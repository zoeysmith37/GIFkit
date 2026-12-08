# GIFkit state machines

This file covers the states GIFkit's app can be in, the rules that should always hold, and how it moves between states. It also lists the invalid states and transitions that the code could actually reach, how each was fixed, and the regression test that now guards it.

Most machines are *implicit*: a set of `Option<…>` and `bool` fields on `GifKitApp` (in `src/app.rs`) that together form one state. The tables below give those fields names. Line numbers drift, so look code up by function name.

Keep this file up to date when a machine changes. Each finding names its test in `src/app_tests.rs`.

---

## Contents

1. [Document lifecycle](#1-document-lifecycle)
2. [Background job slot](#2-background-job-slot)
3. [Edit history (undo, redo, live edits)](#3-edit-history)
4. [Autosave and restore](#4-autosave-and-restore)
5. [Compressed preview](#5-compressed-preview)
6. [Render caches (prerender, live render, proxy)](#6-render-caches)
7. [Software update](#7-software-update)
8. [ffmpeg setup](#8-ffmpeg-setup)
9. [Dialog stacking and file pickers](#9-dialog-stacking-and-file-pickers)
10. [Video import](#10-video-import)
11. [Canvas gestures](#11-canvas-gestures)
12. [Playback](#12-playback)
13. [View mode (Simple View)](#13-view-mode)
14. [Findings](#findings)
15. [Issues, by priority](#issues-by-priority)

---

## 1. Document lifecycle

**Fields:** `base`, `original`, `modified`, `path`, `project_path`, `confirm: Option<Pending>`, `after_save: Option<Pending>`, `quitting`, `close_after_job`

`Pending` is `New | Quit | Restart | Open(path) | Sequence(paths)`: something that would throw away unsaved changes, waiting for an answer.

| State | Meaning |
|---|---|
| **Empty** | `base == None`, nothing open |
| **Loading** | a job is running: `Open`, `Open project`, `Importing video` or `Open sequence`. The old document is already unloaded (`unload_for_open`) |
| **Clean** | `base` is set, `!modified` |
| **Dirty** | `base` is set, `modified` |
| **Asking** | `confirm == Some(p)`: the Save / Discard / Cancel question is up |
| **Saving-then** | `after_save == Some(p)`: Save was chosen, and `p` runs once the save job finishes |
| **Closing** | `quitting`, or `close_after_job` (the window was closed while a job ran) |

**Invariants**

- **D1.** `modified == false` only if what's open matches what's on disk, or is a file opened and not yet changed.
- **D2.** A `Pending` action clears `modified` only once it is really under way. If it is refused or deferred, the changes stay unsaved.
- **D3.** The document is never closed or replaced while a job whose result belongs to it is running.
- **D4.** The window never closes while a job is writing a file, unless the user asks twice.

**Transitions**

| From | Event | Guard | To | Code |
|---|---|---|---|---|
| Empty / Clean | open a file | not busy | Loading | `open_path`, `open_path_now` |
| Dirty | open a file | | Asking(Open) | `open_path` |
| Clean / Dirty | New | Dirty: ask first | Empty | `new_project` |
| Loading | job result Ok | | Clean | `poll_job`, `Loaded` / `ProjectLoaded` |
| Loading | job result Err | | Empty (an error is shown) | `poll_job` |
| Clean | an edit | | Dirty | `snapshot`, `set_base_with_undo` |
| Asking(p) | Cancel or close | | the state before | `confirm_window` |
| Asking(p) | Discard | not busy for New, Open or Sequence | runs `p` | `run_pending` |
| Asking(p) | Discard | busy for New, Open or Sequence | Dirty (error "Wait for … to finish first") | `run_pending` (**fix F5/F7**) |
| Asking(Open video) | Discard | ffmpeg missing, or import settings needed | Dirty, while waiting on ffmpeg or the import dialog | `run_pending` (**fix F6**) |
| Asking(p) | Save | | Saving-then(p) | `confirm_window` |
| Saving-then(p) | save job ends | `!modified` | runs `p` | `guard_close` |
| Saving-then(p) | save failed, was cancelled, or edits came in meanwhile | `modified` | Dirty (`p` dropped) | `guard_close` |
| any | window close | a job is running, first time | Closing(`close_after_job`), close cancelled | `guard_close` (**fix F8**) |
| Closing(`close_after_job`) | job ends | | closes, or Asking(Quit) if Dirty | `guard_close` |
| Closing(`close_after_job`) | window close again | | closes now | `guard_close` |
| Dirty | window close | not busy | Asking(Quit) | `guard_close` |

## 2. Background job slot

**Fields:** `job: Option<Job>`, where `Job { label, rx, progress, total, basis: Basis }`

This is one slot: `spawn_in` does nothing while it's full. `busy()` means `job.is_some()`.

| State | Meaning |
|---|---|
| **Idle** | `job == None` |
| **Running(label, basis)** | a thread is working. `basis` records what it was worked out from |
| **Done** | a result is waiting in `rx`. `poll_job` takes it on the next frame |

`Basis { version, layers, live, plan }`:
- `version`: the frames. It is bumped by every change to `base`, including undo and redo.
- `layers`: `Stack::signature()`, covering the layers and frame edits.
- `live`: `live_sig()`, which is `layers` plus the compression settings. This is everything a project file keeps.
- `plan`: `Stack::plan_signature()`, covering cut, speed and order.

**Invariants**

- **J1.** A result that replaces frames or layers (`Anim`, `Baked`, `Track`, `LoopPoint`) is applied only if `version`, `layers` and `plan` are unchanged since it started. Otherwise it is dropped with "*X* stopped: the GIF changed while it ran. Try again".
- **J2.** `ProjectSaved` clears `modified` only if `live` and the rest are unchanged. Edits made while saving stay unsaved.
- **J3.** Anything that depends on the job's result (`Overlay`'s replace target, for example) travels *with* the job, not in app fields that outlive it.
- **J4.** History can't move while a job runs (`history_jump`, the menu, the toolbar and the keys are all gated).

**What stays usable while busy:** the layers panel, canvas editing, the timeline, and the History window, which is now gated. The tool panel, the menus and the toolbar are disabled. Because some editing stays possible, J1 and J2 are needed.

| From | Event | To |
|---|---|---|
| Idle | `spawn_in` | Running |
| Running | `spawn_in` | Running (the request is ignored, so callers check `busy()` first) |
| Running | thread sends | Done |
| Done | `poll_job`, result fresh | Idle, result applied |
| Done | `poll_job`, result stale (J1) | Idle, result dropped, error shown |
| Running | thread panics (sender dropped) | Idle, "Background task crashed" |

## 3. Edit history

**Fields:** `undo`, `redo` (`Vec<Snapshot>`), `committed: Option<(sig, Stack, GifOptions)>`, `pending_sig`, `commit_since`, `last_coalesce`

A live edit (a slider, a layer drag) changes `stack` straight away. `track_live_edits` turns it into an undo step once it has settled for 0.7 s with no pointer down, or earlier through `flush_live_edit`, which runs before any structural change.

**Invariants**

- **H1.** `undo.last()` is the state before the current one: after `flush_live_edit`, nothing is left pending.
- **H2.** A new edit clears `redo`.
- **H3.** Nothing applies a result computed from a state that history has since moved away from (see J1).

| From | Event | Effect |
|---|---|---|
| Settled | live change | Pending (`pending_sig` moves) |
| Pending | 0.7 s idle, no input | `flush_live_edit`: push undo, clear redo |
| any | structural edit (`set_base_with_undo`) | flush, push, clear redo, bump `version` |
| any | undo / redo | flush, swap the snapshot, bump `version` |
| any | `snapshot(key)` within 1.5 s of the same key | coalesced (no new step) |

## 4. Autosave and restore

**Fields:** `autosave_job: Option<Receiver<bool>>`, `autosave_sig`, `autosave_at`, `restore_offer`, plus the global `AUTOSAVE_EPOCH: Mutex<u64>`

**Files:** `autosave.gifkit` and `autosave.json` in the config folder.

| State | Meaning |
|---|---|
| **Off** | nothing kept (clean exit, saved, or closed) |
| **Writing(epoch)** | a thread is saving to `autosave.gifkit.part` |
| **Kept** | `autosave.gifkit` exists |
| **Offered** | at startup a kept copy was found, and the Restore Work window is up |

**Invariants**

- **A1.** After `clear_autosave` (save, close, quit), no autosave file exists. A writer that started earlier can't bring one back. It commits under the epoch lock only if the epoch hasn't moved (`autosave_commit`).
- **A2.** A failed write is retried at the next interval (`autosave_sig` is reset).

| From | Event | Guard | To |
|---|---|---|---|
| Off / Kept | 60 s tick | dirty, not busy, signature changed | Writing(epoch) |
| Writing(e) | done | epoch still `e` | Kept |
| Writing(e) | done | epoch moved (cleared meanwhile) | Off, temporary file removed (**fix F10**) |
| Writing | failed | | the state before, retried next tick (**fix F11**) |
| Kept | save / close / quit / restart | | Off, epoch + 1 |
| startup | kept copy found | | Offered |
| Offered | Restore / Discard | | document restored / Off |

## 5. Compressed preview

**Fields:** `cmp: Option<CmpResult>`, `cmp_job: Option<CmpJob { key, stop, rx }>`, `cmp_go`, `cmp_full_key`

The whole machine is keyed by `cmp_key()`, a hash of the frames, stack, options and format. A running job whose key no longer matches is stopped (`STOP_BIT`) and forgotten. A result carries its key, and is shown only when its key is current. No invalid transitions were found. The keys make stale results harmless.

## 6. Render caches

`prerender: Option<Prerender { key, rx }>`, `live_job: Option<(key, frame, rx)>`, `proxy_job: Option<(key, rx)>`, `proxy`

Each has the same shape: Idle → Running(key) → result, which is kept only if its key still matches (`manage_proxy`, `render_live`). `unload_for_open` drops them all. No invalid transitions were found.

## 7. Software update

**Fields:** `Updater { started, check, avail, open, dl, installed, err }`

| From | Event | To |
|---|---|---|
| not started | 3 s after start, checks on, more than 20 h since the last | Checking |
| Checking | newer release found | Available (the window opens unless the version was skipped) |
| Checking | up to date or error | Idle (said only if the check was manual) |
| Available | Update | Downloading (the Update button is hidden while it runs) |
| Downloading | Ok | Installed: offer to restart → `Pending::Restart` |
| Downloading | Err | Available, with `err` (Try Again) |
| Installed | Restart, relaunch fails | stays, with an error. The document stays dirty (**fix F5** covers this: `modified` is now cleared only after a successful relaunch) |

A manual check while an automatic one is running replaces the receiver, and the first result is ignored. This is harmless.

## 8. ffmpeg setup

**Fields:** `ffmpeg`, `ff_open`, `ff_job` (a download), `ff_msg`, `ff_then: Option<PathBuf>` (a video waiting to open)

| From | Event | To |
|---|---|---|
| Missing | open a video | Asking (`ff_open`, `ff_then = path`) |
| Asking | Browse… / Download | Downloading or Ready |
| Downloading | Ok | Ready → `ffmpeg_ready` opens `ff_then` |
| Downloading | Err | Asking, with the message |
| Asking | closed | Missing, `ff_then` kept until the next try |

Because Discard → Open video can land here instead of opening, `run_pending` must not count the document as saved at that point (**F6**).

## 9. Dialog stacking and file pickers

**Globals:** `APP_FOCUSED`, `DIALOG_FOCUSED`, `PICKING`. **Field:** `pick_after: Option<(Pick, frames_left)>`

- Each dialog is its own OS window, set AlwaysOnTop while `APP_FOCUSED && !PICKING`. `track_app_focus` gives 0.8 s of grace before letting go.
- `pick_soon(p)` sets `PICKING` (the dialogs drop to normal level) and waits 3 frames. `run_pick` then opens the native picker, which blocks, and clears `PICKING`.

**Invariant:** `PICKING` is true only while a picker is pending or open. `run_pick` clears it on every path.

**Known gap:** pickers opened straight from side panels (Add Image, fonts) don't go through `pick_soon`. They can come up behind an always-on-top dialog.

## 10. Video import

`video_import: Option<(path, info, opts)>`: the Import Video window. Import → `import_video` (a job) → Loading. Cancel → `None`, and the document is untouched.

## 11. Canvas gestures

`drag`, `box_drag`, `mask_drag`, `guide_drag`, `layer_drag`, `group_drag`, `pen_live`, `tl_drag`, and the other `tl_*` drag fields.

Each is None → Some(at press) → None (at release or Escape). Gestures carry their layer's **id**. `BoxDrag` also keeps the index it started at, but uses it only while `li < layers.len() && layers[li].id == id`. So a layer deleted or reordered mid-gesture stops being edited rather than the wrong layer being changed. `open_tool` clears `drag`.

**Invariant:** no gesture edits a layer through an index without checking the id. This was checked in the box-drag update in `canvas_interaction`.

## 12. Playback

`playing`, `cur`, `elapsed`, `tl_in`, `tl_out`, `tl_zone_loop`, `play_speed`

Playing ↔ Paused (space, the transport, Export preview pauses). `cur` is always less than `plan.len()` and is clamped after every plan change (`refresh_plan`, `refit_base`). With a zone, playback wraps from `tl_out` to `tl_in`.

## 13. View mode

`simple`, `view_stash: Option<(rulers, guides, grid)>`, `welcome_open`

- **Full → Simple:** the view aids are stashed and hidden.
- **Simple → Full:** the stash is restored.
- The welcome window shows once, on the first launch with no `simple_view` setting.

---

## Findings

Severity:
- **High:** silent loss of the user's work.
- **Medium:** wrong result, or a false prompt.
- **Low:** confusing, but recoverable.

All findings were reachable in 1.9.0 and are fixed in 1.9.1.

| # | Sev | Invalid state or transition | How to reach it | Evidence | Test |
|---|---|---|---|---|---|
| F1 | High | A bake result put back the layer list from when it started, so layers added or edited meanwhile vanished | Start Collapse All on a long GIF, then add a layer in the layers panel (not disabled while busy) before it finishes | `poll_job` → `Baked` → `set_base_with_undo(a, Some(stack_at_spawn))` | `bake_keeps_layers_added_while_it_ran` |
| F2 | Medium | A frame job's result (Reverse, frame ops) was applied on top of an undo made meanwhile, and the redo steps were wiped | Start a frame job, then jump back in the History window (not gated by `busy`) | `history_window` → `history_jump` had no busy check. `Anim` → `set_base_with_undo` clears `redo` | `frame_job_dropped_after_undo_meanwhile`, `history_jump_waits_for_jobs` |
| F3 | High | The document was marked saved even though edits made during the project save weren't in the file. Closing then lost them without asking | Ctrl+S on a big project, then edit a layer before it finishes | `ProjectSaved(Ok)` set `modified = false` unconditionally | `edits_during_project_save_stay_unsaved` |
| F4 | Medium | Tracking and Find Loop Point results were put on frames that had changed since | Start tracking, then undo or delete frames | Results indexed by frame number from spawn time | covered by the J1 rule (same code path as F1/F2) |
| F5 | High | Discard → Open while a job ran: `modified` cleared, then the open silently did nothing. The document looked saved and closing lost the changes | Dirty document, open another file (question up, non-modal), start Collapse All, then click Discard | `run_pending` set `modified = false` first, then `open_path_now` returned early on `busy()` | `discard_while_busy_keeps_changes_unsaved` |
| F6 | High | Discard → Open a video without ffmpeg (or with import settings to confirm): `modified` cleared while the open waited. Cancelling left a "clean" document with unsaved changes | Dirty document, drop an .mp4 on a machine without ffmpeg, choose Discard, then close the ffmpeg window | `run_pending` → `open_path_now` → `ff_then = Some(p)`, return | `discard_for_a_deferred_video_keeps_changes_unsaved` |
| F7 | Medium | Discard → New while a job ran closed the document under the job. Its result then brought back an orphaned document with no path | As F5, but with New | `close_document` while `job.is_some()`, then `Anim` → `base = Some(a)` | `discard_while_busy_keeps_changes_unsaved` |
| F8 | Medium | Closing the window while a job ran killed it: an export or save was lost, or half written | Export a big GIF and close the window (the document was clean, so nothing asked) | `guard_close` checked only `modified` | `close_waits_for_a_running_job` |
| F9 | Medium | Exports wrote straight over the target, so a full disk or a crash mid-write left a truncated file in place of a good one (including the source GIF when overwriting it) | Export over an existing file on a nearly full disk | `std::fs::write(path, …)` in `save_gif`, `save_apng`, `do_export`, batch | `atomic_write_keeps_the_old_file_on_failure` |
| F10 | Medium | An autosave finishing after a save, close or quit put the recovery file back, so the next start said "GIFkit didn't close normally" and offered old work | Edit, wait about 60 s until an autosave of a big GIF starts, then save or quit within the seconds it takes | The thread's rename wasn't ordered against `clear_autosave` | `autosave_finishing_after_clear_is_thrown_away` |
| F11 | Low | A failed autosave (disk full) was never retried until the next edit | Fill the disk, then wait | `autosave_sig` set before the write, never reset on failure | (one line, covered by the F10 path) |
| F12 | Medium | Replace Image with a file that fails to load left the layer marked for replacing. The next image added replaced that layer instead of becoming a new one | Image tool, Replace Image…, pick a broken file, then drop a picture on the canvas | The `replace_image` field was taken only on `Overlay(Ok)` | `failed_replace_doesnt_hijack_the_next_image` (needs the new API, so it can't run against the old code) |

Proof that the tests guard the fixes: with the F1–F3, F5, F7, F8 and F10 fixes switched back off in a scratch copy, 7 of these tests fail. With the fixes in, all 12 pass.

### Checked and fine

- The compressed preview, render caches and proxy are keyed, so stale results are dropped (machines 5 and 6).
- Canvas gestures look layers up by id (machine 11).
- The Update button is hidden during a download, so there are no concurrent installs.
- `after_save` drops its action if the save was cancelled or failed, because `modified` is still set.

### Known and accepted

- **A failed open leaves the app empty.** `unload_for_open` frees the old document first so big files fit in memory. The user has already agreed to let it go (or it was clean and still on disk).
- **`spawn_in` silently ignores a second job.** Every caller checks `busy()` or sits in UI that's disabled while busy.
- **Side-panel file pickers aren't deferred** (machine 9). This is cosmetic stacking only.

---

## Issues, by priority

Related fixes are grouped as one issue each.

1. **Job results applied to a document that moved on** (F1, F2, F3, F4). High.
   - Each `Job` records a `Basis`, and `poll_job` drops stale frame and layer results (J1).
   - A project save leaves `modified` set when edits came in meanwhile (J2).
   - `history_jump` is gated on `busy()` (J4).
2. **"Unsaved" cleared before the action happens** (F5, F6, F7). High.
   - `run_pending` refuses New, Open and Sequence while busy.
   - It clears `modified` per branch, and only once the open has really started (`busy()` afterwards).
   - Restart clears it only after a successful relaunch.
3. **Leaving mid-write** (F8, F9). Medium.
   - Closing while busy waits for the job (`close_after_job`), and a second close forces it.
   - `io::write_atomic` writes to a hidden `.part` file beside the target, syncs it, then renames it over the target. It is used for GIF, APNG, the export dialog's writes and batch.
4. **Autosave resurrection** (F10, F11). Medium.
   - `AUTOSAVE_EPOCH` under a mutex. `clear_autosave` bumps it, and `autosave_commit` renames only if it is unchanged.
   - Failures reset `autosave_sig` so the next tick retries.
5. **Replace Image target outliving its job** (F12). Medium.
   - The target travels in `JobOutput::Overlay(Option<u64>, …)`, and the `replace_image` field is gone (J3).
