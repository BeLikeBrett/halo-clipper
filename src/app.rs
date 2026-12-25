// Top-level UI + app state.
//
// Each frame we (1) poll the proxy transcode + player state, (2) consume
// keyboard shortcuts, (3) render top/bottom/central panels, and (4) draw
// the export modal on top if an export is in progress or just finished.
//
// Long-running work (proxy generation, ffmpeg export) lives on background
// threads. The UI never blocks on subprocess output.

#[path = "canvas.rs"]
mod canvas;
#[path = "clipboard.rs"]
mod clipboard;
#[path = "editor.rs"]
mod editor;
#[path = "gaps.rs"]
mod gaps;
#[path = "grouping.rs"]
mod grouping;
#[path = "layers.rs"]
mod layers;
#[path = "live.rs"]
mod live;
#[path = "projectfile.rs"]
mod projectfile;
#[path = "simple.rs"]
mod simple;
#[path = "support.rs"]
mod support;
#[path = "textui.rs"]
mod textui;
#[path = "thumbnails.rs"]
mod thumbnails;

use crate::encode::{
    self, AudioCodec, EncodeQuality, EncodeSettings, GpuVendor, ResolutionPreset, VideoCodec,
};
use crate::export::{self, EncodeMode, ExportHandle, ExportPhase, ExportPlan};
use crate::media::{self, MediaInfo};
use crate::player::Player;
use crate::proxy;
use crate::settings::{PanelLayout, ProxyQuality, Settings};
use crate::text::{TextId, TextItem};
use crate::theme;
use crate::timeline::{self, TimelineState};
use crate::track::{self, Clip, ClipId, IdGen, LinkId, MediaAsset, Track, TrackId, TrackKind};
use crate::video_fbo::{self, VideoFbo};

use egui::{Align2, Color32, Frame, Margin, RichText, Rounding, Stroke};
use glow::HasContext;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EditMode {
    /// Single In/Out range; instant export.
    SimpleClip,
    /// Multi-track timeline (V + A lanes, linked by default, detachable).
    MultiTrack,
}

struct Project {
    source: PathBuf,
    /// Scrub proxy file path (in the OS cache dir). When Some, mpv loads
    /// this instead of `source` for the preview, so scrubbing snaps to
    /// the proxy's short GOPs rather than the source's long ones. The
    /// EXPORT pipeline always uses `source` — proxy is preview-only and
    /// has zero impact on output quality.
    proxy: Option<PathBuf>,
    media: MediaInfo,
    /// In `SimpleClip` mode: source-time. In `MultiTrack`: cut-time.
    playhead_ms: i64,
    // SimpleClip state
    simple: simple::Workspace,
    in_ms: Option<i64>,
    out_ms: Option<i64>,
    /// Simple Clip's V1 mute toggle. Skips the audio stream in the
    /// preview filter graph + adds `-an` on export.
    simple_audio_muted: bool,
    // MultiTrack state
    assets: Vec<MediaAsset>,
    canvas: crate::framing::CanvasSettings,
    groups: HashMap<LinkId, grouping::MediaGroup>,
    tracks: Vec<Track>,
    clips: Vec<Clip>,
    selected_clips: HashSet<ClipId>,
    /// Text layers (titles, captions), canvas-positioned and timed
    /// independently of the clips. Painted above all video.
    texts: Vec<TextItem>,
    /// The text layer being edited; mutually exclusive with clip selection.
    selected_text: Option<TextId>,
    id_gen: IdGen,
    mode: EditMode,
}

impl Project {
    /// Create V1 + one audio track per source audio stream (A1, A2, …).
    /// All linked by a single LinkId so edits propagate together until
    /// the user explicitly Detaches. No-op if tracks already exist.
    #[cfg(test)]
    fn ensure_tracks_initialized(&mut self) {
        if !self.tracks.is_empty() {
            return;
        }
        let v_id = self.id_gen.next_track();
        let link = self.id_gen.next_link();
        self.tracks.push(Track {
            id: v_id,
            kind: TrackKind::Video,
            name: "V1".into(),
            muted: false,
            gain: 1.0,
            source_audio_index: None,
            source: None,
        });
        self.clips.push(Clip {
            id: self.id_gen.next_clip(),
            track_id: v_id,
            cut_start_ms: 0,
            src_start_ms: 0,
            src_end_ms: self.media.duration_ms,
            link: Some(link),
            gain: 1.0,
            speed: 1.0,
            transform: track::Transform::default(),
            animation: Default::default(),
            asset_id: None,
            audio_stream: None,
        });
        // One audio track per source audio stream. Guarantee at least
        // one so the data model has consistent shape even for silent
        // sources (export will just emit silence on the lone track).
        let audio_count = self.media.audio_stream_count.max(1);
        for i in 0..audio_count {
            let a_id = self.id_gen.next_track();
            self.tracks.push(Track {
                id: a_id,
                kind: TrackKind::Audio,
                name: format!("A{}", i + 1),
                muted: false,
                gain: 1.0,
                source_audio_index: Some(i),
                source: None,
            });
            self.clips.push(Clip {
                id: self.id_gen.next_clip(),
                track_id: a_id,
                cut_start_ms: 0,
                src_start_ms: 0,
                src_end_ms: self.media.duration_ms,
                link: Some(link),
                gain: 1.0,
                speed: 1.0,
                transform: track::Transform::default(),
                animation: Default::default(),
                asset_id: None,
                audio_stream: None,
            });
        }
    }

    fn needs_composition(&self) -> bool {
        if self.media.audio_stream_count > 1 || self.clips.iter().any(|c| c.link.is_none()) {
            return true;
        }
        if self
            .tracks
            .iter()
            .any(|t| t.kind == TrackKind::Video && t.muted)
        {
            return true;
        }
        self.tracks.iter().any(|t| t.source.is_some())
            || self
                .tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Video)
                .count()
                > 1
            || self.tracks.len() > self.media.audio_stream_count.max(1) + 1
            || self
                .clips
                .iter()
                .any(|c| c.transform != track::Transform::default() || c.animation.active())
    }

    fn composition(&self, preview: bool) -> crate::composition::Composition {
        let mut segments = Vec::new();
        // Top lane is painted last. All audio streams remain independent.
        // A disabled (muted) track is hidden from the preview only — the
        // export still includes it. So we drop muted tracks when building
        // the preview composition, but keep them for export (preview=false).
        for (depth, t) in self
            .tracks
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, t)| !(preview && t.muted))
        {
            for c in self.clips.iter().filter(|c| c.track_id == t.id) {
                let (source, info) = self.clip_source(c);
                let audio_index = c.audio_stream.or(t.source_audio_index).unwrap_or(0);
                if t.kind == TrackKind::Audio && audio_index >= info.audio_stream_count {
                    continue;
                }
                segments.push(crate::composition::Segment {
                    source: if preview
                        && c.asset_id.is_none()
                        && t.source.is_none()
                        && t.kind == TrackKind::Video
                    {
                        self.proxy.clone().unwrap_or_else(|| source.to_path_buf())
                    } else {
                        source.to_path_buf()
                    },
                    audio_index: (t.kind == TrackKind::Audio).then_some(audio_index),
                    start_ms: c.cut_start_ms,
                    end_ms: c.cut_end_ms(),
                    src_start_ms: c.src_start_ms,
                    src_end_ms: c.src_end_ms,
                    speed: c.speed,
                    gain: c.gain * t.gain,
                    transform: c.transform,
                    animation: c.animation,
                    depth,
                    still: info.still,
                });
            }
        }
        let depth: HashMap<TrackId, usize> = self
            .tracks
            .iter()
            .enumerate()
            .map(|(i, t)| (t.id, i))
            .collect();
        // Disabled tracks hide their text in the preview only; the export
        // keeps them (see the segment filter above).
        let muted: HashSet<TrackId> = if preview {
            self.tracks
                .iter()
                .filter(|t| t.muted)
                .map(|t| t.id)
                .collect()
        } else {
            HashSet::new()
        };
        crate::composition::Composition {
            width: self.canvas_media().width,
            height: self.canvas_media().height,
            fps: self.canvas_media().fps,
            duration_ms: self.content_end_ms(),
            background: self.canvas.background,
            segments,
            texts: self
                .texts
                .iter()
                .filter(|t| !muted.contains(&t.track))
                .cloned()
                .collect(),
            text_depth: self
                .texts
                .iter()
                .map(|t| (t.id, depth.get(&t.track).copied().unwrap_or(0)))
                .collect(),
        }
    }

    /// True when `lane` has no text overlapping `[start, end)` other than
    /// `except`.
    fn text_lane_free(&self, lane: TrackId, start: i64, end: i64, except: Option<TextId>) -> bool {
        !self.texts.iter().any(|t| {
            t.track == lane && Some(t.id) != except && start < t.end_ms && end > t.start_ms
        })
    }

    /// The text lane for a new layer over `[start, end)`: `preferred` when
    /// it is a text lane with room, else the top lane when that is a text
    /// lane with room, else a new text lane on top of everything.
    fn text_lane_for(&mut self, start: i64, end: i64, preferred: Option<TrackId>) -> TrackId {
        let is_text = |p: &Self, id: TrackId| {
            p.tracks
                .iter()
                .any(|t| t.id == id && t.kind == TrackKind::Text)
        };
        let candidates = preferred
            .into_iter()
            .chain(self.tracks.first().map(|t| t.id));
        for lane in candidates {
            if is_text(self, lane) && self.text_lane_free(lane, start, end, None) {
                return lane;
            }
        }
        let index = preferred
            .and_then(|id| self.tracks.iter().position(|t| t.id == id))
            .unwrap_or(0);
        self.new_track(TrackKind::Text, index)
    }

    /// Adds an empty text layer at the playhead and selects it. It goes on
    /// `lane` when that has room, otherwise on top of everything.
    fn add_text(&mut self, lane: Option<TrackId>) -> TextId {
        let id = self.id_gen.next_text();
        let start = self.playhead_ms.max(0);
        // Long enough to grab, but never past the end of the clips on its
        // own (that would add blank seconds to the export); never shorter
        // than MIN_NEW_TEXT_MS either. Past all clips it gets the full length.
        let clips_end = track::project_cut_duration(&self.clips);
        let end = if clips_end > start {
            (start + NEW_TEXT_MS).min(clips_end.max(start + MIN_NEW_TEXT_MS))
        } else {
            start + NEW_TEXT_MS
        };
        let track = self.text_lane_for(start, end, lane);
        let mut item = TextItem::new(id, track, start, end);
        // Inherit the look of the previous layer so a run of captions
        // stays consistent without re-styling each one.
        if let Some(last) = self.texts.last() {
            item.style = last.style;
            item.size = last.size;
            item.x = last.x;
            item.y = last.y;
            item.intro = last.intro;
            item.outro = last.outro;
            item.intro_ms = last.intro_ms;
            item.outro_ms = last.outro_ms;
        }
        self.texts.push(item);
        self.select_text(Some(id));
        id
    }

    fn select_text(&mut self, id: Option<TextId>) {
        self.selected_text = id;
        if id.is_some() {
            self.selected_clips.clear();
        }
    }

    fn text(&self, id: TextId) -> Option<&TextItem> {
        self.texts.iter().find(|t| t.id == id)
    }

    fn text_mut(&mut self, id: TextId) -> Option<&mut TextItem> {
        self.texts.iter_mut().find(|t| t.id == id)
    }

    /// Splits text layer `id` at the playhead into two layers with the
    /// same content; the right half becomes the selection. False when the
    /// playhead isn't strictly inside the layer.
    fn split_text(&mut self, id: TextId) -> bool {
        let at = self.playhead_ms;
        let Some(index) = self.texts.iter().position(|t| t.id == id) else {
            return false;
        };
        let item = &self.texts[index];
        if at - item.start_ms < crate::text::MIN_DURATION_MS
            || item.end_ms - at < crate::text::MIN_DURATION_MS
        {
            return false;
        }
        let mut right = item.clone();
        right.id = self.id_gen.next_text();
        right.start_ms = at;
        self.texts[index].end_ms = at;
        let right_id = right.id;
        self.texts.insert(index + 1, right);
        self.select_text(Some(right_id));
        true
    }

    fn split_segments(&mut self, target_ids: &[ClipId], cut_ms: i64) -> Vec<ClipId> {
        let before = self.clips.clone();
        let new_ids = track::split_clips(&mut self.clips, target_ids, cut_ms, &self.id_gen);
        self.remember_split_groups(&before, &new_ids, target_ids, cut_ms);
        new_ids
    }

    /// Stable canvas length for the Advanced timeline. Never shrinks
    /// below the original source duration — so deleting / left-dragging
    /// clips leaves empty space at the right edge instead of collapsing
    /// the rail (which would yank the visual reference out from under
    /// the editor). Grows past source duration only if a clip extends
    /// further (which the current UI doesn't permit, but kept for
    /// defense-in-depth).
    fn canvas_length_ms(&self) -> i64 {
        if self.mode == EditMode::MultiTrack {
            (self.content_end_ms() + 2000).max(10000)
        } else {
            self.media.duration_ms
        }
    }

    /// True end of the cut — the rightmost clip-end position. Used as
    /// the playhead-readout total so the "where will this clip end"
    /// number tracks edits in real time, even though the canvas itself
    /// (above) stays put.
    fn content_end_ms(&self) -> i64 {
        let texts = self.texts.iter().map(|t| t.end_ms).max().unwrap_or(0);
        track::project_cut_duration(&self.clips).max(texts)
    }

    fn first_video_track(&self) -> Option<TrackId> {
        self.tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .map(|t| t.id)
    }
}

/// Snapshot of editable project state for undo/redo. Playhead and mode
/// are intentionally excluded — they're navigation/view state, not edits.
#[derive(Clone)]
struct UndoSnapshot {
    simple_only: bool,
    source: PathBuf,
    media: MediaInfo,
    proxy: Option<PathBuf>,
    in_ms: Option<i64>,
    out_ms: Option<i64>,
    simple_audio_muted: bool,
    assets: Vec<MediaAsset>,
    canvas: crate::framing::CanvasSettings,
    groups: HashMap<LinkId, grouping::MediaGroup>,
    tracks: Vec<Track>,
    clips: Vec<Clip>,
    selected_clips: HashSet<ClipId>,
    texts: Vec<TextItem>,
    selected_text: Option<TextId>,
}

impl UndoSnapshot {
    fn capture(p: &Project) -> Self {
        Self {
            simple_only: p.mode == EditMode::SimpleClip,
            source: p.source.clone(),
            media: p.media.clone(),
            proxy: p.proxy.clone(),
            in_ms: p.in_ms,
            out_ms: p.out_ms,
            simple_audio_muted: p.simple_audio_muted,
            assets: if p.mode == EditMode::SimpleClip {
                Default::default()
            } else {
                p.assets.clone()
            },
            canvas: p.canvas,
            groups: if p.mode == EditMode::SimpleClip {
                Default::default()
            } else {
                p.groups.clone()
            },
            tracks: if p.mode == EditMode::SimpleClip {
                Default::default()
            } else {
                p.tracks.clone()
            },
            clips: if p.mode == EditMode::SimpleClip {
                Default::default()
            } else {
                p.clips.clone()
            },
            selected_clips: if p.mode == EditMode::SimpleClip {
                Default::default()
            } else {
                p.selected_clips.clone()
            },
            texts: if p.mode == EditMode::SimpleClip {
                Default::default()
            } else {
                p.texts.clone()
            },
            selected_text: p.selected_text,
        }
    }

    fn apply(self, p: &mut Project) {
        if self.simple_only {
            p.in_ms = self.in_ms;
            p.out_ms = self.out_ms;
            p.simple_audio_muted = self.simple_audio_muted;
            p.remember_simple();
            return;
        }
        p.source = self.source;
        p.media = self.media;
        p.proxy = self.proxy;
        p.in_ms = self.in_ms;
        p.out_ms = self.out_ms;
        p.simple_audio_muted = self.simple_audio_muted;
        p.assets = self.assets;
        p.canvas = self.canvas;
        p.groups = self.groups;
        p.tracks = self.tracks;
        p.clips = self.clips;
        p.selected_clips = self.selected_clips;
        p.texts = self.texts;
        p.selected_text = self.selected_text;
    }
}

const UNDO_LIMIT: usize = 200;
/// How long a newly added text layer lasts: long enough to grab and trim.
const NEW_TEXT_MS: i64 = 10_000;
/// Shortest a new text layer gets when the clips end soon after the playhead.
const MIN_NEW_TEXT_MS: i64 = 3_000;

/// Top-level export mode picked in the modal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    /// "Just do the right thing". Smart-cut for SimpleClip when nothing
    /// was modified beyond cutting; otherwise re-encode with default
    /// preserve-quality settings (libx264 CRF 18 + AAC 192k).
    Auto,
    /// Size-target encode that fits under a Discord upload cap (per-tier
    /// presets + slider). Always re-encodes via CBR with a resolution
    /// that matches the bitrate budget.
    Discord,
    /// User-controlled. Resolution / codec / quality / fps / audio all
    /// surfaced in the modal. Always re-encodes.
    Custom,
}

/// Pre-computed summary of what Auto mode will do for the current
/// project. Built once when the export modal opens (the keyframe check
/// runs an ffprobe and the size estimate stats the source file); the
/// project can't change while the modal is up, so caching is safe.
struct AutoPreview {
    /// One-line verdict, e.g. "Stream copy — no re-encode".
    headline: String,
    /// Why Auto chose that path.
    reason: String,
    /// (label, value) rows for the summary card: Video, Audio, Length, Size.
    facts: Vec<(&'static str, String)>,
    /// True when the size is a quality-based (CRF) estimate, so the panel
    /// adds the "varies with content" caveat.
    size_estimated: bool,
    /// Shown in red, e.g. when In/Out aren't set yet.
    warning: Option<String>,
}

/// How Custom mode drives the encoder's rate control.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RateControl {
    /// Constant quality — CRF / QP / CQ / ICQ depending on codec.
    /// Predictable quality, variable file size.
    ConstantQuality,
    /// Target bitrate with a maxrate cap. Predictable size, variable
    /// quality.
    Bitrate,
}

/// Persistent Custom-encode settings — kept on `ClipperApp` so the
/// user's last choices survive opening/closing the modal.
#[derive(Clone)]
pub struct CustomEncode {
    pub resolution: ResolutionPreset,
    pub video_codec: VideoCodec,
    pub rate_control: RateControl,
    /// Constant-quality value, interpreted per codec (see
    /// `VideoCodec::quality_name`). Reset to the codec's default when
    /// the codec changes because the scales don't line up.
    pub quality: u32,
    pub video_bitrate_kbps: u32,
    pub video_preset: String,
    /// None = source frame rate.
    pub fps_limit: Option<u32>,
    pub audio_codec: AudioCodec,
    pub audio_bitrate_kbps: u32,
    /// When false, only the headline controls are exposed. When true,
    /// the full set (encoder preset, audio codec/bitrate) unlocks.
    pub advanced_unlocked: bool,
}

impl CustomEncode {
    fn default_for(codec: VideoCodec) -> Self {
        Self {
            resolution: ResolutionPreset::Source,
            video_codec: codec,
            rate_control: RateControl::ConstantQuality,
            quality: codec.default_quality(),
            video_bitrate_kbps: ResolutionPreset::Source.default_bitrate_kbps(),
            video_preset: codec.default_preset().into(),
            fps_limit: None,
            audio_codec: AudioCodec::Aac,
            audio_bitrate_kbps: 192,
            advanced_unlocked: false,
        }
    }

    /// Switch codec, resetting the codec-scale-dependent fields.
    fn set_codec(&mut self, codec: VideoCodec) {
        self.video_codec = codec;
        self.video_preset = codec.default_preset().into();
        self.quality = codec.default_quality();
    }

    fn to_encode_settings(&self, src_w: u32, src_h: u32) -> EncodeSettings {
        let quality = match self.rate_control {
            RateControl::ConstantQuality => EncodeQuality::ConstantQuality(self.quality),
            RateControl::Bitrate => EncodeQuality::Bitrate(self.video_bitrate_kbps),
        };
        EncodeSettings {
            resolution: self.resolution.dimensions(src_w, src_h),
            video_codec: self.video_codec,
            quality,
            video_preset: self.video_preset.clone(),
            fps_limit: self.fps_limit,
            audio_codec: self.audio_codec,
            audio_bitrate_kbps: self.audio_bitrate_kbps,
        }
    }
}

/// Selection delta queued from the timeline widget. Resolved after the
/// per-frame `&mut self.project` borrow ends.
enum SelectionChange {
    /// Plain click — replace whatever was selected with this single clip.
    ReplaceWith(ClipId),
    /// Ctrl/Cmd+click — toggle this clip in/out of the selection.
    Toggle(ClipId),
    /// Click on bare lane background — drop the selection entirely.
    Clear,
}

// Editing intents queued from the bottom controls UI and applied after
// the per-frame `&mut self.project` borrow ends (so push_undo() can run).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ClipAction {
    SetIn,
    SetOut,
    Clear,
    /// Simple Clip "S" key: cycles In → Out → restart.
    CycleMark,
    /// Multi-track "S": split every clip intersecting the playhead.
    Split,
    /// Multi-track "Del": delete selected clip (and its linked partners).
    DeleteSelected,
    /// Multi-track "Detach": break the link on the selected clip's group.
    DetachSelected,
    AttachSelected,
    /// Multi-track "G": ripple the selection left against its neighbours,
    /// or close every gap when nothing is selected.
    CloseGaps,
    /// Ctrl+C: copy the selection with all its edits.
    Copy,
    /// Ctrl+X: copy, then delete.
    Cut,
    /// Ctrl+V: paste at the playhead.
    Paste,
    /// Ctrl+D: copy and paste right after the original.
    Duplicate,
}

#[derive(Default)]
struct ShortcutActions {
    toggle_play: bool,
    toggle_mute: bool,
    undo: bool,
    redo: bool,
}

pub struct ClipperApp {
    project: Option<Project>,
    updater: crate::updater::Updater,
    support_open: bool,
    /// Copied timeline items (Ctrl+C / Ctrl+V).
    clipboard: Option<clipboard::Clipboard>,
    /// Text for the OS clipboard after a copy (see `flush_os_clipboard`).
    os_clipboard_note: Option<String>,
    /// "What happened?" text for the next problem report.
    report_note: String,
    /// A problem report being written on a worker thread.
    report_job: Option<ReportJob>,
    live: live::LivePreview,
    thumbnails: thumbnails::Thumbnails,
    canvas_drag: Option<canvas::CanvasDrag>,
    canvas_ui: canvas::CanvasUi,
    clip_animation_editing: bool,
    /// Edit panel tab for video clips: 0 Frame, 1 Animate, 2 Playback.
    clip_tab: usize,
    text_ui: textui::TextUi,
    status: String,
    export_mode: ExportMode,
    /// Custom-encode settings persist between modal sessions so the user
    /// doesn't lose their preferences each time they cancel + reopen.
    custom_encode: CustomEncode,
    /// Optional encoders this machine can actually run — every hardware
    /// encoder ffmpeg advertises, plus software AV1. Detected once at
    /// startup (hardware AV1 entries are additionally test-encoded, see
    /// `encode::verify_hw_encoders`); surfaced in the Custom codec
    /// dropdown and used by the Discord planner.
    available_codecs: Vec<VideoCodec>,
    /// Discord mode's codec row: Auto (the size-aware picker) or a
    /// pinned family. Session state, like the target-size slider.
    discord_codec_choice: encode::CodecChoice,
    /// GPU vendor probe from /sys/class/drm. Used together with
    /// `available_codecs` to recommend the best encoder.
    detected_gpu: Option<GpuVendor>,
    export: Option<ExportHandle>,
    player: Arc<Player>,
    // Cached volume value for the slider so dragging feels instant while we
    // still respect mpv-reported changes.
    volume_ui: f64,
    // Offscreen FBO mpv renders into. Created lazily on first paint when
    // we have a glow::Context to allocate it against.
    video_fbo: Arc<Mutex<Option<VideoFbo>>>,
    // User-controlled preview width (height derives from source aspect).
    // None until the user first interacts with the resize grip; defaults
    // each frame to "fill most of available width" if None.
    preview_width: Option<f32>,
    // Playhead-ownership tracking. While the user is dragging the
    // scrubber or timeline, we DON'T mirror mpv's reported position back
    // onto the playhead — otherwise mpv's lagging time-pos events fight
    // the user's drag. On drag-release we kick off a short cooldown so
    // mpv has time to settle on the final exact-seek before mirror
    // resumes.
    user_dragging_seek: bool,
    was_dragging_seek: bool,
    seek_cooldown_until: Option<std::time::Instant>,
    histories: HashMap<simple::HistoryKey, (Vec<UndoSnapshot>, Vec<UndoSnapshot>)>,
    undo_stack: Vec<UndoSnapshot>,
    redo_stack: Vec<UndoSnapshot>,
    /// When true, the Export Options modal is shown. The actual export
    /// is kicked off by the modal's "Begin Export" button.
    export_options_open: bool,
    /// What Auto mode will do for the current project, computed once when
    /// the modal opens (the keyframe check runs an ffprobe) and shown in
    /// the Auto panel. None until a project is open / the modal opens.
    auto_preview: Option<AutoPreview>,
    /// Edge-trigger state so mpv's `lavfi-complex` and `mute` properties
    /// are only updated when the desired state actually changes.
    last_lavfi_complex: String,
    /// Set once the startup window has been checked against the monitor.
    window_fit_checked: bool,
    /// Files are being dragged over the window.
    file_hover: bool,
    /// Pointer during that drag, when the OS can tell us.
    file_hover_pos: Option<egui::Pos2>,
    /// Name of the first file being dragged, when the OS exposes it during
    /// the hover (some platforms only give the path on drop). Shown in the
    /// timeline's ghost clip so the drag preview matches a real drop.
    file_hover_label: Option<String>,
    /// File drops on native Wayland (`None` on X11 or before the first frame).
    #[cfg(target_os = "linux")]
    wayland_drops: Option<crate::wayland_drop::WaylandDrops>,
    #[cfg(target_os = "linux")]
    wayland_drops_tried: bool,
    /// Where the Advanced timeline's lanes were drawn last frame, so an
    /// external file drop can land on a time and row.
    timeline_drop: Option<editor::TimelineDropZone>,
    last_audio_track_muted: bool,
    /// Edge-trigger state for `mpv.speed` — only push a property change
    /// when the V1 clip under the playhead changes its speed setting.
    last_clip_speed: f32,
    /// Active clip-drag session (None when no drag in progress). Tracks
    /// the mouse-driven "intended" cut position separately from the
    /// (possibly snapped) actual position so snap stickiness has hysteresis.
    clip_drag_session: Option<ClipDragSession>,
    /// In-flight scrub-proxy transcode (None when cache hit or not yet
    /// started). On completion, update() swaps mpv to the finished file
    /// at the current playhead.
    proxy_handle: Option<proxy::ProxyHandle>,
    /// Persistent user preferences (auto-clear-cache, etc). Loaded once
    /// at startup, mutated in the Settings modal, saved on close.
    settings: Settings,
    /// Tracks panel sizes frame to frame to notice user resizes.
    layout_watch: LayoutWatch,
    /// True while the File → Settings modal is open.
    settings_open: bool,
    /// User-selected Discord target file size, in MB. Tier chips set it
    /// to the matching upload cap; the slider allows anything between
    /// the free tier's 20 MB and Nitro's headroom-adjusted 475 MB.
    /// Persists for the session; not saved to disk.
    discord_target_mb: u32,
}

struct ClipDragSession {
    primary: ClipId,
    /// cut-ms per pixel — used to convert px-based snap thresholds.
    cut_per_px: f32,
    /// Where the mouse "wants" the primary clip's cut_start_ms to be,
    /// before snap is applied. Drifts forward with every drag delta.
    intended_cut: i64,
    /// Currently-snapped target cut_start (if any). Stays sticky while
    /// the mouse is within `SNAP_OUT_PX` of this value.
    snapped_to: Option<i64>,
}

/// A problem report being written: `None` until the worker finishes.
type ReportJob = Arc<Mutex<Option<Result<PathBuf, String>>>>;

impl ClipperApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> anyhow::Result<Self> {
        theme::apply(&cc.egui_ctx);
        let player = Arc::new(Player::new(cc.egui_ctx.clone())?);
        // eframe has made the GL context current here. Attach the video
        // output before main() can open a command-line file: loading first
        // races the initial paint, and mpv disables video permanently if
        // vo=libmpv starts without a render context (audio still plays).
        player.ensure_render_context()?;
        // One probe each — the results feed both the stored fields and
        // the Custom-encode defaults.
        // Every hardware encoder gets a real test encode: ffmpeg lists
        // encoders the GPU/driver can't run, and the Discord planner
        // picks from this list without asking.
        crate::diagnostics::start_watchdog();
        let available_codecs = encode::verify_hw_encoders(encode::detect_available_codecs());
        let detected_gpu = encode::detect_gpu_with(&available_codecs);
        let recommended = encode::recommend_codec(detected_gpu, &available_codecs);
        let settings = Settings::load();
        let mut updater = crate::updater::Updater::default();
        if settings.check_updates_on_startup {
            updater.check();
        }
        Ok(Self {
            project: None,
            updater,
            support_open: false,
            clipboard: None,
            os_clipboard_note: None,
            report_note: String::new(),
            report_job: None,
            live: live::LivePreview::default(),
            thumbnails: thumbnails::Thumbnails::default(),
            canvas_drag: None,
            canvas_ui: Default::default(),
            clip_animation_editing: false,
            clip_tab: 0,
            text_ui: Default::default(),
            status: String::new(),
            export_mode: ExportMode::Auto,
            custom_encode: CustomEncode::default_for(recommended),
            available_codecs,
            detected_gpu,
            export: None,
            player,
            volume_ui: 100.0,
            video_fbo: Arc::new(Mutex::new(None)),
            preview_width: None,
            user_dragging_seek: false,
            was_dragging_seek: false,
            seek_cooldown_until: None,
            histories: HashMap::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            export_options_open: false,
            auto_preview: None,
            last_lavfi_complex: String::new(),
            window_fit_checked: false,
            file_hover: false,
            file_hover_pos: None,
            file_hover_label: None,
            #[cfg(target_os = "linux")]
            wayland_drops: None,
            #[cfg(target_os = "linux")]
            wayland_drops_tried: false,
            timeline_drop: None,
            last_audio_track_muted: false,
            last_clip_speed: 1.0,
            clip_drag_session: None,
            proxy_handle: None,
            settings,
            layout_watch: LayoutWatch::default(),
            settings_open: false,
            discord_target_mb: encode::DiscordNitro::MAX_TARGET_MB,
            discord_codec_choice: encode::CodecChoice::default(),
        })
    }

    /// Mirror the V1 clip's `speed` onto mpv's `speed` property. mpv
    /// has only one speed knob so this follows whichever V1 clip is
    /// under the playhead in MultiTrack mode; SimpleClip and absence-of-
    /// project both fall back to 1.0.
    ///
    /// Edge-triggered to avoid hammering mpv every frame.
    fn sync_clip_speed(&mut self) {
        if self
            .project
            .as_ref()
            .is_some_and(|p| p.mode == EditMode::MultiTrack)
        {
            return;
        }
        let desired_speed: f32 = match self.project.as_ref() {
            Some(p) if p.mode == EditMode::MultiTrack && !p.needs_composition() => p
                .first_video_track()
                .and_then(|v| track::clip_on_track_at(&p.clips, v, p.playhead_ms))
                .map(|c| c.speed)
                .unwrap_or(1.0),
            _ => 1.0,
        };
        if (desired_speed - self.last_clip_speed).abs() > 0.001 {
            if let Err(e) = self.player.set_speed(desired_speed as f64) {
                log::warn!("set_speed failed: {e:#}");
            }
            self.last_clip_speed = desired_speed;
        }
    }

    /// Build mpv's complete lavfi-complex filter graph from the current
    /// project state (audio mix) and
    /// push it to mpv when it differs from last frame. Edge-triggered so
    /// it doesn't fight the user's manual speaker-button mute every frame.
    ///
    /// SimpleClip: no filter — mpv plays the source's default streams;
    /// only the mute toggle is honored.
    ///
    /// MultiTrack: audio mix from unmuted tracks. Segment captions are
    /// composited in egui, independently of mpv's audio filter graph.
    fn sync_audio_mix(&mut self) {
        if self
            .project
            .as_ref()
            .is_some_and(|p| p.mode == EditMode::MultiTrack)
        {
            return;
        }
        let (desired_filter, desired_mute) = self.build_lavfi_complex();
        if desired_filter != self.last_lavfi_complex {
            if let Err(e) = self.player.set_lavfi_complex(&desired_filter) {
                log::warn!("set lavfi-complex failed: {e:#}");
            }
            self.last_lavfi_complex = desired_filter;
            // The preview's video frame doesn't depend on the audio
            // filter; text overlays are composited in egui on top of the
            // preview now, so no seek-to-redraw is needed. mpv applies
            // the new audio chain on the next decoded frame naturally.
        }
        if desired_mute != self.last_audio_track_muted {
            let _ = self.player.set_mute(desired_mute);
            self.last_audio_track_muted = desired_mute;
        }
    }

    fn build_lavfi_complex(&self) -> (String, bool) {
        let Some(p) = self.project.as_ref() else {
            return (String::new(), false);
        };
        if p.mode != EditMode::MultiTrack {
            return (String::new(), p.simple_audio_muted);
        }
        if p.needs_composition() {
            return (String::new(), false);
        }
        // Preview filter graph is audio-only — text overlays composite
        // in egui (see show_text_overlay_handle). Keeps drag smooth.
        let audio_chain = build_audio_chain(p);
        let mute = audio_chain.is_none();
        (audio_chain.unwrap_or_default(), mute)
    }

    /// Capture the current edit state before a mutating action.
    /// Clears the redo stack — any new edit invalidates the redo history.
    fn push_undo(&mut self) {
        let Some(project) = &self.project else { return };
        self.undo_stack.push(UndoSnapshot::capture(project));
        if self.undo_stack.len() > UNDO_LIMIT {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    fn undo(&mut self) {
        self.canvas_ui.stop_wheel();
        log::info!("Undo requested");
        let Some(snap) = self.undo_stack.pop() else {
            return;
        };
        let Some(project) = &mut self.project else {
            return;
        };
        let current = UndoSnapshot::capture(project);
        snap.apply(project);
        self.redo_stack.push(current);
        self.clamp_playhead_after_state_change();
    }

    fn redo(&mut self) {
        self.canvas_ui.stop_wheel();
        let Some(snap) = self.redo_stack.pop() else {
            return;
        };
        let Some(project) = &mut self.project else {
            return;
        };
        let current = UndoSnapshot::capture(project);
        snap.apply(project);
        self.undo_stack.push(current);
        self.clamp_playhead_after_state_change();
    }

    /// After an undo/redo restores segments, the playhead may be past the
    /// new cut duration. Pull it back in range so the timeline doesn't lie.
    fn clamp_playhead_after_state_change(&mut self) {
        let Some(project) = &mut self.project else {
            return;
        };
        if project.mode == EditMode::MultiTrack {
            let total = project.canvas_length_ms();
            if project.playhead_ms > total {
                project.playhead_ms = total;
            }
            // Drop any selection IDs that no longer point at a real clip.
            project
                .selected_clips
                .retain(|id| track::clip_by_id(&project.clips, *id).is_some());
        }
    }

    /// True when a VAAPI encoder is available — proxy generation can
    /// then ride on the GPU instead of libx264. Drops the wall-clock
    /// for a 14-min 4K source from ~6 minutes to ~2 minutes on AMD VCN.
    fn proxy_can_use_vaapi(&self) -> bool {
        if cfg!(windows) {
            return false;
        }
        self.available_codecs
            .iter()
            .any(|c| matches!(c, VideoCodec::VaapiH264))
    }

    /// Poll the active proxy transcode. When it finishes, swap mpv to
    /// the proxy at the current playhead so the scrub-snappy version
    /// takes over transparently.
    fn tick_proxy(&mut self) {
        let Some(handle) = self.proxy_handle.as_ref() else {
            return;
        };
        let progress = handle.progress();

        if let Some(err) = &progress.failed {
            log::warn!("scrub-proxy generation failed: {err}");
            self.status = "Scrub proxy generation failed — falling back to source decode.".into();
            self.proxy_handle = None;
            return;
        }
        if progress.done {
            if let (Some(dest), Some(project)) = (progress.destination, self.project.as_mut()) {
                // Mid-edit swap: preserve playhead. mpv re-loads at the
                // current frame (rounded to its keyframe-step internally).
                let start_ms = project.playhead_ms;
                if project.mode == EditMode::MultiTrack && project.needs_composition() {
                    project.proxy = Some(dest);
                    self.status = "Scrub proxy ready for layered preview.".into();
                } else if let Err(e) = self.player.set_file(&dest, start_ms) {
                    log::warn!("proxy swap failed: {e:#}");
                } else {
                    project.proxy = Some(dest);
                    self.status = "Scrub proxy ready. Timeline scrubbing is now smooth.".into();
                }
            }
            self.proxy_handle = None;
            return;
        }

        // Mid-transcode: keep the status bar updated with %.
        let pct = (progress.fraction() * 100.0).round() as i32;
        self.status = format!("Generating scrub proxy… {pct}%");
    }

    fn open_file(&mut self) {
        if let Some(paths) = rfd::FileDialog::new()
            .add_filter("Video", &["mp4", "mkv", "mov", "webm", "avi", "m4v"])
            .pick_files()
        {
            for path in paths {
                self.open_path(path);
            }
        }
    }

    /// Open a source file directly — used by the file dialog, and by
    /// main() when a path arrives on the command line ("Open With" from
    /// a file manager).
    pub fn open_path(&mut self, path: PathBuf) {
        // Pictures only live on the Advanced timeline.
        if media::is_picture_path(&path) {
            self.add_layer_path(path);
            return;
        }
        if self
            .project
            .as_ref()
            .is_some_and(|p| p.mode == EditMode::MultiTrack)
        {
            self.add_layer_path(path);
            return;
        }
        crate::diagnostics::register_media(&path);
        if self.project.is_some() {
            match media::probe(&path) {
                Ok(info) => {
                    let id = self
                        .project
                        .as_mut()
                        .unwrap()
                        .import_asset(track::LayerSource { path, media: info });
                    self.select_simple_media(id);
                }
                Err(e) => self.status = format!("Could not import video: {e:#}"),
            }
            return;
        }
        match media::probe(&path) {
            Ok(info) => {
                self.live.clear();
                let size_str = std::fs::metadata(&path)
                    .ok()
                    .map(|m| format_bytes(m.len()))
                    .unwrap_or_else(|| "?".into());
                self.status = format!(
                    "{}  ·  {}  ·  {}×{}  ·  {:.0}fps  ·  {}",
                    path.file_name().and_then(|s| s.to_str()).unwrap_or("?"),
                    size_str,
                    info.width,
                    info.height,
                    info.fps,
                    media::format_timestamp(info.duration_ms),
                );
                // Cancel any in-flight proxy from a previous open.
                if let Some(h) = self.proxy_handle.take() {
                    h.cancel();
                }

                // Decide preview source: cached proxy if available,
                // otherwise the original (we'll kick off a transcode
                // below so subsequent opens hit the cache).
                let proxy_quality = self.settings.proxy_quality;
                let cached_proxy = if proxy::proxy_exists(&path, proxy_quality) {
                    proxy::proxy_path_for(&path, proxy_quality)
                } else {
                    None
                };
                let initial_preview = cached_proxy.as_deref().unwrap_or(&path);

                if let Err(e) = self.player.set_file(initial_preview, 0) {
                    self.status = format!("mpv could not load file: {e:#}");
                    log::error!("player set_file failed: {e:#}");
                }

                // No cache hit → start a background transcode. The
                // preview stays on the original source until the proxy
                // finishes; then update() swaps mpv over.
                if cached_proxy.is_none() {
                    match proxy::spawn_transcode(
                        &path,
                        info.duration_ms,
                        self.proxy_can_use_vaapi(),
                        proxy_quality,
                    ) {
                        Ok(h) => {
                            self.proxy_handle = Some(h);
                            self.status = format!(
                                "{} loaded. Generating scrub proxy…",
                                path.file_name().and_then(|s| s.to_str()).unwrap_or("video")
                            );
                        }
                        Err(e) => {
                            log::warn!("proxy spawn failed: {e:#}");
                        }
                    }
                }

                self.project = Some(Project {
                    source: path.clone(),
                    proxy: cached_proxy,
                    media: info.clone(),
                    playhead_ms: 0,
                    in_ms: None,
                    out_ms: None,
                    simple: Default::default(),
                    simple_audio_muted: false,
                    assets: Vec::new(),
                    canvas: Default::default(),
                    groups: HashMap::new(),
                    tracks: Vec::new(),
                    clips: Vec::new(),
                    selected_clips: HashSet::new(),
                    texts: Vec::new(),
                    selected_text: None,
                    id_gen: IdGen::default(),
                    mode: EditMode::SimpleClip,
                });
                if let Some(p) = &mut self.project {
                    p.assets.push(MediaAsset {
                        id: p.id_gen.next_track(),
                        import_number: p.id_gen.next_import_number(),
                        source: track::LayerSource {
                            path: path.clone(),
                            media: info,
                        },
                    });
                }
                if let Some(p) = &mut self.project {
                    p.simple.focus = p.assets.first().map(|a| a.id);
                }
                self.histories.clear();
                self.undo_stack.clear();
                self.redo_stack.clear();
            }
            Err(e) => {
                self.status = format!("Could not open file: {e:#}");
                log::error!("probe failed: {e:#}");
            }
        }
    }

    /// Drive playback in MultiTrack mode. mpv plays the source linearly;
    /// when it crosses the end of the current video clip we either jump
    /// to the next clip on V1 (if any) or pause + reset to the start of
    /// the cut.
    /// Translate the playhead (mode-dependent units) into a source-time
    /// suitable for handing to mpv. In MultiTrack mode this maps via the
    /// V1 clip at the playhead — returns None if no clip covers it (mpv
    /// shouldn't seek anywhere in that case).
    fn playhead_to_src(&self) -> Option<i64> {
        let p = self.project.as_ref()?;
        match p.mode {
            EditMode::SimpleClip => Some(p.playhead_ms),
            EditMode::MultiTrack => None,
        }
    }

    /// Slide a clip (and any linked partners) along the cut timeline by
    /// `delta_ms`. Magnetic snap engages near the playhead, other clips,
    /// and the canvas boundaries with hysteresis so the user "feels a
    /// tug" before breaking through. Group clamping keeps linked clips
    /// aligned when one hits a boundary.
    fn apply_clip_drag(&mut self, id: ClipId, delta_ms: i64) {
        // Pixel-space snap thresholds — kept here so they're a single
        // place to tune the feel.
        const SNAP_IN_PX: f32 = 8.0;
        const SNAP_OUT_PX: f32 = 16.0;

        let Some(session) = self.clip_drag_session.as_mut() else {
            return;
        };
        if session.primary != id {
            return;
        }
        session.intended_cut += delta_ms;

        let Some(p) = &mut self.project else { return };
        let Some(primary) = track::clip_by_id(&p.clips, id).copied() else {
            return;
        };
        let primary_dur = primary.duration_ms();
        let primary_link = primary.link;
        let canvas = p.canvas_length_ms();
        let playhead = p.playhead_ms;

        let snap_in_ms = ((SNAP_IN_PX * session.cut_per_px) as i64).max(1);
        let snap_out_ms = ((SNAP_OUT_PX * session.cut_per_px) as i64).max(2);

        // Hysteresis: stay snapped to the previous target while the mouse
        // is within snap_out_ms; once it breaks free, try a fresh snap.
        let effective = match session.snapped_to {
            Some(prev) if (session.intended_cut - prev).abs() <= snap_out_ms => prev,
            _ => {
                session.snapped_to = None;
                if let Some(t) = find_snap_target(
                    session.intended_cut,
                    primary_dur,
                    id,
                    primary_link,
                    &p.clips,
                    playhead,
                    canvas,
                    snap_in_ms,
                ) {
                    session.snapped_to = Some(t);
                    t
                } else {
                    session.intended_cut
                }
            }
        };
        let effective = effective.max(0);

        let group_delta = effective - primary.cut_start_ms;
        if group_delta == 0 {
            return;
        }

        // Apply the delta uniformly to the link group — clamped against
        // every member's individual bounds so the group keeps alignment.
        let group: Vec<ClipId> = p.edit_ids(id).into_iter().collect();
        let mut allowed = group_delta;
        for cid in &group {
            let Some(c) = track::clip_by_id(&p.clips, *cid) else {
                continue;
            };
            if group_delta < 0 {
                allowed = allowed.max(-c.cut_start_ms);
            }
        }
        if allowed == 0 {
            return;
        }
        for cid in &group {
            let c = track::clip_by_id(&p.clips, *cid).unwrap();
            let start = c.cut_start_ms + allowed;
            if p.clips.iter().any(|other| {
                other.track_id == c.track_id
                    && !group.contains(&other.id)
                    && start < other.cut_end_ms()
                    && start + c.duration_ms() > other.cut_start_ms
            }) {
                return;
            }
        }
        for cid in group {
            if let Some(c) = p.clips.iter_mut().find(|c| c.id == cid) {
                c.cut_start_ms += allowed;
            }
        }
    }

    fn apply_clip_action(&mut self, action: ClipAction) {
        if self.apply_clipboard_action(action) {
            return;
        }
        self.push_undo();
        let Some(p) = &mut self.project else { return };
        // A selected text layer takes Split / Delete for itself.
        if let Some(id) = p.selected_text {
            match action {
                ClipAction::Split => {
                    if !p.split_text(id) {
                        self.undo_stack.pop();
                    }
                    return;
                }
                ClipAction::DeleteSelected => {
                    p.texts.retain(|t| t.id != id);
                    p.selected_text = None;
                    p.prune_tracks();
                    return;
                }
                _ => {}
            }
        }
        match action {
            ClipAction::SetIn => p.in_ms = Some(p.playhead_ms),
            ClipAction::SetOut => p.out_ms = Some(p.playhead_ms),
            ClipAction::Clear => {
                p.in_ms = None;
                p.out_ms = None;
            }
            ClipAction::CycleMark => match (p.in_ms, p.out_ms) {
                (None, _) => p.in_ms = Some(p.playhead_ms),
                (Some(_), None) => p.out_ms = Some(p.playhead_ms),
                (Some(_), Some(_)) => {
                    p.in_ms = Some(p.playhead_ms);
                    p.out_ms = None;
                }
            },
            ClipAction::Split => {
                // Build the target set. Selection-aware, but always
                // expand to the full link group(s) so the split keeps
                // V/A pairs in sync — otherwise the unsplit partners
                // still share the old LinkId and a later Delete would
                // cascade across all of them.
                //
                // Only selected pieces that actually span the playhead are
                // cut; when none do (the selection is the left half of the
                // previous cut), fall back to whatever sits under the
                // playhead. Afterwards the selection moves to the right-hand
                // pieces, so play → S → S → S keeps cutting from the keyboard.
                let under_playhead = |c: &Clip| c.contains_cut(p.playhead_ms);
                let selected: Vec<ClipId> = p
                    .selected_clips
                    .iter()
                    .flat_map(|id| p.edit_ids(*id))
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .filter(|id| track::clip_by_id(&p.clips, *id).is_some_and(under_playhead))
                    .collect();
                let target_ids: Vec<ClipId> = if selected.is_empty() {
                    p.clips
                        .iter()
                        .filter(|c| under_playhead(c))
                        .map(|c| c.id)
                        .collect()
                } else {
                    selected
                };
                let had_selection = !p.selected_clips.is_empty();
                let groups_before = p.groups.len();
                let new_ids = p.split_segments(&target_ids, p.playhead_ms);
                if new_ids.is_empty() && p.groups.len() == groups_before {
                    self.undo_stack.pop();
                } else if had_selection && !new_ids.is_empty() {
                    p.selected_clips = new_ids.into_iter().collect();
                }
            }
            ClipAction::DeleteSelected => {
                // Build the set of target IDs first so we can decide
                // whether the operation will leave the project empty.
                let targets: Vec<ClipId> = if p.selected_clips.is_empty() {
                    p.first_video_track()
                        .and_then(|v| {
                            track::clip_on_track_at(&p.clips, v, p.playhead_ms).map(|c| c.id)
                        })
                        .into_iter()
                        .collect()
                } else {
                    p.selected_clips.iter().copied().collect()
                };
                if targets.is_empty() {
                    self.undo_stack.pop();
                    return;
                }
                // Note: we used to refuse a delete that would empty the
                // project. That made the very first Delete a no-op in the
                // default (everything-linked) state, since every clip
                // shares a single LinkId. Trust Ctrl+Z instead.
                let ids: HashSet<_> = targets.into_iter().flat_map(|id| p.edit_ids(id)).collect();
                p.clips.retain(|c| !ids.contains(&c.id));
                p.selected_clips.clear();
                // Playhead stays where it was. Canvas length is preserved
                // via Project::canvas_length_ms, so deleted clips leave a
                // visible hole rather than collapsing the timeline.
            }
            ClipAction::DetachSelected => {
                if !p.detach_selection() {
                    self.undo_stack.pop();
                }
            }
            ClipAction::AttachSelected => {
                if !p.attach_selection() {
                    self.undo_stack.pop();
                }
            }
            ClipAction::CloseGaps => {
                if p.close_gaps() {
                    self.live.pause();
                } else {
                    self.undo_stack.pop();
                }
            }
            // Handled up front by apply_clipboard_action.
            ClipAction::Copy | ClipAction::Cut | ClipAction::Paste | ClipAction::Duplicate => {
                self.undo_stack.pop();
            }
        }
    }

    pub fn set_mode(&mut self, new_mode: EditMode) {
        if self.project.is_none() && new_mode == EditMode::MultiTrack {
            self.project = Some(Project::empty());
        }
        if self.project.as_ref().is_some_and(|p| p.mode == new_mode) {
            return;
        }
        self.stash_history();
        let p = self.project.as_mut().unwrap();
        if p.mode == EditMode::SimpleClip {
            p.remember_simple();
        } else {
            p.simple.advanced_position = p.playhead_ms;
        }
        if new_mode == EditMode::SimpleClip {
            let focus = p
                .simple
                .focus
                .filter(|id| {
                    p.assets
                        .iter()
                        .any(|a| a.id == *id && a.source.media.width > 0)
                })
                .or_else(|| {
                    p.assets
                        .iter()
                        .find(|a| a.source.media.width > 0)
                        .map(|a| a.id)
                });
            // Focus restoration must not save the Advanced playhead as a source position.
            if let Some(id) = focus {
                p.focus_simple(id);
            } else {
                p.source = PathBuf::new();
                p.media = Project::blank_media();
                p.playhead_ms = 0;
                p.in_ms = None;
                p.out_ms = None;
            }
        } else {
            p.playhead_ms = p.simple.advanced_position;
        }
        p.mode = new_mode;
        self.live.clear();
        self.canvas_drag = None;
        self.canvas_ui = Default::default();
        let _ = self.player.set_paused(true);
        if new_mode == EditMode::MultiTrack {
            // Advanced plays through its own decoders. Unload Simple's
            // player outright so it can never sound alongside them.
            let _ = self.player.stop();
        }
        let _ = self.player.set_lavfi_complex("");
        self.last_lavfi_complex.clear();
        if let Some(h) = self.proxy_handle.take() {
            h.cancel();
        }
        self.restore_history();
        if new_mode == EditMode::SimpleClip {
            self.load_simple_preview();
        } else {
            self.seed_advanced_timeline();
        }
    }

    /// An empty Advanced timeline starts with the clip being worked on in
    /// Simple Clip (or the first imported video), so switching modes never
    /// lands on a blank editor. One undo step.
    fn seed_advanced_timeline(&mut self) {
        let Some(p) = self.project.as_ref() else {
            return;
        };
        if !p.clips.is_empty() || !p.texts.is_empty() {
            return;
        }
        let video = |id: &TrackId| {
            p.assets
                .iter()
                .any(|a| a.id == *id && a.source.media.width > 0)
        };
        let Some(id) = p
            .simple
            .focus
            .filter(video)
            .or_else(|| p.assets.iter().map(|a| a.id).find(video))
        else {
            return;
        };
        self.push_undo();
        if let Some(p) = &mut self.project {
            p.place_asset(id, 0, None, 0);
            p.selected_clips.clear();
            p.playhead_ms = p.playhead_ms.min(p.content_end_ms());
        }
    }
    fn toggle_play(&mut self) {
        if let Some(p) = &mut self.project {
            if p.mode == EditMode::MultiTrack {
                if p.clips.is_empty() {
                    return;
                }
                if p.playhead_ms >= p.content_end_ms() {
                    p.playhead_ms = 0;
                }
                self.live.toggle(p.playhead_ms);
                return;
            }
            if let (Some(a), Some(b)) = (p.in_ms, p.out_ms) {
                if self.player.state().paused
                    && (p.playhead_ms < a.min(b) || p.playhead_ms >= a.max(b))
                {
                    p.playhead_ms = a.min(b);
                    let _ = self.player.seek(p.playhead_ms);
                }
            }
        }
        if let Err(e) = self.player.toggle_play() {
            self.status = format!("Playback failed: {e:#}");
        }
    }

    /// The total output duration in ms — used by size-targeted modes
    /// (Discord) to compute the bitrate budget.
    /// - SimpleClip: out - in
    /// - MultiTrack: real output length — gaps kept (they export as
    ///   black), per-clip speed applied (a 2× clip renders half as long)
    fn cut_duration_ms_for_export(&self, project: &Project) -> i64 {
        match project.mode {
            EditMode::SimpleClip => match (project.in_ms, project.out_ms) {
                (Some(a), Some(b)) => (b - a).abs(),
                _ => project.media.duration_ms,
            },
            EditMode::MultiTrack => project.content_end_ms().max(1),
        }
    }

    fn start_export(&mut self) {
        let Some(project) = &self.project else { return };

        let suggested = export::suggest_output(&project.source);
        let suggested_ext = suggested
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4")
            .to_string();
        let Some(destination) = rfd::FileDialog::new()
            .add_filter(
                format!("{} video", suggested_ext.to_uppercase()),
                &[suggested_ext.as_str()],
            )
            .add_filter("All files", &["*"])
            .set_file_name(
                suggested
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("clip.mp4"),
            )
            .set_directory(
                suggested
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new(".")),
            )
            .save_file()
        else {
            return;
        };
        let destination = export::ensure_extension(destination, &suggested);

        let same_file = |source: &std::path::Path| {
            source == destination
                || source
                    .canonicalize()
                    .ok()
                    .zip(destination.canonicalize().ok())
                    .is_some_and(|(a, b)| a == b)
        };
        if same_file(&project.source)
            || project.assets.iter().any(|a| same_file(&a.source.path))
            || project
                .tracks
                .iter()
                .filter_map(|t| t.source.as_ref())
                .any(|s| same_file(&s.path))
        {
            self.status =
                "Choose a different output file — original media cannot be overwritten.".into();
            return;
        }

        // Source dimensions for resolution-preset math.
        let (src_w, src_h) = (project.canvas_media().width, project.canvas_media().height);
        let cut_duration_ms = self.cut_duration_ms_for_export(project);
        // One plan, shared by both export paths below and computed the
        // same way the Discord stats panel computes it, so what the user
        // was shown is what gets encoded.
        let nitro_plan = encode::NitroPlan::compute(
            cut_duration_ms,
            encode::DiscordNitro::target_bytes_from_mb(self.discord_target_mb),
            src_w,
            src_h,
            project.canvas_media().fps,
            self.discord_codec_choice,
            self.detected_gpu,
            &self.available_codecs,
        );

        // Resolve the encode plan based on the user's chosen export mode.
        let resolve_encode = |has_modifications: bool,
                              aligned_copy_possible: bool|
         -> (EncodeMode, Option<String>) {
            match self.export_mode {
                ExportMode::Custom => (
                    EncodeMode::Encode(self.custom_encode.to_encode_settings(src_w, src_h)),
                    Some(format!(
                        "Custom → {} at {}",
                        self.custom_encode.video_codec.display(),
                        self.custom_encode.resolution.label(),
                    )),
                ),
                ExportMode::Discord => (
                    EncodeMode::Encode(nitro_plan.settings.clone()),
                    Some(format!(
                        "Discord → {} CBR at {} (≈ {:.0} MB target).",
                        nitro_plan.codec.display(),
                        nitro_plan.resolution.label(),
                        nitro_plan.est_mb(),
                    )),
                ),
                ExportMode::Auto => {
                    if !has_modifications && aligned_copy_possible {
                        (
                            EncodeMode::Copy,
                            Some("Auto → stream copy (in mark keyframe-aligned).".into()),
                        )
                    } else {
                        (
                            EncodeMode::Encode(EncodeSettings::default_for_source(src_w, src_h)),
                            Some("Auto → re-encode (preserves source quality).".into()),
                        )
                    }
                }
            }
        };

        let (plan, note) = match project.mode {
            EditMode::SimpleClip => {
                let (Some(in_ms), Some(out_ms)) = (project.in_ms, project.out_ms) else {
                    self.status = "Set both an In and Out point before exporting.".into();
                    return;
                };
                let (lo, hi) = (in_ms.min(out_ms), in_ms.max(out_ms));
                // SimpleClip has no modifications other than the cut
                // itself — text/speed/gain don't exist outside MultiTrack.
                // Copy is possible if the In mark is keyframe-aligned.
                let aligned_copy_possible = match self.resolve_smart_cut(&project.source, lo) {
                    (false, _) => true,
                    (true, _) => false,
                };
                let (encode, note) = resolve_encode(false, aligned_copy_possible);
                (
                    ExportPlan::Simple {
                        source: project.source.to_path_buf(),
                        destination,
                        source_codec: project.media.video_codec.clone(),
                        src_start_ms: lo,
                        src_end_ms: hi,
                        encode,
                        audio_muted: project.simple_audio_muted,
                    },
                    note,
                )
            }
            EditMode::MultiTrack => {
                if project.clips.is_empty() {
                    self.status = "Nothing to export — the timeline is empty.".into();
                    return;
                }
                // MultiTrack always re-encodes (filter_complex requires
                // decode). Auto/Custom/Discord all route through the
                // filter graph; they just produce different
                // EncodeSettings.
                let settings = match self.export_mode {
                    ExportMode::Custom => self.custom_encode.to_encode_settings(src_w, src_h),
                    ExportMode::Discord => nitro_plan.settings.clone(),
                    ExportMode::Auto => EncodeSettings::default_for_source(src_w, src_h),
                };
                let note = Some(match self.export_mode {
                    ExportMode::Custom => format!(
                        "Custom → {} at {} (multi-track filter graph).",
                        settings.video_codec.display(),
                        self.custom_encode.resolution.label(),
                    ),
                    ExportMode::Discord => format!(
                        "Discord → {} CBR at {} (≈ {:.0} MB target; multi-track \
                         filter graph).",
                        nitro_plan.codec.display(),
                        nitro_plan.resolution.label(),
                        nitro_plan.est_mb(),
                    ),
                    ExportMode::Auto => {
                        "Auto → re-encode (multi-track filter graph; preserves quality).".into()
                    }
                });
                (
                    ExportPlan::Layered {
                        composition: project.composition(false),
                        destination,
                        encode: settings,
                    },
                    note,
                )
            }
        };

        // Discord's target is a hard upload cap: the export re-checks the
        // finished file and shrinks it if the encoder overshot.
        // If a hardware encoder dies mid-export (driver, firmware, an
        // input size it rejects), the export redoes itself on the CPU
        // encoder for the same format instead of failing.
        let guards = export::Guards {
            size_cap_bytes: (self.export_mode == ExportMode::Discord)
                .then(|| encode::DiscordNitro::target_bytes_from_mb(self.discord_target_mb)),
            available_codecs: self.available_codecs.clone(),
        };
        match export::spawn_guarded(plan, guards) {
            Ok(handle) => {
                self.export = Some(handle);
                self.status = match note {
                    Some(n) => format!("Export started. {n}"),
                    None => "Export started.".into(),
                };
            }
            Err(e) => {
                self.status = format!("Could not start export: {e:#}");
            }
        }
    }

    /// Smart-cut probe for SimpleClip (single In point). Returns
    /// `(frame_accurate, status_note)`. 50 ms tolerance: PTS drift this
    /// small isn't user-visible.
    fn resolve_smart_cut(&self, source: &std::path::Path, in_ms: i64) -> (bool, Option<String>) {
        const TOLERANCE_MS: i64 = 50;
        if in_ms <= TOLERANCE_MS {
            return (
                false,
                Some("Smart-cut → stream copy (In at file start).".into()),
            );
        }
        match media::nearest_keyframe_before(source, in_ms) {
            Ok(kt) => {
                let drift = in_ms - kt;
                if drift > TOLERANCE_MS {
                    (
                        true,
                        Some(format!(
                            "Smart-cut → re-encode (In is {drift}ms past nearest keyframe)."
                        )),
                    )
                } else {
                    (
                        false,
                        Some("Smart-cut → stream copy (In aligned with keyframe).".into()),
                    )
                }
            }
            Err(e) => {
                log::warn!("smart-cut probe failed: {e:#}; falling back to re-encode");
                (
                    true,
                    Some("Smart-cut → re-encode (keyframe probe failed).".into()),
                )
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) -> ShortcutActions {
        let mut actions = ShortcutActions::default();
        if self.export.is_some() {
            return actions;
        }
        // While a text input has focus, hand the keys to it — otherwise
        // Backspace/Delete would delete the selected clip while the user
        // is typing a caption, Space would toggle play, etc.
        if ctx
            .memory(|m| m.focused())
            .is_some_and(|id| egui::TextEdit::load_state(ctx, id).is_some())
        {
            if ctx.input(|i| {
                i.events
                    .iter()
                    .any(|e| matches!(e, egui::Event::Copy | egui::Event::Paste(_)))
            }) {
                log::info!("shortcut skipped: a text field has focus");
            }
            return actions;
        }
        let background_editor = self.canvas_ui.background_open;
        let Some(project) = &mut self.project else {
            // Even without a project, swallow ctrl+z so it doesn't reach
            // unrelated widgets. With a project, undo is handled below.
            return actions;
        };

        // Edits that need an undo snapshot. We can't call self.push_undo()
        // inside the input closure (already borrowing self.project), so
        // queue intents here and apply them after.
        let mut deferred_action: Option<ClipAction> = None;
        let mut add_text = false;

        ctx.input_mut(|i| {
            let step = if i.modifiers.shift { 5000 } else { 1000 };
            let max_playhead = match project.mode {
                EditMode::SimpleClip => project.media.duration_ms,
                EditMode::MultiTrack => project.canvas_length_ms(),
            };
            // Ctrl+Z = undo, Ctrl+Shift+Z = redo (Ctrl+Y also redo).
            if (i.modifiers.command || i.modifiers.ctrl) && i.key_pressed(egui::Key::Z) {
                if i.modifiers.shift {
                    actions.redo = true;
                } else {
                    actions.undo = true;
                }
            }
            if (i.modifiers.command || i.modifiers.ctrl) && i.key_pressed(egui::Key::Y) {
                actions.redo = true;
            }
            if background_editor {
                return;
            }
            match project.mode {
                EditMode::SimpleClip => {
                    if i.key_pressed(egui::Key::I) {
                        deferred_action = Some(ClipAction::SetIn);
                    }
                    if i.key_pressed(egui::Key::O) {
                        deferred_action = Some(ClipAction::SetOut);
                    }
                    // Match the "press S" feel of Split mode: one key
                    // cycles In → Out → reset.
                    if i.key_pressed(egui::Key::S) {
                        deferred_action = Some(ClipAction::CycleMark);
                    }
                }
                EditMode::MultiTrack => {
                    if i.key_pressed(egui::Key::S) {
                        deferred_action = Some(ClipAction::Split);
                    }
                    if i.consume_key(egui::Modifiers::NONE, egui::Key::T) {
                        add_text = true;
                    }
                    if i.consume_key(egui::Modifiers::NONE, egui::Key::G) {
                        deferred_action = Some(ClipAction::CloseGaps);
                    }
                    if i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace) {
                        deferred_action = Some(ClipAction::DeleteSelected);
                    }
                    // Copy / cut / paste / duplicate. egui turns Ctrl+C/X/V
                    // into Copy/Cut/Paste events (Paste only when the OS
                    // clipboard holds text), so accept either form.
                    let command = i.modifiers.command || i.modifiers.ctrl;
                    let event = |want: fn(&egui::Event) -> bool| i.events.iter().any(want);
                    if (command && i.key_pressed(egui::Key::C))
                        || event(|e| matches!(e, egui::Event::Copy))
                    {
                        deferred_action = Some(ClipAction::Copy);
                    }
                    if (command && i.key_pressed(egui::Key::X))
                        || event(|e| matches!(e, egui::Event::Cut))
                    {
                        deferred_action = Some(ClipAction::Cut);
                    }
                    if (command && i.key_pressed(egui::Key::V))
                        || event(|e| matches!(e, egui::Event::Paste(_)))
                    {
                        deferred_action = Some(ClipAction::Paste);
                    }
                    if command && i.key_pressed(egui::Key::D) {
                        deferred_action = Some(ClipAction::Duplicate);
                    }
                    // D = Detach (only meaningful when a clip is selected
                    // and its link group has more than one member).
                    if i.key_pressed(egui::Key::D)
                        && !i.modifiers.ctrl
                        && !i.modifiers.command
                        && !i.modifiers.alt
                    {
                        deferred_action = Some(if i.modifiers.shift {
                            ClipAction::AttachSelected
                        } else {
                            ClipAction::DetachSelected
                        });
                    }
                }
            }
            if i.key_pressed(egui::Key::J) || i.key_pressed(egui::Key::ArrowLeft) {
                project.playhead_ms = (project.playhead_ms - step).max(0);
            }
            if i.key_pressed(egui::Key::L) || i.key_pressed(egui::Key::ArrowRight) {
                project.playhead_ms = (project.playhead_ms + step).min(max_playhead);
            }
            if i.key_pressed(egui::Key::Home) {
                project.playhead_ms = 0;
            }
            if i.key_pressed(egui::Key::End) {
                project.playhead_ms = match project.mode {
                    EditMode::SimpleClip => max_playhead,
                    EditMode::MultiTrack => project.content_end_ms(),
                };
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::Space) {
                actions.toggle_play = true;
            }
            if i.key_pressed(egui::Key::M) {
                actions.toggle_mute = true;
            }
        });

        if let Some(action) = deferred_action {
            ctx.request_repaint();
            self.apply_clip_action(action);
            self.flush_os_clipboard(ctx);
        }
        if add_text {
            ctx.request_repaint();
            self.add_text_layer();
        }
        actions
    }
}

impl eframe::App for ClipperApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let _frame_timer = crate::diagnostics::FrameGuard::begin();
        crate::diagnostics::phase("window & input");
        self.fit_window_to_monitor(ctx);
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let (mut hovering, mut dropped) = ctx.input(|i| {
            (
                !i.raw.hovered_files.is_empty(),
                i.raw
                    .dropped_files
                    .iter()
                    .filter_map(|f| f.path.clone())
                    .collect::<Vec<_>>(),
            )
        });
        // Native Wayland: winit reports no file drags, read them ourselves.
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut wayland_cursor = None;
        #[cfg(target_os = "linux")]
        {
            if !std::mem::replace(&mut self.wayland_drops_tried, true) {
                self.wayland_drops = crate::platform::wayland_drops(frame, ctx);
            }
            if let Some(drops) = &self.wayland_drops {
                if let Some((x, y)) = drops.hover() {
                    hovering = true;
                    // Surface coordinates are logical px; egui points add zoom.
                    let scale = ctx
                        .input(|i| i.viewport().native_pixels_per_point)
                        .unwrap_or(1.0)
                        / ctx.pixels_per_point();
                    wayland_cursor = Some(egui::pos2(x as f32 * scale, y as f32 * scale));
                }
                dropped.extend(drops.take());
            }
        }
        if hovering || !dropped.is_empty() {
            let cursor = wayland_cursor
                .or_else(|| crate::platform::drag_cursor(frame, ctx.pixels_per_point()))
                .or_else(|| ctx.pointer_latest_pos());
            if cursor.is_some() {
                self.file_hover_pos = cursor;
            }
            ctx.request_repaint();
        }
        if hovering {
            // Keep the last known name through frames where the OS stops
            // reporting the path mid-drag, so the ghost clip's label doesn't
            // flicker. Cleared when the drag ends.
            if let Some(name) = ctx.input(|i| {
                i.raw
                    .hovered_files
                    .iter()
                    .find_map(|f| f.path.as_ref())
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
            }) {
                self.file_hover_label = Some(name);
            }
        } else {
            self.file_hover_label = None;
        }
        self.file_hover = hovering;
        if !dropped.is_empty() {
            crate::diagnostics::phase("file drop import");
            let spot = self
                .file_hover_pos
                .and_then(|pos| self.timeline_drop.as_ref()?.spot(pos));
            match spot {
                Some((start, lane, index)) => self.drop_on_timeline(dropped, start, lane, index),
                None => self.import_dropped_media(dropped),
            }
            self.file_hover_pos = None;
        }
        // The Advanced timeline re-records its lanes every frame it draws.
        if !self
            .project
            .as_ref()
            .is_some_and(|p| p.mode == EditMode::MultiTrack)
        {
            self.timeline_drop = None;
        }
        crate::diagnostics::phase("updates & proxy");
        self.updater.poll();
        if self.proxy_handle.is_some()
            || matches!(self.updater.state, crate::updater::State::Working(_))
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        self.tick_proxy();
        crate::diagnostics::phase("live preview sync");
        self.tick_live_preview(ctx);
        crate::diagnostics::phase("audio mix");
        self.sync_audio_mix();
        crate::diagnostics::phase("layout & widgets");
        self.sync_clip_speed();

        // Pull current player state and use it to drive the playhead while
        // mpv is playing. Local state owns the playhead otherwise.
        let player_state = self.player.state();
        let has_file = player_state.loaded_file.is_some();
        let mpv_playing = has_file
            && !player_state.paused
            && !self
                .project
                .as_ref()
                .is_some_and(|p| p.mode == EditMode::MultiTrack);

        // While the user is dragging (or within ~300ms of a release) we
        // skip the mpv mirror — otherwise mpv's lagging time-pos events
        // would yank the playhead away from where the user is dragging it.
        let in_seek_cooldown = self
            .seek_cooldown_until
            .map(|t| std::time::Instant::now() < t)
            .unwrap_or(false);
        let user_owns_playhead = self.was_dragging_seek || in_seek_cooldown;

        if mpv_playing && !user_owns_playhead {
            // Collect the inputs we need without holding &mut self.project
            // across player calls (which take &self).
            let mode = self.project.as_ref().map(|p| p.mode);
            match mode {
                Some(EditMode::SimpleClip) => {
                    let project = self.project.as_mut().unwrap();
                    project.playhead_ms = player_state.position_ms;
                    // Stop at Out: pause + seek back to In when playback
                    // crosses the Out mark.
                    if let (Some(in_ms), Some(out_ms)) = (project.in_ms, project.out_ms) {
                        let lo = in_ms.min(out_ms);
                        let hi = in_ms.max(out_ms);
                        if project.playhead_ms >= hi {
                            let _ = self.player.set_paused(true);
                            project.playhead_ms = lo;
                            let _ = self.player.seek(lo);
                        }
                    }
                }
                Some(EditMode::MultiTrack) => {}
                None => {}
            }
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        // Reset per-frame drag flag; show_controls sets it when dragging.
        self.user_dragging_seek = false;
        // Mirror mpv-reported volume to the slider unless the user is
        // actively dragging it.
        if (player_state.volume - self.volume_ui).abs() > 0.5 {
            self.volume_ui = player_state.volume;
        }

        // Record playhead pre-UI so we can detect user-initiated seeks.
        let pre_playhead = self.project.as_ref().map(|p| p.playhead_ms);
        let actions = self.handle_shortcuts(ctx);
        if actions.undo {
            self.undo();
        }
        if actions.redo {
            self.redo();
        }
        if actions.toggle_play {
            self.toggle_play();
        }
        if actions.toggle_mute {
            let _ = self.player.toggle_mute();
        }

        if self.support_open {
            crate::diagnostics::phase("help window");
            self.show_support(ctx);
        }

        // Top bar
        egui::TopBottomPanel::top("top_bar")
            .frame(
                Frame::none()
                    .fill(theme::BG_HEADER)
                    .inner_margin(Margin::symmetric(8.0, 6.0))
                    .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                // A fixed-height row so the menus center on the tall switch.
                let row = egui::vec2(ui.available_width(), 42.0);
                ui.allocate_ui_with_layout(
                    row,
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        let mut want_open = false;
                        let mut want_save_edit = false;
                        let mut want_open_edit = false;
                        let mut want_settings = false;
                        let mut want_support = false;
                        let mut want_quit = false;
                        // One app menu behind the logo: everything File and Help held.
                        let update =
                            matches!(self.updater.state, crate::updater::State::Available(..));
                        // Only offer "Save Edit" when there's actually something
                        // to save — a loaded video, clips, or text.
                        let can_save = self.project.as_ref().is_some_and(|p| {
                            !p.clips.is_empty() || !p.texts.is_empty() || !p.assets.is_empty()
                        });
                        crate::widgets::app_menu_button(ui, update, 220.0, |ui| {
                            want_open =
                                crate::widgets::menu_item(ui, "Open Video…", None).clicked();
                            crate::widgets::menu_separator(ui);
                            want_open_edit =
                                crate::widgets::menu_item(ui, "Open Edit…", None).clicked();
                            if can_save {
                                want_save_edit = crate::widgets::menu_item(ui, "Save Edit…", None)
                                    .on_hover_text(
                                        "Saves your timeline to a file. It links to your source \
                                         videos — keep them where they are.",
                                    )
                                    .clicked();
                            }
                            crate::widgets::menu_separator(ui);
                            want_settings =
                                crate::widgets::menu_item(ui, "Settings…", None).clicked();
                            if crate::widgets::menu_item(ui, "Send logs…", None).clicked() {
                                want_support = true;
                            }
                            want_support |= crate::widgets::menu_item(
                                ui,
                                if update {
                                    "Install update…"
                                } else {
                                    "Help & updates…"
                                },
                                None,
                            )
                            .clicked();
                            crate::widgets::menu_separator(ui);
                            want_quit = crate::widgets::menu_item(ui, "Quit", None).clicked();
                            want_open
                                || want_open_edit
                                || want_save_edit
                                || want_settings
                                || want_support
                                || want_quit
                        });
                        if want_open {
                            self.open_file();
                        }
                        if want_open_edit {
                            self.open_edit();
                        }
                        if want_save_edit {
                            self.save_edit();
                        }
                        if want_settings {
                            self.settings_open = true;
                        }
                        if want_support {
                            self.support_open = true;
                        }
                        if want_quit {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }

                        // Mode switch, centered in the bar regardless of what
                        // sits on the left.
                        let mode = self.project.as_ref().map(|p| p.mode);
                        let options = [
                            (
                                "Simple Clip",
                                "Mark In/Out and export one range. Instant; single-cut workflow.",
                            ),
                            (
                                "Advanced",
                                "Multi-track editing: split, delete, layer video and audio, \
                             detach audio streams into their own lanes.",
                            ),
                        ];
                        let switch_w = 302.0;
                        let center = ui.max_rect().center().x;
                        let gap = (center - switch_w * 0.5 - ui.cursor().left()).max(8.0);
                        ui.add_space(gap);
                        let selected = usize::from(mode == Some(EditMode::MultiTrack));
                        if let Some(index) = crate::widgets::mode_switch(ui, options, selected) {
                            self.set_mode(if index == 0 {
                                EditMode::SimpleClip
                            } else {
                                EditMode::MultiTrack
                            });
                        }
                    },
                );
            });

        let advanced = self
            .project
            .as_ref()
            .is_some_and(|p| p.mode == EditMode::MultiTrack);
        let rows = self
            .project
            .as_ref()
            .map(|p| p.timeline_view().0.len())
            .unwrap_or(0);
        // One spare row under the lanes: room for a drag's new lane to open
        // without resizing the panel (and moving the lanes) mid-drag.
        let fit_rows = rows + 1;
        let panel_id = if advanced {
            egui::Id::new(("advanced_timeline", fit_rows))
        } else {
            egui::Id::new("simple_controls")
        };
        let mut panel = egui::TopBottomPanel::bottom(panel_id).frame(
            Frame::none()
                .fill(theme::BG_PANEL)
                .inner_margin(Margin::symmetric(12.0, 8.0)),
        );
        let fitted = fit_rows as f32 * 54.0 + 134.0;
        if self.layout_watch.timeline_id != Some(panel_id) {
            // A new row count: start from the fitted height plus the
            // user's offset, not a size this id remembered from earlier.
            ctx.data_mut(|d| d.remove::<egui::containers::panel::PanelState>(panel_id));
        }
        if advanced {
            let max = (ctx.available_rect().height() - 150.0).max(160.0);
            let extra = self.settings.layout.timeline_extra.unwrap_or(0.0);
            panel = panel
                .resizable(true)
                .default_height((fitted + extra).clamp(150.0, max))
                .height_range(150.0..=max);
        } else {
            panel = panel
                .default_height(360.0)
                .height_range(300.0..=(ctx.available_rect().height() - 130.0).max(360.0));
        }
        panel.show(ctx, |ui| {
            self.show_controls(ui);
            if !advanced && !self.status.is_empty() {
                ui.add_space(6.0);
                self.show_status_bar(ui);
            }
        });

        // Left: media list
        egui::SidePanel::left(MEDIA_PANEL)
            .resizable(true)
            .default_width(self.settings.layout.media_width.unwrap_or(200.0))
            .width_range(170.0..=300.0)
            .frame(
                Frame::none()
                    .fill(theme::BG_PANEL)
                    .inner_margin(Margin::same(12.0)),
            )
            .show(ctx, |ui| {
                self.show_media_bin(ui);
            });

        // Right: Edit panel. Shows whenever a clip is selected in
        // Advanced mode — click a clip to edit it, click empty lane (or
        // switch modes) and it goes away. No open/close ceremony.
        let edit_shown = self.project.as_ref().is_some_and(|p| {
            p.mode == EditMode::MultiTrack
                && (!p.selected_clips.is_empty() || p.selected_text.is_some())
        });
        if edit_shown {
            egui::SidePanel::right(EDIT_PANEL)
                .resizable(true)
                .default_width(self.settings.layout.edit_width.unwrap_or(300.0))
                .min_width(284.0)
                .frame(
                    Frame::none()
                        .fill(theme::BG_PANEL)
                        .inner_margin(Margin::same(12.0)),
                )
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("clip_edit_scroll")
                        .max_height(ui.available_height())
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                        )
                        .show(ui, |ui| {
                            if self
                                .project
                                .as_ref()
                                .is_some_and(|p| p.selected_text.is_some())
                            {
                                self.show_text_inspector(ui);
                            } else {
                                self.show_edit_panel(ui);
                            }
                            ui.add_space(12.0);
                        });
                });
        }

        self.remember_layout(ctx, panel_id, advanced.then_some(fitted), edit_shown);

        // Central: preview top-right, rest empty (room for future tracks/effects)
        egui::CentralPanel::default()
            .frame(
                Frame::none()
                    .fill(theme::BG_CANVAS)
                    .inner_margin(Margin::same(14.0)),
            )
            .show(ctx, |ui| {
                self.show_preview(ui);
            });

        // Export options modal (pre-export). Mutually exclusive with the
        // progress modal — once an export is running, the options modal is
        // forced closed.
        if self.export.is_some() {
            self.export_options_open = false;
        }
        if self.export_options_open {
            self.show_export_options_modal(ctx);
        }

        if self.settings_open {
            self.show_settings_modal(ctx);
        }

        // Export progress modal (during/after).
        if self.export.is_some() {
            self.show_export_modal(ctx);
            ctx.request_repaint_after(Duration::from_millis(80));
        }

        // Decide what kind of seek (if any) to issue this frame.
        //   - Currently dragging   → fast keyframe seek (cheap, snappy)
        //   - Just released drag  → final exact seek + start cooldown
        //   - Click without drag  → exact seek (normal click-to-seek)
        let post_playhead = self.project.as_ref().map(|p| p.playhead_ms);
        let drag_released = self.was_dragging_seek && !self.user_dragging_seek;
        let playhead_changed = matches!(
            (pre_playhead, post_playhead),
            (Some(a), Some(b)) if a != b
        );

        let post_src = self.playhead_to_src();
        if self.user_dragging_seek && playhead_changed {
            if let Some(src) = post_src {
                let _ = self.player.seek_fast(src);
            }
        } else if drag_released {
            if let Some(src) = post_src {
                let _ = self.player.seek(src);
            }
            self.seek_cooldown_until = Some(std::time::Instant::now() + Duration::from_millis(300));
        } else if playhead_changed {
            if let Some(src) = post_src {
                let _ = self.player.seek(src);
            }
        }
        let _ = post_playhead;

        // While the user is dragging the scrubber or timeline, force a
        // continuous repaint. egui's default is "repaint only on input
        // events", which means if the cursor pauses mid-drag the GL
        // paint callback also stops firing — even though mpv has been
        // seeking in the background and has a fresher frame ready. The
        // unconditional repaint here is what makes scrubbing feel like
        // a native video player instead of a slideshow.
        if self.user_dragging_seek {
            ctx.request_repaint();
        }

        self.was_dragging_seek = self.user_dragging_seek;
        release_mouse_focus(ctx);
    }

    /// Final shutdown hook. eframe calls this once the user has closed
    /// the window. If the user opted in, wipe the scrub-proxy cache so
    /// the next launch starts with a fresh disk footprint. We also
    /// cancel any in-flight transcode so the ffmpeg child doesn't keep
    /// running after our process exits.
    fn on_exit(&mut self, _gl: Option<&glow::Context>) {
        // Stop reading the Wayland display before winit closes it.
        #[cfg(target_os = "linux")]
        if let Some(mut drops) = self.wayland_drops.take() {
            drops.stop();
        }
        if let Some(gl) = _gl {
            self.live.destroy(gl);
        } else {
            self.live.clear();
        }
        if let Some(h) = self.proxy_handle.take() {
            h.cancel();
        }
        if self.settings.auto_clear_cache_on_close {
            match proxy::clear_cache() {
                Ok(freed) if freed > 0 => {
                    log::info!("auto-clear: freed {} from proxy cache", format_bytes(freed))
                }
                Ok(_) => log::info!("auto-clear: nothing to remove"),
                Err(e) => log::warn!("auto-clear failed: {e}"),
            }
        }
    }
}

impl ClipperApp {
    /// Right-side Edit panel. Appears automatically while a clip is
    /// selected in Advanced mode and reflects that clip. Settings act on
    /// the audio TRACK that owns the clip (or every linked audio partner
    /// track if a video clip is selected), so changes are immediately
    /// audible in preview and consistent between collapsed and detached
    /// states. The ✕ deselects, which hides the panel — clicking empty
    /// timeline does the same.
    fn show_edit_panel(&mut self, ui: &mut egui::Ui) {
        let mut want_close = false;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Edit")
                    .size(17.0)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let close = ui
                    .add(
                        egui::Button::new(RichText::new("✕").size(14.0).color(theme::TEXT_MUTED))
                            .fill(Color32::TRANSPARENT)
                            .rounding(Rounding::same(4.0))
                            .min_size(egui::vec2(28.0, 28.0)),
                    )
                    .on_hover_text("Deselect")
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if close.clicked() {
                    want_close = true;
                }
            });
        });
        ui.add_space(2.0);
        // Video clips: Frame / Animate / Playback tabs. Audio-only clips
        // only have Playback, so no tabs.
        let video = self
            .edited_clip()
            .is_some_and(|c| self.project.as_ref().is_some_and(|p| p.is_video(c.id)));
        let tab = if video {
            let width = ui.available_width() - 2.0;
            if let Some(tab) = crate::widgets::tab_bar(
                ui,
                "clip_tabs",
                &["Frame", "Animate", "Playback"],
                self.clip_tab,
                width,
            ) {
                self.clip_tab = tab;
            }
            ui.add_space(14.0);
            self.clip_tab
        } else {
            ui.add_space(8.0);
            2
        };
        match tab {
            0 => self.show_clip_frame(ui),
            1 => self.show_clip_animation(ui),
            _ => self.show_link_action(ui),
        }

        // Snapshot all data we need before touching `self.project` mutably.
        // The intermediate block scopes the borrow so the writes later
        // (push_undo, track / clip mutation) don't conflict.
        struct Snapshot {
            /// Which audio CLIPS this Edit affects. Gain is per-clip so
            /// one loud segment can be pulled down without touching the
            /// rest of the track. For an audio clip: just itself. For a
            /// linked video clip: every audio partner clip in that link
            /// group. For an unlinked video clip: none.
            audio_clip_ids: Vec<ClipId>,
            initial_gain: f32,
            /// Every clip whose speed should change together — the
            /// selected clip + every link partner. Speed must match
            /// across V/A or A/V sync drifts.
            speed_target_clip_ids: Vec<ClipId>,
            initial_speed: f32,
        }
        let snap: Option<Snapshot> = 'snap: {
            let Some(project) = self.project.as_ref() else {
                break 'snap None;
            };
            let Some(&clip_id) = project.selected_clips.iter().min() else {
                break 'snap None;
            };
            let Some(clip) = track::clip_by_id(&project.clips, clip_id) else {
                break 'snap None;
            };
            let track = project.tracks.iter().find(|t| t.id == clip.track_id);
            let kind = track.map(|t| t.kind);

            let mut audio_clip_ids: Vec<ClipId> = if kind == Some(TrackKind::Audio) {
                vec![clip_id]
            } else {
                project
                    .edit_ids(clip_id)
                    .into_iter()
                    .filter(|id| !project.is_video(*id))
                    .collect()
            };
            audio_clip_ids.sort_unstable();
            let initial_gain = audio_clip_ids
                .first()
                .and_then(|cid| track::clip_by_id(&project.clips, *cid))
                .map(|c| c.gain)
                .unwrap_or(1.0);
            // Speed applies to clip + link partners (so V/A stay synced).
            let speed_target_clip_ids: Vec<ClipId> =
                project.edit_ids(clip_id).into_iter().collect();
            Some(Snapshot {
                audio_clip_ids,
                initial_gain,
                speed_target_clip_ids,
                initial_speed: clip.speed,
            })
        };

        let Some(snap) = snap else {
            // Shouldn't happen (the panel only renders with a selection),
            // but stay graceful if the selected clip vanished mid-frame.
            ui.label(RichText::new("Select a clip on the timeline.").color(theme::TEXT_MUTED));
            return;
        };

        // ─────────── Audio gain ───────────
        if tab == 2 && !snap.audio_clip_ids.is_empty() {
            textui::section(ui, "Audio");
            let row_w = ui.available_width() - 2.0;
            let mut gain = snap.initial_gain;
            let resp = textui::slider_row(
                ui,
                "Gain",
                crate::widgets::Slim::new(&mut gain, 0.0..=2.0)
                    .step_by(0.01)
                    .fixed_decimals(2),
                row_w,
            );
            if resp.drag_started() || (resp.changed() && !resp.dragged()) {
                self.push_undo();
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (preset, label) in [
                    (0.0_f32, "Mute"),
                    (0.5, "-6 dB"),
                    (1.0, "1×"),
                    (1.5, "+3.5 dB"),
                ] {
                    let active = (gain - preset).abs() < 0.005;
                    if speed_preset_chip(ui, label, active).clicked() {
                        self.push_undo();
                        gain = preset;
                    }
                }
            });
            if (gain - snap.initial_gain).abs() > 0.0001 {
                if let Some(p) = self.project.as_mut() {
                    for cid in &snap.audio_clip_ids {
                        if let Some(c) = p.clips.iter_mut().find(|c| c.id == *cid) {
                            c.gain = gain.clamp(0.0, 2.0);
                        }
                    }
                }
            }
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);
        }

        // ─────────── Speed ───────────
        if tab == 2 {
            textui::section(ui, "Speed");
            let row_w = ui.available_width() - 2.0;
            let mut speed = snap.initial_speed;
            let speed_resp = textui::slider_row(
                ui,
                "Rate",
                crate::widgets::Slim::new(&mut speed, 0.25..=4.0)
                    .step_by(0.05)
                    .fixed_decimals(2)
                    .suffix("×"),
                row_w,
            )
            .on_hover_text(if snap.speed_target_clip_ids.len() > 1 {
                "Applies to the linked audio too, so they stay in sync"
            } else {
                "Playback speed of this clip"
            });
            if speed_resp.drag_started() || (speed_resp.changed() && !speed_resp.dragged()) {
                self.push_undo();
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (preset, label) in [(0.5_f32, "0.5×"), (1.0, "1×"), (2.0, "2×"), (4.0, "4×")]
                {
                    let active = (speed - preset).abs() < 0.001;
                    if speed_preset_chip(ui, label, active).clicked() {
                        self.push_undo();
                        speed = preset;
                    }
                }
            });
            if (speed - snap.initial_speed).abs() > 0.0001 {
                if let Some(p) = self.project.as_mut() {
                    for cid in &snap.speed_target_clip_ids {
                        if let Some(c) = p.clips.iter_mut().find(|c| c.id == *cid) {
                            c.speed = speed.clamp(0.25, 4.0);
                        }
                    }
                }
            }
        }

        if want_close {
            if let Some(p) = self.project.as_mut() {
                p.selected_clips.clear();
            }
        }
    }

    fn show_preview(&mut self, ui: &mut egui::Ui) {
        if self
            .project
            .as_ref()
            .is_some_and(|p| p.mode == EditMode::MultiTrack)
        {
            self.show_canvas(ui);
            return;
        }
        let avail = ui.available_rect_before_wrap();
        let aspect = match self.player.state().video_size {
            Some((w, h)) if w > 0 && h > 0 => w as f32 / h as f32,
            _ => 16.0 / 9.0,
        };

        // Reserve space at the bottom of the central panel for the Pop
        // Out + Volume controls row that sits beneath the preview. Without
        // this, an aspect-locked preview can grow to the full panel height
        // and push the controls row off-screen (the bug visible in image 6).
        let controls_h = 36.0_f32;
        let controls_gap = 6.0_f32;
        let reserved_below = controls_h + controls_gap + 2.0;
        let avail_h_for_preview = (avail.height() - reserved_below).max(80.0);

        // Largest preview that fits in (avail.width, avail_h_for_preview),
        // locked to source aspect.
        let max_w_by_height = avail_h_for_preview * aspect;
        let default_w = avail.width().min(max_w_by_height);
        let current_w = self.preview_width.unwrap_or(default_w);
        let max_w = avail.width().min(max_w_by_height).max(1.0);
        let pw = current_w.clamp(280.0_f32.min(max_w), max_w);
        let ph = pw / aspect;

        // Center the preview horizontally in the available width — keeps
        // empty space balanced on both sides when the panel is wider than
        // the aspect-locked frame.
        let preview_x = avail.center().x - pw * 0.5;
        let preview_rect =
            egui::Rect::from_min_size(egui::pos2(preview_x, avail.top()), egui::vec2(pw, ph));

        // Render preview frame
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(preview_rect)
                .layout(egui::Layout::top_down(egui::Align::LEFT)),
        );
        Frame::none()
            .fill(theme::BG_PREVIEW)
            .rounding(Rounding::same(8.0))
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .show(&mut child, |ui| {
                ui.set_min_size(preview_rect.size());
                ui.set_max_size(preview_rect.size());
                if self.project.is_none()
                    || self
                        .project
                        .as_ref()
                        .is_some_and(|p| p.source.as_os_str().is_empty())
                {
                    ui.allocate_ui_with_layout(
                        preview_rect.size(),
                        egui::Layout::centered_and_justified(egui::Direction::TopDown),
                        |ui| {
                            ui.label(
                                RichText::new("No media")
                                    .color(theme::TEXT_MUTED)
                                    .size(13.0),
                            );
                        },
                    );
                    return;
                }
                let (rect, _) = ui.allocate_exact_size(preview_rect.size(), egui::Sense::hover());
                // In Advanced mode, the playhead can sit in a gap between
                // clips on V1 (e.g. after split + delete). The export bakes
                // those gaps as black, so the preview matches by painting
                // black instead of leaving mpv's stale frame on screen.
                let in_v1_gap = self.project.as_ref().is_some_and(|p| {
                    p.mode == EditMode::MultiTrack
                        && !p.needs_composition()
                        && p.first_video_track().is_some_and(|v| {
                            track::clip_on_track_at(&p.clips, v, p.playhead_ms).is_none()
                        })
                });
                if in_v1_gap {
                    ui.painter()
                        .rect_filled(rect, Rounding::same(0.0), Color32::BLACK);
                } else {
                    let player = self.player.clone();
                    let video_fbo = self.video_fbo.clone();
                    let callback = egui::PaintCallback {
                        rect,
                        callback: Arc::new(egui_glow::CallbackFn::new(move |info, painter| {
                            paint_mpv(&player, &video_fbo, info, painter);
                        })),
                    };
                    ui.painter().add(callback);
                }
            });

        // Preview-local controls row directly under the preview frame:
        // pop out + volume. These only affect playback, not editing, so
        // they live with the preview rather than in the bottom toolbar.
        let player_state = self.player.state();
        let controls_rect = egui::Rect::from_min_size(
            egui::pos2(preview_rect.left(), preview_rect.bottom() + controls_gap),
            egui::vec2(pw, controls_h),
        );
        let mut controls_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(controls_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        controls_ui.set_min_size(controls_rect.size());

        let mut want_popout = false;
        let mut want_mute = false;
        let mut new_volume: Option<f64> = None;
        controls_ui.horizontal(|ui| {
            if secondary_button(ui, "⧉  Pop Out", true)
                .on_hover_text(
                    "Open this video in a separate mpv window\n\
                                (the embedded preview keeps working)",
                )
                .clicked()
            {
                want_popout = true;
            }
            ui.separator();
            let mute_label = if player_state.muted { "🔇" } else { "🔊" };
            if ui.button(mute_label).on_hover_text("Mute (M)").clicked() {
                want_mute = true;
            }
            let vol_response = ui
                .scope(|ui| {
                    ui.spacing_mut().slider_width = 160.0;
                    ui.add(
                        crate::widgets::Slim::new(&mut self.volume_ui, 0.0..=130.0)
                            .show_value(false),
                    )
                })
                .inner;
            if vol_response.changed() {
                new_volume = Some(self.volume_ui);
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("{:.0}", self.volume_ui))
                    .monospace()
                    .color(theme::TEXT_MUTED)
                    .small(),
            );
        });
        if want_popout {
            if let Some(project) = &self.project {
                let start = project.playhead_ms as f64 / 1000.0;
                let _ = crate::platform::command("mpv")
                    .arg(format!("--start={start:.3}"))
                    .arg(&project.source)
                    .spawn();
            }
        }
        if want_mute {
            let _ = self.player.toggle_mute();
        }
        if let Some(v) = new_volume {
            let _ = self.player.set_volume(v);
        }

        // Resize grip at the bottom-left corner. Drag down/left to grow,
        // up/right to shrink. Aspect-ratio locked via width.
        let grip_size = 22.0;
        let grip_rect = egui::Rect::from_min_size(
            egui::pos2(preview_rect.left(), preview_rect.bottom() - grip_size),
            egui::vec2(grip_size, grip_size),
        );
        let grip_resp = ui.interact(
            grip_rect,
            egui::Id::new("preview_resize_grip"),
            egui::Sense::drag(),
        );
        if grip_resp.dragged() {
            let delta = grip_resp.drag_delta();
            // Down (delta.y > 0) and Left (delta.x < 0) both grow.
            let dw = delta.y - delta.x;
            // Same height-for-preview cap used above — keeps the resize
            // grip from growing the preview into the controls row.
            self.preview_width = Some(
                (self.preview_width.unwrap_or(default_w) + dw).clamp(280.0_f32.min(max_w), max_w),
            );
        }
        // Draw the grip glyph (three diagonal lines, bottom-left corner)
        let grip_painter = ui.painter_at(grip_rect);
        let grip_color = if grip_resp.hovered() || grip_resp.dragged() {
            theme::ACCENT
        } else {
            theme::TEXT_MUTED.linear_multiply(0.7)
        };
        for i in 0..3 {
            let off = 5.0 + (i as f32) * 4.0;
            grip_painter.line_segment(
                [
                    egui::pos2(grip_rect.left() + 3.0, grip_rect.bottom() - 3.0 - off),
                    egui::pos2(grip_rect.left() + 3.0 + off, grip_rect.bottom() - 3.0),
                ],
                Stroke::new(1.5_f32, grip_color),
            );
        }
        if grip_resp.hovered() || grip_resp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeSouthWest);
        }
    }

    fn show_controls(&mut self, ui: &mut egui::Ui) {
        if self
            .project
            .as_ref()
            .is_some_and(|p| p.mode == EditMode::MultiTrack)
        {
            self.show_editor_timeline(ui);
            return;
        }
        let mut want_open = false;
        let mut want_play = false;
        let mut want_export = false;
        let mut dragging_any = false;
        let mut clip_action: Option<ClipAction> = None;
        let player_state = self.player.state();
        let is_playing = player_state.loaded_file.is_some() && !player_state.paused;

        let mut want_mute_track: Option<TrackId> = None;
        let mut want_toggle_simple_mute = false;
        let mut want_toggle_linked_audio = false;
        // Pending selection change from the timeline widget. None outer
        // means "no change this frame"; Some(SelectionChange::*) describes
        // what to do.
        let mut want_selection: Option<SelectionChange> = None;
        let mut clip_drag_started: Option<(ClipId, f32)> = None;
        let mut clip_drag_delta: Option<(ClipId, i64)> = None;
        let mut clip_drag_ended: bool = false;
        if let Some(project) = &mut self.project {
            let mode = project.mode;
            // Display length stays put when clips are deleted — the canvas
            // is static so the user sees gaps instead of a collapsing rail.
            let cut_duration = project.canvas_length_ms();
            let scrubber_duration = match mode {
                EditMode::SimpleClip => project.media.duration_ms,
                EditMode::MultiTrack => cut_duration,
            };
            let mut tl_state = TimelineState {
                duration_ms: scrubber_duration,
                playhead_ms: project.playhead_ms,
                in_ms: if mode == EditMode::SimpleClip {
                    project.in_ms
                } else {
                    None
                },
                out_ms: if mode == EditMode::SimpleClip {
                    project.out_ms
                } else {
                    None
                },
                audio_muted: project.simple_audio_muted,
            };

            // Playhead readout above the timeline — large monospace
            // figures so the user can read the current frame at a
            // glance. For Advanced mode the total tracks the rightmost
            // clip-end (live), so editing reshapes the "/ 12:34" half
            // even though the timeline canvas itself stays put.
            let display_total = match mode {
                EditMode::SimpleClip => project.media.duration_ms,
                EditMode::MultiTrack => project.content_end_ms(),
            };
            show_playhead_readout(ui, project.playhead_ms, display_total);
            ui.add_space(6.0);

            // Scrubber row: Play button + slim progress bar
            ui.horizontal(|ui| {
                if crate::widgets::play_button(ui, is_playing)
                    .on_hover_text("Play / pause  ·  Space")
                    .clicked()
                {
                    want_play = true;
                }
                let scrubber_out = timeline::scrubber(ui, &mut tl_state);
                dragging_any |= scrubber_out.dragging;
            });

            ui.add_space(4.0);

            // Main timeline — different widget per mode.
            match mode {
                EditMode::SimpleClip => {
                    let (_, tl_out) = timeline::show(ui, &mut tl_state);
                    dragging_any |= tl_out.dragging;
                    project.playhead_ms = tl_state.playhead_ms;
                    if tl_out.mute_toggled {
                        want_toggle_simple_mute = true;
                    }
                }
                EditMode::MultiTrack => {
                    project.playhead_ms = tl_state.playhead_ms;
                    let mut mt_state = timeline::MultiTrackTimelineState {
                        tracks: &project.tracks,
                        clips: &project.clips,
                        playhead_cut_ms: project.playhead_ms,
                        cut_duration_ms: cut_duration,
                        selected_clips: &project.selected_clips,
                    };
                    let (_, mt_out) = egui::ScrollArea::vertical()
                        .id_salt("layer_timeline")
                        .max_height(220.0)
                        .show(ui, |ui| timeline::show_multitrack(ui, &mut mt_state))
                        .inner;
                    dragging_any |= mt_out.dragging;
                    project.playhead_ms = mt_state.playhead_cut_ms;
                    want_mute_track = mt_out.mute_toggled;
                    if let Some(c) = mt_out.clicked_clip {
                        want_selection = Some(if c.additive {
                            SelectionChange::Toggle(c.id)
                        } else {
                            SelectionChange::ReplaceWith(c.id)
                        });
                    } else if mt_out.clicked_empty {
                        want_selection = Some(SelectionChange::Clear);
                    }
                    clip_drag_started = mt_out.clip_drag_started;
                    clip_drag_delta = mt_out.clip_drag_delta;
                    clip_drag_ended = mt_out.clip_drag_ended;
                    if mt_out.linked_audio_mute_toggled {
                        want_toggle_linked_audio = true;
                    }
                }
            }

            ui.add_space(8.0);

            // Info row — different stats per mode.
            match mode {
                EditMode::SimpleClip => {
                    show_simpleclip_info(ui, project);
                }
                EditMode::MultiTrack => {
                    show_multitrack_info(ui, project, cut_duration);
                }
            }

            ui.add_space(8.0);

            // Action row.
            ui.horizontal(|ui| match mode {
                EditMode::SimpleClip => {
                    if accent_button(ui, "Set In  (I)", theme::ACCENT_IN, true).clicked() {
                        clip_action = Some(ClipAction::SetIn);
                    }
                    if accent_button(ui, "Set Out  (O)", theme::ACCENT_OUT, true).clicked() {
                        clip_action = Some(ClipAction::SetOut);
                    }
                    if secondary_button(ui, "Clear", true).clicked() {
                        clip_action = Some(ClipAction::Clear);
                    }

                    let can_export = project.in_ms.is_some()
                        && project.out_ms.is_some()
                        && self.export.is_none();

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if primary_button(ui, "Export Clip…", can_export).clicked() {
                            want_export = true;
                        }
                    });
                }
                EditMode::MultiTrack => {
                    let can_split = !project.clips.is_empty()
                        && project.playhead_ms > 0
                        && project.playhead_ms < cut_duration;
                    if accent_button(ui, "Split  (S)", theme::ACCENT_OUT, can_split)
                        .on_hover_text("Split every clip the playhead is on")
                        .clicked()
                    {
                        clip_action = Some(ClipAction::Split);
                    }
                    let can_delete = !project.clips.is_empty()
                        && (!project.selected_clips.is_empty()
                            || project.first_video_track().is_some());
                    if accent_button(ui, "Delete  (Del)", theme::ACCENT_ERR, can_delete)
                        .on_hover_text("Delete the selected clip(s) + linked partners")
                        .clicked()
                    {
                        clip_action = Some(ClipAction::DeleteSelected);
                    }
                    let can_detach = project.selected_clips.iter().any(|id| {
                        track::clip_by_id(&project.clips, *id).is_some_and(|c| c.link.is_some())
                    });
                    if secondary_button(ui, "Detach Audio  (D)", can_detach)
                        .on_hover_text("Detach the selected clip(s) — exposes their audio lanes")
                        .clicked()
                    {
                        clip_action = Some(ClipAction::DetachSelected);
                    }

                    let can_export = !project.clips.is_empty() && self.export.is_none();

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if primary_button(ui, "Export Cut…", can_export).clicked() {
                            want_export = true;
                        }
                    });
                }
            });
        } else {
            ui.vertical_centered(|ui| {
                ui.add_space(8.0);
                if primary_button(ui, "Open Video…", true).clicked() {
                    want_open = true;
                }
                ui.add_space(8.0);
            });
        }

        if want_open {
            self.open_file();
        }
        if want_play {
            self.toggle_play();
        }
        if want_export {
            self.open_export_options();
        }
        if let Some(action) = clip_action {
            self.apply_clip_action(action);
        }
        // Selection change from the multi-track widget (a click on a clip
        // selects it; a click on bare lane clears the selection).
        // Clip drag — push_undo + open a session on the frame the drag
        // begins, apply per-frame deltas through the snap-aware handler,
        // then clear the session on drag end.
        if let Some((id, cut_per_px)) = clip_drag_started {
            self.push_undo();
            if let Some(p) = self.project.as_ref() {
                if let Some(primary) = track::clip_by_id(&p.clips, id) {
                    self.clip_drag_session = Some(ClipDragSession {
                        primary: id,
                        cut_per_px,
                        intended_cut: primary.cut_start_ms,
                        snapped_to: None,
                    });
                }
            }
        }
        if let Some((id, delta_ms)) = clip_drag_delta {
            self.apply_clip_drag(id, delta_ms);
        }
        if clip_drag_ended {
            self.clip_drag_session = None;
        }
        if let Some(change) = want_selection {
            if let Some(p) = &mut self.project {
                match change {
                    SelectionChange::ReplaceWith(id) => {
                        p.selected_clips.clear();
                        p.selected_clips.insert(id);
                    }
                    SelectionChange::Toggle(id) => {
                        if !p.selected_clips.remove(&id) {
                            p.selected_clips.insert(id);
                        }
                    }
                    SelectionChange::Clear => {
                        p.selected_clips.clear();
                    }
                }
            }
        }
        // Mute toggle from a track header — undoable.
        if let Some(track_id) = want_mute_track {
            self.push_undo();
            if let Some(p) = &mut self.project {
                if let Some(t) = p.tracks.iter_mut().find(|t| t.id == track_id) {
                    t.muted = !t.muted;
                }
            }
        }
        // Simple Clip V1 mute toggle.
        if want_toggle_simple_mute {
            self.push_undo();
            if let Some(p) = &mut self.project {
                p.simple_audio_muted = !p.simple_audio_muted;
            }
        }
        // Advanced V1 mute (collapsed-audio state) — toggles every audio
        // track's muted flag together. If they're mixed currently, force
        // them all to muted; otherwise unmute all.
        if want_toggle_linked_audio {
            self.push_undo();
            if let Some(p) = &mut self.project {
                let all_muted = p
                    .tracks
                    .iter()
                    .filter(|t| t.kind == TrackKind::Audio)
                    .all(|t| t.muted);
                let new_muted = !all_muted;
                for t in p.tracks.iter_mut().filter(|t| t.kind == TrackKind::Audio) {
                    t.muted = new_muted;
                }
            }
        }
        self.user_dragging_seek = dragging_any;
    }

    fn show_status_bar(&self, ui: &mut egui::Ui) {
        Frame::none()
            .fill(theme::BG_STATUS)
            .rounding(Rounding::same(6.0))
            .inner_margin(Margin::symmetric(14.0, 8.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&self.status)
                                .size(12.5)
                                .color(theme::TEXT_PRIMARY),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&self.status);
                });
            });
    }

    /// File → Settings modal. Houses preferences that persist across
    /// runs in `~/.config/halo-clipper/config.json`: proxy quality,
    /// cache auto-clear, and a manual cache-clear button.
    fn show_settings_modal(&mut self, ctx: &egui::Context) {
        let screen = ctx.screen_rect();
        ctx.layer_painter(egui::LayerId::new(
            egui::Order::Background,
            egui::Id::new("settings_dim"),
        ))
        .rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(0, 0, 0, 140));

        let mut close = false;
        let cache_bytes = proxy::cache_size_bytes();

        egui::Window::new("settings_modal")
            .title_bar(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .fixed_size([560.0, 470.0])
            .frame(
                Frame::window(&ctx.style())
                    .fill(theme::BG_MODAL)
                    .rounding(Rounding::same(12.0))
                    .stroke(Stroke::new(1.0_f32, theme::BORDER))
                    .inner_margin(Margin::same(28.0)),
            )
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Settings")
                        .size(24.0)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Saved to ~/.config/halo-clipper/config.json")
                        .size(12.0)
                        .color(theme::TEXT_MUTED),
                );
                ui.add_space(22.0);

                ui.label(
                    RichText::new("Scrub proxy quality")
                        .size(14.5)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.radio_value(
                        &mut self.settings.proxy_quality,
                        ProxyQuality::Standard,
                        RichText::new("Standard").size(13.0),
                    )
                    .on_hover_text(
                        "Keyframe every 12 frames — small proxies, scrubs land \
                         within a fraction of a second of the pointer.",
                    );
                    ui.radio_value(
                        &mut self.settings.proxy_quality,
                        ProxyQuality::AllIntra,
                        RichText::new("All-intra (frame-exact)").size(13.0),
                    )
                    .on_hover_text(
                        "Every frame is a keyframe — scrubs land exactly where \
                         you point, but proxies are several times larger and \
                         slower to generate.",
                    );
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Applies to the next video you open. Existing proxies \
                         for the other profile stay cached.",
                    )
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
                );

                ui.add_space(18.0);
                ui.separator();
                ui.add_space(18.0);

                ui.label(
                    RichText::new("Scrub proxy cache")
                        .size(14.5)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                ui.add_space(6.0);

                // Auto-clear toggle.
                let mut toggle = self.settings.auto_clear_cache_on_close;
                let resp = ui.add(egui::Checkbox::new(
                    &mut toggle,
                    RichText::new("Clear cache automatically when I close the app")
                        .size(13.0)
                        .color(theme::TEXT_PRIMARY),
                ));
                if resp.changed() {
                    self.settings.auto_clear_cache_on_close = toggle;
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Off (default): proxies stay cached so re-opening the same \
                         clip is instant. On: free the disk space when you quit.",
                    )
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
                );

                ui.add_space(18.0);
                ui.separator();
                ui.add_space(18.0);

                // Manual clear row.
                ui.label(
                    RichText::new(format!("Cache size on disk: {}", format_bytes(cache_bytes)))
                        .size(13.0)
                        .color(theme::TEXT_PRIMARY)
                        .monospace(),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let has_cache = cache_bytes > 0;
                    if secondary_button(ui, "Clear cache now", has_cache).clicked() {
                        match proxy::clear_cache() {
                            Ok(freed) => {
                                self.status = format!(
                                    "Scrub-proxy cache cleared ({} freed).",
                                    format_bytes(freed),
                                );
                            }
                            Err(e) => {
                                log::warn!("clear_cache failed: {e}");
                                self.status = "Could not clear proxy cache — see log.".into();
                            }
                        }
                    }
                });

                ui.add_space(18.0);
                ui.label(
                    RichText::new("Layout")
                        .size(15.0)
                        .color(theme::TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Panel sizes you drag are remembered.")
                        .size(13.0)
                        .color(theme::TEXT_MUTED),
                );
                ui.add_space(8.0);
                let custom = self.settings.layout != PanelLayout::default();
                if secondary_button(ui, "Reset panel sizes", custom).clicked() {
                    self.reset_layout(ui.ctx());
                }

                ui.add_space(18.0);
                ui.separator();
                ui.add_space(14.0);

                ui.horizontal(|ui| {
                    let cancel_btn = egui::Button::new(
                        RichText::new("Cancel")
                            .size(14.0)
                            .color(theme::TEXT_PRIMARY),
                    )
                    .rounding(Rounding::same(6.0))
                    .min_size(egui::vec2(110.0, 34.0));
                    if ui
                        .add(cancel_btn)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        // Cancel reverts in-memory changes by re-loading
                        // from disk; user expects "X out" to discard.
                        self.settings = Settings::load();
                        close = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if primary_button(ui, "Save", true).clicked() {
                            if let Err(e) = self.settings.save() {
                                log::warn!("settings save failed: {e:#}");
                                self.status = "Could not save settings — see log.".into();
                            } else {
                                self.status = "Settings saved.".into();
                            }
                            close = true;
                        }
                    });
                });
            });

        if close {
            self.settings_open = false;
        }
    }

    /// The default 1280x800 window is taller than a 1366x768 laptop
    /// screen, which pushed the timeline and Export button off the bottom.
    /// Once the monitor size is known, maximize if the window doesn't fit.
    fn fit_window_to_monitor(&mut self, ctx: &egui::Context) {
        if self.window_fit_checked {
            return;
        }
        let (monitor, outer) = ctx.input(|i| {
            let vp = i.viewport();
            (vp.monitor_size, vp.outer_rect)
        });
        let Some(monitor) = monitor else {
            return; // not reported yet; try again next frame
        };
        self.window_fit_checked = true;
        let outer = outer.map(|r| r.size()).unwrap_or(egui::vec2(1280.0, 830.0));
        // Leave room for the taskbar / panels.
        if outer.x > monitor.x || outer.y > monitor.y - 40.0 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
        }
    }

    /// Pre-export options modal. Two top-level modes — **Auto**
    /// (decides copy vs re-encode based on what was modified) and
    /// **Custom** (resolution / codec / bitrate / advanced unlock).
    /// "Begin Export" closes the modal and runs start_export().
    fn show_export_options_modal(&mut self, ctx: &egui::Context) {
        let screen = ctx.screen_rect();
        ctx.layer_painter(egui::LayerId::new(
            egui::Order::Background,
            egui::Id::new("export_opts_dim"),
        ))
        .rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(0, 0, 0, 140));

        let mut begin = false;
        let mut cancel = false;
        let mut next_mode = self.export_mode;
        // The window sizes to its content (no reserved empty space) and the
        // body scrolls only when the screen is too short for it.
        const MODAL_WIDTH: f32 = 540.0;
        const MARGIN: f32 = 22.0;
        // Header (title + mode switch + description) and footer heights.
        const HEADER_HEIGHT: f32 = 26.0 + 12.0 + 30.0 + 8.0 + 18.0 + 12.0;
        const FOOTER_HEIGHT: f32 = 12.0 + 1.0 + 12.0 + 34.0 + 6.0;
        // A fixed top edge (where a typical ~640 px modal would start), so
        // switching modes grows the window downward instead of moving the
        // mode switch out from under the pointer.
        let top = ((screen.height() - 640.0) / 2.0).max(24.0);
        let max_body =
            (screen.height() - top - 24.0 - 2.0 * MARGIN - HEADER_HEIGHT - FOOTER_HEIGHT)
                .max(120.0);

        egui::Window::new("export_options_modal")
            .title_bar(false)
            .anchor(Align2::CENTER_TOP, [0.0, top])
            .collapsible(false)
            .resizable(false)
            .min_width(MODAL_WIDTH)
            .max_width(MODAL_WIDTH)
            .frame(
                Frame::window(&ctx.style())
                    .fill(theme::BG_MODAL)
                    .rounding(Rounding::same(12.0))
                    .stroke(Stroke::new(1.0_f32, theme::BORDER))
                    .inner_margin(Margin::same(MARGIN)),
            )
            .show(ctx, |ui| {
                ui.set_width(MODAL_WIDTH);
                ui.label(
                    RichText::new("Export")
                        .font(theme::semibold(20.0))
                        .color(theme::TEXT_PRIMARY),
                );
                ui.add_space(12.0);
                let modes = [
                    (
                        ExportMode::Auto,
                        "Auto",
                        "Keeps source quality; copies without re-encoding when nothing changed.",
                    ),
                    (
                        ExportMode::Discord,
                        "Discord",
                        "Fits under a Discord upload limit.",
                    ),
                    (
                        ExportMode::Custom,
                        "Custom",
                        "Choose resolution, codec, quality and frame rate.",
                    ),
                ];
                let options: Vec<(&str, &str)> = modes.iter().map(|m| (m.1, "")).collect();
                let selected = modes.iter().position(|m| m.0 == next_mode).unwrap_or(0);
                if let Some(i) = crate::widgets::segmented_fill(
                    ui,
                    "export_mode",
                    &options,
                    selected,
                    MODAL_WIDTH,
                ) {
                    next_mode = modes[i].0;
                }
                ui.add_space(8.0);
                let blurb = modes
                    .iter()
                    .find(|m| m.0 == next_mode)
                    .map(|m| m.2)
                    .unwrap_or_default();
                ui.label(RichText::new(blurb).size(12.5).color(theme::TEXT_MUTED));
                ui.add_space(12.0);

                egui::ScrollArea::vertical()
                    .id_salt("export_options_body")
                    .max_height(max_body)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        // Per-mode sub-panel.
                        match next_mode {
                            ExportMode::Discord => self.show_discord_nitro_panel(ui),
                            ExportMode::Custom => self.show_custom_encode_panel(ui),
                            ExportMode::Auto => self.show_auto_panel(ui),
                        }
                    });

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(12.0);

                ui.horizontal(|ui| {
                    let cancel_btn = egui::Button::new(
                        RichText::new("Cancel")
                            .size(14.0)
                            .color(theme::TEXT_PRIMARY),
                    )
                    .rounding(Rounding::same(6.0))
                    .min_size(egui::vec2(110.0, 34.0));
                    if ui
                        .add(cancel_btn)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        cancel = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if primary_button(ui, "Begin Export", true).clicked() {
                            begin = true;
                        }
                    });
                });
            });

        self.export_mode = next_mode;
        if cancel {
            self.export_options_open = false;
            self.auto_preview = None;
        }
        if begin {
            self.export_options_open = false;
            self.auto_preview = None;
            self.start_export();
        }
    }

    /// Opens the export window. Both modes' Export buttons go through here,
    /// so the Auto tab's plan is always worked out for what's being exported.
    pub(super) fn open_export_options(&mut self) {
        self.export_options_open = true;
        self.auto_preview = self.compute_auto_preview();
    }

    /// Works out what Auto mode will produce for the current project:
    /// stream copy vs re-encode (mirroring the decision in
    /// [`start_export`]), the concrete output settings, and an estimated
    /// file size. Runs an ffprobe keyframe check and stats the source, so
    /// it's called once when the modal opens, not every frame.
    fn compute_auto_preview(&self) -> Option<AutoPreview> {
        let project = self.project.as_ref()?;
        let media = project.canvas_media();
        let (src_w, src_h) = (media.width, media.height);
        let cut_ms = self.cut_duration_ms_for_export(project);

        // Source bytes-per-millisecond drives the size estimate. For a
        // stream copy the output is that slice of the source, so the
        // estimate is tight; for a re-encode it's a ballpark (CRF targets
        // quality, not size), which the caller flags as such.
        let total_ms = project.media.duration_ms.max(1);
        let src_bytes = std::fs::metadata(&project.source).map(|m| m.len()).ok();
        let human = |bytes: f64| {
            let mb = bytes / 1_048_576.0;
            if mb >= 1024.0 {
                format!("{:.2} GB", mb / 1024.0)
            } else {
                format!("{mb:.0} MB")
            }
        };
        let size_fact = |scale: f64| {
            src_bytes.map(|b| {
                format!(
                    "≈ {}",
                    human(b as f64 * cut_ms as f64 / total_ms as f64 * scale)
                )
            })
        };

        let fps_label = if media.fps > 0.0 {
            format!("{:.0} fps", media.fps)
        } else {
            "source fps".into()
        };
        let length = format!("{}:{:02}", cut_ms / 60_000, (cut_ms % 60_000) / 1000);

        // Mirror start_export()'s copy-vs-encode decision exactly.
        let (copy, reason, warning) = match project.mode {
            EditMode::SimpleClip => match (project.in_ms, project.out_ms) {
                (Some(a), Some(b)) => {
                    let aligned = !self.resolve_smart_cut(&project.source, a.min(b)).0;
                    if aligned {
                        (
                            true,
                            "Nothing was re-timed and the In point lands on a keyframe, so \
                             the clip is copied straight out — no quality loss, near-instant."
                                .to_string(),
                            None,
                        )
                    } else {
                        (
                            false,
                            "The In point isn't on a keyframe, so the clip is re-encoded to \
                             cut exactly where you set it."
                                .to_string(),
                            None,
                        )
                    }
                }
                _ => (
                    false,
                    "Re-encodes at source quality.".to_string(),
                    Some("Set an In and Out point to see the exact plan.".to_string()),
                ),
            },
            EditMode::MultiTrack => (
                false,
                "The timeline has layers or edits, so frames are re-rendered through the \
                 filter graph and re-encoded at source quality."
                    .to_string(),
                None,
            ),
        };

        let mut facts: Vec<(&'static str, String)> = Vec::new();
        let headline = if copy {
            facts.push((
                "Video",
                format!(
                    "Original {} · {}×{} · {}",
                    media.video_codec.to_uppercase(),
                    src_w,
                    src_h,
                    fps_label
                ),
            ));
            facts.push(("Audio", "Copied as-is".into()));
            facts.push(("Length", length));
            if let Some(s) = size_fact(1.0) {
                facts.push(("Size", s));
            }
            "Stream copy — no re-encode".to_string()
        } else {
            facts.push(("Video", format!("H.264 · {src_w}×{src_h} · {fps_label}")));
            facts.push(("Audio", "AAC 192 kbps".into()));
            facts.push(("Length", length));
            if let Some(s) = size_fact(1.0) {
                facts.push(("Size", s));
            }
            "Re-encode — H.264, CRF 18 (visually lossless)".to_string()
        };

        Some(AutoPreview {
            headline,
            reason,
            facts,
            size_estimated: !copy,
            warning,
        })
    }

    /// Renders the Auto mode body: the verdict, why, and a summary card
    /// of the concrete settings and projected size.
    fn show_auto_panel(&mut self, ui: &mut egui::Ui) {
        let Some(preview) = self.auto_preview.as_ref() else {
            ui.label(RichText::new("Open a video first.").color(theme::TEXT_MUTED));
            return;
        };

        ui.label(
            RichText::new(&preview.headline)
                .font(theme::medium(14.0))
                .color(theme::TEXT_PRIMARY),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(&preview.reason)
                .size(12.5)
                .color(theme::TEXT_MUTED),
        );
        ui.add_space(12.0);

        Frame::none()
            .fill(theme::BG_BUTTON)
            .rounding(Rounding::same(8.0))
            .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
            .inner_margin(Margin::symmetric(14.0, 12.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let fact = |ui: &mut egui::Ui, label: &str, value: &str| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new(label).size(11.0).color(theme::TEXT_MUTED));
                        ui.label(
                            RichText::new(value)
                                .font(theme::mono(12.5))
                                .color(theme::TEXT_PRIMARY),
                        );
                    });
                };
                egui::Grid::new("auto_plan_stats")
                    .num_columns(2)
                    .min_col_width((ui.available_width() - 16.0) / 2.0)
                    .spacing([16.0, 10.0])
                    .show(ui, |ui| {
                        for (i, (label, value)) in preview.facts.iter().enumerate() {
                            fact(ui, label, value);
                            if i % 2 == 1 {
                                ui.end_row();
                            }
                        }
                        if preview.facts.len() % 2 == 1 {
                            ui.end_row();
                        }
                    });
            });

        if preview.size_estimated {
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "Size is an estimate — a quality-based (CRF) encode, so the real file \
                     tracks how much motion the footage has.",
                )
                .size(11.5)
                .color(theme::TEXT_MUTED),
            );
        }
        if let Some(warning) = &preview.warning {
            ui.add_space(8.0);
            ui.label(
                RichText::new(warning)
                    .size(12.0)
                    .color(theme::ACCENT_ERR.linear_multiply(0.85)),
            );
        }
    }

    /// Stats panel for Discord mode. Recomputes the target bitrate /
    /// resolution from the current cut duration each frame so the user
    /// sees what's about to encode without having to commit.
    fn show_discord_nitro_panel(&mut self, ui: &mut egui::Ui) {
        let Some(project) = self.project.as_ref() else {
            ui.label(RichText::new("Open a video first.").color(theme::TEXT_MUTED));
            return;
        };
        let duration_ms = self.cut_duration_ms_for_export(project);

        // ── Target size: tier chips beside the label, slider under ──
        let width = ui.available_width();
        export_row(ui, "Target size", |ui| {
            for (label, mb) in encode::DiscordNitro::TIERS {
                let active = self.discord_target_mb == *mb;
                if speed_preset_chip(ui, label, active).clicked() {
                    self.discord_target_mb = *mb;
                }
            }
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            // Under the chips, spanning the rest of the row with its value box.
            ui.add_space(96.0 + ui.spacing().item_spacing.x - 4.0);
            ui.spacing_mut().slider_width = (width - 96.0 - 90.0).max(120.0);
            ui.add(
                crate::widgets::Slim::new(
                    &mut self.discord_target_mb,
                    encode::DiscordNitro::MIN_TARGET_MB..=encode::DiscordNitro::MAX_TARGET_MB,
                )
                .step_by(5.0)
                .suffix(" MB"),
            )
            .on_hover_text("Pick your tier, or drag for any size; resolution and bitrate follow.");
        });
        ui.add_space(12.0);

        // ── Codec: Auto, or pin a family ──
        // Auto is right almost always; someone posting to a server full of
        // phone clients may want H.264 regardless, someone who knows their
        // audience may want AV1 anyway.
        let av1_available =
            encode::DiscordNitro::best_av1(self.detected_gpu, &self.available_codecs).is_some();
        export_row(ui, "Codec", |ui| {
            for choice in encode::CodecChoice::ALL {
                let active = self.discord_codec_choice == *choice;
                let selectable = *choice != encode::CodecChoice::Av1 || av1_available;
                let resp = ui
                    .add_enabled_ui(selectable, |ui| {
                        speed_preset_chip(ui, choice.label(), active)
                    })
                    .inner;
                if resp.clicked() {
                    self.discord_codec_choice = *choice;
                }
                let tip = if selectable {
                    choice.hint()
                } else {
                    "No usable AV1 encoder on this machine"
                };
                resp.on_hover_text(tip);
            }
        });
        ui.add_space(14.0);

        // ── Live stats reflecting the slider value ──
        // Same NitroPlan::compute the export uses, so the panel can't
        // promise a codec or resolution the encode won't deliver.
        let target_bytes = encode::DiscordNitro::target_bytes_from_mb(self.discord_target_mb);
        let plan = encode::NitroPlan::compute(
            duration_ms,
            target_bytes,
            project.canvas_media().width,
            project.canvas_media().height,
            project.canvas_media().fps,
            self.discord_codec_choice,
            self.detected_gpu,
            &self.available_codecs,
        );
        let video_kbps = plan.video_kbps;
        let audio_kbps = plan.audio_kbps;
        // True when the MAX_BITRATE_KBPS global ceiling is doing more
        // work than the slider. Short clips can't usefully consume the
        // full target; we surface that so the user understands why a
        // 15-second clip at the 475 MB slider position still lands
        // smaller than expected — the cap, not the slider, is the
        // binding constraint.
        let cap_dominates = plan.cap_dominates;
        let resolution = plan.resolution;
        let dims = plan.dims;
        // Round to the nearest 5 MB. The 0.948 fudge in the estimate is
        // accurate to ~±5%, so "≈ 57 MB" implies more precision than we
        // actually have — "≈ 55 MB" reads as a ballpark, which it is.
        let est_mb_rounded = ((plan.est_mb() / 5.0).round() * 5.0).max(5.0) as i64;

        let length = format!(
            "{}:{:02}",
            duration_ms / 60_000,
            (duration_ms % 60_000) / 1000
        );
        let bitrate = format!(
            "{:.1} Mbps + {} kbps audio{}",
            video_kbps as f64 / 1000.0,
            audio_kbps,
            if cap_dominates { " (capped)" } else { "" },
        );
        // A compact summary card: what will come out, in two columns.
        Frame::none()
            .fill(theme::BG_BUTTON)
            .rounding(Rounding::same(8.0))
            .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
            .inner_margin(Margin::symmetric(14.0, 12.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let fact = |ui: &mut egui::Ui, label: &str, value: String| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new(label).size(11.0).color(theme::TEXT_MUTED));
                        ui.label(
                            RichText::new(value)
                                .font(theme::mono(12.5))
                                .color(theme::TEXT_PRIMARY),
                        );
                    });
                };
                egui::Grid::new("discord_nitro_stats")
                    .num_columns(2)
                    .min_col_width((ui.available_width() - 16.0) / 2.0)
                    .spacing([16.0, 10.0])
                    .show(ui, |ui| {
                        fact(ui, "Size", format!("≈ {est_mb_rounded} MB"));
                        fact(ui, "Length", length);
                        ui.end_row();
                        fact(
                            ui,
                            "Resolution",
                            format!("{} ({}×{})", resolution.label(), dims.0, dims.1),
                        );
                        fact(ui, "Codec", plan.codec.display().to_string());
                        ui.end_row();
                    });
                ui.add_space(8.0);
                ui.label(
                    RichText::new(bitrate)
                        .font(theme::mono(11.0))
                        .color(theme::TEXT_MUTED),
                )
                .on_hover_text(format!(
                    "Constant bitrate aiming near {est_mb_rounded} MB. The finished file is \
                     checked against the {} MB limit and re-encoded smaller if it overshoots.",
                    self.discord_target_mb
                ));
            });

        // One note at most: a warning when the bitrate is capped or thin,
        // otherwise why this codec (the AV1 switch changes encode time and
        // playback compatibility, so it shouldn't happen silently).
        let warning = if cap_dominates {
            Some(format!(
                "Bitrate capped at {} Mbps: a {} s clip can't use the full {} MB, \
                 so it lands near {} MB.",
                encode::DiscordNitro::MAX_BITRATE_KBPS / 1000,
                duration_ms / 1000,
                self.discord_target_mb,
                est_mb_rounded,
            ))
        } else if video_kbps + audio_kbps < 500 {
            Some(
                "Long clip at this size: the bitrate is very low, so the picture may look soft."
                    .into(),
            )
        } else {
            None
        };
        ui.add_space(8.0);
        match warning {
            Some(text) => ui.label(
                RichText::new(text)
                    .size(12.0)
                    .color(theme::ACCENT_ERR.linear_multiply(0.85)),
            ),
            None => ui.label(RichText::new(plan.codec_note()).size(12.0).color(
                if plan.codec.is_av1() {
                    theme::ACCENT.linear_multiply(0.85)
                } else {
                    theme::TEXT_MUTED
                },
            )),
        };
    }

    /// The body of the Custom export panel. Headline controls:
    /// resolution, frame rate, codec, rate control (constant quality vs
    /// target bitrate). The "Advanced" toggle reveals encoder preset and
    /// audio codec/bitrate.
    fn show_custom_encode_panel(&mut self, ui: &mut egui::Ui) {
        let src_fps = self.project.as_ref().map(|p| p.media.fps).unwrap_or(0.0);

        // Resolution + frame rate on one row.
        ui.horizontal(|ui| {
            ui.label(RichText::new("Resolution").color(theme::TEXT_MUTED).small());
            let current = self.custom_encode.resolution;
            egui::ComboBox::from_id_salt("custom_resolution")
                .selected_text(current.label())
                .show_ui(ui, |ui| {
                    for preset in ResolutionPreset::ALL {
                        let resp = ui.selectable_label(*preset == current, preset.label());
                        if resp.clicked() && *preset != current {
                            self.custom_encode.resolution = *preset;
                            // Snap bitrate to the preset's default so the
                            // user doesn't have to retype every time.
                            self.custom_encode.video_bitrate_kbps = preset.default_bitrate_kbps();
                        }
                    }
                });

            ui.add_space(12.0);
            ui.label(RichText::new("Frame rate").color(theme::TEXT_MUTED).small());
            let fps_label = |limit: Option<u32>| match limit {
                None => {
                    if src_fps > 0.0 {
                        format!("Source ({src_fps:.0} fps)")
                    } else {
                        "Source".into()
                    }
                }
                Some(n) => format!("{n} fps"),
            };
            egui::ComboBox::from_id_salt("custom_fps")
                .selected_text(fps_label(self.custom_encode.fps_limit))
                .show_ui(ui, |ui| {
                    for option in [None, Some(24), Some(30), Some(60)] {
                        ui.selectable_value(
                            &mut self.custom_encode.fps_limit,
                            option,
                            fps_label(option),
                        );
                    }
                });
        });
        if self
            .custom_encode
            .fps_limit
            .is_some_and(|n| src_fps > 0.0 && n as f64 >= src_fps + 0.5)
        {
            ui.label(
                RichText::new(
                    "Chosen frame rate is above the source's — frames will be \
                     duplicated, not gained.",
                )
                .small()
                .color(theme::ACCENT_ERR.linear_multiply(0.85)),
            );
        }
        ui.add_space(6.0);

        // Recommendation banner — surfaces what the GPU probe came up
        // with so the user doesn't have to know which codec maps to
        // their hardware.
        let recommended = encode::recommend_codec(self.detected_gpu, &self.available_codecs);
        let banner = match self.detected_gpu {
            Some(g) if recommended != VideoCodec::X264 => format!(
                "Detected {} GPU → {} recommended for fastest encode.",
                g.display(),
                recommended.display(),
            ),
            Some(g) => format!(
                "Detected {} GPU but no matching HW encoder in ffmpeg — \
                 falling back to {} on the CPU.",
                g.display(),
                VideoCodec::X264.display(),
            ),
            None => format!(
                "No GPU detected — {} on the CPU.",
                VideoCodec::X264.display(),
            ),
        };
        ui.label(
            RichText::new(banner)
                .small()
                .color(theme::ACCENT.linear_multiply(0.85)),
        );
        ui.add_space(4.0);

        // Codec row. Always offer software encoders; HW encoders only
        // appear when ffmpeg actually advertised them at startup. The
        // recommended codec gets a "★ Recommended" suffix in the list.
        ui.horizontal(|ui| {
            ui.label(RichText::new("Codec").color(theme::TEXT_MUTED).small());
            let mut all_codecs: Vec<VideoCodec> = vec![VideoCodec::X264, VideoCodec::X265];
            all_codecs.extend(self.available_codecs.iter().copied());
            let current = self.custom_encode.video_codec;
            let selected_text = if current == recommended {
                format!("{}  ★", current.display())
            } else {
                current.display().to_string()
            };
            egui::ComboBox::from_id_salt("custom_codec")
                .selected_text(selected_text)
                .show_ui(ui, |ui| {
                    for codec in &all_codecs {
                        let label = if *codec == recommended {
                            format!("{}  ★ Recommended", codec.display())
                        } else {
                            codec.display().to_string()
                        };
                        let resp = ui.selectable_label(*codec == current, label);
                        if resp.clicked() && *codec != current {
                            self.custom_encode.set_codec(*codec);
                        }
                    }
                });
        });
        ui.add_space(8.0);

        // Rate control: constant quality (default) vs target bitrate.
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Rate control")
                    .color(theme::TEXT_MUTED)
                    .small(),
            );
            ui.radio_value(
                &mut self.custom_encode.rate_control,
                RateControl::ConstantQuality,
                "Constant quality",
            )
            .on_hover_text("Same visual quality everywhere; file size varies with content.");
            ui.radio_value(
                &mut self.custom_encode.rate_control,
                RateControl::Bitrate,
                "Target bitrate",
            )
            .on_hover_text("Predictable file size; quality varies with content.");
        });
        ui.add_space(4.0);

        match self.custom_encode.rate_control {
            RateControl::ConstantQuality => {
                let codec = self.custom_encode.video_codec;
                let range = codec.quality_range();
                self.custom_encode.quality = self
                    .custom_encode
                    .quality
                    .clamp(*range.start(), *range.end());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Quality ({})", codec.quality_name()))
                            .color(theme::TEXT_MUTED)
                            .small(),
                    );
                    ui.add(
                        crate::widgets::Slim::new(&mut self.custom_encode.quality, range)
                            .text("lower = better"),
                    );
                });
                ui.label(
                    RichText::new(format!(
                        "{} ≈ visually lossless. Each step up shrinks the file \
                         and softens fine detail.",
                        codec.default_quality(),
                    ))
                    .small()
                    .color(theme::TEXT_MUTED.linear_multiply(0.7)),
                );
            }
            RateControl::Bitrate => {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Bitrate (kbps)")
                            .color(theme::TEXT_MUTED)
                            .small(),
                    );
                    ui.add(
                        crate::widgets::Slim::new(
                            &mut self.custom_encode.video_bitrate_kbps,
                            500..=50_000,
                        )
                        .logarithmic(true),
                    );
                });
                // Rough size estimate so the slider means something.
                if let Some(project) = self.project.as_ref() {
                    let dur_ms = self.cut_duration_ms_for_export(project);
                    let total_kbps = self.custom_encode.video_bitrate_kbps as i64
                        + self.custom_encode.audio_bitrate_kbps as i64;
                    let est_mb = (total_kbps * dur_ms) as f64 / 8_000.0 / (1024.0 * 1024.0);
                    ui.label(
                        RichText::new(format!("≈ {est_mb:.0} MB at the current cut length."))
                            .small()
                            .color(theme::TEXT_MUTED.linear_multiply(0.7)),
                    );
                }
            }
        }
        ui.add_space(8.0);

        // Advanced unlock toggle.
        ui.checkbox(
            &mut self.custom_encode.advanced_unlocked,
            "Advanced — encoder preset, audio codec + bitrate",
        );

        if self.custom_encode.advanced_unlocked {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Preset").color(theme::TEXT_MUTED).small());
                let preset_options: &[&str] = match self.custom_encode.video_codec {
                    VideoCodec::X264 | VideoCodec::X265 => &[
                        "ultrafast",
                        "superfast",
                        "veryfast",
                        "faster",
                        "fast",
                        "medium",
                        "slow",
                        "slower",
                        "veryslow",
                    ],
                    // SVT-AV1 numbers its presets: 0 slowest, 13 fastest.
                    // Below 4 the encode is slower than most people will
                    // sit through, so the list starts at 4.
                    VideoCodec::SvtAv1 => &["4", "5", "6", "7", "8", "9", "10", "11", "12", "13"],
                    VideoCodec::NvencH264 | VideoCodec::NvencHevc | VideoCodec::NvencAv1 => {
                        &["p1", "p2", "p3", "p4", "p5", "p6", "p7"]
                    }
                    VideoCodec::QsvH264 | VideoCodec::QsvHevc => {
                        &["veryfast", "faster", "fast", "medium", "slow", "veryslow"]
                    }
                    VideoCodec::AmfH264 | VideoCodec::AmfHevc => &["speed", "balanced", "quality"],
                    // VAAPI has no preset knob at all; av1_qsv / av1_amf
                    // take a bare number with no named aliases, so both
                    // stay on the encoder's own default.
                    VideoCodec::VaapiH264
                    | VideoCodec::VaapiHevc
                    | VideoCodec::VaapiAv1
                    | VideoCodec::QsvAv1
                    | VideoCodec::AmfAv1 => &[""],
                };
                egui::ComboBox::from_id_salt("custom_preset")
                    .selected_text(if self.custom_encode.video_preset.is_empty() {
                        "(default)"
                    } else {
                        self.custom_encode.video_preset.as_str()
                    })
                    .show_ui(ui, |ui| {
                        for opt in preset_options {
                            let label = if opt.is_empty() { "(default)" } else { opt };
                            ui.selectable_value(
                                &mut self.custom_encode.video_preset,
                                (*opt).into(),
                                label,
                            );
                        }
                    });
                if matches!(
                    self.custom_encode.video_codec,
                    VideoCodec::VaapiH264
                        | VideoCodec::VaapiHevc
                        | VideoCodec::VaapiAv1
                        | VideoCodec::QsvAv1
                        | VideoCodec::AmfAv1
                ) {
                    ui.label(
                        RichText::new("(no preset knob on this encoder)")
                            .small()
                            .color(theme::TEXT_MUTED.linear_multiply(0.7)),
                    );
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Audio codec")
                        .color(theme::TEXT_MUTED)
                        .small(),
                );
                let current_audio = self.custom_encode.audio_codec;
                egui::ComboBox::from_id_salt("custom_audio_codec")
                    .selected_text(current_audio.display())
                    .show_ui(ui, |ui| {
                        for codec in AudioCodec::ALL {
                            ui.selectable_value(
                                &mut self.custom_encode.audio_codec,
                                *codec,
                                codec.display(),
                            );
                        }
                    });
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Audio bitrate (kbps)")
                        .color(theme::TEXT_MUTED)
                        .small(),
                );
                ui.add(
                    crate::widgets::Slim::new(&mut self.custom_encode.audio_bitrate_kbps, 64..=320)
                        .step_by(32.0),
                );
            });
        }

        if self.available_codecs.is_empty() {
            ui.add_space(6.0);
            ui.label(
                RichText::new("No hardware encoders or AV1 support detected in your ffmpeg build.")
                    .small()
                    .color(theme::TEXT_MUTED.linear_multiply(0.7)),
            );
        }
    }

    fn show_export_modal(&mut self, ctx: &egui::Context) {
        crate::diagnostics::phase("export dialog");
        let progress = self.export.as_ref().unwrap().progress();

        // Dim the background.
        let screen = ctx.screen_rect();
        ctx.layer_painter(egui::LayerId::new(
            egui::Order::Background,
            egui::Id::new("modal_dim"),
        ))
        .rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(0, 0, 0, 140));

        let mut close = false;
        let mut cancel = false;
        let mut open_folder = false;

        // Size adapts to phase — Running needs more room (stats grid),
        // Done/Cancelled are short, Failed scrolls so we cap at a max.
        let modal_height = match &progress.phase {
            ExportPhase::Running => 380.0,
            ExportPhase::Done => 260.0,
            ExportPhase::Failed(_) => 360.0,
            ExportPhase::Cancelled => 220.0,
        };

        egui::Window::new("export_modal")
            .title_bar(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .fixed_size([580.0, modal_height])
            .frame(
                Frame::window(&ctx.style())
                    .fill(theme::BG_MODAL)
                    .rounding(Rounding::same(12.0))
                    .stroke(Stroke::new(1.0_f32, theme::BORDER))
                    .inner_margin(Margin::same(28.0)),
            )
            .show(ctx, |ui| {
                match &progress.phase {
                    ExportPhase::Running => {
                        // Header — title + destination filename.
                        ui.label(
                            RichText::new("Exporting Clip")
                                .size(22.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!(
                                "→  {}",
                                progress
                                    .destination
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("")
                            ))
                            .size(12.5)
                            .color(theme::TEXT_MUTED)
                            .monospace(),
                        );

                        ui.add_space(22.0);

                        // State copy + percentage. They sit ABOVE the
                        // bar so the bar itself stays clean.
                        let initializing =
                            progress.current_ms == 0 && progress.elapsed().as_secs() >= 2;
                        let pct = (progress.fraction() * 100.0).round() as i32;
                        let state_text = if initializing {
                            "Initializing encoder…".to_string()
                        } else {
                            format!("Encoding · {pct}%")
                        };
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&state_text)
                                    .size(13.5)
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let speed_label = if initializing || progress.speed < 0.01 {
                                        String::new()
                                    } else {
                                        format!("{:.2}×", progress.speed)
                                    };
                                    if !speed_label.is_empty() {
                                        ui.label(
                                            RichText::new(speed_label)
                                                .size(13.5)
                                                .monospace()
                                                .color(theme::TEXT_MUTED),
                                        );
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);
                        paint_progress_bar(ui, progress.fraction(), initializing);

                        ui.add_space(20.0);

                        // Stats grid — 4 columns: label, value, label, value.
                        // Labels muted/small; values primary/monospace.
                        let elapsed = export::format_duration(progress.elapsed());
                        let eta = if initializing {
                            "warming up…".to_string()
                        } else {
                            progress
                                .eta()
                                .map(export::format_duration)
                                .unwrap_or_else(|| "calculating…".into())
                        };
                        let speed_v = if progress.speed < 0.01 {
                            "—".into()
                        } else {
                            format!("{:.2}× realtime", progress.speed)
                        };
                        let fps_v = if progress.fps < 0.1 {
                            "—".into()
                        } else {
                            format!("{:.0}", progress.fps)
                        };
                        let progress_v = format!(
                            "{} / {}",
                            media::format_timestamp(progress.current_ms),
                            media::format_timestamp(progress.total_ms)
                        );
                        let mode_v = progress.mode_label.to_string();

                        egui::Grid::new("export_stats_v2")
                            .num_columns(4)
                            .spacing([20.0, 12.0])
                            .min_col_width(70.0)
                            .show(ui, |ui| {
                                stat_grid_row(ui, "Elapsed", &elapsed, "ETA", &eta);
                                stat_grid_row(ui, "Speed", &speed_v, "Encode FPS", &fps_v);
                                stat_grid_row(ui, "Progress", &progress_v, "Mode", &mode_v);
                            });

                        ui.add_space(22.0);
                        ui.separator();
                        ui.add_space(14.0);

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if secondary_button(ui, "Cancel", true).clicked() {
                                cancel = true;
                            }
                        });
                    }
                    ExportPhase::Done => {
                        ui.label(
                            RichText::new("✓  Export Complete")
                                .size(22.0)
                                .strong()
                                .color(theme::ACCENT_OK),
                        );
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(progress.destination.display().to_string())
                                .size(12.5)
                                .monospace()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!(
                                "Took {}  ·  {}",
                                export::format_duration(progress.elapsed()),
                                progress.mode_label,
                            ))
                            .size(12.5)
                            .color(theme::TEXT_MUTED),
                        );

                        ui.add_space(24.0);
                        ui.separator();
                        ui.add_space(14.0);

                        ui.horizontal(|ui| {
                            if secondary_button(ui, "Open Folder", true).clicked() {
                                open_folder = true;
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if primary_button(ui, "Done", true).clicked() {
                                        close = true;
                                    }
                                },
                            );
                        });
                    }
                    ExportPhase::Failed(err) => {
                        ui.label(
                            RichText::new("✗  Export Failed")
                                .size(22.0)
                                .strong()
                                .color(theme::ACCENT_ERR),
                        );
                        ui.add_space(14.0);
                        egui::ScrollArea::vertical()
                            .max_height(160.0)
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(err)
                                        .size(12.0)
                                        .monospace()
                                        .color(theme::TEXT_PRIMARY),
                                );
                            });
                        ui.add_space(14.0);
                        ui.separator();
                        ui.add_space(14.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if secondary_button(ui, "Close", true).clicked() {
                                close = true;
                            }
                        });
                    }
                    ExportPhase::Cancelled => {
                        ui.label(
                            RichText::new("Export Cancelled")
                                .size(22.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new("The output file may be incomplete.")
                                .size(13.0)
                                .color(theme::TEXT_MUTED),
                        );
                        ui.add_space(20.0);
                        ui.separator();
                        ui.add_space(14.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if secondary_button(ui, "Close", true).clicked() {
                                close = true;
                            }
                        });
                    }
                }
            });

        if open_folder {
            crate::platform::reveal_in_file_manager(&progress.destination);
        }

        if cancel {
            if let Some(h) = &self.export {
                h.cancel();
            }
        }
        if close {
            // Snapshot status before dropping handle
            self.status = match progress.phase {
                ExportPhase::Done => format!("Exported to {}", progress.destination.display()),
                ExportPhase::Failed(_) => "Export failed.".into(),
                ExportPhase::Cancelled => "Export cancelled.".into(),
                ExportPhase::Running => self.status.clone(),
            };
            self.export = None;
        }
    }
}

// Paint callback invoked once per frame, inside egui's render pass.
// Runs on the main (UI) thread with a current GL context.
//
// Pipeline:
//   1. Snapshot GL state we might disturb.
//   2. Keep an offscreen FBO at a stable source size (up to 1080p).
//   3. Bind our FBO, ask mpv to render into it.
//   4. Bind the original draw FBO back, blit our FBO into the rect.
//   5. Restore GL state for egui's subsequent draws.
//
// Why the FBO indirection: mpv calls glViewport(0,0,w,h) internally before
// drawing, so any viewport we set is overwritten — mpv always paints into
// the bottom-left corner of whatever framebuffer is bound. A stable
// source-sized FBO avoids reallocations and fractional scaler artifacts
// while changing focus or resizing. Blit-copy it into the display rect.
fn paint_mpv(
    player: &Arc<Player>,
    video_fbo: &Arc<Mutex<Option<VideoFbo>>>,
    info: egui::PaintCallbackInfo,
    painter: &egui_glow::Painter,
) {
    if let Err(e) = player.ensure_render_context() {
        log::error!("ensure_render_context: {e:#}");
        return;
    }

    let gl = painter.gl();
    let _interop = unsafe { crate::gl_interop::Guard::capture(gl) };
    let vp = info.viewport_in_pixels();
    let (vp_x, vp_y) = (vp.left_px, vp.from_bottom_px);
    let (vp_w, vp_h) = (vp.width_px, vp.height_px);
    if vp_w <= 0 || vp_h <= 0 {
        return;
    }

    let (source_w, source_h) = player
        .state()
        .video_size
        .filter(|(w, h)| *w > 0 && *h > 0)
        .unwrap_or((vp_w, vp_h));
    let fit = (1920.0 / source_w as f32)
        .min(1080.0 / source_h as f32)
        .min(1.0);
    let render_w = (source_w as f32 * fit).round().max(2.0) as i32;
    let render_h = (source_h as f32 * fit).round().max(2.0) as i32;
    let mut fbo_slot = video_fbo.lock().unwrap();

    unsafe {
        // Snapshot
        let prev_draw_fbo = gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING);
        let prev_read_fbo = gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING);
        let mut prev_viewport = [0i32; 4];
        gl.get_parameter_i32_slice(glow::VIEWPORT, &mut prev_viewport);
        let prev_scissor_enabled = gl.is_enabled(glow::SCISSOR_TEST);
        let mut prev_scissor = [0i32; 4];
        gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut prev_scissor);
        let prev_blend_enabled = gl.is_enabled(glow::BLEND);
        let prev_depth_enabled = gl.is_enabled(glow::DEPTH_TEST);
        let prev_cull_enabled = gl.is_enabled(glow::CULL_FACE);
        let prev_active_tex = gl.get_parameter_i32(glow::ACTIVE_TEXTURE);

        VideoFbo::ensure_size(&mut fbo_slot, gl, render_w, render_h);
        let Some(my_fbo) = fbo_slot.as_ref() else {
            log::error!("video FBO allocation failed; skipping frame");
            return;
        };

        gl.disable(glow::SCISSOR_TEST);

        // 1. Bind our FBO and let mpv render into it.
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(my_fbo.fbo()));
        gl.viewport(0, 0, render_w, render_h);
        if let Err(e) = player.render(my_fbo.fbo_id_i32(), render_w, render_h, true) {
            log::error!("mpv render: {e:#}");
        }

        // 2. Blit our FBO into the rect on the original draw target.
        let dst_fbo = video_fbo::fbo_from_raw(prev_draw_fbo);
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(my_fbo.fbo()));
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, dst_fbo);
        gl.blit_framebuffer(
            0,
            0,
            render_w,
            render_h,
            vp_x,
            vp_y,
            vp_x + vp_w,
            vp_y + vp_h,
            glow::COLOR_BUFFER_BIT,
            glow::LINEAR,
        );

        // Restore for egui's next draws.
        gl.bind_framebuffer(
            glow::READ_FRAMEBUFFER,
            video_fbo::fbo_from_raw(prev_read_fbo),
        );
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, dst_fbo);
        gl.viewport(
            prev_viewport[0],
            prev_viewport[1],
            prev_viewport[2],
            prev_viewport[3],
        );
        gl.scissor(
            prev_scissor[0],
            prev_scissor[1],
            prev_scissor[2],
            prev_scissor[3],
        );
        if prev_scissor_enabled {
            gl.enable(glow::SCISSOR_TEST);
        }
        if prev_blend_enabled {
            gl.enable(glow::BLEND);
        } else {
            gl.disable(glow::BLEND);
        }
        if prev_depth_enabled {
            gl.enable(glow::DEPTH_TEST);
        } else {
            gl.disable(glow::DEPTH_TEST);
        }
        if prev_cull_enabled {
            gl.enable(glow::CULL_FACE);
        } else {
            gl.disable(glow::CULL_FACE);
        }
        gl.active_texture(prev_active_tex as u32);
    }
}

/// Build the audio half of mpv's lavfi-complex filter graph. Returns
/// None when every audio track in scope is muted — caller falls back to
/// mute=on.
///
/// Linked state (no audio clip detached): only A1 plays. The other
/// audio streams sit hidden under V1 and shouldn't all blast in the
/// preview at once.
///
/// Detached state: mix every non-muted audio track via amix, matching
/// the per-track mute glyphs the user can now see.
fn build_audio_chain(p: &Project) -> Option<String> {
    // A soundless source still gets one audio lane in the data model,
    // but referencing [aid1] on a file with no audio stream makes mpv
    // reject the whole filter graph.
    if p.media.audio_stream_count == 0 {
        return None;
    }
    let any_audio_detached = p.clips.iter().any(|c| {
        c.link.is_none()
            && p.tracks
                .iter()
                .any(|t| t.id == c.track_id && t.kind == TrackKind::Audio)
    });
    let stream_exists = |idx: &usize| *idx < p.media.audio_stream_count;
    // Effective gain = track gain × the gain of the clip currently under
    // the playhead on that track. Gain is a per-clip property, and mpv's
    // volume filter is a single scalar, so the preview follows whichever
    // segment is playing — the same edge-triggered trick `sync_clip_speed`
    // uses. The chain string changes when the playhead crosses into a
    // clip with a different gain, and `sync_audio_mix` pushes it then.
    let effective_gain = |t: &Track| -> f32 {
        let clip_gain = track::clip_on_track_at(&p.clips, t.id, p.playhead_ms)
            .map(|c| c.gain)
            .unwrap_or(1.0);
        (t.gain * clip_gain).max(0.0)
    };
    let unmuted: Vec<(usize, f32)> = if any_audio_detached {
        p.tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Audio && !t.muted)
            .filter_map(|t| {
                t.source_audio_index
                    .filter(stream_exists)
                    .map(|idx| (idx, effective_gain(t)))
            })
            .collect()
    } else {
        p.tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio && !t.muted)
            .and_then(|t| {
                t.source_audio_index
                    .filter(stream_exists)
                    .map(|idx| (idx, effective_gain(t)))
            })
            .into_iter()
            .collect()
    };
    if unmuted.is_empty() {
        return None;
    }
    if unmuted.len() == 1 {
        let (idx, gain) = unmuted[0];
        return Some(format!("[aid{}]volume={:.3}[ao]", idx + 1, gain));
    }
    let mut filter = String::new();
    let mut labels: Vec<String> = Vec::with_capacity(unmuted.len());
    for (i, (idx, gain)) in unmuted.iter().enumerate() {
        let label = format!("[t{}]", i);
        filter.push_str(&format!("[aid{}]volume={:.3}{};", idx + 1, gain, label));
        labels.push(label);
    }
    filter.push_str(&format!(
        "{}amix=inputs={}[ao]",
        labels.concat(),
        labels.len(),
    ));
    Some(filter)
}

/// Find the nearest snap candidate for a clip being dragged.
///
/// Returns the `cut_start_ms` the primary clip should land at, or None if
/// no candidate is within `threshold_ms` of any edge. Considers:
/// project bounds, the playhead, and every other clip's `cut_start` /
/// `cut_end` (skipping the primary's own link group — those move with it).
#[allow(clippy::too_many_arguments)]
fn find_snap_target(
    intended_cut: i64,
    primary_dur: i64,
    primary_id: ClipId,
    primary_link: Option<LinkId>,
    clips: &[Clip],
    playhead: i64,
    canvas_length: i64,
    threshold_ms: i64,
) -> Option<i64> {
    let intended_end = intended_cut + primary_dur;
    let mut best: Option<(i64, i64)> = None;
    let mut consider = |target_cut: i64, distance: i64| {
        if distance > threshold_ms {
            return;
        }
        match best {
            Some((_, d)) if d <= distance => {}
            _ => best = Some((target_cut, distance)),
        }
    };

    // Project boundaries.
    consider(0, intended_cut.abs());
    consider(
        (canvas_length - primary_dur).max(0),
        (intended_end - canvas_length).abs(),
    );
    // Playhead — align either edge to it.
    consider(playhead, (intended_cut - playhead).abs());
    consider(playhead - primary_dur, (intended_end - playhead).abs());
    // Edges of every other clip (skip link partners — they move with us).
    for c in clips {
        if c.id == primary_id {
            continue;
        }
        if let Some(pl) = primary_link {
            if c.link == Some(pl) {
                continue;
            }
        }
        let cs = c.cut_start_ms;
        let ce = c.cut_end_ms();
        consider(cs, (intended_cut - cs).abs());
        consider(ce, (intended_cut - ce).abs());
        consider(cs - primary_dur, (intended_end - cs).abs());
        consider(ce - primary_dur, (intended_end - ce).abs());
    }

    best.map(|(t, _)| t)
}

fn format_bytes(b: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if b >= GB {
        format!("{:.2} GB", b as f64 / GB as f64)
    } else if b >= MB {
        format!("{:.1} MB", b as f64 / MB as f64)
    } else if b >= KB {
        format!("{:.1} KB", b as f64 / KB as f64)
    } else {
        format!("{b} B")
    }
}

fn show_simpleclip_info(ui: &mut egui::Ui, project: &Project) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("In").color(theme::ACCENT_IN).small().strong());
        ui.label(
            RichText::new(match project.in_ms {
                Some(ms) => media::format_timestamp(ms),
                None => "—".into(),
            })
            .monospace()
            .color(theme::TEXT_PRIMARY),
        );

        ui.add_space(10.0);
        ui.label(
            RichText::new("Out")
                .color(theme::ACCENT_OUT)
                .small()
                .strong(),
        );
        ui.label(
            RichText::new(match project.out_ms {
                Some(ms) => media::format_timestamp(ms),
                None => "—".into(),
            })
            .monospace()
            .color(theme::TEXT_PRIMARY),
        );

        if let (Some(i), Some(o)) = (project.in_ms, project.out_ms) {
            ui.add_space(10.0);
            let dur = (i.max(o) - i.min(o)).max(0);
            ui.label(RichText::new("Selection").color(theme::TEXT_MUTED).small());
            ui.label(
                RichText::new(media::format_timestamp(dur))
                    .monospace()
                    .strong()
                    .color(theme::ACCENT),
            );
        }
    });
}

/// Big monospace playhead / total readout that sits above the timeline.
/// Acts as the "primary timecode display" — what the user looks at to
/// see where they are. Style is borrowed from Resolve / Premiere: bold
/// current value, muted divisor, lots of horizontal breathing room.
fn show_playhead_readout(ui: &mut egui::Ui, playhead_ms: i64, total_ms: i64) {
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        ui.label(
            RichText::new(media::format_timestamp(playhead_ms))
                .monospace()
                .size(22.0)
                .strong()
                .color(theme::TEXT_PRIMARY),
        );
        ui.label(
            RichText::new("/")
                .monospace()
                .size(20.0)
                .color(theme::TEXT_MUTED),
        );
        ui.label(
            RichText::new(media::format_timestamp(total_ms))
                .monospace()
                .size(20.0)
                .color(theme::TEXT_MUTED),
        );
    });
}

fn show_multitrack_info(ui: &mut egui::Ui, project: &Project, cut_duration: i64) {
    let video_track = project.first_video_track();
    let video_clip_count = video_track
        .map(|v| project.clips.iter().filter(|c| c.track_id == v).count())
        .unwrap_or(0);

    ui.horizontal(|ui| {
        ui.label(RichText::new("Playhead").color(theme::TEXT_MUTED).small());
        ui.label(
            RichText::new(media::format_timestamp(project.playhead_ms))
                .monospace()
                .strong()
                .color(theme::TEXT_PRIMARY),
        );
        ui.label(
            RichText::new(format!("/ {}", media::format_timestamp(cut_duration)))
                .monospace()
                .color(theme::TEXT_MUTED),
        );

        ui.add_space(16.0);
        ui.separator();
        ui.add_space(8.0);

        ui.label(RichText::new("V1 clips").color(theme::TEXT_MUTED).small());
        ui.label(
            RichText::new(format!("{video_clip_count}"))
                .monospace()
                .color(theme::TEXT_PRIMARY),
        );
    });
}

/// App mark + name for the top bar: a ring (the "halo") with a bright arc,
/// painted so it stays crisp at any scale.
/// Primary call-to-action button. Uses the muted-teal `BTN_PRIMARY`
/// palette instead of the high-contrast `ACCENT` so it draws the eye
/// without glaring. One source of truth for every primary CTA
/// (Export Clip / Export Cut / Begin Export / Open Video).
fn primary_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    painted_button(
        ui,
        label,
        enabled,
        egui::vec2(150.0, 34.0),
        theme::BTN_PRIMARY,
        theme::BTN_PRIMARY_HOVER,
        theme::BTN_PRIMARY_TEXT,
        theme::TEXT_MUTED,
        14.0,
        true,
    )
}

/// Generic painted-button core used by primary/secondary/accent.
/// One source of truth so all clickable controls react identically to
/// hover/press — same rounding, same hand-cursor, same disabled fade.
///
/// The button auto-grows to fit `label` (min size = `min`), so longer
/// captions like "Detach Audio (D)" don't get cropped.
#[allow(clippy::too_many_arguments)]
fn painted_button(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    min: egui::Vec2,
    fill_normal: Color32,
    fill_hover: Color32,
    text_normal: Color32,
    text_disabled: Color32,
    font_size: f32,
    _strong: bool,
) -> egui::Response {
    let font_id = egui::FontId::new(font_size, egui::FontFamily::Proportional);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font_id.clone(), text_normal);
    let pad_x = 18.0;
    let desired = egui::vec2((galley.size().x + pad_x * 2.0).max(min.x), min.y);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(desired, sense);

    let (fill, text_color) = if !enabled {
        (theme::BG_BUTTON_DISABLED, text_disabled)
    } else if response.hovered() {
        (fill_hover, text_normal)
    } else {
        (fill_normal, text_normal)
    };

    ui.painter().rect_filled(rect, Rounding::same(4.0), fill);
    if enabled {
        ui.painter().rect_stroke(
            rect.shrink(0.5),
            4.0,
            Stroke::new(
                1.0_f32,
                if response.hovered() {
                    theme::ACCENT.gamma_multiply(0.7)
                } else {
                    theme::BORDER
                },
            ),
        );
    }
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        font_id,
        text_color,
    );

    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

/// Secondary action button — Set In/Set Out/Split/Delete/Pop Out, etc.
/// Same shape as primary_button but with the muted-grey palette so
/// primaries (Export, Begin Export) still draw the eye.
fn secondary_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    painted_button(
        ui,
        label,
        enabled,
        egui::vec2(110.0, 32.0),
        theme::BG_BUTTON,
        theme::BG_BUTTON_HOVER,
        theme::TEXT_PRIMARY,
        theme::TEXT_MUTED,
        13.5,
        true,
    )
}

/// Like `secondary_button` but with a colored label — for the In/Out/
/// Split/Delete actions where the color carries meaning (green = Set In,
/// red = delete, etc). Stays on the muted grey fill so the row reads as
/// a uniform action strip, not a row of confetti.
fn accent_button(ui: &mut egui::Ui, label: &str, accent: Color32, enabled: bool) -> egui::Response {
    painted_button(
        ui,
        label,
        enabled,
        egui::vec2(120.0, 32.0),
        theme::BG_BUTTON,
        theme::BG_BUTTON_HOVER,
        accent,
        theme::TEXT_MUTED,
        13.5,
        true,
    )
}

/// Slim progress bar used by the export modal — designed to fit the
/// app's palette and to gracefully handle the "no frames yet" case.
///
/// Two modes:
///
/// - **Determinate** (`indeterminate = false`): a static fill from 0
///   to `fraction × width`, no inline text. Percentage is shown
///   separately above the bar so the bar itself stays uncluttered.
///
/// - **Indeterminate** (`indeterminate = true`): an animated stripe
///   that loops across the bar. Used while ffmpeg is initializing and
///   hasn't reported any frames yet — better than showing a "0%" sliver
///   that looks broken. Schedules a continuous repaint so the
///   animation runs smoothly at refresh-rate.
fn paint_progress_bar(ui: &mut egui::Ui, fraction: f32, indeterminate: bool) {
    let height = 10.0;
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    let rounding = Rounding::same(height * 0.5);

    // Track background.
    ui.painter().rect_filled(rect, rounding, theme::BG_BUTTON);

    if indeterminate {
        // Stripe slides across the track at ~1 cycle / 1.6s.
        let t = ui.input(|i| i.time);
        let cycle = 1.6_f64;
        let phase = ((t % cycle) / cycle) as f32; // 0..1
        let stripe_w = rect.width() * 0.30;
        // Travel range so stripe enters from the left edge and exits the right.
        let travel = rect.width() + stripe_w;
        let stripe_left = rect.left() - stripe_w + travel * phase;
        let stripe_right = stripe_left + stripe_w;
        // Clip to the track so the rounded ends look clean.
        let clipped_left = stripe_left.max(rect.left());
        let clipped_right = stripe_right.min(rect.right());
        if clipped_right > clipped_left {
            let stripe_rect = egui::Rect::from_min_max(
                egui::pos2(clipped_left, rect.top()),
                egui::pos2(clipped_right, rect.bottom()),
            );
            ui.painter()
                .rect_filled(stripe_rect, rounding, theme::BTN_PRIMARY);
        }
        ui.ctx().request_repaint();
    } else {
        let fill_w = rect.width() * fraction.clamp(0.0, 1.0);
        if fill_w > 0.5 {
            let fill_rect = egui::Rect::from_min_size(rect.min, egui::vec2(fill_w, height));
            ui.painter()
                .rect_filled(fill_rect, rounding, theme::BTN_PRIMARY);
        }
    }
}

/// Small chip-style button used for the Speed preset row (0.5×/1×/etc.).
/// Active chip uses the primary palette so the user can see at a glance
/// which preset matches the current speed. Inactive chips are flat
/// buttons that brighten on hover.
/// An export setting on one line: a fixed-width label column, then its
/// controls left to right, so stacked rows line up.
fn export_row(ui: &mut egui::Ui, label: &str, controls: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(96.0, 26.0), egui::Sense::hover());
        ui.painter().text(
            rect.left_center(),
            Align2::LEFT_CENTER,
            label,
            theme::medium(13.0),
            theme::TEXT_PRIMARY,
        );
        ui.spacing_mut().item_spacing.x = 6.0;
        controls(ui);
    });
}

fn speed_preset_chip(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
    let font_id = egui::FontId::new(12.5, egui::FontFamily::Proportional);
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_string(), font_id.clone(), theme::TEXT_PRIMARY);
    let size = egui::vec2((galley.size().x + 18.0).max(44.0), 26.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());

    let hovered = response.hovered();
    let (fill, text_color) = if active {
        (theme::BTN_PRIMARY, theme::BTN_PRIMARY_TEXT)
    } else if hovered {
        (theme::BG_BUTTON_HOVER, theme::TEXT_PRIMARY)
    } else {
        (theme::BG_BUTTON, theme::TEXT_PRIMARY)
    };

    ui.painter().rect_filled(rect, Rounding::same(4.0), fill);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        font_id,
        text_color,
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Two label/value pairs rendered as one Grid row — label cells use
/// muted/small typography, value cells use primary/monospace. Stacks
/// flow as a clean 4-column block when called inside `egui::Grid::new`
/// with `num_columns(4)`. Used by the export modal stats panel.
fn stat_grid_row(ui: &mut egui::Ui, k1: &str, v1: &str, k2: &str, v2: &str) {
    ui.label(RichText::new(k1).size(12.0).color(theme::TEXT_MUTED));
    ui.label(
        RichText::new(v1)
            .size(13.5)
            .monospace()
            .color(theme::TEXT_PRIMARY),
    );
    ui.label(RichText::new(k2).size(12.0).color(theme::TEXT_MUTED));
    ui.label(
        RichText::new(v2)
            .size(13.5)
            .monospace()
            .color(theme::TEXT_PRIMARY),
    );
    ui.end_row();
}

/// Buttons clicked with the mouse must not keep keyboard focus: a focused
/// egui button eats Space/Enter and arrow keys, so pressing Split and then
/// `S` (or Play and then Space) would stop working until the user clicked
/// empty space. Text fields keep their focus; Tab navigation still works
/// because it moves focus without a pointer press.
fn release_mouse_focus(ctx: &egui::Context) {
    if !ctx.input(|i| i.pointer.any_pressed() || i.pointer.any_released()) {
        return;
    }
    if let Some(id) = ctx.memory(|m| m.focused()) {
        if egui::TextEdit::load_state(ctx, id).is_none() {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
    }
}

#[cfg(test)]
mod text_layer_tests {
    use super::*;

    fn project() -> Project {
        let mut p = Project {
            source: PathBuf::from("test.mp4"),
            proxy: None,
            media: MediaInfo {
                duration_ms: 6_000,
                width: 320,
                height: 180,
                fps: 30.0,
                video_codec: "h264".into(),
                audio_codec: None,
                audio_stream_count: 0,
                still: false,
            },
            playhead_ms: 0,
            in_ms: None,
            out_ms: None,
            simple: Default::default(),
            simple_audio_muted: false,
            assets: Vec::new(),
            canvas: Default::default(),
            groups: HashMap::new(),
            tracks: Vec::new(),
            clips: Vec::new(),
            selected_clips: HashSet::new(),
            texts: Vec::new(),
            selected_text: None,
            id_gen: IdGen::default(),
            mode: EditMode::MultiTrack,
        };
        p.ensure_tracks_initialized();
        p
    }

    #[test]
    fn new_text_starts_at_the_playhead_selected_and_inherits_the_last_look() {
        let mut p = project();
        p.selected_clips.insert(p.clips[0].id);
        p.playhead_ms = 1_500;
        let first = p.add_text(None);
        assert_eq!(p.selected_text, Some(first));
        assert!(
            p.selected_clips.is_empty(),
            "text and clip selection are exclusive"
        );
        let t = p.text(first).unwrap();
        assert_eq!(
            (t.start_ms, t.end_ms),
            (1_500, 6_000),
            "runs to the end of the 6 s clip"
        );

        let moved = p.text_mut(first).unwrap();
        moved.x = 0.2;
        moved.style.font = crate::text::TextFont::Bangers;
        let second = p.add_text(None);
        assert_ne!(first, second);
        let t = p.text(second).unwrap();
        assert_eq!(t.x, 0.2);
        assert_eq!(t.style.font, crate::text::TextFont::Bangers);
        assert!(t.text.is_empty());
    }

    #[test]
    fn split_text_cuts_at_the_playhead_and_selects_the_right_half() {
        let mut p = project();
        let id = p.add_text(None);
        p.text_mut(id).unwrap().text = "Hello".into();
        p.playhead_ms = 100;
        assert!(!p.split_text(id), "too close to the start");
        p.playhead_ms = 1_000;
        assert!(p.split_text(id));
        let right = p.selected_text.unwrap();
        assert_ne!(right, id);
        assert_eq!(
            (p.text(id).unwrap().start_ms, p.text(id).unwrap().end_ms),
            (0, 1_000)
        );
        let r = p.text(right).unwrap();
        assert_eq!(
            (r.start_ms, r.end_ms, r.text.as_str()),
            (1_000, 6_000, "Hello")
        );
    }

    #[test]
    fn undo_restores_text_layers_and_selection() {
        let mut p = project();
        let before = UndoSnapshot::capture(&p);
        let id = p.add_text(None);
        p.text_mut(id).unwrap().text = "Hi".into();
        let after = UndoSnapshot::capture(&p);
        before.apply(&mut p);
        assert!(p.texts.is_empty());
        assert_eq!(p.selected_text, None);
        after.apply(&mut p);
        assert_eq!(p.text(id).unwrap().text, "Hi");
        assert_eq!(p.selected_text, Some(id));
    }

    #[test]
    fn new_text_lasts_ten_seconds_past_the_clips() {
        let mut p = project();
        p.playhead_ms = 7_000;
        let id = p.add_text(None);
        let t = p.text(id).unwrap();
        assert_eq!((t.start_ms, t.end_ms), (7_000, 7_000 + NEW_TEXT_MS));
    }

    #[test]
    fn text_past_the_last_clip_extends_the_export() {
        let mut p = project();
        p.playhead_ms = 5_000;
        let id = p.add_text(None);
        assert_eq!(p.content_end_ms(), 8_000);
        let composition = p.composition(false);
        assert_eq!(composition.texts.len(), 1);
        assert_eq!(composition.texts[0].id, id);
        assert_eq!(composition.duration_ms, 8_000);
    }
}

const MEDIA_PANEL: &str = "media_panel";
const EDIT_PANEL: &str = "edit_panel";

/// Last frame's panel sizes (media width, edit width, timeline offset
/// from its fitted height) and which of them moved under a held pointer.
#[derive(Default)]
struct LayoutWatch {
    last: [Option<f32>; 3],
    moved: [bool; 3],
    timeline_id: Option<egui::Id>,
}

fn panel_size(ctx: &egui::Context, id: egui::Id) -> Option<egui::Vec2> {
    egui::containers::panel::PanelState::load(ctx, id).map(|s| s.size())
}

impl ClipperApp {
    /// Notices panel resizes (a size change while the pointer is held)
    /// and saves the new sizes once the pointer is released.
    fn remember_layout(
        &mut self,
        ctx: &egui::Context,
        timeline_id: egui::Id,
        fitted: Option<f32>,
        edit_shown: bool,
    ) {
        let watch = &mut self.layout_watch;
        if watch.timeline_id != Some(timeline_id) {
            // Rows changed (or the mode): not a user resize.
            watch.last[2] = None;
            watch.timeline_id = Some(timeline_id);
        }
        let now = [
            panel_size(ctx, egui::Id::new(MEDIA_PANEL)).map(|s| s.x),
            edit_shown
                .then(|| panel_size(ctx, egui::Id::new(EDIT_PANEL)).map(|s| s.x))
                .flatten(),
            fitted.and_then(|f| panel_size(ctx, timeline_id).map(|s| s.y - f)),
        ];
        let held = ctx.input(|i| i.pointer.any_down());
        if held {
            for ((moved, last), now) in watch.moved.iter_mut().zip(watch.last).zip(now) {
                if let (Some(a), Some(b)) = (last, now) {
                    *moved |= (a - b).abs() > 0.5;
                }
            }
        }
        watch.last = now;
        if held || !watch.moved.iter().any(|m| *m) {
            return;
        }
        let layout = &mut self.settings.layout;
        let slots = [
            &mut layout.media_width,
            &mut layout.edit_width,
            &mut layout.timeline_extra,
        ];
        for (i, slot) in slots.into_iter().enumerate() {
            if std::mem::take(&mut watch.moved[i]) {
                if let Some(v) = now[i] {
                    *slot = Some(v.round());
                }
            }
        }
        if let Err(e) = Settings::save_layout(self.settings.layout) {
            log::warn!("saving panel layout failed: {e:#}");
        }
    }

    /// Back to the built-in panel sizes, now and on the next start.
    fn reset_layout(&mut self, ctx: &egui::Context) {
        self.settings.layout = PanelLayout::default();
        let ids = [egui::Id::new(MEDIA_PANEL), egui::Id::new(EDIT_PANEL)]
            .into_iter()
            .chain(self.layout_watch.timeline_id);
        ctx.data_mut(|d| {
            for id in ids {
                d.remove::<egui::containers::panel::PanelState>(id);
            }
        });
        self.layout_watch = LayoutWatch::default();
        if let Err(e) = Settings::save_layout(self.settings.layout) {
            log::warn!("saving panel layout failed: {e:#}");
        }
    }
}

impl ClipperApp {
    /// Copy / Cut / Paste / Duplicate. Returns false for other actions.
    fn apply_clipboard_action(&mut self, action: ClipAction) -> bool {
        if matches!(
            action,
            ClipAction::Copy | ClipAction::Cut | ClipAction::Paste | ClipAction::Duplicate
        ) {
            log::info!("timeline {action:?}");
        }
        let count = |board: &clipboard::Clipboard| board.describe();
        match action {
            ClipAction::Copy | ClipAction::Cut | ClipAction::Duplicate => {
                let Some(board) = self.project.as_ref().and_then(|p| p.copy_selection()) else {
                    self.status = "Select a clip or text to copy.".into();
                    return true;
                };
                match action {
                    ClipAction::Copy => {
                        self.status =
                            format!("Copied {}. Ctrl+V pastes at the playhead.", count(&board));
                        self.os_clipboard_note = Some(format!("Halo Clipper: {}", count(&board)));
                        self.clipboard = Some(board);
                    }
                    ClipAction::Cut => {
                        self.status =
                            format!("Cut {}. Ctrl+V pastes at the playhead.", count(&board));
                        self.os_clipboard_note = Some(format!("Halo Clipper: {}", count(&board)));
                        self.clipboard = Some(board);
                        self.apply_clip_action(ClipAction::DeleteSelected);
                        if let Some(p) = &mut self.project {
                            p.prune_tracks();
                        }
                    }
                    _ => {
                        // Paste at the copy's own start: the collision rule
                        // puts it straight after the original.
                        let at = board.first_ms();
                        self.paste_board(&board, at);
                    }
                }
                true
            }
            ClipAction::Paste => {
                let Some(board) = self.clipboard.clone() else {
                    self.status = "Nothing copied yet — select a clip and press Ctrl+C.".into();
                    return true;
                };
                let at = self.project.as_ref().map_or(0, |p| p.playhead_ms);
                self.paste_board(&board, at);
                true
            }
            _ => false,
        }
    }

    /// egui only reports Ctrl+V when the OS clipboard holds text (and
    /// Ctrl+C/X only as Copy/Cut events), so a timeline copy also puts a
    /// short note on the OS clipboard. Without it Ctrl+V after Ctrl+C
    /// never reached the app whenever the clipboard was empty or held a
    /// picture or files.
    fn flush_os_clipboard(&mut self, ctx: &egui::Context) {
        if let Some(note) = self.os_clipboard_note.take() {
            ctx.copy_text(note);
        }
    }

    fn paste_board(&mut self, board: &clipboard::Clipboard, at: i64) {
        self.push_undo();
        let Some(p) = &mut self.project else { return };
        if p.mode != EditMode::MultiTrack {
            self.undo_stack.pop();
            self.status = "Paste works on the Advanced timeline.".into();
            return;
        }
        match p.paste(board, at) {
            Some(_) => {
                self.live.pause();
                self.status = format!("Pasted {}.", board.describe());
            }
            None => {
                self.undo_stack.pop();
                self.status = "Couldn't paste: the copied media isn't available.".into();
            }
        }
    }
}
