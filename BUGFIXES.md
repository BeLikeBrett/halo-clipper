# Bug Fixes

Running log of bugs found and fixed in Halo Clipper (formerly
brett-clipper). Newest at top.

---

## 2026-12-24 — Advanced: Auto export tab says "Open a video first."

### Symptom

Export in Advanced opened on the Auto tab with "Open a video first." and no
plan, whatever was on the timeline. The export itself worked.

### Root cause

The Auto plan is computed once, when the window opens. Only Simple Clip's
Export button did that; Advanced has its own transport and just set
`export_options_open`.

### Fix

Both buttons call `open_export_options()`, which opens the window and
computes the plan.

---

## 2026-12-08 — Windows (RX 5600 XT): export problems and periodic freezes

### Symptom

One Windows user (RX 5600 XT) had trouble exporting, and the editor froze
for a moment now and then. 0.10.16 had also replaced the Windows app with
an end-of-life screen; 0.10.17 restores it.

### Root cause

- **10-bit sources passed straight through.** Simple / multi-track
  exports set no output pixel format. A 10-bit capture (HDR game
  recordings, HEVC Main10 from AMD/NVIDIA recorders) made libx264 write
  H.264 High 10 (unplayable in Discord, browsers and Movies & TV) and made
  h264_amf fail: AMF lists p010 as an input but AMD H.264 is 8-bit only.
- **No GPU detection on Windows.** `detect_gpu` reads `/sys/class/drm`,
  so every Windows PC reported "No GPU detected" and all exports ran on
  the CPU (Discord mode could even pick software AV1). `recommend_codec`
  also only knew VAAPI for AMD, which doesn't exist on Windows.
- AMF CQP set I/P QP but not B (RDNA H.264/HEVC emit B-frames), and the
  bitrate mode relied on the driver's automatic rate-control choice.
- **UI-thread stalls, worse on Windows:** the proxy transcode (libx264,
  all cores) ran at normal priority after every import; every new
  live-preview decoder compiled its OpenGL shaders from scratch (slow on
  AMD's Windows GL driver); destroying an mpv core (WASAPI/D3D11
  teardown) blocked the UI thread; batch imports ran one ffprobe after
  another on the UI thread (process launch is slow on Windows).

### Fix

- `VideoCodec::output_pix_fmt`: `-pix_fmt yuv420p` (software, NVENC) or
  `nv12` (AMF, QSV) on every non-VAAPI encode; the startup encoder probe
  uses the same format.
- `detect_gpu_with` / `gpu_from_encoders`: on Windows, the vendor comes
  from whichever hardware encoder passed its test encode. AMD prefers
  VAAPI, then AMF, for H.264 and AV1.
- AMF: `-qp_b` with CQP, explicit `-rc vbr_peak` for bitrate targets.
- `platform::background_command` (BELOW_NORMAL_PRIORITY_CLASS on Windows)
  for proxies and thumbnails; `gpu-shader-cache-dir` shared by all mpv
  instances; the mpv core is destroyed on a reaper thread; D3D11VA
  copy-back preferred on Windows; `media::probe_layers` probes batches in
  parallel.

### Verification

- `e2e_ten_bit_source_exports_as_8bit_420`: an HEVC Main10 source exports
  as H.264 High / yuv420p (before: High 10 / yuv420p10le).
- Unit tests for vendor inference, AMF/AV1 selection, pixel formats and AMF
  rate control. 184 tests pass; clippy and fmt are clean; the Windows target
  type-checks (`cargo check --target x86_64-pc-windows-gnu`).
- Headless sway smoke test: the app starts, imports and thumbnails media,
  and creates the shader cache folder.
- Not verified on real AMD/Windows hardware.

---

## 2026-11-15 — Half-screen window: video painted under the Edit panel

### Symptom

At ~900 px wide (half a 1440p screen) with a clip selected, the preview video
extended under the Edit panel, the selection frame was cut at the panel edge,
and toolbar buttons (Background, Add text) were clipped.

### Root cause

- The preview toolbar was a non-wrapping `ui.horizontal` wider than the
  central panel; egui grows the parent's max rect to include overflowing
  children, so `available_rect_before_wrap()` for the canvas was wider than
  the panel.
- The GL compositor scissored to the callback's own rect (the canvas), not
  egui's clip rect, so the oversized video wasn't clipped to the panel.

### Fix

Toolbar wraps and caps dropdown widths at the panel; canvas rect intersects
the panel rect; compositor scissor = canvas ∩ clip rect.

### Verification

Headless sway at 912×940 and 700×900: toolbar wraps, video and selection stay
inside the preview, Edit panel intact.

---

## 2026-11-15 — Text vanished when deselected at its start; broken launcher icon

### Symptom

- With the playhead on a text's first frame (e.g. 0:00), the text showed
  while selected and vanished when clicking off it.
- Halo Clipper showed a "missing image" icon in brett-launcher (GTK3).

### Root cause

- Selected text previews settled (`Look::STILL`) while paused; unselected
  text used `look_at`, and the default Pop intro (also Fade, Slide, Words)
  is fully transparent on its first frame.
- GTK picks `scalable/apps/halo-clipper.svg` at 32 px. The SVG opened with a
  long comment before `<svg`, so gdk-pixbuf/glycin's format sniffing didn't
  recognise it ("Couldn't recognize the image file format"). PNG sizes worked.

### Fix

- `Look::is_blank`; while paused, a blank look shows settled (`canvas_texts`,
  which also drives hit-testing, so the text can be grabbed there).
- Moved the comment inside the `<svg>` element; reinstalled the user icon and
  refreshed its icon cache.

### Verification

- `text::tests::intros_start_blank_and_settle`; headless sway: deselected text
  at 0:00 stays visible.
- GTK3 `IconTheme.lookup_icon("halo-clipper", 32)` loads the SVG (failed before).

---

## 2026-11-15 — Linux: file drops did nothing on Wayland; Shift+Enter finished text

### Symptom

- On niri, dragging a video from a file manager onto Media or the timeline
  did nothing (it worked on Windows). Window focus didn't matter.
- In the inline text editor, Shift+Enter finished editing instead of adding
  a line.
- Dragging a clip or text bar between layers overlapped the lanes; text bars
  hovered half a row off, and lanes didn't make room.

### Root cause

- winit 0.30 implements `HoveredFile`/`DroppedFile` only for X11; its Wayland
  backend never emits them. A native Wayland window never sees file drops.
- `InputState::consume_key(Modifiers::NONE, Enter)` uses `matches_logically`,
  which ignores an unrequested Shift, so Shift+Enter was consumed as "finish"
  before the text field could insert the newline.
- Lane decisions used the closed layout while the lanes were drawn shifted;
  text lanes had their own rules and drew the "new lane" ghost straddling
  two rows.

### Fix

- `wayland_drop.rs`: a `wl_data_device` on winit's display (own event queue,
  polled on a thread, stopped in `on_exit`), `text/uri-list` parsed to paths.
  Verified in a headless sway session with a GTK4 drag source and a virtual
  pointer: hover highlight, Media import, and a timeline drop at the pointer.
- Inline editor: Enter finishes only without Shift.
- `editor::resolve_lane` shared by clip, media and text drags, reading the
  drawn layout (gap hysteresis); `lane_drag_tests` cover it.

---

## 2026-11-15 — Advanced: echoing / clipping audio while playing and editing

### Symptom

- Playing, pausing or moving clips in Advanced sometimes doubled the audio
  for a moment (echo), and a clip with two audio streams could distort.
- Once, after editing in Simple Clip and switching to Advanced, the audio
  sounded clipped, as if both editors were playing.

### Root cause

- Every audio stream had its own mpv decoder. Two streams of the same file
  drifted apart independently, which is heard as an echo.
- The decoders' outputs were summed by the sound server with no limiter,
  while the export runs `amix` + `alimiter`; loud game audio plus mic clipped
  only in preview.
- After a seek or resume, a decoder that came back late was only corrected by
  the periodic drift check (up to ~750 ms of overlap).
- Splitting a clip reloaded the same file at the cut, which briefly overlapped
  the old and new decoders.
- Entering Advanced paused but did not unload the Simple Clip player, so
  nothing guaranteed it stayed silent.

### Fix

- `live.rs`: group streams by file and timing; one decoder per group with a
  lavfi-complex `volume`/`amix`/`alimiter` graph matching the export (unit
  test pins the graph string). Lone streams fold their gain into mpv's cubic
  volume.
- An epoch counter forces immediate realignment after seek/pause/play.
  Same-file clip changes seek instead of reloading. Standby decoders are
  parked on the next cut and swapped in.
- `set_mode` calls `Player::stop()` when entering Advanced.
- Verified in the Xvfb rig with a two-stream test file: steady drift −9 ms
  video / +13 ms audio, and −3 / −25 ms across a cut.

---

## 2026-11-13 — Windows: app did nothing when launched; export/UI gaps on Windows

Found by installing the CI-built `Halo-Clipper-Setup.exe` (0.10.4) on a clean
Windows 10 22H2 VM (`/satassd/winiso/clipper-test.qcow2`, an overlay over
`win10.qcow2`).

### Symptom

- Finish → "Open Halo Clipper", the desktop shortcut, and running the exe
  all did nothing: no window, no message, process gone in ~2 s.
- With the window working: typing an export name without ".mp4" failed
  with ffmpeg "Unable to choose an output format".
- "Open Folder" after an export did nothing.
- On a 1024x768 / 1366x768 screen the 1280x800 window and the Export
  Options dialog ran off the bottom; Begin Export was unreachable.

### Root cause

- The log said `egui_glow requires opengl 2.0+`: the VM's Basic Display
  Adapter only has GDI OpenGL 1.1. `run_native` returned Err, `main`
  returned it, and a `windows_subsystem = "windows"` exe has no console,
  so the user saw nothing. Same for real users without a vendor GPU
  driver or on Remote Desktop.
- `rfd` returns exactly what was typed; the Windows dialog filter was "All
  Files", so nothing appended an extension.
- Open Folder spawned `xdg-open` unconditionally.
- The export modal used a fixed height with no scroll area.
- CI only runs `--self-check` on Windows, which never creates a window, so
  none of this was covered.

### Fix

- `platform::show_startup_error` shows a MessageBox (and logs) when
  `run_native` fails, with an OpenGL/driver hint when relevant.
- `export::ensure_extension` appends the suggested extension when the
  chosen path has none; the dialog also gets a "<EXT> video" filter.
- `platform::reveal_in_file_manager`: `explorer.exe /select,"<file>"` on
  Windows, `xdg-open <dir>` elsewhere.
- Export modal height is capped to the window and its body is a
  `ScrollArea`; `fit_window_to_monitor` maximizes on the first frame if the
  window doesn't fit the monitor.

### Verification

On the VM: no-GL launch shows the error box; with Mesa llvmpipe
(`opengl32.dll` + `libgallium_wgl.dll` next to the exe and
`GALLIUM_DRIVER=llvmpipe` — without that env var Mesa picks its D3D12
backend, which dies with exit 0x80070057 in a VM without D3D12) the app
opens maximized, plays, exports via Discord and Auto, a typed
"typed_name" saves as typed_name.mp4, and Open Folder selects it in
Explorer. Unit test `typed_name_without_extension_gets_suggested_one`.

---

## 2026-11-13 — Shortcuts stopped after clicking Play or Split

### Symptom

After clicking Play (or Split) with the mouse, pressing S or Space did
nothing until the user clicked an empty part of the window.

### Root cause

egui buttons take keyboard focus when clicked, and a focused button claims
Space/Enter/arrow keys. Split also kept the original (left) clip selected,
so the next S press looked for a selected clip under the playhead and found
none.

### Fix

Painted controls use a non-focusable click sense (`widgets::CLICK`), and
`release_mouse_focus` drops focus left on non-text widgets by a mouse press
at the end of each frame. Split now selects the right-hand pieces.

---

## 2026-11-13 — Windows light mode turned stock widgets light

### Symptom

Under Windows (seen in Wine) labels, the Import button and separators
rendered in egui's light style on the dark panels: near-black "Media" title,
white buttons.

### Root cause

egui 0.29 follows the OS theme by default. `set_visuals` only styled the
active theme, so when the OS reported light mode egui switched to its
default light style for every stock widget.

### Fix

`theme::apply` pins `Theme::Dark` and sets the dark visuals/style
explicitly with `set_visuals_of` / `set_style_of`.

---

## 2026-11-13 — Duplicate "Halo Clipper" launcher entry with a gear icon

### Symptom

The app menu listed Halo Clipper twice, one entry with a generic icon.

### Root cause

Testing the Windows installer under Wine let winemenubuilder mirror the
Start-menu shortcut into ~/.local/share/applications/wine/. Separately, the
long-running launcher daemon had cached a failed icon lookup.

### Fix

Removed the Wine-generated entries, refreshed the icon cache and restarted
the launcher daemon. winemenubuilder is disabled in the build prefix
(`HKCU\Software\Wine\DllOverrides`, `winemenubuilder.exe` = "").

---

## 2026-11-13 — Advanced: dragged clip stayed visible in its old lane

### Symptom

Dragging a clip (or a V+A compound) to another track drew the drop ghost
at the target while the original bar kept rendering at its old position until
release, so the clip looked duplicated rather than moved.

### Root cause

The lane loop painted every clip unconditionally; the drag payload only added
a ghost on top.

### Fix

`show_editor_timeline` skips the clip whose id matches an `EditorDrag::Clip`
payload once `placement` resolves a drop position, and the ghost is painted
with the full clip renderer (thumbnail, label, audio strip). Seam markers
ignore the moving clip, so a split partner doesn't show a cut against a gap.

### Verification

Headless Xvfb rig: split a clip, dragged the right half to a new lane, and
captured mid-drag. The old lane was empty; only the ghost was drawn.

---

## 2026-11-13 — Advanced timeline panel shrank 8 px per frame

### Symptom

While building the pinned ruler, the bottom panel shrank on every frame
until the floor height, ignoring the row-count default.

### Root cause

egui's resizable `TopBottomPanel` stores the height its content actually
used. The lane `ScrollArea` budget subtracted two item spacings while only one
followed it, so content came up 8 px short each frame.

### Fix

Budget exactly one spacing, and end the timeline with
`ui.expand_to_include_rect(ui.max_rect())` so a short frame can never
ratchet the panel down.

### Verification

Rig: dropped a second clip; panel grew to the 2-row default and stayed put.

---

## 2026-08-27 — Edit panel: audio gain applied to the whole track, not the clip

### Symptom

Pull the Gain slider down on one loud segment and *every* segment on
that audio track got quieter — in the preview and in the export. There
was no way to duck a single moment (say, a spot where your voice spikes)
without ducking the entire clip. Speed, sitting right below it in the
same panel, was correctly per-clip, which made the gain behavior read as
a bug rather than a design choice. It was.

### Root cause

`Clip` already carried a per-clip `gain` field, `export.rs` already
emitted `volume=` per clip inside the concat, and `split_clip` already
copied gain to both halves. The Edit panel was the only piece that never
got the message: its snapshot collected `audio_track_ids` and the slider
wrote `Track::gain`, so `Clip::gain` was dead weight everywhere except
the export filter graph, which faithfully applied a value nothing could
change. The preview mix (`build_audio_chain`) read track gain too.

### Fix

`src/app.rs`:

1. The Edit panel snapshot now collects `audio_clip_ids` — the selected
   clip itself for an audio clip, or the audio partners in that clip's
   link group for a video clip — and the slider writes `Clip::gain` on
   each. Track gain is left alone (still applied after the concat, still
   available for a future mixer).
2. `build_audio_chain` multiplies each track's gain by the gain of the
   clip currently under the playhead, so the preview follows the segment
   being played. mpv's volume filter is a single scalar, so this is the
   same edge-triggered trick `sync_clip_speed` already used for speed —
   the chain string changes at a clip boundary and `sync_audio_mix`
   pushes it.
3. Added Mute / −6 dB / 1× / +3.5 dB preset chips next to the slider,
   matching the speed row.

### Note

Gain is per *clip*, so ducking part of a take still starts with a split
(**S**) — the panel now says so.

---

## 2026-07-16 — Advanced export: A/V desync after any timeline gap

### Symptom

In Advanced mode, any project with a gap on the timeline (split + delete
a middle piece, drag clips apart, delete the first clip) exported with
video and audio out of sync from the gap onward. The preview looked
right; the exported file drifted by exactly the gap length.

### Root cause

`run_multitrack` built the two chains with different timeline models.
The video chain concatenated the trimmed segments back-to-back, which
*squashes* gaps out of the output. The audio chain inserted `anullsrc`
silence for every gap, which *keeps* them. Video came out shorter than
audio, and every clip after the first gap played against the wrong
sound. (A leading gap or trailing gap also desynced the tail because the
audio's final padding used the sum of clip durations rather than the
timeline extent.)

### Fix

`src/export.rs`:

1. Video gaps (leading, between clips, and trailing up to the shared
   timeline end) are synthesized as black `color=` segments and fed into
   the concat in cut order — matching both the preview (which paints
   black in gaps) and the audio chain's silence. On the VAAPI path the
   gap source is bridged with `format=nv12,hwupload` so concat sees one
   surface type.
2. New `timeline_end_ms()` — the rightmost cut position across video
   clips and emitting audio tracks — is now the padding target for both
   chains, so their durations always match.
3. `total_output_ms()` (progress-bar total) now uses the real output
   duration: gaps kept, per-clip speed applied (a 2× clip renders half
   as long). Discord's bitrate budget uses the same math, so its size
   targeting is no longer wrong for sped-up or gapped cuts.

### Verification

New end-to-end tests in `export::tests` run the real pipeline against a
generated source: `e2e_gap_exports_black_and_keeps_av_sync` asserts both
streams come out at the full timeline length and `blackdetect` finds the
black interval at the gap position; `e2e_speed_clip_shortens_both_streams`
asserts a 2× clip halves both streams and the progress total;
`e2e_vaapi_gap_graph_when_hardware_present` runs the same graph through
the full VAAPI GPU path (verified locally on the 7800 XT).

---

## 2026-07-16 — Advanced export fails outright on videos with no audio stream

### Symptom

Opening a soundless video (screen capture without mic, some phone
clips), switching to Advanced, and exporting failed with an ffmpeg
"matches no streams" error.

### Root cause

`ensure_tracks_initialized` guarantees at least one audio lane so the
data model keeps a consistent shape, giving it `source_audio_index = 0`
even when `audio_stream_count == 0`. The export plan then emitted
`[0:a:0]atrim=...` against a stream that doesn't exist, which aborts the
whole ffmpeg run. The preview had the same latent problem via mpv's
`lavfi-complex` (`[aid1]` with no audio track).

### Fix

- `start_export` drops audio tracks whose `source_audio_index` isn't
  backed by a real source stream; if none remain the export gets `-an`.
- `build_audio_chain` (preview) returns None for soundless sources and
  skips tracks pointing at nonexistent streams.

Verified by `e2e_silent_source_exports_without_audio`.

---

## 2026-07-16 — Burned-in captions render at the wrong size on scaled exports

### Symptom

A caption positioned/sized against the preview exported noticeably
larger than shown whenever the output resolution was below the source
(e.g. 4K source → 1080p export), and smaller when upscaling.

### Root cause

`drawtext` runs *after* the `scale` step, so its `fontsize` is in output
pixels — but the app passed the overlay's `font_size_px`, which is in
source pixels (that's what the preview scales against).

### Fix

`build_drawtext` in `src/export.rs` scales every pixel-denominated value
(font size, outline width, shadow offset) by `output_height /
source_height`. Pinned by `drawtext_scales_pixel_values_to_output_height`.

---

## 2026-07-16 — Dead thumbnail pipeline burned an ffmpeg spawn on every seek

### Symptom

No visible symptom — that's the problem. Every playhead move while
paused spawned an ffmpeg process to extract a 1280px still, decoded it,
and uploaded it as an egui texture… which nothing ever painted. The
embedded mpv preview replaced the still-frame preview long ago, but the
worker was never unplugged.

### Fix

Removed `src/thumb.rs`, the `ThumbWorker` field, and the per-frame
request/drain calls. Scrubbing no longer forks ffmpeg processes at all.

---

## 2026-07-16 — "Open With" from a file manager opened an empty app

### Symptom

The .desktop entry advertises video MIME types and passes `%F`, but
choosing Halo Clipper in a file manager's "Open With" menu launched the
app without loading the file.

### Root cause

`main()` never read `argv`.

### Fix

`main.rs` picks up the first CLI argument and routes it through the new
`ClipperApp::open_path()` (the same path the file dialog uses).

---

## 2026-07-16 — Startup probed the GPU and ffmpeg encoders twice

`ClipperApp::new` ran `detect_hw_encoders()` (an ffmpeg subprocess) and
`detect_gpu()` twice each — once for the stored fields, once inside the
Custom-encode defaults block. Now probed once and shared.

---

## 2026-06-27 — Advanced export: long "warming up" stall before encoding starts

### Symptom

In Advanced (MultiTrack) mode, exporting a clip taken from late in a long
source sits on "Initializing encoder… / warming up…" with progress pinned
at `00:00.000` for a long time before it starts. A real case: a 28s clip
sourced from `14:01.950` of a 15-minute 1440p60 replay warmed up for ~46s.
The further into the source the clip starts, the longer the stall; clips
near the start of a file barely stall at all.

### Root cause

`run_multitrack` (`src/export.rs`) trimmed entirely inside the filter graph
on **absolute** source timestamps (`[0:v]trim=start=841.95:...`) and passed
**no `-ss` before `-i`**. So ffmpeg decoded the source from `t=0` and fed
every frame through `trim`, which discarded everything before the in-point.
For a clip at 14:01 that's ~14 minutes (~50k frames at 1440p60) of pure
decode-and-discard — on the GPU via the VAAPI path, but still wall-clock
time — before a single output frame reached the encoder and `-progress`
could report anything. The Simple path was unaffected: it already fast-seeks
with `-ss` before `-i` (`run_simple`).

### Fix

All in `src/export.rs`:

1. New pure helper `earliest_src_start_ms(video_clips, audio_tracks)` —
   the smallest `src_start_ms` across every clip that actually enters the
   graph (all video clips + audio clips of non-muted, non-empty tracks).
2. `run_multitrack` computes `seek_ms` from it, emits `-ss {seek_ms}`
   before `-i`, and rebases every `trim`/`atrim` start/end by subtracting
   `seek_ms`. Input `-ss` accurate-seeks to the keyframe before the point,
   decode-discards to the exact frame, and rebases output timestamps to 0
   — so the rebased trims line up exactly. `anullsrc` silence durations are
   on the output timeline, so they're untouched. Muted/empty tracks are
   excluded so the seek never reaches back for frames nothing references.

Helper is `≤` every emitted start, so rebased trim values stay non-negative.

### Verification

- `cargo build --release` + `cargo test` clean (50 pass, incl. 4 new
  `earliest_src_start_ms` tests); `cargo clippy --release` warning-free.
- Frame-accuracy: replicated the generated filtergraph old (absolute trim,
  no seek) vs new (`-ss` + rebased trim) on a 20s source, decoding a 3s
  mid-GOP range near the end to deterministic rawvideo. Outputs are
  **byte-identical** (same md5, 90 frames) — the seek selects the exact
  same frames.
- Warm-up: same comparison on the VAAPI path, 5-min 720p30 source, last 5s
  → old **4.77s** vs new **0.32s** wall (~15×), both outputs valid 5.0s
  video+audio. Effect scales with how far the in-point sits into the source.

---

## 2026-05-23 — Advanced mode: preview goes black, Play does nothing after split + delete

### Symptom

In Advanced (MultiTrack) mode, after splitting a clip and deleting one of
the halves, the preview goes black-or-frozen and clicking Play does
nothing. Export of the same project still produces a correct file.

### Root cause

The playhead can land in a *gap* on V1 — i.e. a cut position with no clip
covering it. The classic trigger:

1. Playhead at `30`.
2. Split V1 clip `[0..60]` at `30` → `[0..30]` and `[30..60]`.
3. Delete the right half `[30..60]`.
4. Playhead is now `30`, but `[0..30]`'s `contains_cut` is exclusive of
   the end (`t < cut_end`), so no V1 clip covers `30`.

From here, three pieces of preview/playback code all fall over:

- **`tick_multitrack_playback`**: the "no clip at playhead" branch called
  `set_paused(true)` and snapped the playhead to `0` every frame mpv was
  playing. So pressing Play unpaused mpv for one frame, the next tick saw
  the gap, paused again, snapped to `0` — and from the user's POV "Play
  does nothing."
- **`toggle_play`** only special-cased "playhead at end of canvas → wrap
  to start." It did nothing for a gap in the middle, so it couldn't break
  the pause-loop above.
- **`playhead_to_src`** returns `None` in a gap, so the seek dispatch in
  `update()` issues no seek. mpv's FBO keeps whatever it last rendered.
  If the window/preview had been resized recently, the FBO is cleared to
  black → blank preview.

Export is unaffected because the export pipeline already treats V1 gaps
as black silence — it doesn't go through any of this preview code.

### Fix

All in `src/app.rs`. Three small changes:

1. **`tick_multitrack_playback`** — when the playhead is in a gap during
   playback, skip *forward* to the next clip's `cut_start_ms` and seek
   mpv to its `src_start_ms`. Only pause (cleanly, at `content_end_ms`)
   when nothing follows. No more reset-to-0 on every gap frame.

2. **`toggle_play`** (MultiTrack branch) — before unpausing, if the
   playhead is in a gap, pre-snap forward to the next clip's
   `cut_start_ms` (or wrap to the first clip if nothing's after).
   Guarantees Play lands on real content instead of fighting the tick
   handler.

3. **`show_preview`** — when the playhead is in a V1 gap, paint an
   explicit black rect instead of running the mpv paint callback. The
   preview now reads "black during gaps", which both matches what the
   export produces and makes the gap state visually obvious instead of
   showing a stale frame.

### Verification

- `cargo build --release` clean.
- Open a video → Advanced → Split, Delete one half → Play now skips
  forward to the next clip and plays normally.
- Preview shows black (not frozen) while the playhead sits in a gap.
- Export pipeline is untouched (no behavioural change there).

## 2026-11-15 — Discord export lands over the 20 MB limit on some machines

### Symptom

A friend's HaloOS PC (RX 9600 XT) produced Discord-mode exports of
~20.8–22 MB on the 20 MB tier, so uploads failed.

### Root cause

1. **Zero headroom.** The planner spent 100% of the target on bitrate
   (`target_bytes_from_mb` = MiB, 20 MB → 20,971,520 B budget). Encoders
   never hit a bitrate target exactly; measured on a 1440p58 Overwatch
   clip, 60 s @ the old 20 MB budget: av1_vaapi 99.5%, h264_vaapi
   99.8%, **libx264 100.7% (over)** on the 7800 XT (VCN 4). Another GPU
   generation / Mesa rate control only needs to run a few % hotter.
2. **No verification.** Nothing checked the finished file, and the UI
   even promised "±10% in practice" around a target equal to the cap.
3. MiB vs MB: "20 MB" was read as the *larger* 20 MiB.

### Fix

- `DiscordNitro::target_bytes_from_mb` is now the hard cap in decimal
  bytes (20 MB → 20,000,000 — the smaller reading fits either way).
- `budget_bytes` = 95% of the cap; all bitrate math aims at that.
  Tiers are the real caps now (Nitro 500, not 475).
- `export::spawn_capped`: after each Discord encode the file size is
  checked; if over the cap, the video bitrate is scaled down by the
  measured overshoot (`refit_video_kbps`) and re-encoded, up to 2 more
  passes. If it still can't fit, the export fails with a clear message
  instead of reporting Done.

### Verification

- Same 60 s clip at the new budget: av1_vaapi 18.91 MB (94.5% of cap),
  libx264 19.14 MB (95.7%).
- `e2e_size_cap_reencodes_an_oversized_export_under_the_cap` forces a
  ~2× overshoot (1.16 MB first pass vs a 600 KB cap) and asserts the
  final file is under the cap. 175 tests pass.

## 2026-11-15 — Hardware encoder failures had no CPU fallback

### Symptom (latent)

Discord/Custom exports on a listed-but-broken hardware encoder failed
outright instead of finishing on the CPU.

### Root cause

- Only hardware **AV1** encoders were test-encoded at startup
  (`verify_av1_encoders`). `h264_vaapi`/`h264_nvenc`/`h264_qsv` were
  trusted because `ffmpeg -encoders` lists them — but it lists whatever
  ffmpeg was built with (e.g. Mesa without H.264 encode, no NVIDIA driver).
- Nothing retried when a hardware encode failed on real input.

### Fix

- `verify_hw_encoders` test-encodes **every** hardware encoder, in
  parallel (~60 ms total here, not ~60 ms × N).
- `VideoCodec::cpu_fallback` (AV1 → SVT-AV1 if present else x264,
  HEVC → x265, H.264 → x264) and `export::Guards` /
  `spawn_guarded`: a failed hardware encode reruns once on the CPU
  encoder; the Done screen says "re-encode on CPU (GPU encoder failed)".

### Verification

- `e2e_failed_hardware_encode_falls_back_to_cpu`: h264_nvenc on a
  machine with no NVIDIA GPU → export finishes as H.264 via x264.
- 177 tests pass, clippy clean.
