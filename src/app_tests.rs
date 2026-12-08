//! The app's state machines, driven without a window: what happens to a
//! background job's result when the document changed while it ran, the
//! unsaved-changes question, closing mid-job and the autosave copy. Each test
//! is a transition docs/STATE_MACHINES.md lists as once reachable and wrong.

use super::*;
use crate::anim::Frame;
use image::{Rgba, RgbaImage};

/// The config folder (settings, autosave) is a temporary one, so the tests
/// never touch a real one, and the preview renderer stays off.
fn test_env() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let d = std::env::temp_dir().join(format!("gifkit-apptests-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        // set once, before any app exists
        std::env::set_var("XDG_CONFIG_HOME", &d);
        std::env::set_var("APPDATA", &d);
        if cfg!(target_os = "macos") {
            std::env::set_var("HOME", &d);
        }
        std::env::set_var("GIFKIT_CPU_PREVIEW", "1");
        std::env::set_var("GIFKIT_NO_UPDATE_CHECK", "1");
        d
    })
    .clone()
}

fn anim(n: usize) -> Animation {
    let frames = (0..n)
        .map(|i| Frame::new(RgbaImage::from_pixel(24, 16, Rgba([(i * 40) as u8, 90, 200, 255])), 10))
        .collect();
    Animation { frames, loop_count: None }
}

/// An app with a small GIF open and nothing changed.
fn app_with(n: usize) -> (GifKitApp, egui::Context) {
    test_env();
    let ctx = egui::Context::default();
    let cc = eframe::CreationContext::_new_kittest(ctx.clone());
    let mut app = GifKitApp::new(&cc, None);
    let a = anim(n);
    app.original = Some(a.clone());
    app.base = Some(a);
    app.bump();
    app.refresh_plan();
    app.modified = false;
    (app, ctx)
}

/// Wait for the background job and take its result in.
fn finish_job(app: &mut GifKitApp, ctx: &egui::Context) {
    let t0 = std::time::Instant::now();
    while app.job.is_some() {
        assert!(t0.elapsed().as_secs() < 60, "job never finished");
        std::thread::sleep(std::time::Duration::from_millis(5));
        app.poll_job(ctx);
    }
}

fn text_layer(s: &str) -> LayerKind {
    LayerKind::Text(text::Annotation { text: s.into(), ..Default::default() })
}

/// A layer added while "Collapse all" runs used to vanish when the result
/// came in (it put back the layer list from when it started).
#[test]
fn bake_keeps_layers_added_while_it_ran() {
    let (mut app, ctx) = app_with(4);
    app.stack.push(text_layer("baked"));
    app.bake(&ctx, false);
    assert!(app.busy());
    let late = app.stack.push(text_layer("added meanwhile"));
    app.modified = true;
    finish_job(&mut app, &ctx);
    assert!(app.stack.index_of(late).is_some(), "the layer added during the bake is gone");
    assert_eq!(app.stack.layers.len(), 2, "nothing was baked over the newer layers");
}

/// Without changes meanwhile, collapsing works as before.
#[test]
fn bake_applies_when_nothing_changed() {
    let (mut app, ctx) = app_with(4);
    app.stack.push(text_layer("baked"));
    app.bake(&ctx, false);
    finish_job(&mut app, &ctx);
    assert!(app.stack.layers.is_empty());
    assert_eq!(app.undo.len(), 1);
}

/// An undo while a frame job ran: the job's result (made from the frames
/// before the undo) used to replace them and wipe out the redo steps.
#[test]
fn frame_job_dropped_after_undo_meanwhile() {
    let (mut app, ctx) = app_with(4);
    app.set_base_with_undo(anim(3), None, "Delete a frame");
    app.run_anim(&ctx, "Reverse", |a, _| Ok(crate::ops::reverse(a)));
    app.do_undo();
    let undone = app.base.as_ref().unwrap().len();
    finish_job(&mut app, &ctx);
    assert_eq!(app.base.as_ref().unwrap().len(), undone, "the stale result replaced the frames");
    assert_eq!(app.redo.len(), 1, "the redo step survived");
}

/// History can't jump while a job runs (its result is based on now).
#[test]
fn history_jump_waits_for_jobs() {
    let (mut app, ctx) = app_with(4);
    app.set_base_with_undo(anim(3), None, "Delete a frame");
    app.run_anim(&ctx, "Reverse", |a, _| Ok(crate::ops::reverse(a)));
    app.history_jump(-1);
    assert_eq!(app.undo.len(), 1, "jumped back while busy");
    finish_job(&mut app, &ctx);
    assert_eq!(app.base.as_ref().unwrap().len(), 3);
    assert_eq!(app.undo.len(), 2);
}

/// Edits made while a project saved aren't in the file, so the document
/// must still count as unsaved (it used to be marked saved, and closing
/// then lost the edits without asking).
#[test]
fn edits_during_project_save_stay_unsaved() {
    let (mut app, ctx) = app_with(3);
    let path = test_env().join("edits-during-save.gifkit");
    app.project_path = Some(path.clone());
    app.modified = true;
    app.save_project(&ctx, false);
    assert!(app.busy());
    app.stack.push(text_layer("after the save began"));
    app.modified = true;
    finish_job(&mut app, &ctx);
    assert!(path.exists());
    assert!(app.modified, "edits made while saving were marked saved");
}

#[test]
fn project_save_marks_saved() {
    let (mut app, ctx) = app_with(3);
    let path = test_env().join("plain-save.gifkit");
    app.project_path = Some(path.clone());
    app.modified = true;
    app.save_project(&ctx, false);
    finish_job(&mut app, &ctx);
    assert!(!app.modified);
}

/// "Discard" for an open that can't start yet (a job is running) used to
/// mark the document saved and then do nothing: closing later lost the
/// changes without asking.
#[test]
fn discard_while_busy_keeps_changes_unsaved() {
    let (mut app, ctx) = app_with(4);
    app.stack.push(text_layer("x"));
    app.modified = true;
    app.bake(&ctx, false);
    let other = test_env().join("other.gif");
    app.run_pending(&ctx, Pending::Open(other));
    assert!(app.modified, "changes were marked saved but the open never happened");
    assert!(app.base.is_some());
    // New would close the document under the running job
    app.run_pending(&ctx, Pending::New);
    assert!(app.base.is_some() && app.modified);
    finish_job(&mut app, &ctx);
}

/// "Discard" then a video while ffmpeg isn't set up: the open waits for the
/// setup, which can be cancelled, so the changes must still count as unsaved.
#[test]
fn discard_for_a_deferred_video_keeps_changes_unsaved() {
    let (mut app, ctx) = app_with(3);
    app.ffmpeg = false;
    app.modified = true;
    app.run_pending(&ctx, Pending::Open(test_env().join("clip.mp4")));
    assert!(app.ff_open, "asked to set ffmpeg up");
    assert!(app.modified, "changes marked saved though nothing was opened");
    assert!(app.base.is_some());
}

/// A picture that failed to load for "Replace Image" used to leave the
/// layer marked for replacing: the next image added replaced it instead of
/// becoming a layer of its own.
#[test]
fn failed_replace_doesnt_hijack_the_next_image() {
    let (mut app, ctx) = app_with(2);
    let dir = test_env();
    let good = dir.join("pic.png");
    RgbaImage::from_pixel(8, 8, Rgba([255, 0, 0, 255])).save(&good).unwrap();
    app.load_overlay(good.clone(), &ctx, None);
    finish_job(&mut app, &ctx);
    assert_eq!(app.stack.layers.len(), 1);
    let first = app.stack.layers[0].id;
    let bad = dir.join("broken.png");
    std::fs::write(&bad, b"not a picture").unwrap();
    app.load_overlay(bad, &ctx, Some(first));
    finish_job(&mut app, &ctx);
    app.load_overlay(good, &ctx, None);
    finish_job(&mut app, &ctx);
    assert_eq!(app.stack.layers.len(), 2, "the new image replaced a layer instead of being added");
}

/// An autosave finishing after the kept copy was cleared (saved, closed,
/// quit) used to put it back, so the next start offered to restore work
/// that was never lost.
#[test]
fn autosave_finishing_after_clear_is_thrown_away() {
    let (mut app, _ctx) = app_with(2);
    let dir = test_env().join("autosave-race");
    std::fs::create_dir_all(&dir).unwrap();
    let (tmp, path, note) = (dir.join("a.part"), dir.join("a.gifkit"), dir.join("a.json"));
    std::fs::write(&tmp, b"kept").unwrap();
    let epoch = autosave_epoch();
    app.clear_autosave();
    assert!(!autosave_commit(epoch, &tmp, &path, &note, "{}"));
    assert!(!path.exists() && !note.exists() && !tmp.exists());
    // one started after the clear is kept
    std::fs::write(&tmp, b"kept").unwrap();
    assert!(autosave_commit(autosave_epoch(), &tmp, &path, &note, "{}"));
    assert!(path.exists() && note.exists());
}

/// Closing the window while a job runs waits for it; closing again doesn't.
#[test]
fn close_waits_for_a_running_job() {
    let (mut app, ctx) = app_with(4);
    app.stack.push(text_layer("x"));
    app.bake(&ctx, false);
    let close = |ctx: &egui::Context, app: &mut GifKitApp| {
        let mut raw = egui::RawInput::default();
        raw.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
        let out = ctx.run_ui(raw, |ui| app.guard_close(ui.ctx()));
        out.viewport_output.get(&egui::ViewportId::ROOT).map(|v| v.commands.clone()).unwrap_or_default()
    };
    let cmds = close(&ctx, &mut app);
    assert!(cmds.contains(&egui::ViewportCommand::CancelClose), "closed under a running job");
    assert!(app.close_after_job);
    finish_job(&mut app, &ctx);
    let out = ctx.run_ui(egui::RawInput::default(), |ui| app.guard_close(ui.ctx()));
    let cmds = out.viewport_output.get(&egui::ViewportId::ROOT).map(|v| v.commands.clone()).unwrap_or_default();
    assert!(cmds.contains(&egui::ViewportCommand::Close), "didn't close once the job was done");
}

/// A write that fails part way leaves the old file as it was.
#[test]
fn atomic_write_keeps_the_old_file_on_failure() {
    let dir = test_env().join("atomic");
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("out.gif");
    io::write_atomic(&f, b"first").unwrap();
    io::write_atomic(&f, b"second").unwrap();
    assert_eq!(std::fs::read(&f).unwrap(), b"second");
    // the target's folder is gone: an error, and nothing left behind
    let gone = dir.join("missing").join("x.gif");
    assert!(io::write_atomic(&gone, b"x").is_err());
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
    assert_eq!(left.len(), 1, "temporary files left: {left:?}");
}
