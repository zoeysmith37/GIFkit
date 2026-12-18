//! Non-destructive live edit stack.
//!
//! The base animation holds the pixels. Everything else is applied live when
//! a frame is shown or exported:
//!
//!   base frames
//!     → transform: cut range, speed, reverse/boomerang (the frame *plan*),
//!                  crop → resize → flip/rotate (geometry)
//!     → ordered layers, bottom to top: effects / censor / image / text
//!
//! Layer coordinates and frame ranges refer to the output (what you see).

use crate::pixels::Pixels;
use crate::anim::{effective_delay, Animation, Frame};
use crate::effects::{self, CensorSettings, EffectSettings, ShieldSettings, WatermarkSettings, WatermarkSprite};
use crate::geo::{map_box, GeoMap, Obb};
use crate::ops::{self, AspectMode, ResizeFilter};
use crate::overlay::{OverlaySource, Placement};
use crate::shapes::{self, EmojiSettings, MarkupSettings, ShapeKind, ShapeSettings, StrokeSprite};
use crate::text::{self, Annotation, FontEntry};
use image::{imageops, Rgba, RgbaImage};
use rayon::prelude::*;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

// ---------------------------------------------------------------- transform

#[derive(Clone, Copy, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub enum SpeedMode {
    Percent,
    DelayAll,
    Fps,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Transform {
    // timing
    pub cut_on: bool,
    pub cut_by_time: bool,
    /// 1-based inclusive base frame range; end 0 = last
    pub cut_start: usize,
    pub cut_end: usize,
    pub cut_t0: f32,
    pub cut_t1: f32,
    pub speed_on: bool,
    pub speed_mode: SpeedMode,
    pub speed_val: f32,
    pub reverse: bool,
    pub boomerang: bool,
    /// master switch for reverse / boomerang / loop
    pub play_on: bool,
    pub set_loop: bool,
    pub loop_count: u16,
    // geometry
    pub crop_on: bool,
    /// the part of the crop inside the frame: x, y, w, h (source px)
    pub crop: [u32; 4],
    /// how far the crop reaches past the frame's top, right, bottom and left
    /// edges (source px): a bigger canvas, as Photoshop's crop does
    pub crop_grow: [u32; 4],
    /// what fills the canvas past the frame
    pub crop_fill_transparent: bool,
    pub crop_fill: [u8; 3],
    pub resize_on: bool,
    pub rs_w: u32,
    pub rs_h: u32,
    pub rs_pct: f32,
    pub rs_mode: AspectMode,
    pub rs_filter: ResizeFilter,
    /// master switch for flips / rotation
    pub rot_on: bool,
    pub flip_v: bool,
    pub flip_h: bool,
    /// 0, 90, 180 or 270 (clockwise)
    pub rot: u16,
    pub rot_any: bool,
    pub rot_deg: f32,
    pub rot_expand: bool,
    pub rot_bg_transparent: bool,
    pub rot_bg: [u8; 3],
    // extra canvas around the frames, after everything else
    pub pad_on: bool,
    /// pixels added at the top, right, bottom and left
    pub pad: [u32; 4],
    pub pad_transparent: bool,
    pub pad_color: [u8; 3],
    /// for previews: the frames given are this much smaller than the
    /// source (0 or 1 = full size); never saved
    #[serde(skip)]
    pub pre_scale: f32,
    /// a shape the GIF itself shows only inside (or outside): see-through past it
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mask: Option<crate::shapes::LayerMask>,
}

impl Default for Transform {
    fn default() -> Self {
        Self {
            cut_on: false,
            cut_by_time: false,
            cut_start: 1,
            cut_end: 0,
            cut_t0: 0.0,
            cut_t1: 1.0,
            speed_on: false,
            speed_mode: SpeedMode::Percent,
            speed_val: 100.0,
            reverse: false,
            boomerang: false,
            set_loop: false,
            play_on: true,
            loop_count: 0,
            crop_on: false,
            crop: [0, 0, 0, 0],
            crop_grow: [0; 4],
            crop_fill_transparent: true,
            crop_fill: [255, 255, 255],
            resize_on: false,
            rs_w: 0,
            rs_h: 0,
            rs_pct: 0.0,
            rs_mode: AspectMode::CenterCrop,
            rs_filter: ResizeFilter::Lanczos3,
            rot_on: false,
            flip_v: false,
            flip_h: false,
            rot: 0,
            rot_any: false,
            rot_deg: 45.0,
            rot_expand: true,
            rot_bg_transparent: true,
            rot_bg: [255, 255, 255],
            pad_on: false,
            pad: [0; 4],
            pad_transparent: false,
            pad_color: [255, 255, 255],
            pre_scale: 1.0,
            mask: None,
        }
    }
}

/// The longest side a resize may make: the most WebP allows, and well past
/// what anyone shares, so a stray number can't use up all memory.
pub const MAX_SIDE: u32 = 16383;

pub fn resize_target(w: u32, h: u32, tw: u32, th: u32, pct: f32) -> Option<(u32, u32)> {
    let t = if pct > 0.0 {
        (((w as f32 * pct / 100.0).round() as u32).max(1), ((h as f32 * pct / 100.0).round() as u32).max(1))
    } else {
        match (tw, th) {
            (0, 0) => return None,
            (tw, 0) => (tw, ((h as f32 * tw as f32 / w as f32).round() as u32).max(1)),
            (0, th) => (((w as f32 * th as f32 / h as f32).round() as u32).max(1), th),
            (tw, th) => (tw, th),
        }
    };
    let side = t.0.max(t.1);
    if side <= MAX_SIDE {
        return Some(t);
    }
    let k = MAX_SIDE as f32 / side as f32;
    Some((((t.0 as f32 * k).round() as u32).clamp(1, MAX_SIDE), ((t.1 as f32 * k).round() as u32).clamp(1, MAX_SIDE)))
}

impl Transform {
    pub fn geometry_identity(&self) -> bool {
        !(self.crop_on && self.crop[2] > 0 && self.crop[3] > 0) && !self.resize_on && !self.rotates() && !self.pads()
    }

    pub(crate) fn pre(&self) -> f32 {
        if self.pre_scale > 0.0 && self.pre_scale < 1.0 { self.pre_scale } else { 1.0 }
    }

    /// The same edits for frames `s` times the size (pixel amounts scale).
    pub fn scaled(&self, s: f32) -> Transform {
        let mut t = self.clone();
        let px = |v: u32| if v == 0 { 0 } else { ((v as f32 * s).round() as u32).max(1) };
        t.crop = self.crop.map(px);
        t.crop_grow = self.crop_grow.map(px);
        t.rs_w = px(self.rs_w);
        t.rs_h = px(self.rs_h);
        t.pad = self.pad.map(px);
        t.pre_scale = s;
        t
    }

    /// The crop is on and has an area.
    pub fn crops(&self) -> bool {
        self.crop_on && self.crop[2] > 0 && self.crop[3] > 0
    }

    /// The crop reaches past the frame's edges.
    pub fn crop_grows(&self) -> bool {
        self.crops() && self.crop_grow.iter().any(|g| *g > 0)
    }

    /// The whole crop, past the edges included: x, y (negative past the
    /// top or left), w, h. None when there's no crop.
    pub fn crop_area(&self) -> Option<[i64; 4]> {
        self.crops().then(|| {
            let [t, r, b, l] = self.crop_grow.map(|g| g as i64);
            let [x, y, w, h] = self.crop.map(|v| v as i64);
            [x - l, y - t, w + l + r, h + t + b]
        })
    }

    /// Set the whole crop (it may reach past the frame, `fw` × `fh`): the
    /// part inside goes in `crop`, the rest in `crop_grow`. An area wholly
    /// off the frame is moved back until it covers a pixel of it.
    pub fn set_crop_area(&mut self, a: [i64; 4], fw: u32, fh: u32) {
        let (fw, fh) = (fw.max(1) as i64, fh.max(1) as i64);
        let (w, h) = (a[2].max(1), a[3].max(1));
        let x = a[0].clamp(1 - w, fw - 1);
        let y = a[1].clamp(1 - h, fh - 1);
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = ((x + w).min(fw), (y + h).min(fh));
        self.crop = [x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32];
        self.crop_grow = [(y0 - y) as u32, (x + w - x1) as u32, (y + h - y1) as u32, (x0 - x) as u32];
    }

    /// Put the cropped frame on the bigger canvas the crop reaches out to.
    fn apply_crop_grow(&self, img: RgbaImage) -> RgbaImage {
        if !self.crop_grows() {
            return img;
        }
        let [t, r, b, l] = self.crop_grow;
        let bg = if self.crop_fill_transparent { Rgba([0, 0, 0, 0]) } else { Rgba([self.crop_fill[0], self.crop_fill[1], self.crop_fill[2], 255]) };
        let (w, h) = img.dimensions();
        let mut out = RgbaImage::from_pixel(w + l + r, h + t + b, bg);
        imageops::replace(&mut out, &img, l as i64, t as i64);
        out
    }

    /// Adds canvas around the frames.
    pub fn pads(&self) -> bool {
        self.pad_on && self.pad.iter().any(|p| *p > 0)
    }

    /// Put the frame on a bigger canvas (transparent or a colour).
    fn apply_pad(&self, img: RgbaImage) -> RgbaImage {
        if !self.pads() {
            return img;
        }
        let [t, r, b, l] = self.pad;
        let bg = if self.pad_transparent { Rgba([0, 0, 0, 0]) } else { Rgba([self.pad_color[0], self.pad_color[1], self.pad_color[2], 255]) };
        let (w, h) = img.dimensions();
        let mut out = RgbaImage::from_pixel(w + l + r, h + t + b, bg);
        imageops::replace(&mut out, &img, l as i64, t as i64);
        out
    }

    /// The GIF's mask, when one is on.
    pub fn active_mask(&self) -> Option<&crate::shapes::LayerMask> {
        self.mask.as_ref().filter(|m| m.on)
    }

    pub fn is_identity(&self) -> bool {
        self.active_mask().is_none() && self.geometry_identity() && !self.cut_on && !(self.speed_on && !(self.speed_mode == SpeedMode::Percent && self.speed_val == 100.0)) && !(self.play_on && (self.reverse || self.boomerang || self.set_loop))
    }

    pub fn rotates(&self) -> bool {
        self.rot_on && (self.flip_v || self.flip_h || self.rot % 360 != 0 || (self.rot_any && self.rot_deg % 360.0 != 0.0))
    }

    /// Crop → resize → flip / rotate.
    pub fn apply_geometry(&self, src: &RgbaImage) -> RgbaImage {
        let mut img: Option<RgbaImage> = None;
        let cur = |i: &Option<RgbaImage>| -> (u32, u32) { i.as_ref().map(|x| x.dimensions()).unwrap_or(src.dimensions()) };
        if self.crop_on && self.crop[2] > 0 && self.crop[3] > 0 {
            let (w, h) = src.dimensions();
            let x = self.crop[0].min(w.saturating_sub(1));
            let y = self.crop[1].min(h.saturating_sub(1));
            let cw = self.crop[2].clamp(1, w - x);
            let ch = self.crop[3].clamp(1, h - y);
            img = Some(self.apply_crop_grow(imageops::crop_imm(src, x, y, cw, ch).to_image()));
        }
        if self.resize_on {
            let (w, h) = cur(&img);
            if let Some((tw, th)) = resize_target(w, h, self.rs_w, self.rs_h, self.rs_pct) {
                if (tw, th) != (w, h) || self.rs_mode == AspectMode::FitPad {
                    let s = img.as_ref().unwrap_or(src);
                    img = Some(ops::resize_image(s, tw, th, self.rs_mode, self.rs_filter));
                }
            }
        }
        let mut out = img.unwrap_or_else(|| src.clone());
        if !self.rot_on {
            return self.apply_pad(out);
        }
        if self.flip_v {
            out = imageops::flip_vertical(&out);
        }
        if self.flip_h {
            out = imageops::flip_horizontal(&out);
        }
        match self.rot % 360 {
            90 => out = imageops::rotate90(&out),
            180 => out = imageops::rotate180(&out),
            270 => out = imageops::rotate270(&out),
            _ => {}
        }
        if self.rot_any && self.rot_deg % 360.0 != 0.0 {
            let bg = if self.rot_bg_transparent { Rgba([0, 0, 0, 0]) } else { Rgba([self.rot_bg[0], self.rot_bg[1], self.rot_bg[2], 255]) };
            out = ops::rotate_any_image(&out, self.rot_deg, bg, self.rot_expand);
        }
        self.apply_pad(out)
    }

    /// Where `apply_geometry` moves source pixels (must mirror it exactly).
    pub fn geo_map(&self, w: u32, h: u32) -> GeoMap {
        // a preview is made from frames `pre_scale` times the source size
        // (w × h are those frames): source pixels shrink first
        let p = self.pre();
        let mut g = GeoMap::new(w as f32 / p, h as f32 / p);
        if p < 1.0 {
            g.scale_to(p, p, w as f32, h as f32);
        }
        let (mut cw, mut ch) = (w, h);
        if self.crop_on && self.crop[2] > 0 && self.crop[3] > 0 {
            let x = self.crop[0].min(w.saturating_sub(1));
            let y = self.crop[1].min(h.saturating_sub(1));
            cw = self.crop[2].clamp(1, w - x);
            ch = self.crop[3].clamp(1, h - y);
            g.crop(x as f32, y as f32, cw as f32, ch as f32);
            if self.crop_grows() {
                let [t, r, b, l] = self.crop_grow;
                cw += l + r;
                ch += t + b;
                g.offset(l as f32, t as f32, cw as f32, ch as f32);
            }
        }
        if self.resize_on {
            if let Some((tw, th)) = resize_target(cw, ch, self.rs_w, self.rs_h, self.rs_pct) {
                if (tw, th) != (cw, ch) || self.rs_mode == AspectMode::FitPad {
                    let (fw, fh) = (cw as f32, ch as f32);
                    match self.rs_mode {
                        AspectMode::Stretch => g.scale_to(tw as f32 / fw, th as f32 / fh, tw as f32, th as f32),
                        AspectMode::CenterCrop => {
                            let s = (tw as f32 / fw).max(th as f32 / fh);
                            let nw = ((fw * s).round() as u32).max(tw);
                            let nh = ((fh * s).round() as u32).max(th);
                            g.scale_to(nw as f32 / fw, nh as f32 / fh, nw as f32, nh as f32);
                            g.crop(((nw - tw) / 2) as f32, ((nh - th) / 2) as f32, tw as f32, th as f32);
                        }
                        AspectMode::FitPad => {
                            let s = (tw as f32 / fw).min(th as f32 / fh);
                            let nw = ((fw * s).round() as u32).clamp(1, tw);
                            let nh = ((fh * s).round() as u32).clamp(1, th);
                            g.scale_to(nw as f32 / fw, nh as f32 / fh, nw as f32, nh as f32);
                            g.offset(((tw - nw) / 2) as f32, ((th - nh) / 2) as f32, tw as f32, th as f32);
                        }
                    }
                }
            }
        }
        if self.rot_on {
            if self.flip_v {
                g.flip_v();
            }
            if self.flip_h {
                g.flip_h();
            }
            match self.rot % 360 {
                90 => g.rot90(),
                180 => g.rot180(),
                270 => g.rot270(),
                _ => {}
            }
            if self.rot_any && self.rot_deg % 360.0 != 0.0 {
                g.rot_any(self.rot_deg, self.rot_expand);
            }
        }
        if self.pads() {
            let [t, r, b, l] = self.pad;
            let (w, h) = (g.w, g.h);
            g.offset(l as f32, t as f32, w + (l + r) as f32, h + (t + b) as f32);
        }
        g
    }

    /// The new delay in hundredths of a second, before rounding. Delays under
    /// 2 cs are measured as players show them (10 cs).
    fn scale_delay_exact(&self, d: u16) -> f64 {
        let v = self.speed_val.max(0.01) as f64;
        match self.speed_mode {
            SpeedMode::Percent => crate::anim::effective_delay(d) as f64 * 100.0 / v,
            SpeedMode::DelayAll => v,
            SpeedMode::Fps => 100.0 / v,
        }
    }

    fn scale_delay(&self, d: u16) -> u16 {
        if !self.speed_on {
            return d;
        }
        let v = self.speed_val.max(0.01);
        match self.speed_mode {
            SpeedMode::Percent => ((d as f32 * 100.0 / v).round() as u16).max(1),
            SpeedMode::DelayAll => (v.round() as u16).max(1),
            SpeedMode::Fps => ((100.0 / v).round() as u16).max(1),
        }
    }

    /// Base frame range kept by the cut (0-based inclusive).
    pub fn cut_range(&self, base: &Animation) -> (usize, usize) {
        let n = base.len();
        if n == 0 {
            return (0, 0);
        }
        if !self.cut_on {
            return (0, n - 1);
        }
        if self.cut_by_time {
            return ops::time_to_frame_range(base, self.cut_t0, self.cut_t1);
        }
        let s = self.cut_start.clamp(1, n) - 1;
        let e = if self.cut_end == 0 { n - 1 } else { self.cut_end.clamp(1, n) - 1 };
        (s.min(e), e.max(s))
    }
}

// ---------------------------------------------------------------- layers

#[derive(Clone)]
pub struct OverlayLayer {
    pub src: Arc<OverlaySource>,
    /// Placement per output frame.
    pub placements: Vec<Placement>,
    pub opacity: f32,
}

impl OverlayLayer {
    pub fn placement(&self, i: usize) -> Placement {
        self.placements.get(i).or(self.placements.last()).copied().unwrap_or(Placement { enabled: false, x: 0, y: 0, w: 0, h: 0, angle: 0.0 })
    }
}

#[derive(Clone)]
pub enum LayerKind {
    Effects(Box<EffectSettings>),
    Text(Annotation),
    Censor(CensorSettings),
    Overlay(OverlayLayer),
    Watermark(Box<WatermarkSettings>),
    Shield(ShieldSettings),
    Shape(Box<ShapeSettings>),
    Markup(MarkupSettings),
    Emoji(Box<EmojiSettings>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Effects,
    /// an effects layer of adjustments made in the Adjust panel
    Adjust,
    /// an effects layer made in the Animation panel
    Animation,
    Text,
    Censor,
    Overlay,
    Watermark,
    Shield,
    Shape,
    Markup,
    Emoji,
}

#[derive(Clone)]
pub struct Layer {
    pub id: u64,
    pub visible: bool,
    pub kind: LayerKind,
    /// user-chosen name (None = automatic)
    pub label: Option<String>,
    /// clips and keyframes from the timeline
    pub timing: crate::timeline::Timing,
    /// can't be moved or changed on the timeline or the picture
    pub locked: bool,
    /// its bar's colour on the timeline (None: by kind)
    pub color: Option<[u8; 3]>,
    /// the whole layer's opacity, % (on top of any keyed opacity)
    pub opacity: f32,
    /// a clipping mask: shows only where the nearest unclipped layer below
    /// it has drawn something, as in Photoshop
    pub clip: bool,
    /// a shape the layer shows only inside (or outside, inverted)
    pub mask: Option<crate::shapes::LayerMask>,
    /// mirrored left to right, top to bottom, in its own box
    pub flip: [bool; 2],
    /// how it meets what's under it (Photoshop's blend modes)
    pub blend: crate::adjust::Blend,
    /// stroke, drop shadow and outer glow (text, shapes and emoji)
    pub style: crate::layerstyle::LayerStyle,
    /// the group (folder) it's in
    pub group: Option<u64>,
    /// its group is hidden (kept by `Stack::tidy_groups`, not saved)
    pub in_hidden: bool,
}

impl Layer {
    /// Can it have a layer style? (text, shapes, emoji and images)
    pub fn can_style(k: &LayerKind) -> bool {
        matches!(k, LayerKind::Text(_) | LayerKind::Shape(_) | LayerKind::Emoji(_) | LayerKind::Overlay(_))
    }

    /// Can it be mirrored? (things drawn in a box)
    pub fn can_flip(&self) -> bool {
        matches!(self.kind, LayerKind::Text(_) | LayerKind::Shape(_) | LayerKind::Emoji(_) | LayerKind::Overlay(_))
    }

    /// Its mask, when one is on.
    pub fn active_mask(&self) -> Option<&crate::shapes::LayerMask> {
        self.mask.as_ref().filter(|m| m.on)
    }

    /// Its motion at plan frame `i` of `n`, with the layer's own opacity and
    /// its fades in.
    pub fn motion(&self, i: usize, n: usize) -> crate::timeline::Motion {
        let mut m = self.timing.motion(i);
        m.opacity *= (self.opacity / 100.0).clamp(0.0, 1.0) * self.timing.fade_at(i, n);
        m
    }

    pub fn kind(&self) -> Kind {
        match self.kind {
            LayerKind::Effects(ref fx) if fx.anim => Kind::Animation,
            LayerKind::Effects(ref fx) if fx.adjust_layer => Kind::Adjust,
            LayerKind::Effects(_) => Kind::Effects,
            LayerKind::Text(_) => Kind::Text,
            LayerKind::Censor(_) => Kind::Censor,
            LayerKind::Overlay(_) => Kind::Overlay,
            LayerKind::Watermark(_) => Kind::Watermark,
            LayerKind::Shield(_) => Kind::Shield,
            LayerKind::Shape(_) => Kind::Shape,
            LayerKind::Markup(_) => Kind::Markup,
            LayerKind::Emoji(_) => Kind::Emoji,
        }
    }
    /// Shown: its own eye and its group's are both open.
    pub fn shown(&self) -> bool {
        self.visible && !self.in_hidden
    }

    pub fn active(&self) -> bool {
        self.shown()
            && match &self.kind {
                LayerKind::Effects(fx) => **fx != EffectSettings { anim: fx.anim, adjust_layer: fx.adjust_layer, ..Default::default() },
                LayerKind::Text(t) => !t.text.is_empty(),
                LayerKind::Censor(c) => c.w > 0 && c.h > 0,
                LayerKind::Overlay(_) => true,
                LayerKind::Watermark(w) => w.active(),
                LayerKind::Shield(s) => s.strength > 0.0 && (s.pattern || s.noise || s.jitter),
                LayerKind::Shape(s) => s.w > 0 && s.h > 0,
                LayerKind::Markup(m) => !m.strokes.is_empty(),
                LayerKind::Emoji(e) => e.w > 0 && e.h > 0,
            }
    }
    /// The layer's oriented box in source-frame space (for source frame `src`).
    pub fn source_box(&self, src: usize, fonts: &[FontEntry]) -> Option<Obb> {
        match &self.kind {
            LayerKind::Effects(_) | LayerKind::Watermark(_) | LayerKind::Shield(_) | LayerKind::Markup(_) => None,
            LayerKind::Shape(s) => Some(Obb::from_rect(s.x as f32, s.y as f32, s.w as f32, s.h as f32, s.angle)),
            LayerKind::Emoji(e) => Some(Obb::from_rect(e.x as f32, e.y as f32, e.w as f32, e.h as f32, e.angle)),
            LayerKind::Text(t) => {
                if t.text.is_empty() {
                    return None;
                }
                let (w, h) = text::measure(fonts, t);
                Some(Obb::from_rect(t.x as f32, t.y as f32, w as f32, h as f32, t.angle))
            }
            LayerKind::Censor(c) => Some(Obb::from_rect(c.x as f32, c.y as f32, c.w as f32, c.h as f32, c.angle)),
            LayerKind::Overlay(o) => {
                let p = o.placement(src);
                p.enabled.then(|| Obb::from_rect(p.x as f32, p.y as f32, p.w as f32, p.h as f32, p.angle))
            }
        }
    }

    /// Content that should stay readable (never shown upside-down after flips).
    pub fn readable(&self) -> bool {
        match &self.kind {
            LayerKind::Censor(_) => false,
            // arrows and bubbles follow flips; an emoji stays the right way up
            LayerKind::Shape(s) => s.kind == ShapeKind::Emoji,
            _ => true,
        }
    }

    pub fn name(&self) -> String {
        if let Some(l) = self.label.as_ref().filter(|l| !l.trim().is_empty()) {
            return l.clone();
        }
        match &self.kind {
            LayerKind::Effects(fx) if fx.anim => "Animation".into(),
            LayerKind::Effects(fx) if fx.adjust_layer => crate::adjust::layer_name(&fx.adjust),
            LayerKind::Effects(_) => "Effects".into(),
            LayerKind::Text(t) => t.text.lines().next().unwrap_or("").to_string(),
            LayerKind::Censor(c) => format!("Censor · {:?}", c.method),
            LayerKind::Overlay(o) => o.src.name.clone(),
            LayerKind::Watermark(w) => if w.use_image { "Watermark · image".into() } else { format!("Watermark · {}", w.text) },
            LayerKind::Shield(_) => "AI shield".into(),
            LayerKind::Shape(s) => {
                if s.kind == ShapeKind::Emoji {
                    format!("Emoji · {}", crate::emoji::name_of(&s.emoji))
                } else {
                    format!("Shape · {}", s.kind.label())
                }
            }
            LayerKind::Markup(m) => format!("Markup · {} stroke{}", m.strokes.len(), if m.strokes.len() == 1 { "" } else { "s" }),
            LayerKind::Emoji(e) => format!("Emoji · {}", crate::emoji::name_of(&e.emoji)),
        }
    }
}

/// Hash of a layer's content (not its id or visibility).
pub fn layer_signature(l: &Layer) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    match &l.kind {
        LayerKind::Effects(fx) => format!("{fx:?}").hash(&mut h),
        LayerKind::Text(t) => format!("{t:?}").hash(&mut h),
        LayerKind::Censor(c) => format!("{c:?}").hash(&mut h),
        LayerKind::Overlay(o) => (o.opacity.to_bits(), format!("{:?}", o.placements), Arc::as_ptr(&o.src) as usize).hash(&mut h),
        LayerKind::Watermark(w) => (format!("{w:?}"), w.image.as_ref().map(|i| Arc::as_ptr(i) as usize)).hash(&mut h),
        LayerKind::Shield(sh) => format!("{sh:?}").hash(&mut h),
        LayerKind::Shape(sh) => format!("{sh:?}").hash(&mut h),
        LayerKind::Markup(m) => format!("{m:?}").hash(&mut h),
        LayerKind::Emoji(e) => format!("{e:?}").hash(&mut h),
    }
    if !l.timing.is_default() {
        format!("{:?}", l.timing).hash(&mut h);
    }
    if l.opacity < 100.0 {
        l.opacity.to_bits().hash(&mut h);
    }
    if l.clip {
        "clip".hash(&mut h);
    }
    if l.blend != crate::adjust::Blend::Normal {
        l.blend.hash(&mut h);
    }
    if !l.style.is_none() {
        format!("{:?}", l.style).hash(&mut h);
    }
    if let Some(m) = &l.mask {
        format!("{m:?}").hash(&mut h);
    }
    if l.flip != [false; 2] {
        l.flip.hash(&mut h);
    }
    h.finish()
}

#[derive(Clone, Default)]
pub struct Stack {
    pub transform: Transform,
    /// Bottom-most first.
    pub layers: Vec<Layer>,
    pub next_id: u64,
    /// named points on the timeline (output frames), sorted
    pub markers: Vec<crate::timeline::Marker>,
    /// how fast each part plays (output frames), sorted; empty: as it is
    pub speed_env: Vec<crate::timeline::SpeedPoint>,
    /// the GIF track's bar colour on the timeline (None: the accent)
    pub gif_color: Option<[u8; 3]>,
    /// guide lines dragged out of the rulers, in output pixels
    pub guides: Vec<Guide>,
    /// layer groups (folders); their layers sit together in `layers`
    pub groups: Vec<Group>,
}

/// A folder of layers, shown, hidden, locked and moved as one.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Group {
    pub id: u64,
    pub name: String,
    pub visible: bool,
    pub locked: bool,
    /// its layers listed under it in the Layers panel
    pub open: bool,
    /// Pass Through, as Photoshop's default: its layers blend with what's
    /// under the group one by one, as if there were no group
    pub pass_through: bool,
    /// otherwise its layers are put together first, then laid over what's
    /// under it in this mode
    pub blend: crate::adjust::Blend,
    /// %, the whole group's
    pub opacity: f32,
    /// its label colour in the Layers panel, as Photoshop's
    pub color: Option<[u8; 3]>,
}

impl Group {
    /// Are its layers put together on their own before they meet what's
    /// under it?
    pub fn isolated(&self) -> bool {
        !self.pass_through || self.opacity < 99.95
    }
}

impl Default for Group {
    fn default() -> Self {
        Group { id: 0, name: "Group".into(), visible: true, locked: false, open: true, pass_through: true, blend: Default::default(), opacity: 100.0, color: None }
    }
}

/// A guide line: an upright one at x = `at`, or a level one at y = `at`.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Guide {
    pub vertical: bool,
    pub at: f32,
    /// made on the original file's view (its own pixels), not the result's
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source: bool,
}

/// Size of a preview frame `s` times the source size.
pub fn proxy_size(w: u32, h: u32, s: f32) -> (u32, u32) {
    (((w as f32 * s).round() as u32).max(1), ((h as f32 * s).round() as u32).max(1))
}

/// Give the frames their sped up delays without going under 2 cs, which
/// browsers and players turn into 10 cs (a crawl). Frames too short to show
/// are skipped and their time goes to the frame before, so the overall speed
/// is right. Rounding error is carried along instead of piling up.
fn retime(plan: &mut [PlanFrame], exact: &[f64]) {
    let mut t = 0.0f64;
    let mut open: Option<(usize, i64)> = None; // frame being timed, its start
    for i in 0..plan.len() {
        if !plan[i].enabled {
            continue;
        }
        let now = t.round() as i64;
        match open {
            Some((_, start)) if now - start < 2 => {
                // still under 2 cs: this frame folds into the open one
                plan[i].enabled = false;
                plan[i].delay = 0;
            }
            _ => {
                if let Some((o, start)) = open {
                    plan[o].delay = (now - start).clamp(2, u16::MAX as i64) as u16;
                }
                open = Some((i, now));
            }
        }
        t += exact[i];
    }
    if let Some((o, start)) = open {
        plan[o].delay = (t.round() as i64 - start).clamp(2, u16::MAX as i64) as u16;
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PlanFrame {
    pub src: usize,
    pub delay: u16,
    pub enabled: bool,
}

/// Per-render cache: layer maps and text sprites (already scaled / rotated
/// into output space), computed once per render.
pub struct Prepared {
    /// this one alone: the graphics card keeps its sprites by their address,
    /// and a new Prepared can reuse an old one's addresses. Keyed by the
    /// layers' signature instead, flipping a layer and back (the same
    /// signature again) showed old sprites of other layers.
    pub id: u64,
    pub maps: Vec<GeoMap>,
    sprites: Vec<Option<(RgbaImage, i64, i64)>>,
    /// typing text: the picture after each step (the last step is `sprites`)
    reveals: Vec<Vec<RgbaImage>>,
    watermarks: Vec<Option<WatermarkSprite>>,
    /// shape and markup sprites per layer, each with its source frame range
    stamps: Vec<Vec<StrokeSprite>>,
    /// each layer's mask shape, feathered, where it sits before any motion
    /// (None: no mask, or one too small to draw)
    lmasks: Vec<Option<(RgbaImage, i64, i64)>>,
    /// the GIF's own mask, the same way
    base_mask: Option<(RgbaImage, i64, i64)>,
}

impl Prepared {
    /// Was this made for `st`'s layers? (one entry per layer)
    pub fn fits(&self, st: &Stack) -> bool {
        let n = st.layers.len();
        self.maps.len() == n && self.sprites.len() == n && self.watermarks.len() == n && self.stamps.len() == n && self.reveals.len() == n && self.lmasks.len() == n
    }
}

/// What a clipping base and the layers clipped to it add over `under`, on
/// its own: `img` is under with it on top, `mask` its coverage. Straight
/// colours, see-through elsewhere.
fn lift(img: &RgbaImage, under: &RgbaImage, mask: &image::GrayImage) -> RgbaImage {
    use rayon::prelude::*;
    let mut out = RgbaImage::new(img.width(), img.height());
    out.par_chunks_mut(4).zip(img.par_chunks(4)).zip(under.par_chunks(4)).zip(mask.as_raw().par_iter()).for_each(|(((o, p), u), m)| {
        let a = *m as f32 / 255.0;
        if a <= 0.0 {
            return;
        }
        // premultiplied: img = base + under * (1 - a)
        let (pa, ua) = (p[3] as f32 / 255.0, u[3] as f32 / 255.0);
        let ba = (pa - ua * (1.0 - a)).clamp(0.0, 1.0);
        if ba <= 0.0 {
            return;
        }
        for k in 0..3 {
            let bp = (p[k] as f32 * pa - u[k] as f32 * ua * (1.0 - a)).max(0.0);
            o[k] = (bp / ba).round().clamp(0.0, 255.0) as u8;
        }
        o[3] = (ba * 255.0).round() as u8;
    });
    out
}

/// Mirror a sprite (before it's turned into place).
fn flip_image(img: &mut RgbaImage, flip: [bool; 2]) {
    if flip[0] {
        image::imageops::flip_horizontal_in_place(img);
    }
    if flip[1] {
        image::imageops::flip_vertical_in_place(img);
    }
}

/// Mix `img` back toward `before` where `mask` is clear: a clipped layer
/// shows only where its base drew.
fn mask_blend(img: &mut RgbaImage, before: &RgbaImage, mask: &image::GrayImage) {
    use rayon::prelude::*;
    img.par_chunks_mut(4).zip(before.par_chunks(4)).zip(mask.as_raw().par_iter()).for_each(|((p, q), m)| {
        let a = *m as f32 / 255.0;
        for k in 0..4 {
            p[k] = (q[k] as f32 + (p[k] as f32 - q[k] as f32) * a).round() as u8;
        }
    });
}

/// Pictures shrunk to `w`×`h` with the triangle filter: on the graphics card
/// when there is one, otherwise on every core.
/// `shrink_images` for stored frames: a batch at a time is unpacked, shrunk
/// and packed again, so a long animation is never all unpacked at once.
pub fn shrink_pixels(frames: &[&Pixels], w: u32, h: u32) -> Vec<Pixels> {
    let mut out = Vec::with_capacity(frames.len());
    for chunk in frames.chunks(16) {
        let owned: Vec<Arc<RgbaImage>> = chunk.iter().map(|p| p.get()).collect();
        let imgs: Vec<&RgbaImage> = owned.iter().map(|x| &**x).collect();
        let small = shrink_images(&imgs, w, h);
        out.extend(small.into_par_iter().map(|i| Pixels::new(i).packed()).collect::<Vec<_>>());
    }
    out
}

pub fn shrink_images(imgs: &[&RgbaImage], w: u32, h: u32) -> Vec<RgbaImage> {
    if let Some(v) = crate::gpu_render::shrink_many(imgs, w, h).filter(|v| v.len() == imgs.len()) {
        return v;
    }
    imgs.par_iter().map(|i| image::imageops::resize(*i, w, h, image::imageops::FilterType::Triangle)).collect()
}

/// Run the calling thread at a lower priority, so long background renders
/// never starve the desktop compositor or the app's own UI.
pub fn lower_thread_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        // on Linux the nice value is per thread
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 10);
    }
    #[cfg(windows)]
    unsafe {
        // Windows runs normal priority threads round-robin, so a pool of busy
        // workers would otherwise take turns with the UI thread and stall playback
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
    }
    #[cfg(target_os = "macos")]
    unsafe {
        // "utility" quality of service: runs on efficiency cores first and yields to the UI
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
}

/// Background work steps aside while the user is working: the UI marks
/// itself busy for a moment on each input, and long jobs wait between frames
/// until it's been quiet. On a laptop the CPU, its graphics and their power
/// budget are shared, so a busy encoder otherwise slows every redraw.
static FG_UNTIL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn clock_ms() -> u64 {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

thread_local! {
    static IS_UI: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The UI thread: never waits in `yield_to_foreground`.
pub fn mark_ui_thread() {
    IS_UI.with(|c| c.set(true));
}

/// The user is doing something: background work waits for `ms`.
pub fn foreground_busy(ms: u64) {
    FG_UNTIL.fetch_max(clock_ms() + ms, Ordering::Relaxed);
}

static PLAYING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The preview is playing: background work on the graphics card goes a
/// frame at a time with a rest between, so playback never waits on it.
pub fn set_playing(on: bool) {
    PLAYING.store(on, Ordering::Relaxed);
}

pub fn playing() -> bool {
    PLAYING.load(Ordering::Relaxed)
}

/// In background work, between frames: wait while the user is busy (or
/// until the job is stopped).
pub fn yield_to_foreground(progress: Option<&AtomicUsize>) {
    if IS_UI.with(|c| c.get()) {
        return;
    }
    while clock_ms() < FG_UNTIL.load(Ordering::Relaxed) && !stopped(progress) {
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
}

/// Thread pool for background work (pre-rendering, compression, exports) so
/// it never competes with preview rendering on the UI thread's pool.
pub fn bg_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
        rayon::ThreadPoolBuilder::new()
            .num_threads(n.saturating_sub(1).max(1))
            .thread_name(|i| format!("gifkit-bg-{i}"))
            .start_handler(|_| lower_thread_priority())
            .build()
            .expect("thread pool")
    })
}

impl Stack {
    pub fn push(&mut self, kind: LayerKind) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.layers.push(Layer { id, visible: true, kind, label: None, timing: Default::default(), locked: false, color: None, opacity: 100.0, clip: false, mask: None, flip: [false; 2], blend: Default::default(), style: Default::default(), group: None, in_hidden: false });
        id
    }

    pub fn index_of(&self, id: u64) -> Option<usize> {
        self.layers.iter().position(|l| l.id == id)
    }

    pub fn needs_render(&self) -> bool {
        !self.eff_transform(true).geometry_identity() || self.transform.active_mask().is_some() || self.layers.iter().any(|l| l.active())
    }

    pub fn is_empty(&self) -> bool {
        self.layers.is_empty() && self.transform.is_identity()
    }

    /// Keeps groups sound: each group's layers together (strays leave it),
    /// no empty groups, and hidden groups hiding their layers.
    pub fn tidy_groups(&mut self) {
        let ids: Vec<u64> = self.groups.iter().map(|g| g.id).collect();
        for l in &mut self.layers {
            if l.group.is_some_and(|g| !ids.contains(&g)) {
                l.group = None;
            }
        }
        for &gid in &ids {
            // runs of this group's layers; the longest stays (the top one on a tie)
            let mut runs: Vec<(usize, usize)> = Vec::new();
            for (i, l) in self.layers.iter().enumerate() {
                if l.group == Some(gid) {
                    match runs.last_mut() {
                        Some(r) if r.1 == i => r.1 = i + 1,
                        _ => runs.push((i, i + 1)),
                    }
                }
            }
            if runs.len() > 1 {
                let keep = *runs.iter().rev().max_by_key(|r| r.1 - r.0).unwrap();
                for r in runs.iter().filter(|r| **r != keep) {
                    for l in &mut self.layers[r.0..r.1] {
                        l.group = None;
                    }
                }
            }
        }
        let used: std::collections::HashSet<u64> = self.layers.iter().filter_map(|l| l.group).collect();
        self.groups.retain(|g| used.contains(&g.id));
        for l in &mut self.layers {
            l.in_hidden = l.group.and_then(|g| self.groups.iter().find(|x| x.id == g)).is_some_and(|g| !g.visible);
        }
    }

    pub fn group(&self, id: u64) -> Option<&Group> {
        self.groups.iter().find(|g| g.id == id)
    }

    pub fn group_mut(&mut self, id: u64) -> Option<&mut Group> {
        self.groups.iter_mut().find(|g| g.id == id)
    }

    /// The layers of group `id`, bottom to top, as a range of `layers`.
    pub fn group_range(&self, id: u64) -> Option<std::ops::Range<usize>> {
        let a = self.layers.iter().position(|l| l.group == Some(id))?;
        let b = self.layers.iter().rposition(|l| l.group == Some(id))?;
        Some(a..b + 1)
    }

    /// The isolated group layer `li` is in, if any.
    pub fn isolated_group(&self, li: usize) -> Option<&Group> {
        let g = self.layers.get(li)?.group?;
        self.group(g).filter(|g| g.isolated() && g.visible)
    }

    /// Puts layer `li` in a new group of its own. Gives the group's id.
    pub fn group_layer(&mut self, li: usize) -> Option<u64> {
        if li >= self.layers.len() {
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        let n = self.groups.len() + 1;
        self.groups.push(Group { id, name: format!("Group {n}"), ..Default::default() });
        self.layers[li].group = Some(id);
        self.tidy_groups();
        Some(id)
    }

    /// Moves the layers `ids` (keeping their order) so they sit together
    /// at `pos` (a place between layers, 0 = the bottom, counted before
    /// the move). Gives where the block starts.
    pub fn move_block(&mut self, ids: &[u64], pos: usize) -> usize {
        let pos = pos.min(self.layers.len());
        let below = self.layers[..pos].iter().filter(|l| ids.contains(&l.id)).count();
        let mut block = Vec::new();
        let mut i = 0;
        while i < self.layers.len() {
            if ids.contains(&self.layers[i].id) {
                block.push(self.layers.remove(i));
            } else {
                i += 1;
            }
        }
        let at = (pos - below).min(self.layers.len());
        for (k, l) in block.into_iter().enumerate() {
            self.layers.insert(at + k, l);
        }
        at
    }

    /// Puts the layers `ids` in one new group, gathered where the top one
    /// was. Gives the group's id.
    pub fn group_layers(&mut self, ids: &[u64]) -> Option<u64> {
        let top = self.layers.iter().rposition(|l| ids.contains(&l.id))?;
        let at = self.move_block(ids, top + 1);
        let gid = self.next_id;
        self.next_id += 1;
        let n = self.groups.len() + 1;
        self.groups.push(Group { id: gid, name: format!("Group {n}"), ..Default::default() });
        let count = ids.iter().filter(|id| self.index_of(**id).is_some()).count();
        for l in &mut self.layers[at..at + count] {
            l.group = Some(gid);
        }
        self.tidy_groups();
        Some(gid)
    }

    /// Takes the group away, keeping its layers where they are.
    pub fn ungroup(&mut self, id: u64) {
        for l in &mut self.layers {
            if l.group == Some(id) {
                l.group = None;
            }
        }
        self.tidy_groups();
    }

    /// After layer `li` moved: it joins a group it landed inside, stays in
    /// its own while still next to it, and leaves it otherwise.
    pub fn regroup_after_move(&mut self, li: usize) {
        if li >= self.layers.len() {
            return;
        }
        let below = li.checked_sub(1).and_then(|i| self.layers[i].group);
        let above = self.layers.get(li + 1).and_then(|l| l.group);
        let own = self.layers[li].group;
        self.layers[li].group = if below.is_some() && below == above {
            below
        } else if own.is_some() && (own == below || own == above) {
            own
        } else {
            None
        };
        self.tidy_groups();
    }

    pub fn count(&self, k: Kind) -> usize {
        self.layers.iter().filter(|l| l.kind() == k).count()
    }

    /// Hash of everything that affects rendering.
    pub fn signature(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        format!("{:?}", self.transform).hash(&mut h);
        for l in &self.layers {
            (l.id, l.shown(), layer_signature(l)).hash(&mut h);
        }
        for g in self.groups.iter().filter(|g| g.isolated()) {
            (g.id, g.pass_through, g.blend, g.opacity.to_bits()).hash(&mut h);
            if let Some(r) = self.group_range(g.id) {
                (r.start, r.end).hash(&mut h);
            }
        }
        h.finish()
    }

    /// Hash of what affects the frame plan (order / count / timing).
    pub fn plan_signature(&self) -> u64 {
        let t = &self.transform;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (t.cut_on, t.cut_by_time, t.cut_start, t.cut_end, t.cut_t0.to_bits(), t.cut_t1.to_bits(), t.speed_on, format!("{:?}", t.speed_mode), t.speed_val.to_bits(), t.play_on && t.reverse, t.play_on && t.boomerang).hash(&mut h);
        for p in &self.speed_env {
            (p.frame, p.pct.to_bits()).hash(&mut h);
        }
        h.finish()
    }

    pub fn plan(&self, base: &Animation) -> Vec<PlanFrame> {
        if base.is_empty() {
            return Vec::new();
        }
        let t = &self.transform;
        let (s, e) = t.cut_range(base);
        let mut idx: Vec<usize> = (s..=e).collect();
        if t.play_on && t.reverse {
            idx.reverse();
        }
        if t.play_on && t.boomerang && idx.len() > 2 {
            let back: Vec<usize> = idx[1..idx.len() - 1].iter().rev().copied().collect();
            idx.extend(back);
        }
        let mut plan: Vec<PlanFrame> = idx
            .into_iter()
            .map(|src| {
                let f = &base.frames[src];
                PlanFrame { src, delay: t.scale_delay(f.delay_cs), enabled: f.enabled }
            })
            .collect();
        if t.speed_on || !self.speed_env.is_empty() {
            let exact: Vec<f64> = plan
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let d = base.frames[f.src].delay_cs;
                    let d = if t.speed_on { t.scale_delay_exact(d) } else { crate::anim::effective_delay(d) as f64 };
                    d * 100.0 / crate::timeline::speed_at(&self.speed_env, i as f32) as f64
                })
                .collect();
            retime(&mut plan, &exact);
        }
        plan
    }

    /// The source frames the timeline uses: the Cut range (first, last).
    /// None when that's all of them.
    pub fn unused_source(&self, base: &Animation) -> Option<(usize, usize)> {
        if base.is_empty() {
            return None;
        }
        let (s, e) = self.transform.cut_range(base);
        (s > 0 || e + 1 < base.len()).then_some((s, e))
    }

    /// Keep only source frames `s..=e` (the Cut range), so the frames the
    /// timeline doesn't use aren't kept or saved. Everything that counts in
    /// source frames moves down with them; the Cut is taken off, as the
    /// frames left are just the ones it kept. The timeline plays the same.
    pub fn trim_source(&mut self, base: &mut Animation, (s, e): (usize, usize)) {
        let n = e + 1 - s;
        // a 1-based range (`to` 0: to the end) in the frames left; None: none of it is left
        let shift = |from: usize, to: usize| -> Option<(usize, usize)> {
            let (from, to) = (from.max(1), if to == 0 { usize::MAX } else { to });
            if to < s + 1 || from > e + 1 {
                return None;
            }
            let nf = from.saturating_sub(s).max(1);
            let nt = if to > e + 1 { 0 } else { to - s };
            Some((nf, nt))
        };
        // a layer's own range: out of the frames left, it shows on none
        let never = (n + 1, n + 1);
        for l in &mut self.layers {
            match &mut l.kind {
                LayerKind::Text(t) => (t.from, t.to) = shift(t.from, t.to).unwrap_or(never),
                LayerKind::Censor(c) => (c.from, c.to) = shift(c.from, c.to).unwrap_or(never),
                LayerKind::Shape(sh) => (sh.from, sh.to) = shift(sh.from, sh.to).unwrap_or(never),
                LayerKind::Emoji(em) => (em.from, em.to) = shift(em.from, em.to).unwrap_or(never),
                LayerKind::Markup(mk) => {
                    mk.strokes.retain_mut(|st| match shift(st.from, st.to) {
                        Some((f, t)) => {
                            (st.from, st.to) = (f, t);
                            true
                        }
                        None => false,
                    });
                }
                _ => {}
            }
        }
        base.frames.truncate(e + 1);
        base.frames.drain(..s);
        debug_assert_eq!(base.len(), n);
        let t = &mut self.transform;
        t.cut_on = false;
        t.cut_by_time = false;
        t.cut_start = 1;
        t.cut_end = 0;
    }

    pub fn loop_count(&self, base: &Animation) -> Option<u16> {
        let t = &self.transform;
        if t.play_on && t.set_loop {
            if t.loop_count == 0 { None } else { Some(t.loop_count) }
        } else {
            base.loop_count
        }
    }

    /// Map from source-frame space to the image each layer is drawn on:
    /// frame edits followed by every active effects layer below it.
    pub fn layer_maps(&self, w: u32, h: u32) -> Vec<GeoMap> {
        self.layer_maps_for(&self.eff_transform(true), w, h)
    }

    fn layer_maps_for(&self, t: &Transform, w: u32, h: u32) -> Vec<GeoMap> {
        let mut g = t.geo_map(w, h);
        let mut out = Vec::with_capacity(self.layers.len());
        for l in &self.layers {
            out.push(g);
            if let LayerKind::Effects(fx) = &l.kind {
                if l.active() {
                    fx.geo_map(&mut g);
                }
            }
        }
        out
    }

    pub fn prepare(&self, base: &Animation, fonts: &[FontEntry]) -> Prepared {
        /// A layer's picture with its style under it, moved so the picture
        /// itself stays put.
        fn styled(l: &Layer, m: &crate::geo::Affine, (sp, x, y): (RgbaImage, i64, i64)) -> (RgbaImage, i64, i64) {
            if l.style.is_none() || !Layer::can_style(&l.kind) {
                return (sp, x, y);
            }
            let scale = shapes::map_scale(m);
            let pad = l.style.pad(scale) as i64;
            (l.style.apply(&sp, scale), x - pad, y - pad)
        }
        let maps = self.layer_maps(base.width(), base.height());
        let sprites = self
            .layers
            .iter()
            .enumerate()
            .map(|(li, l)| match &l.kind {
                LayerKind::Text(t) if l.active() => {
                    let b = l.source_box(0, fonts)?;
                    let o = map_box(&maps[li].m, b, true);
                    let scale = ((o.w / b.w.max(1e-3)) * (o.h / b.h.max(1e-3))).sqrt();
                    let mut t2 = t.clone();
                    t2.size = (t.size * scale).clamp(1.0, 4000.0);
                    t2.wrap_px = t.wrap_px * scale;
                    let mut sp = text::render_sprite(fonts, &t2);
                    flip_image(&mut sp, l.flip);
                    if (o.angle % 360.0).abs() > 0.01 {
                        sp = crate::ops::rotate_any_image(&sp, o.angle, image::Rgba([0, 0, 0, 0]), true);
                    }
                    let x = (o.cx - sp.width() as f32 / 2.0).round() as i64;
                    let y = (o.cy - sp.height() as f32 / 2.0).round() as i64;
                    Some(styled(l, &maps[li].m, (sp, x, y)))
                }
                _ => None,
            })
            .collect();
        let watermarks = self
            .layers
            .iter()
            .enumerate()
            .map(|(li, l)| match &l.kind {
                LayerKind::Watermark(w) if l.active() => w.sprite(fonts, maps[li].w, maps[li].h),
                _ => None,
            })
            .collect();
        let stamps = self
            .layers
            .iter()
            .enumerate()
            .map(|(li, l)| {
                if !l.active() {
                    return Vec::new();
                }
                let m = &maps[li].m;
                match &l.kind {
                    LayerKind::Shape(s) => {
                        let Some(b) = l.source_box(0, fonts) else { return Vec::new() };
                        let o = map_box(m, b, l.readable());
                        shapes::shape_sprite(s, o, shapes::map_scale(m), l.flip).map(|sp| styled(l, m, sp)).map(|(img, x, y)| vec![StrokeSprite { img, x, y, from: s.from, to: s.to }]).unwrap_or_default()
                    }
                    LayerKind::Emoji(e) => {
                        let Some(b) = l.source_box(0, fonts) else { return Vec::new() };
                        let o = map_box(m, b, true);
                        shapes::emoji_sprite(&e.emoji, o, e.shadow.then_some(&e.shadow_style), l.flip).map(|sp| styled(l, m, sp)).map(|(img, x, y)| vec![StrokeSprite { img, x, y, from: e.from, to: e.to }]).unwrap_or_default()
                    }
                    LayerKind::Markup(mk) => {
                        let sc = shapes::map_scale(m);
                        mk.strokes
                            .par_iter()
                            .filter_map(|st| {
                                let pts: Vec<(f32, f32)> = st.points.iter().map(|p| m.apply(p[0], p[1])).collect();
                                shapes::stroke_sprite(st, &pts, st.width * sc)
                            })
                            .collect()
                    }
                    _ => Vec::new(),
                }
            })
            .collect();
        // typing text: a picture for each step, laid out as the whole text
        let reveals = self
            .layers
            .iter()
            .enumerate()
            .map(|(li, l)| match &l.kind {
                LayerKind::Text(t) if l.active() && t.reveal != text::Reveal::None && !fonts.is_empty() => {
                    let Some(b) = l.source_box(0, fonts) else { return Vec::new() };
                    let o = map_box(&maps[li].m, b, true);
                    let scale = ((o.w / b.w.max(1e-3)) * (o.h / b.h.max(1e-3))).sqrt();
                    let mut t2 = t.clone();
                    t2.size = (t.size * scale).clamp(1.0, 4000.0);
                    t2.wrap_px = t.wrap_px * scale;
                    let font = &fonts[t2.font_idx.min(fonts.len() - 1)];
                    let steps = t2.reveal_steps(font);
                    use rayon::prelude::*;
                    steps[..steps.len().saturating_sub(1)]
                        .par_iter()
                        .map(|&k| {
                            let mut sp = text::render_sprite_upto(fonts, &t2, Some(k));
                            flip_image(&mut sp, l.flip);
                            if (o.angle % 360.0).abs() > 0.01 {
                                sp = crate::ops::rotate_any_image(&sp, o.angle, image::Rgba([0, 0, 0, 0]), true);
                            }
                            styled(l, &maps[li].m, (sp, 0, 0)).0
                        })
                        .collect()
                }
                _ => Vec::new(),
            })
            .collect();
        let lmasks = self
            .layers
            .iter()
            .enumerate()
            .map(|(li, l)| {
                let mk = l.active_mask()?;
                let m = &maps[li].m;
                // the frame, and room around it for a mask the layer's motion carries in
                let (fw, fh) = (maps[li].w, maps[li].h);
                let boxes: Vec<Obb> = mk.shapes.iter().map(|sh| map_box(m, sh.obb(), false)).collect();
                let area = if mk.linked && !l.timing.keys.is_empty() {
                    let far = l.timing.keys.iter().map(|k| k.x.abs().max(k.y.abs())).fold(0.0f32, f32::max) * shapes::map_scale(m);
                    let r = fw.max(fh) + far.min(1e5);
                    (-r, -r, fw + r, fh + r)
                } else {
                    (0.0, 0.0, fw, fh)
                };
                shapes::mask_sprite(mk, &boxes, shapes::map_scale(m), area, fonts)
            })
            .collect();
        let base_mask = self.transform.active_mask().and_then(|mk| {
            let g = self.eff_transform(true).geo_map(base.width(), base.height());
            let boxes: Vec<Obb> = mk.shapes.iter().map(|sh| map_box(&g.m, sh.obb(), false)).collect();
            shapes::mask_sprite(mk, &boxes, shapes::map_scale(&g.m), (0.0, 0.0, g.w, g.h), fonts)
        });
        static PREP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = PREP_ID.fetch_add(1, Ordering::Relaxed) | (1 << 62);
        Prepared { id, maps, sprites, watermarks, stamps, reveals, lmasks, base_mask }
    }

    /// The transformed frame before any layer (geometry only).
    pub fn geometry_frame(&self, base: &Animation, plan: &[PlanFrame], i: usize) -> RgbaImage {
        let f = &base.frames[plan[i].src];
        if f.blank {
            // a gap on the GIF track: nothing, through the same frame edits
            let empty = RgbaImage::new(f.image.width(), f.image.height());
            let t = self.eff_transform(true);
            return if t.geometry_identity() { empty } else { t.apply_geometry(&empty) };
        }
        let src = f.image.get();
        let t = self.eff_transform(true);
        if t.geometry_identity() { (*src).clone() } else { t.apply_geometry(&src) }
    }

    /// Render output frame `i` of `plan`.
    pub fn render_frame(&self, base: &Animation, plan: &[PlanFrame], times: &[f32], i: usize, fonts: &[FontEntry], prep: &Prepared) -> RgbaImage {
        // made for another layer list (one was just added or removed):
        // make it again rather than read past its end
        let fresh;
        let prep = if prep.fits(self) {
            prep
        } else {
            fresh = self.prepare(base, fonts);
            &fresh
        };
        let n = plan.len();
        let mut img = self.geometry_frame(base, plan, i);
        // the GIF's mask: see-through past it
        if let Some(mk) = self.transform.active_mask() {
            let (w, h) = img.dimensions();
            let mut cov = RgbaImage::new(w, h);
            if let Some((sp, x, y)) = &prep.base_mask {
                crate::ops::overlay_with_opacity(&mut cov, sp, *x, *y, 1.0);
            }
            for (p, c) in img.pixels_mut().zip(cov.pixels()) {
                let m = if mk.invert { 255 - c[3] } else { c[3] } as u32;
                p[3] = ((p[3] as u32 * m + 127) / 255) as u8;
            }
        }
        // each clipped layer's base: the nearest unclipped layer below it
        let mut base_of: Vec<Option<usize>> = vec![None; self.layers.len()];
        let mut last = None;
        for (li, l) in self.layers.iter().enumerate() {
            if l.clip {
                base_of[li] = last;
            } else {
                last = Some(li);
            }
        }
        let has_clips = |li: usize| self.layers.get(li + 1).is_some_and(|l| l.clip);
        // the base's coverage, made when the base is drawn, and the frame
        // under it (an animation clipped to it moves it over that)
        let mut masks: Vec<Option<image::GrayImage>> = vec![None; self.layers.len()];
        let mut unders: Vec<Option<RgbaImage>> = vec![None; self.layers.len()];
        // an isolated group: its layers go on a clear picture of their own,
        // which then meets what's under the group in the group's blend
        let mut open_group: Option<(u64, RgbaImage)> = None;
        for li in 0..=self.layers.len() {
            let here = if li < self.layers.len() { self.isolated_group(li).map(|g| g.id) } else { None };
            if open_group.as_ref().is_some_and(|(g, _)| Some(*g) != here) {
                if let Some((g, under)) = open_group.take() {
                    img = self.close_group(g, under, img);
                }
            }
            if li == self.layers.len() {
                break;
            }
            if let (Some(g), None) = (here, &open_group) {
                let (w, h) = img.dimensions();
                open_group = Some((g, std::mem::replace(&mut img, RgbaImage::new(w, h))));
            }
            match base_of[li].filter(|_| self.layers[li].clip) {
                Some(b) => {
                    let Some(mask) = &masks[b] else {
                        // a base that draws nothing here hides what's clipped to it
                        if self.layer_shows(b, i, n) && !Self::coverage_kind(&self.layers[b].kind) {
                            self.draw_layer_masked(&mut img, li, i, plan, times, fonts, prep, None);
                        }
                        continue;
                    };
                    if let (LayerKind::Effects(fx), Some(under)) = (&self.layers[li].kind, &unders[b]) {
                        if fx.anim && under.dimensions() == img.dimensions() && mask.dimensions() == img.dimensions() {
                            // the base itself moves: lift it off what's under it,
                            // animate it alone and put it back down
                            let group = lift(&img, under, mask);
                            let mut moved = group.clone();
                            let fx2 = EffectSettings { fade_to_transparent: true, ..(**fx).clone() };
                            self.draw_layer_as(&mut moved, li, i, plan, times, fonts, prep, Some(&fx2));
                            if moved.dimensions() == img.dimensions() {
                                let mut out = under.clone();
                                crate::ops::overlay_with_opacity(&mut out, &moved, 0, 0, 1.0);
                                img = out;
                                // later layers clipped to it follow it to where it moved
                                masks[b] = Some(image::GrayImage::from_fn(img.width(), img.height(), |x, y| image::Luma([moved.get_pixel(x, y)[3]])));
                            }
                            continue;
                        }
                    }
                    if mask.dimensions() == img.dimensions() {
                        self.draw_layer_masked(&mut img, li, i, plan, times, fonts, prep, Some(mask));
                    } else {
                        self.draw_layer_masked(&mut img, li, i, plan, times, fonts, prep, None);
                    }
                }
                None => {
                    let clips_anim = has_clips(li) && self.layers[li + 1..].iter().take_while(|l| l.clip).any(|l| matches!(&l.kind, LayerKind::Effects(fx) if fx.anim && l.active()));
                    let under = (clips_anim && Self::coverage_kind(&self.layers[li].kind)).then(|| img.clone());
                    self.draw_layer_masked(&mut img, li, i, plan, times, fonts, prep, None);
                    unders[li] = under;
                    if has_clips(li) && Self::coverage_kind(&self.layers[li].kind) && self.layer_shows(li, i, n) {
                        // what this layer draws, on its own (within its own
                        // mask), as the mask for those clipped to it
                        let (w, h) = img.dimensions();
                        let mut alone = RgbaImage::new(w, h);
                        self.draw_layer(&mut alone, li, i, plan, times, fonts, prep);
                        let lm = self.mask_coverage(li, i, plan, fonts, prep, (w, h));
                        masks[li] = Some(image::GrayImage::from_fn(w, h, |x, y| {
                            let a = alone.get_pixel(x, y)[3];
                            image::Luma([lm.as_ref().map(|m| ((a as u32 * m.get_pixel(x, y)[0] as u32 + 127) / 255) as u8).unwrap_or(a)])
                        }));
                    }
                }
            }
        }
        img
    }

    /// A group's own picture `content` laid over `under` in its blend and
    /// opacity.
    fn close_group(&self, gid: u64, mut under: RgbaImage, mut content: RgbaImage) -> RgbaImage {
        let Some(g) = self.group(gid) else { return under };
        if under.dimensions() != content.dimensions() {
            return content;
        }
        let k = (g.opacity / 100.0).clamp(0.0, 1.0);
        if k < 0.999 {
            for p in content.pixels_mut() {
                p[3] = (p[3] as f32 * k).round() as u8;
            }
        }
        let mode = if g.pass_through { crate::adjust::Blend::Normal } else { g.blend };
        blend_onto(&mut under, &content, mode);
        under
    }

    /// Where layer `li`'s mask lets it show at plan frame `i`, at `size`:
    /// None when it has no mask.
    fn mask_coverage(&self, li: usize, i: usize, plan: &[PlanFrame], fonts: &[FontEntry], prep: &Prepared, size: (u32, u32)) -> Option<image::GrayImage> {
        let l = &self.layers[li];
        let mk = l.active_mask()?;
        let mut cov = RgbaImage::new(size.0, size.1);
        if let Some((sp, x, y)) = prep.lmasks.get(li).and_then(|m| m.as_ref()) {
            let mo = l.motion(i, plan.len());
            let place = mk.linked && mo.moves();
            if place {
                let (centre, d, lin) = self.mask_place(li, i, plan, fonts, prep, sp, *x, *y);
                if let Some((t, tx, ty)) = crate::timeline::transform_sprite(sp, *x, *y, centre, d, lin) {
                    crate::ops::overlay_with_opacity(&mut cov, &t, tx, ty, 1.0);
                }
            } else {
                crate::ops::overlay_with_opacity(&mut cov, sp, *x, *y, 1.0);
            }
        }
        Some(image::GrayImage::from_fn(size.0, size.1, |x, y| {
            let a = cov.get_pixel(x, y)[3];
            image::Luma([if mk.invert { 255 - a } else { a }])
        }))
    }

    /// Where a sprite of layer `li` at (x, y) goes at plan frame `i`, with
    /// the layer's motion (as `draw_layer` moves its sprites).
    #[allow(clippy::too_many_arguments)]
    fn mask_place(&self, li: usize, i: usize, plan: &[PlanFrame], fonts: &[FontEntry], prep: &Prepared, sp: &RgbaImage, x: i64, y: i64) -> ((f32, f32), (f32, f32), [f32; 4]) {
        let l = &self.layers[li];
        let mo = l.motion(i, plan.len());
        let m = &prep.maps[li].m;
        let src = plan[i].src;
        let ob = l.source_box(src, fonts).map(|b| map_box(m, b, false));
        let (cx, cy) = ob.map(|o| (o.cx, o.cy)).unwrap_or((x as f32 + sp.width() as f32 / 2.0, y as f32 + sp.height() as f32 / 2.0));
        let d = m.apply_vec(mo.dx, mo.dy);
        ((cx, cy), d, crate::timeline::motion_matrix(mo.sx, mo.sy, ob.map(|o| o.angle).unwrap_or(0.0), mo.angle * m.det().signum()))
    }

    /// Draw layer `li`, kept to its mask and to `clip` (a clipping base's
    /// coverage) where it has them.
    #[allow(clippy::too_many_arguments)]
    fn draw_layer_masked(&self, img: &mut RgbaImage, li: usize, i: usize, plan: &[PlanFrame], times: &[f32], fonts: &[FontEntry], prep: &Prepared, clip: Option<&image::GrayImage>) {
        let n = plan.len();
        let lm = if self.layer_shows(li, i, n) { self.mask_coverage(li, i, plan, fonts, prep, img.dimensions()) } else { None };
        if lm.is_none() && clip.is_none() {
            self.draw_layer_blended(img, li, i, plan, times, fonts, prep);
            return;
        }
        let before = img.clone();
        self.draw_layer_blended(img, li, i, plan, times, fonts, prep);
        if img.dimensions() != before.dimensions() {
            return;
        }
        let m = match (lm, clip) {
            (Some(mut a), Some(c)) if c.dimensions() == a.dimensions() => {
                for (p, q) in a.iter_mut().zip(c.iter()) {
                    *p = ((*p as u32 * *q as u32 + 127) / 255) as u8;
                }
                a
            }
            (Some(a), _) => a,
            (None, Some(c)) if c.dimensions() == img.dimensions() => c.clone(),
            _ => return,
        };
        mask_blend(img, &before, &m);
    }

    /// `draw_layer` in the layer's blend mode: drawn on its own and laid
    /// over what's under it, or (an effect) its result blended with the
    /// frame before it.
    #[allow(clippy::too_many_arguments)]
    fn draw_layer_blended(&self, img: &mut RgbaImage, li: usize, i: usize, plan: &[PlanFrame], times: &[f32], fonts: &[FontEntry], prep: &Prepared) {
        let mode = self.layers[li].blend;
        if mode == crate::adjust::Blend::Normal || !self.layer_shows(li, i, plan.len()) {
            self.draw_layer(img, li, i, plan, times, fonts, prep);
            return;
        }
        if Self::coverage_kind(&self.layers[li].kind) {
            let (w, h) = img.dimensions();
            let mut alone = RgbaImage::new(w, h);
            self.draw_layer(&mut alone, li, i, plan, times, fonts, prep);
            if alone.dimensions() == img.dimensions() {
                blend_onto(img, &alone, mode);
            }
        } else {
            let before = img.clone();
            self.draw_layer(img, li, i, plan, times, fonts, prep);
            if img.dimensions() == before.dimensions() {
                blend_full(img, &before, mode);
            }
        }
    }

    /// Does layer `li` show at plan frame `i`?
    fn layer_shows(&self, li: usize, i: usize, n: usize) -> bool {
        let l = &self.layers[li];
        l.active() && l.timing.shows(i, n) && l.motion(i, n).opacity > 0.001
    }

    /// Layers that draw something with a shape, which clipped layers can
    /// follow. Effects, censors and the shield work on the whole frame, so
    /// clipping to them clips to everything.
    fn coverage_kind(k: &LayerKind) -> bool {
        !matches!(k, LayerKind::Effects(_) | LayerKind::Censor(_) | LayerKind::Shield(_))
    }

    /// Draw layer `li` onto `img` for plan frame `i`.
    #[allow(clippy::too_many_arguments)]
    fn draw_layer(&self, target: &mut RgbaImage, li: usize, i: usize, plan: &[PlanFrame], times: &[f32], fonts: &[FontEntry], prep: &Prepared) {
        self.draw_layer_as(target, li, i, plan, times, fonts, prep, None);
    }

    /// `draw_layer`, with other effect settings for an effects layer.
    #[allow(clippy::too_many_arguments)]
    fn draw_layer_as(&self, target: &mut RgbaImage, li: usize, i: usize, plan: &[PlanFrame], times: &[f32], fonts: &[FontEntry], prep: &Prepared, over: Option<&EffectSettings>) {
        let n = plan.len();
        let src = plan[i].src;
        let l = &self.layers[li];
        if !l.active() || !l.timing.shows(i, n) {
            return;
        }
        let mo = l.motion(i, plan.len());
        if mo.opacity <= 0.001 {
            return;
        }
        let mut img = std::mem::take(target);
        // a keyed fade mixes the layer's result with what was under it
        let before = (mo.opacity < 0.999).then(|| img.clone());
        let m = &prep.maps[li].m;
        // sprites drawn ahead of time follow the motion as bitmaps
        let draw = |img: &mut RgbaImage, sp: &RgbaImage, x: i64, y: i64, alpha: f32| {
            if mo.moves() {
                let ob = l.source_box(src, fonts).map(|b| map_box(m, b, false));
                let centre = ob.map(|o| (o.cx, o.cy)).unwrap_or((x as f32 + sp.width() as f32 / 2.0, y as f32 + sp.height() as f32 / 2.0));
                let d = m.apply_vec(mo.dx, mo.dy);
                // width and height stretch along the layer's own sides
                let lin = crate::timeline::motion_matrix(mo.sx, mo.sy, ob.map(|o| o.angle).unwrap_or(0.0), mo.angle * m.det().signum());
                if let Some((t, tx, ty)) = crate::timeline::transform_sprite(sp, x, y, centre, d, lin) {
                    crate::ops::overlay_with_opacity(img, &t, tx, ty, alpha);
                }
            } else {
                crate::ops::overlay_with_opacity(img, sp, x, y, alpha);
            }
        };
        match &l.kind {
            LayerKind::Effects(fx) => {
                let fx = over.unwrap_or(fx);
                // effects run from the layer's first frame to its last, across its clips, so
                // an intro is at its start and an outro at its end wherever clips move
                let (s0, s1) = l.timing.extent(n);
                // count only frames that show: skipped ones (trims, speed-ups)
                // would otherwise swallow the start of an intro or the end of an outro
                let shown = |a: usize, b: usize| plan[a..b].iter().filter(|f| f.enabled).count();
                let end_t = times[s1] + if plan[s1].enabled { effective_delay(plan[s1].delay) as f32 / 100.0 } else { 0.0 };
                img = effects::apply_frame(&img, shown(s0, i), shown(s0, s1 + 1).max(1), times[i] - times[s0], end_t - times[s0], fx, fonts);
            }
            LayerKind::Censor(c) => {
                if c.applies_to(src) {
                    if let Some(b) = l.source_box(src, fonts) {
                        img = effects::censor_obb(&img, map_box(m, mo.apply(b), false), c);
                    }
                }
            }
            LayerKind::Overlay(o) => {
                if let Some(b) = l.source_box(src, fonts) {
                    let frame = o.src.frame_at(times[i]);
                    let ob = map_box(m, mo.apply(b), true);
                    if l.style.is_none() {
                        crate::overlay::draw_in_obb(&mut img, frame, ob, o.opacity / 100.0, l.flip);
                    } else if let Some((sp, x, y)) = styled_overlay(frame, ob, l.flip, &l.style, shapes::map_scale(m)) {
                        draw(&mut img, &sp, x, y, o.opacity / 100.0);
                    }
                }
            }
            LayerKind::Watermark(w) => {
                if let Some(Some(sp)) = prep.watermarks.get(li) {
                    effects::draw_watermark(&mut img, sp, w.opacity);
                }
            }
            LayerKind::Shield(sh) => img = effects::shield(&img, sh, src),
            LayerKind::Shape(sh) => {
                if let Some(st) = prep.stamps.get(li) {
                    for sp in st.iter().filter(|_| sh.applies_to(src)) {
                        draw(&mut img, &sp.img, sp.x, sp.y, sh.opacity / 100.0);
                    }
                }
            }
            LayerKind::Emoji(e) => {
                if let Some(st) = prep.stamps.get(li) {
                    for sp in st.iter().filter(|_| e.applies_to(src)) {
                        draw(&mut img, &sp.img, sp.x, sp.y, e.opacity / 100.0);
                    }
                }
            }
            LayerKind::Markup(_) => {
                if let Some(st) = prep.stamps.get(li) {
                    for sp in st {
                        let i = src + 1;
                        if i >= sp.from.max(1) && (sp.to == 0 || i <= sp.to) {
                            draw(&mut img, &sp.img, sp.x, sp.y, 1.0);
                        }
                    }
                }
            }
            LayerKind::Text(t) => {
                if t.caption != text::Caption::None && t.bar_h > 0 && t.applies_to(src) {
                    let c = t.bar_color;
                    let (w, h) = img.dimensions();
                    let p = self.transform.pre();
                    let (by, bh) = ((t.bar_y as f32 * p).round() as i32, (t.bar_h as f32 * p).round() as i32);
                    let y0 = by.clamp(0, h as i32) as u32;
                    let y1 = (by + bh).clamp(0, h as i32) as u32;
                    for y in y0..y1 {
                        for x in 0..w {
                            img.put_pixel(x, y, Rgba([c[0], c[1], c[2], 255]));
                        }
                    }
                }
                if let Some(Some((s, x, y))) = prep.sprites.get(li) {
                    if t.applies_to(src) {
                        let s = self.reveal_sprite(prep, li, times, i).unwrap_or(s);
                        draw(&mut img, s, *x, *y, t.opacity as f32 / 100.0);
                    }
                }
            }
        }
        if let Some(b) = before {
            crate::timeline::blend(&mut img, &b, mo.opacity);
        }
        *target = img;
    }

    /// The frame edits plus the room caption bars need (when `captions`).
    pub fn eff_transform(&self, captions: bool) -> Transform {
        let mut t = self.transform.clone();
        if !captions {
            return t;
        }
        let (mut top, mut bottom) = (0u32, 0u32);
        for l in &self.layers {
            if let LayerKind::Text(a) = &l.kind {
                if l.active() {
                    match a.caption {
                        text::Caption::Top => top += a.bar_h,
                        text::Caption::Bottom => bottom += a.bar_h,
                        text::Caption::None => {}
                    }
                }
            }
        }
        if top + bottom > 0 {
            if !t.pad_on {
                t.pad = [0; 4];
                t.pad_transparent = false;
            }
            t.pad_on = true;
            let p = t.pre();
            t.pad[0] += (top as f32 * p).round() as u32;
            t.pad[2] += (bottom as f32 * p).round() as u32;
        }
        t
    }

    /// A copy for previews made from frames `s` times the source size:
    /// frame edits and pixel amounts in effects scale with it, layers keep
    /// their source positions (the maps shrink them).
    pub fn proxy(&self, s: f32) -> Stack {
        let mut st = self.clone();
        st.transform = self.transform.scaled(s);
        let px = |v: u32| if v == 0 { 0 } else { ((v as f32 * s).round() as u32).max(1) };
        for l in &mut st.layers {
            match &mut l.kind {
                LayerKind::Effects(fx) => {
                    fx.blur_sigma *= s;
                    fx.sharpen_sigma *= s;
                    fx.oil_radius = px(fx.oil_radius);
                    fx.rounded_radius *= s;
                    fx.border_px = px(fx.border_px);
                    fx.rc_edge_px = px(fx.rc_edge_px);
                    fx.wave_amp *= s;
                    fx.wave_len *= s;
                }
                LayerKind::Censor(c) => {
                    c.square = px(c.square).max(2);
                    c.sigma *= s;
                }
                _ => {}
            }
        }
        st
    }

    /// Lay out text that follows the canvas: wrapping at its edge, centring
    /// across it, and caption bars sized to their text. Returns whether
    /// anything moved (the caller re-renders then).
    pub fn layout_text(&mut self, w: u32, h: u32, fonts: &[FontEntry]) -> bool {
        use text::Caption;
        if fonts.is_empty() || !self.layers.iter().any(|l| matches!(&l.kind, LayerKind::Text(t) if t.wrap || t.centre || t.caption != Caption::None)) {
            return false;
        }
        // the canvas without caption bars sets the line length and bar sizes
        let maps0 = self.layer_maps_for(&self.eff_transform(false), w, h);
        let mut changed = false;
        let mut bars: Vec<(usize, Caption, u32)> = Vec::new();
        for li in 0..self.layers.len() {
            let active = self.layers[li].active();
            let LayerKind::Text(t) = &mut self.layers[li].kind else { continue };
            let k = maps0[li].m.det().abs().sqrt().max(1e-3);
            let wrap = t.wrap || t.caption != Caption::None;
            let wp = if wrap { (maps0[li].w * 0.92 / k).max(8.0) } else { 0.0 };
            if (t.wrap_px - wp).abs() > 0.25 {
                t.wrap_px = wp;
                changed = true;
            }
            if t.caption != Caption::None {
                let bh = if active && !t.text.is_empty() {
                    let (_, th) = text::measure(fonts, t);
                    (th as f32 * k + 2.0 * t.size * k * t.bar_pad.clamp(0.0, 1000.0) / 100.0).round().max(1.0) as u32
                } else {
                    0
                };
                if t.bar_h != bh {
                    t.bar_h = bh;
                    changed = true;
                }
                if bh > 0 {
                    bars.push((li, t.caption, bh));
                }
            }
        }
        let top: u32 = bars.iter().filter(|b| b.1 == Caption::Top).map(|b| b.2).sum();
        // with the bars in place, put each text where it belongs
        let maps = self.layer_maps(w, h);
        let mut bar_y: std::collections::HashMap<usize, (i32, u32)> = std::collections::HashMap::new();
        let (mut ty, mut by) = (0u32, 0u32);
        for (li, side, bh) in &bars {
            let y = match side {
                Caption::Top => {
                    let y = ty;
                    ty += bh;
                    y
                }
                _ => {
                    let y = top + maps0[*li].h.round() as u32 + by;
                    by += bh;
                    y
                }
            };
            bar_y.insert(*li, (y as i32, *bh));
        }
        for li in 0..self.layers.len() {
            let LayerKind::Text(t) = &mut self.layers[li].kind else { continue };
            if !(t.centre || t.caption != Caption::None) || t.text.is_empty() {
                continue;
            }
            let m = maps[li].m;
            let inv = m.inverse();
            let (tw, th) = text::measure(fonts, t);
            let (sx, sy) = (t.x as f32 + tw as f32 / 2.0, t.y as f32 + th as f32 / 2.0);
            let (_, oy_now) = m.apply(sx, sy);
            let ox = maps[li].w / 2.0;
            let oy = match bar_y.get(&li) {
                Some(&(y, bh)) => {
                    if t.bar_y != y {
                        t.bar_y = y;
                        changed = true;
                    }
                    if t.angle != 0.0 {
                        t.angle = 0.0;
                        changed = true;
                    }
                    y as f32 + bh as f32 / 2.0
                }
                None => oy_now,
            };
            let (cx, cy) = inv.apply(ox, oy);
            let (nx, ny) = ((cx - tw as f32 / 2.0).round() as i32, (cy - th as f32 / 2.0).round() as i32);
            if (nx, ny) != (t.x, t.y) {
                (t.x, t.y) = (nx, ny);
                changed = true;
            }
        }
        changed
    }

    /// Whether layer `li` shows on each output frame by its own frame range
    /// (before it has timeline clips).
    pub fn legacy_shown(&self, li: usize, plan: &[PlanFrame]) -> Vec<bool> {
        let l = &self.layers[li];
        plan.iter()
            .map(|f| match &l.kind {
                LayerKind::Text(t) => t.applies_to(f.src),
                LayerKind::Censor(c) => c.applies_to(f.src),
                LayerKind::Shape(s) => s.applies_to(f.src),
                LayerKind::Emoji(e) => e.applies_to(f.src),
                _ => true,
            })
            .collect()
    }

    /// Give layer `li` explicit clips (from its old frame range), and hand
    /// the range over to them so the two don't both apply.
    pub fn ensure_clips(&mut self, li: usize, plan: &[PlanFrame]) {
        if self.layers[li].timing.clips.is_some() {
            return;
        }
        let shown = self.legacy_shown(li, plan);
        let l = &mut self.layers[li];
        l.timing.take_clips(&shown);
        match &mut l.kind {
            LayerKind::Text(t) => (t.from, t.to) = (1, 0),
            LayerKind::Censor(c) => (c.from, c.to) = (1, 0),
            LayerKind::Shape(s) => (s.from, s.to) = (1, 0),
            LayerKind::Emoji(e) => (e.from, e.to) = (1, 0),
            _ => {}
        }
    }

    /// Bake the stack into a new animation.
/// What to export of the timeline: only output frames `range` (the in and
    /// out points), and whether see-through frames at the end are left off.
    /// Also gives back when (seconds) the exported part starts and ends.
    pub fn flatten_for_export(&self, base: &Animation, fonts: &[FontEntry], progress: Option<&AtomicUsize>, range: Option<(usize, usize)>, cut_empty: bool) -> (Animation, (f32, f32)) {
        let plan = self.plan(base);
        let times = plan_times(&plan);
        let n = plan.len();
        let (a, b) = range.map(|(a, b)| (a.min(n.saturating_sub(1)), b.min(n.saturating_sub(1)))).unwrap_or((0, n.saturating_sub(1)));
        let prep = self.prepare(base, fonts);
        let idx: Vec<usize> = (a..=b.max(a)).collect();
        let frames = self.render_frames(base, &plan, &times, &idx, fonts, &prep, progress);
        let mut out = Animation { frames, loop_count: self.loop_count(base) };
        effects::normalize_sizes(&mut out);
        if cut_empty {
            // nothing to see at the end (a clip shortened, a gap left): it goes
            while out.frames.len() > 1 && out.frames.last().is_some_and(|f| !f.enabled || f.image.is_fully_transparent()) {
                out.frames.pop();
            }
        }
        let start = times.get(a).copied().unwrap_or(0.0);
        let d = out.duration_secs();
        (out, (start, start + d))
    }

    pub fn flatten(&self, base: &Animation, fonts: &[FontEntry], progress: Option<&AtomicUsize>) -> Animation {
        let plan = self.plan(base);
        let times = plan_times(&plan);
        let prep = self.prepare(base, fonts);
        let idx: Vec<usize> = (0..plan.len()).collect();
        let frames = self.render_frames(base, &plan, &times, &idx, fonts, &prep, progress);
        let mut out = Animation { frames, loop_count: self.loop_count(base) };
        effects::normalize_sizes(&mut out);
        out
    }

    /// Output frames `idx` of `plan`: on the graphics card when one is free
    /// for background work and can draw this stack, else on the CPU across
    /// every core. Untouched frames share the source image.
    #[allow(clippy::too_many_arguments)]
    pub fn render_frames(&self, base: &Animation, plan: &[PlanFrame], times: &[f32], idx: &[usize], fonts: &[FontEntry], prep: &Prepared, progress: Option<&AtomicUsize>) -> Vec<Frame> {
        let render = self.needs_render() || base.frames.iter().any(|f| f.blank);
        if render && self.gpu_capable() {
            if let Some(Some(f)) = crate::gpu_render::with_shared(|gpu| self.render_frames_gpu(gpu, base, plan, times, idx, fonts, prep, progress)) {
                if std::env::var_os("GIFKIT_PERF").is_some() {
                    eprintln!("frames: {} on the graphics card", f.len());
                }
                return f;
            }
        }
        idx.par_iter()
            .map(|&i| {
                yield_to_foreground(progress);
                // packed as it's made: a long render never sits unpacked all at once
                let image = if render && !stopped(progress) { Pixels::new(self.render_frame(base, plan, times, i, fonts, prep)).packed() } else { base.frames[plan[i].src].image.clone() };
                if let Some(p) = progress {
                    p.fetch_add(1, Ordering::Relaxed);
                }
                Frame { image, delay_cs: plan[i].delay, enabled: plan[i].enabled, cut: false, blank: false, trim: 0 }
            })
            .collect()
    }

    /// `render_frames` on the card: a batch of frames goes out, then all of
    /// them come back in one wait. A frame the card can't take (too big)
    /// renders on the CPU. None if nothing could be drawn there.
    #[allow(clippy::too_many_arguments)]
    fn render_frames_gpu(&self, gpu: &mut crate::gpu_render::GpuRenderer, base: &Animation, plan: &[PlanFrame], times: &[f32], idx: &[usize], fonts: &[FontEntry], prep: &Prepared, progress: Option<&AtomicUsize>) -> Option<Vec<Frame>> {
        static GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let gen = GEN.fetch_add(1, Ordering::Relaxed);
        let mut out: Vec<Frame> = Vec::with_capacity(idx.len());
        // a few frames at a time: enough to keep the card busy, little
        // enough that a stop or other work never waits long
        let (bw, bh) = (base.width().max(1) as usize, base.height().max(1) as usize);
        let batch = if playing() { 1 } else { ((128usize << 20) / (bw * bh * 4 * 2)).clamp(1, 8) };
        for chunk in idx.chunks(batch) {
            let mut texs = Vec::new();
            let mut slots: Vec<Option<Pixels>> = Vec::with_capacity(chunk.len());
            yield_to_foreground(progress);
            // a rest for the card between frames while the preview plays
            if playing() && !stopped(progress) {
                std::thread::sleep(std::time::Duration::from_millis(12));
            }
            for &i in chunk {
                let src = plan[i].src;
                if stopped(progress) {
                    slots.push(Some(base.frames[src].image.clone()));
                    continue;
                }
                let frame = base.frames[src].image.get();
                let job = self.gpu_frame(base, plan, times, i, fonts, prep).filter(|j| j.fits(&frame, gpu.max_side));
                match job {
                    Some(job) => {
                        texs.push(gpu.render_straight(&frame, src as u64 + 1, &job, gen));
                        slots.push(None);
                    }
                    None => slots.push(Some(Pixels::new(self.render_frame(base, plan, times, i, fonts, prep)).packed())),
                }
            }
            let mut read = gpu.read_raw(&texs).into_iter();
            let mut images: Vec<Pixels> = Vec::with_capacity(chunk.len());
            for slot in slots.iter_mut() {
                images.push(match slot.take() {
                    Some(img) => img,
                    None => Pixels::new(read.next()?),
                });
            }
            // packed as they come back, on every core
            let images: Vec<Pixels> = images.into_par_iter().map(|p| p.packed()).collect();
            for (k, &i) in chunk.iter().enumerate() {
                let image = images[k].clone();
                if let Some(p) = progress {
                    p.fetch_add(1, Ordering::Relaxed);
                }
                out.push(Frame { image, delay_cs: plan[i].delay, enabled: plan[i].enabled, cut: false, blank: false, trim: 0 });
            }
        }
        Some(out)
    }

    /// Typing text on layer `li` at output frame `i`: the picture to show
    /// instead of the whole text (None: all of it).
    fn reveal_sprite<'a>(&self, prep: &'a Prepared, li: usize, times: &[f32], i: usize) -> Option<&'a RgbaImage> {
        let shots = prep.reveals.get(li).filter(|v| !v.is_empty())?;
        let l = &self.layers[li];
        let LayerKind::Text(t) = &l.kind else { return None };
        let (s0, _) = l.timing.extent(times.len());
        let since = times.get(i).copied().unwrap_or(0.0) - times.get(s0).copied().unwrap_or(0.0);
        let k = t.reveal_step(shots.len() + 1, since)?;
        shots.get(k)
    }

    /// The GIF's frames were taken out or copied: `map[i]` is where old
    /// source frame `i` went in `new` (None: deleted). Everything counted
    /// in frames follows the frames that stay: clips, keyframes, markers,
    /// speed points, frame ranges and the cut. Gives back, for each old
    /// timeline frame, where it starts and ends up on the new timeline.
    pub fn refit_frames(&mut self, old: &Animation, new: &Animation, map: &[Option<usize>]) -> (Vec<usize>, Vec<usize>) {
        let old_plan = self.plan(old);
        // old frame ranges first become clips, so they stay with their frames
        for li in 0..self.layers.len() {
            self.ensure_clips(li, &old_plan);
        }
        let n_old = old.len();
        let n_new = new.len();
        // a deleted source frame lands on the next one kept (starts) or the
        // one before (ends)
        let next: Vec<Option<usize>> = {
            let mut v = vec![None; n_old + 1];
            for i in (0..n_old).rev() {
                v[i] = map[i].or(v[i + 1]);
            }
            v
        };
        let prev: Vec<Option<usize>> = {
            let mut v = vec![None; n_old];
            let mut last = None;
            for i in 0..n_old {
                last = map[i].or(last);
                v[i] = last;
            }
            v
        };
        let src_start = |s: usize| next.get(s).copied().flatten().or_else(|| prev.get(s).copied().flatten()).unwrap_or(0);
        let src_end = |s: usize| prev.get(s).copied().flatten().or_else(|| next.get(s).copied().flatten()).unwrap_or(0);
        // the cut, counted from 1 in source frames
        {
            let t = &mut self.transform;
            if !t.cut_by_time {
                if t.cut_start > 1 {
                    t.cut_start = src_start((t.cut_start - 1).min(n_old.saturating_sub(1))) + 1;
                }
                if t.cut_end != 0 {
                    t.cut_end = src_end((t.cut_end - 1).min(n_old.saturating_sub(1))) + 1;
                }
            }
        }
        // pen strokes and older frame ranges, counted from 1
        let fix_range = |from: &mut usize, to: &mut usize| {
            if *from > 1 {
                *from = src_start((*from - 1).min(n_old.saturating_sub(1))) + 1;
            }
            if *to != 0 {
                *to = src_end((*to - 1).min(n_old.saturating_sub(1))) + 1;
            }
        };
        for l in &mut self.layers {
            match &mut l.kind {
                LayerKind::Markup(m) => m.strokes.iter_mut().for_each(|st| fix_range(&mut st.from, &mut st.to)),
                LayerKind::Overlay(o) if o.placements.len() == n_old => {
                    let mut pl = vec![None; n_new];
                    for (i, m) in map.iter().enumerate() {
                        if let Some(j) = m {
                            if *j < n_new && pl[*j].is_none() {
                                pl[*j] = Some(o.placements[i]);
                            }
                        }
                    }
                    let mut last = o.placements.first().copied();
                    o.placements = pl.into_iter().map(|p| {
                        if p.is_some() {
                            last = p;
                        }
                        p.or(last).unwrap()
                    }).collect();
                }
                _ => {}
            }
        }
        // timeline frames: find each old one's source in the new timeline,
        // the same time round when it shows twice (boomerang)
        let new_plan = self.plan(new);
        let mut where_new: std::collections::HashMap<usize, Vec<usize>> = std::collections::HashMap::new();
        for (q, f) in new_plan.iter().enumerate() {
            where_new.entry(f.src).or_default().push(q);
        }
        let mut seen: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        let mut direct: Vec<Option<usize>> = Vec::with_capacity(old_plan.len());
        for f in &old_plan {
            let k = seen.entry(f.src).or_insert(0);
            let at = map.get(f.src).copied().flatten().and_then(|ns| where_new.get(&ns)).map(|v| v[(*k).min(v.len() - 1)]);
            *k += 1;
            direct.push(at);
        }
        let n_plan_new = new_plan.len();
        let last_new = n_plan_new.saturating_sub(1);
        let mut starts = vec![last_new; old_plan.len()];
        let mut nxt = None;
        for p in (0..old_plan.len()).rev() {
            nxt = direct[p].or(nxt);
            starts[p] = nxt.unwrap_or(last_new);
        }
        let mut ends = vec![0; old_plan.len()];
        let mut prv = None;
        for p in 0..old_plan.len() {
            prv = direct[p].or(prv);
            ends[p] = prv.or(direct[p]).unwrap_or(0);
        }
        let n_plan_old = old_plan.len();
        let st = |f: usize| starts.get(f).copied().unwrap_or(last_new);
        let en = |f: usize| ends.get(f).copied().unwrap_or(last_new);
        for l in &mut self.layers {
            if let Some(cl) = &mut l.timing.clips {
                let mut out = Vec::new();
                for c in cl.iter() {
                    let ns = st(c.start);
                    let ne = c.end.filter(|&e| e + 1 < n_plan_old).map(en);
                    if ne.is_some_and(|e| e < ns) || (c.start >= n_plan_old && n_plan_old > 0) {
                        continue;
                    }
                    out.push(crate::timeline::Clip { start: ns, end: ne });
                }
                *cl = out;
            }
            let mut keys: Vec<crate::timeline::Key> = Vec::new();
            for k in l.timing.keys.drain(..) {
                let f = st(k.frame);
                match keys.last_mut() {
                    Some(last) if last.frame == f => *last = crate::timeline::Key { frame: f, ..k },
                    _ => keys.push(crate::timeline::Key { frame: f, ..k }),
                }
            }
            l.timing.keys = keys;
        }
        for m in &mut self.markers {
            m.frame = st(m.frame);
        }
        for sp in &mut self.speed_env {
            sp.frame = st(sp.frame);
        }
        self.speed_env.dedup_by_key(|s| s.frame);
        (starts, ends)
    }

    /// Keep per-frame data in sync with the number of source frames.
    pub fn sync_len(&mut self, n: usize) {
        for l in &mut self.layers {
            if let LayerKind::Overlay(o) = &mut l.kind {
                if o.placements.len() != n && n > 0 {
                    let last = o.placements.last().copied().unwrap_or(Placement { enabled: true, x: 0, y: 0, w: 64, h: 64, angle: 0.0 });
                    o.placements.resize(n, last);
                }
            }
        }
    }
}

/// An image layer's picture for one frame, put in its box `ob` on a
/// see-through sprite and styled. Gives the sprite and its top-left.
fn styled_overlay(frame: &RgbaImage, ob: crate::geo::Obb, flip: [bool; 2], style: &crate::layerstyle::LayerStyle, scale: f32) -> Option<(RgbaImage, i64, i64)> {
    let t = ob.angle.to_radians();
    let (c, s) = (t.cos().abs(), t.sin().abs());
    let (hw, hh) = ((ob.w * c + ob.h * s) / 2.0, (ob.w * s + ob.h * c) / 2.0);
    let (x0, y0) = ((ob.cx - hw).floor() as i64 - 1, (ob.cy - hh).floor() as i64 - 1);
    let (x1, y1) = ((ob.cx + hw).ceil() as i64 + 1, (ob.cy + hh).ceil() as i64 + 1);
    let (cw, ch) = ((x1 - x0).max(1) as u32, (y1 - y0).max(1) as u32);
    if cw as u64 * ch as u64 > 4096 * 4096 {
        return None;
    }
    let mut img = RgbaImage::new(cw, ch);
    crate::overlay::draw_in_obb(&mut img, frame, crate::geo::Obb { cx: ob.cx - x0 as f32, cy: ob.cy - y0 as f32, ..ob }, 1.0, flip);
    let pad = style.pad(scale) as i64;
    Some((style.apply(&img, scale), x0 - pad, y0 - pad))
}

/// Start time (seconds) of each plan frame.
pub fn plan_times(plan: &[PlanFrame]) -> Vec<f32> {
    let mut t = 0.0;
    plan.iter()
        .map(|f| {
            let s = t;
            if f.enabled {
                t += effective_delay(f.delay) as f32 / 100.0;
            }
            s
        })
        .collect()
}

/// Index of the frame showing at time `t` (seconds, wrapped) in an animation.
/// Set in a job's progress counter by the Stop button: the work checks it
/// and gives up early.
pub const STOP_BIT: usize = 1 << (usize::BITS - 2);

/// The Stop button was pressed for the job counting on `p`.
pub fn stopped(p: Option<&AtomicUsize>) -> bool {
    p.is_some_and(|p| p.load(Ordering::Relaxed) & STOP_BIT != 0)
}

/// When frame `i` starts, in seconds (skipped frames take no time).
pub fn frame_start_time(a: &Animation, i: usize) -> f32 {
    a.frames.iter().take(i).filter(|f| f.enabled).map(|f| effective_delay(f.delay_cs) as f32 / 100.0).sum()
}

pub fn frame_at_time(a: &Animation, t: f32) -> usize {
    let total = a.duration_secs();
    if total <= 0.0 || a.is_empty() {
        return 0;
    }
    let mut tt = t.rem_euclid(total);
    for (i, f) in a.frames.iter().enumerate() {
        if !f.enabled {
            continue;
        }
        let d = effective_delay(f.delay_cs) as f32 / 100.0;
        if tt < d {
            return i;
        }
        tt -= d;
    }
    a.len() - 1
}

// ---------------------------------------------------------------- graphics card

impl Stack {
    /// Every layer is one the graphics card can draw.
    pub fn gpu_capable(&self) -> bool {
        !self.layers.iter().any(|l| l.active() && matches!(&l.kind, LayerKind::Effects(fx) if !crate::gpu_fx::effects_ok(fx)))
    }


    /// Frame `i` as work for the graphics card, or None when something in
    /// it only renders on the CPU (then the whole frame does, so it never
    /// goes back and forth). Mirrors `render_frame`.
    pub fn gpu_frame<'a>(&'a self, base: &Animation, plan: &[PlanFrame], times: &[f32], i: usize, fonts: &[FontEntry], prep: &'a Prepared) -> Option<crate::gpu_render::GpuFrame<'a>> {
        use crate::geo::Affine;
        use crate::gpu_render::{GpuDraw, GpuFrame, GpuGeo, GpuOp, GpuSrc};
        if !prep.fits(self) {
            return None;
        }
        let n = plan.len();
        let src = plan.get(i)?.src;
        let (fw, fh) = base.frames.get(src)?.image.dimensions();
        // only layers the card can draw
        for l in &self.layers {
            if !l.active() || !l.timing.shows(i, n) {
                continue;
            }
            if matches!(&l.kind, LayerKind::Effects(fx) if !crate::gpu_fx::effects_ok(fx)) {
                return None;
            }
        }
        let t = self.eff_transform(true);
        // a crop past the frame's edges is drawn on the CPU
        if t.crop_grows() {
            return None;
        }
        let full = t.geo_map(fw, fh);
        let (ow, oh) = (full.w.round().max(1.0) as u32, full.h.round().max(1.0) as u32);
        let p = t.pre();
        let inv = full.m.inverse().then(Affine::scale(p, p));
        let crop = if t.crop_on && t.crop[2] > 0 && t.crop[3] > 0 {
            let x = t.crop[0].min(fw.saturating_sub(1));
            let y = t.crop[1].min(fh.saturating_sub(1));
            let cw = t.crop[2].clamp(1, fw - x);
            let ch = t.crop[3].clamp(1, fh - y);
            [x as f32, y as f32, (x + cw) as f32, (y + ch) as f32]
        } else {
            [0.0, 0.0, fw as f32, fh as f32]
        };
        let mut t2 = t.clone();
        t2.rot_any = false;
        t2.pad_on = false;
        let cm = t2.geo_map(fw, fh);
        let inner = if t.pads() {
            let [pt, pr, pb, pl] = t.pad;
            [pl as f32, pt as f32, ow as f32 - pr as f32, oh as f32 - pb as f32]
        } else {
            [0.0, 0.0, ow as f32, oh as f32]
        };
        let turned = t.rot_on && t.rot_any && t.rot_deg % 360.0 != 0.0;
        let geo = GpuGeo {
            inv,
            crop,
            inv_canvas: full.m.inverse().then(cm.m),
            canvas: (cm.w, cm.h),
            inner,
            pad_bg: if t.pad_transparent { [0; 4] } else { [t.pad_color[0], t.pad_color[1], t.pad_color[2], 255] },
            rot_bg: if turned && !t.rot_bg_transparent { [t.rot_bg[0], t.rot_bg[1], t.rot_bg[2], 255] } else { [0; 4] },
            nearest: t.resize_on && t.rs_filter == ResizeFilter::Nearest,
            resize: None,
            blank: base.frames[src].blank,
        };
        // the size change apply_geometry makes, and the picture it makes
        let mut geo = geo;
        if t.resize_on {
            let (cw, ch) = ((crop[2] - crop[0]) as u32, (crop[3] - crop[1]) as u32);
            if let Some((tw, th)) = resize_target(cw, ch, t.rs_w, t.rs_h, t.rs_pct) {
                if (tw, th) != (cw, ch) || t.rs_mode == AspectMode::FitPad {
                    let (fw, fh) = (cw as f32, ch as f32);
                    let (nw, nh) = match t.rs_mode {
                        AspectMode::Stretch => (tw, th),
                        AspectMode::CenterCrop => {
                            let s = (tw as f32 / fw).max(th as f32 / fh);
                            (((fw * s).round() as u32).max(tw), ((fh * s).round() as u32).max(th))
                        }
                        AspectMode::FitPad => {
                            let s = (tw as f32 / fw).min(th as f32 / fh);
                            (((fw * s).round() as u32).clamp(1, tw), ((fh * s).round() as u32).clamp(1, th))
                        }
                    };
                    if (nw, nh) != (cw, ch) {
                        let kernel = match t.rs_filter {
                            ResizeFilter::Nearest => 0,
                            ResizeFilter::Bilinear => 1,
                            ResizeFilter::Bicubic => 2,
                            ResizeFilter::Lanczos3 => 3,
                        };
                        geo.resize = Some(crate::gpu_render::GpuResize { size: (nw, nh), kernel });
                    }
                }
            }
        }
        let geo = geo;
        let mut draws: Vec<GpuOp<'a>> = Vec::new();
        let mut owned: Vec<RgbaImage> = Vec::new();
        // the frame's size as layers go (effects can change it)
        let mut cur = (ow, oh);
        // the slow passes' work so far (see gpu_fx::MAX_COST)
        let mut cost = 0.0f64;
        // clipping, as render_frame: each clipped layer's base, and the bases
        // that drew here (their coverage is the mask)
        let mut base_of: Vec<Option<usize>> = vec![None; self.layers.len()];
        let mut last = None;
        for (li, l) in self.layers.iter().enumerate() {
            if l.clip {
                base_of[li] = last;
            } else {
                last = Some(li);
            }
        }
        let has_clips = |li: usize| self.layers.get(li + 1).is_some_and(|l| l.clip);
        let mut masked = vec![false; self.layers.len()];
        // bases with an animation clipped to them: the frame under them is kept
        let mut undered = vec![false; self.layers.len()];
        let clips_anim = |li: usize| self.layers[li + 1..].iter().take_while(|l| l.clip).any(|l| matches!(&l.kind, LayerKind::Effects(fx) if fx.anim && l.active()));
        // a clipped layer's ops to close, or a base's draws to make a mask of
        // the GIF's mask, as render_frame: see-through past it
        if let Some(mk) = self.transform.active_mask() {
            let slot = 2 * self.layers.len() + 1;
            let ds = match &prep.base_mask {
                Some((sp, x, y)) => vec![GpuDraw { src: GpuSrc::Img(sp), m: Affine::translate(*x as f32, *y as f32), opacity: 1.0 }],
                None => Vec::new(),
            };
            draws.push(GpuOp::Mask { draws: ds, slot });
            draws.push(GpuOp::KeepIn { slot, invert: mk.invert });
        }
        let mut open_clip: Option<usize> = None;
        let mut mask_from: Option<(usize, usize)> = None;
        // a layer mask's slot and whether it's inverted, to close
        let mut open_lmask: Option<(usize, bool)> = None;
        let close = |draws: &mut Vec<GpuOp<'a>>, open_clip: &mut Option<usize>, mask_from: &mut Option<(usize, usize)>, masked: &mut Vec<bool>, open_lmask: &mut Option<(usize, bool)>| {
            let lmask = open_lmask.take();
            if let Some((slot, invert)) = lmask {
                draws.push(GpuOp::ClipEnd { slot, invert });
            }
            if let Some(b) = open_clip.take() {
                draws.push(GpuOp::ClipEnd { slot: b, invert: false });
            }
            if let Some((b, from)) = mask_from.take() {
                let ds: Vec<GpuDraw<'a>> = draws[from..].iter().filter_map(|o| if let GpuOp::Draw(d) = o { Some(*d) } else { None }).collect();
                draws.push(GpuOp::Mask { draws: ds, slot: b });
                // a masked base clips to what shows of it
                if let Some((by, invert)) = lmask {
                    draws.push(GpuOp::MaskMul { slot: b, by, invert });
                }
                masked[b] = true;
            }
        };
        // an isolated group: its layers drawn on clear, then blended as one
        let group_end = |g: u64| -> GpuOp<'a> {
            let gr = self.group(g);
            let mode = gr.map(|g| if g.pass_through { crate::adjust::Blend::Normal } else { g.blend }).unwrap_or_default();
            GpuOp::BlendEnd { mode: mode.code(), full: false, fade: 1.0 - gr.map(|g| g.opacity / 100.0).unwrap_or(1.0).clamp(0.0, 1.0) }
        };
        let mut open_group: Option<u64> = None;
        for (li, l) in self.layers.iter().enumerate() {
            close(&mut draws, &mut open_clip, &mut mask_from, &mut masked, &mut open_lmask);
            let here = self.isolated_group(li).map(|g| g.id);
            if let Some(g) = open_group.filter(|g| Some(*g) != here) {
                draws.push(group_end(g));
                open_group = None;
            }
            if let (Some(g), None) = (here, open_group) {
                draws.push(GpuOp::BlendBegin { clear: true });
                open_group = Some(g);
            }
            if !l.active() || !l.timing.shows(i, n) {
                continue;
            }
            let mo = l.motion(i, plan.len());
            if mo.opacity <= 0.001 {
                continue;
            }
            let mut anim_clip = None;
            match base_of[li].filter(|_| l.clip) {
                Some(b) if masked[b] && undered[b] && matches!(&l.kind, LayerKind::Effects(fx) if fx.anim) => anim_clip = Some(b),
                Some(b) if masked[b] => {
                    draws.push(GpuOp::ClipBegin);
                    open_clip = Some(b);
                }
                // a base that doesn't draw here hides it; one that works on
                // the whole frame (an effect) leaves it unclipped
                Some(b) => {
                    if !(self.layer_shows(b, i, n) && !Self::coverage_kind(&self.layers[b].kind)) {
                        continue;
                    }
                }
                None => {
                    if has_clips(li) && Self::coverage_kind(&l.kind) {
                        if clips_anim(li) {
                            draws.push(GpuOp::Under { slot: li });
                            undered[li] = true;
                        }
                        mask_from = Some((li, draws.len()));
                    }
                }
            }
            let m = &prep.maps[li].m;
            // a sprite at (x, y), moved the way `transform_sprite` moves it
            let place = |sp: &RgbaImage, x: i64, y: i64| -> Affine {
                if !mo.moves() {
                    return Affine::translate(x as f32, y as f32);
                }
                let ob = l.source_box(src, fonts).map(|b| map_box(m, b, false));
                let (cx, cy) = ob.map(|o| (o.cx, o.cy)).unwrap_or((x as f32 + sp.width() as f32 / 2.0, y as f32 + sp.height() as f32 / 2.0));
                let d = m.apply_vec(mo.dx, mo.dy);
                let [a, b, c, dd] = crate::timeline::motion_matrix(mo.sx, mo.sy, ob.map(|o| o.angle).unwrap_or(0.0), mo.angle * m.det().signum());
                Affine::translate(x as f32 - cx, y as f32 - cy).then(Affine { a, b, c, d: dd, tx: 0.0, ty: 0.0 }).then(Affine::translate(cx + d.0, cy + d.1))
            };
            let k = mo.opacity;
            let mk = |sp: &'a RgbaImage, x: i64, y: i64, alpha: f32| GpuOp::Draw(GpuDraw { src: GpuSrc::Img(sp), m: place(sp, x, y), opacity: alpha * k });
            // a layer mask: the frame is kept, the layer drawn, and it shows
            // only where the mask is (as render_frame)
            if let Some(lm) = l.active_mask() {
                let slot = self.layers.len() + li;
                let ds = match prep.lmasks.get(li).and_then(|x| x.as_ref()) {
                    Some((sp, x, y)) => vec![GpuDraw { src: GpuSrc::Img(sp), m: if lm.linked { place(sp, *x, *y) } else { Affine::translate(*x as f32, *y as f32) }, opacity: 1.0 }],
                    None => Vec::new(),
                };
                draws.push(GpuOp::Mask { draws: ds, slot });
                draws.push(GpuOp::ClipBegin);
                open_lmask = Some((slot, lm.invert));
            }
            // a blend mode: the frame kept, the layer drawn (on clear, unless
            // it works on the whole frame), then the two blended
            let blended = l.blend != crate::adjust::Blend::Normal && anim_clip.is_none();
            if blended {
                draws.push(GpuOp::BlendBegin { clear: Self::coverage_kind(&l.kind) });
            }
            match &l.kind {
                LayerKind::Effects(fx) => {
                    // as render_frame: from the layer's first frame to its last
                    let (s0, s1) = l.timing.extent(n);
                    let shown = |a: usize, b: usize| plan[a..b].iter().filter(|f| f.enabled).count();
                    let end_t = times[s1] + if plan[s1].enabled { effective_delay(plan[s1].delay) as f32 / 100.0 } else { 0.0 };
                    let mut pl = crate::gpu_fx::Plan::new(cur, &mut owned);
                    // a clipped animation moves its base alone: what it uncovers is see-through
                    let lifted;
                    let fx = if anim_clip.is_some() {
                        lifted = EffectSettings { fade_to_transparent: true, ..(**fx).clone() };
                        &lifted
                    } else {
                        &**fx
                    };
                    crate::gpu_fx::effects(&mut pl, fx, shown(s0, i), shown(s0, s1 + 1).max(1), times[i] - times[s0], end_t - times[s0], fonts);
                    cost += pl.cost;
                    if cost > crate::gpu_fx::MAX_COST {
                        return None;
                    }
                    let passes = pl.passes;
                    match anim_clip {
                        Some(b) => draws.push(GpuOp::AnimClip { slot: b, passes, mix: k }),
                        None => {
                            cur = pl.size;
                            draws.push(GpuOp::Effect { passes, mix: k });
                        }
                    }
                }
                LayerKind::Censor(c) => {
                    if c.applies_to(src) {
                        if let Some(b) = l.source_box(src, fonts) {
                            let mut pl = crate::gpu_fx::Plan::new(cur, &mut owned);
                            crate::gpu_fx::censor(&mut pl, map_box(m, mo.apply(b), false), c);
                            let passes = pl.passes;
                            draws.push(GpuOp::Effect { passes, mix: k });
                        }
                    }
                }
                LayerKind::Shield(sh) => {
                    let mut pl = crate::gpu_fx::Plan::new(cur, &mut owned);
                    crate::gpu_fx::shield(&mut pl, sh, src);
                    let passes = pl.passes;
                    draws.push(GpuOp::Effect { passes, mix: k });
                }
                LayerKind::Overlay(o) => {
                    if let Some(b) = l.source_box(src, fonts) {
                        let frame = o.src.frame_at(times[i]);
                        let ob = map_box(m, mo.apply(b), true);
                        if !l.style.is_none() {
                            // styled: drawn here, the same as the processor does
                            if let Some((sp, x, y)) = styled_overlay(frame, ob, l.flip, &l.style, shapes::map_scale(m)) {
                                owned.push(sp);
                                draws.push(GpuOp::Draw(GpuDraw { src: GpuSrc::Owned(owned.len() - 1), m: Affine::translate(x as f32, y as f32), opacity: o.opacity / 100.0 * k }));
                            }
                        } else {
                            let (iw, ih) = (frame.width().max(1) as f32, frame.height().max(1) as f32);
                            let am = Affine::scale(ob.w.round().max(1.0) / iw, ob.h.round().max(1.0) / ih)
                                .then(Affine::translate(-ob.w.round().max(1.0) / 2.0, -ob.h.round().max(1.0) / 2.0))
                                .then(Affine::scale(if l.flip[0] { -1.0 } else { 1.0 }, if l.flip[1] { -1.0 } else { 1.0 }))
                                .then(Affine::rotate(ob.angle))
                                .then(Affine::translate(ob.cx, ob.cy));
                            draws.push(GpuOp::Draw(GpuDraw { src: GpuSrc::Img(frame), m: am, opacity: o.opacity / 100.0 * k }));
                        }
                    }
                }
                LayerKind::Watermark(w) => {
                    let o = (w.opacity / 100.0).clamp(0.0, 1.0) * k;
                    match prep.watermarks.get(li) {
                        Some(Some(WatermarkSprite::Single(s, x, y))) => draws.push(GpuOp::Draw(GpuDraw { src: GpuSrc::Img(s), m: Affine::translate(*x as f32, *y as f32), opacity: o })),
                        Some(Some(WatermarkSprite::Tiled(s, sx, sy))) => {
                            let (w, h) = (cur.0 as f32, cur.1 as f32);
                            let mut row = 0;
                            let mut y = -(s.height() as f32);
                            while y < h {
                                let off = if row % 2 == 1 { sx / 2.0 } else { 0.0 };
                                let mut x = -(s.width() as f32) + off;
                                while x < w {
                                    draws.push(GpuOp::Draw(GpuDraw { src: GpuSrc::Img(s), m: Affine::translate(x.round(), y.round()), opacity: o }));
                                    x += sx;
                                }
                                y += sy;
                                row += 1;
                            }
                        }
                        _ => {}
                    }
                }
                LayerKind::Shape(sh) => {
                    if let Some(st) = prep.stamps.get(li) {
                        for sp in st.iter().filter(|_| sh.applies_to(src)) {
                            draws.push(mk(&sp.img, sp.x, sp.y, sh.opacity / 100.0));
                        }
                    }
                }
                LayerKind::Emoji(e) => {
                    if let Some(st) = prep.stamps.get(li) {
                        for sp in st.iter().filter(|_| e.applies_to(src)) {
                            draws.push(mk(&sp.img, sp.x, sp.y, e.opacity / 100.0));
                        }
                    }
                }
                LayerKind::Markup(_) => {
                    if let Some(st) = prep.stamps.get(li) {
                        for sp in st {
                            let f = src + 1;
                            if f >= sp.from.max(1) && (sp.to == 0 || f <= sp.to) {
                                draws.push(mk(&sp.img, sp.x, sp.y, 1.0));
                            }
                        }
                    }
                }
                LayerKind::Text(tx) => {
                    if tx.caption != text::Caption::None && tx.bar_h > 0 && tx.applies_to(src) {
                        let c = tx.bar_color;
                        let (by, bh) = ((tx.bar_y as f32 * p).round() as i32, (tx.bar_h as f32 * p).round() as i32);
                        let y0 = by.clamp(0, cur.1 as i32);
                        let y1 = (by + bh).clamp(0, cur.1 as i32);
                        if y1 > y0 {
                            draws.push(GpuOp::Draw(GpuDraw { src: GpuSrc::Solid([c[0], c[1], c[2], 255], (cur.0 as f32, (y1 - y0) as f32)), m: Affine::translate(0.0, y0 as f32), opacity: k }));
                        }
                    }
                    if let Some(Some((s, x, y))) = prep.sprites.get(li) {
                        if tx.applies_to(src) {
                            let s = self.reveal_sprite(prep, li, times, i).unwrap_or(s);
                            draws.push(mk(s, *x, *y, tx.opacity as f32 / 100.0));
                        }
                    }
                }
            }
            if blended {
                draws.push(GpuOp::BlendEnd { mode: l.blend.code(), full: !Self::coverage_kind(&l.kind), fade: 0.0 });
            }
        }
        close(&mut draws, &mut open_clip, &mut mask_from, &mut masked, &mut open_lmask);
        if let Some(g) = open_group.take() {
            draws.push(group_end(g));
        }
        Some(GpuFrame { size: (ow, oh), geo, ops: draws, owned })
    }
}

/// `alone` (one layer, straight alpha) laid over `under` in blend `mode`, as
/// W3C compositing (and the shader's op 60) does it.
pub fn blend_onto(under: &mut RgbaImage, alone: &RgbaImage, mode: crate::adjust::Blend) {
    use rayon::prelude::*;
    let w = under.width() as usize * 4;
    under.as_mut().par_chunks_mut(w.max(4)).zip(alone.as_raw().par_chunks(w.max(4))).for_each(|(row, top)| {
        for (d, s) in row.chunks_exact_mut(4).zip(top.chunks_exact(4)) {
            if s[3] == 0 {
                continue;
            }
            let sa = s[3] as f32 / 255.0;
            let sc = [s[0] as f32 / 255.0, s[1] as f32 / 255.0, s[2] as f32 / 255.0];
            if d[3] == 0 {
                d.copy_from_slice(s);
                continue;
            }
            let ba = d[3] as f32 / 255.0;
            let bc = [d[0] as f32 / 255.0, d[1] as f32 / 255.0, d[2] as f32 / 255.0];
            let m = mode.apply(bc, sc);
            let ao = sa + ba * (1.0 - sa);
            for k in 0..3 {
                let co = sa * (1.0 - ba) * sc[k] + sa * ba * m[k] + (1.0 - sa) * ba * bc[k];
                d[k] = (co / ao * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            d[3] = (ao * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    });
}

/// A whole-frame layer's result `after`, blended with the frame `before` it
/// in `mode` (where both show).
pub fn blend_full(after: &mut RgbaImage, before: &RgbaImage, mode: crate::adjust::Blend) {
    use rayon::prelude::*;
    let w = after.width() as usize * 4;
    after.as_mut().par_chunks_mut(w.max(4)).zip(before.as_raw().par_chunks(w.max(4))).for_each(|(row, under)| {
        for (a, b) in row.chunks_exact_mut(4).zip(under.chunks_exact(4)) {
            if a[3] == 0 || b[3] == 0 {
                continue;
            }
            let s = [a[0] as f32 / 255.0, a[1] as f32 / 255.0, a[2] as f32 / 255.0];
            let d = [b[0] as f32 / 255.0, b[1] as f32 / 255.0, b[2] as f32 / 255.0];
            let m = mode.apply(d, s);
            for k in 0..3 {
                a[k] = (m[k] * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    });
}
