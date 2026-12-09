// ffprobe wrapper. Reads container/stream metadata into a MediaInfo struct.
// We spawn ffprobe as a subprocess and parse its JSON output — no native
// ffmpeg linking, so updating system ffmpeg never requires a rebuild.

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MediaInfo {
    pub duration_ms: i64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// ffprobe `codec_name` — used by the export pipeline to decide
    /// whether to take the VAAPI HW-decode fast path for this source.
    pub video_codec: String,
    #[allow(dead_code)]
    pub audio_codec: Option<String>,
    /// Number of audio streams in the source. Stream specifier `0:a:N`
    /// where N ∈ [0, audio_stream_count).
    pub audio_stream_count: usize,
    /// A still picture (PNG, JPEG, WebP, BMP, TIFF). It has no length of
    /// its own: `duration_ms` is [`STILL_SOURCE_MS`] so a clip can be
    /// stretched freely, and exports loop the single frame.
    #[serde(default)]
    pub still: bool,
}

/// Source length given to still pictures: the most a picture clip can be
/// stretched to on the timeline.
pub const STILL_SOURCE_MS: i64 = 3_600_000;
/// True when `path` has a picture file extension.
pub fn is_picture_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| IMAGE_EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// Length a picture gets when first placed on the timeline.
pub const STILL_DEFAULT_MS: i64 = 5_000;

/// File extensions offered as pictures in the import dialogs.
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp", "tif", "tiff"];

impl MediaInfo {
    /// Length of a fresh timeline clip for this media.
    pub fn placed_ms(&self) -> i64 {
        if self.still {
            STILL_DEFAULT_MS
        } else {
            self.duration_ms
        }
    }
}

/// ffprobe codec names of single-picture formats. Animated GIF/APNG are
/// left out: ffprobe gives them a real duration and they play as video.
fn is_still_codec(codec: &str) -> bool {
    matches!(
        codec,
        "png" | "mjpeg" | "jpegls" | "webp" | "bmp" | "tiff" | "jpeg2000" | "qoi"
    )
}

#[derive(Deserialize)]
struct FfprobeOutput {
    streams: Vec<FfprobeStream>,
    format: FfprobeFormat,
}

#[derive(Deserialize)]
struct FfprobeStream {
    codec_type: String,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    #[serde(default)]
    disposition: StreamDisposition,
}

#[derive(Default, Deserialize)]
struct StreamDisposition {
    #[serde(default)]
    attached_pic: u32,
}
impl FfprobeStream {
    fn is_video(&self) -> bool {
        self.codec_type == "video"
            && self.width.unwrap_or(0) > 0
            && self.disposition.attached_pic == 0
    }
}

#[derive(Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
}

pub fn probe(path: &Path) -> Result<MediaInfo> {
    let info = probe_layer(path)?;
    if info.width == 0 || info.height == 0 {
        anyhow::bail!("no video stream in file");
    }
    if info.still {
        anyhow::bail!(
            "pictures go on the Advanced timeline — switch to Advanced and import it there"
        );
    }
    Ok(info)
}

/// [`probe_layer`] for several files at once, results in input order.
/// Each probe is a separate ffprobe process; a process launch costs far
/// more on Windows (with antivirus scanning) than on Linux, so a batch
/// import probed one by one froze the window for seconds.
pub fn probe_layers(paths: &[std::path::PathBuf]) -> Vec<Result<MediaInfo>> {
    const AT_ONCE: usize = 6;
    let mut out = Vec::with_capacity(paths.len());
    for chunk in paths.chunks(AT_ONCE) {
        std::thread::scope(|scope| {
            let probes: Vec<_> = chunk
                .iter()
                .map(|p| scope.spawn(move || probe_layer(p)))
                .collect();
            for probe in probes {
                out.push(
                    probe
                        .join()
                        .unwrap_or_else(|_| Err(anyhow!("media probe crashed"))),
                );
            }
        });
    }
    out
}

/// Layer imports also accept audio-only media.
pub fn probe_layer(path: &Path) -> Result<MediaInfo> {
    let output = crate::platform::command("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .context("failed to spawn ffprobe — is it installed?")?;

    if !output.status.success() {
        return Err(anyhow!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let parsed: FfprobeOutput =
        serde_json::from_slice(&output.stdout).context("ffprobe returned unparseable JSON")?;

    let video = parsed.streams.iter().find(|s| s.is_video());

    let audio = parsed.streams.iter().find(|s| s.codec_type == "audio");
    let audio_stream_count = parsed
        .streams
        .iter()
        .filter(|s| s.codec_type == "audio")
        .count();

    let duration_secs: Option<f64> = parsed
        .format
        .duration
        .as_deref()
        .and_then(|s| s.parse().ok())
        .filter(|d: &f64| d.is_finite() && *d > 0.0);
    // A picture: one video frame, no audio, and either no duration or
    // ffprobe's nominal one-frame duration (0.04 s for image2).
    if let Some(v) = video.filter(|v| {
        audio_stream_count == 0
            && v.codec_name.as_deref().is_some_and(is_still_codec)
            && duration_secs.is_none_or(|d| d < 0.5)
    }) {
        return Ok(MediaInfo {
            duration_ms: STILL_SOURCE_MS,
            width: v.width.unwrap_or(0),
            height: v.height.unwrap_or(0),
            fps: 30.0,
            video_codec: v.codec_name.clone().unwrap_or_default(),
            audio_codec: None,
            audio_stream_count: 0,
            still: true,
        });
    }
    let duration_secs = duration_secs.ok_or_else(|| anyhow!("could not determine duration"))?;

    if !duration_secs.is_finite() || duration_secs <= 0.0 {
        anyhow::bail!("media duration must be positive");
    }
    if video.is_none() && audio_stream_count == 0 {
        anyhow::bail!("no playable video or audio stream");
    }
    let fps = video
        .and_then(|v| v.avg_frame_rate.as_deref().or(v.r_frame_rate.as_deref()))
        .and_then(parse_fraction)
        .unwrap_or(30.0);

    Ok(MediaInfo {
        duration_ms: (duration_secs * 1000.0) as i64,
        width: video.and_then(|v| v.width).unwrap_or(0),
        height: video.and_then(|v| v.height).unwrap_or(0),
        fps,
        video_codec: video.and_then(|v| v.codec_name.clone()).unwrap_or_default(),
        audio_codec: audio.and_then(|a| a.codec_name.clone()),
        audio_stream_count,
        still: false,
    })
}

// ffmpeg reports framerate as a fraction string like "30000/1001".
fn parse_fraction(s: &str) -> Option<f64> {
    let (num, den) = s.split_once('/')?;
    let n: f64 = num.parse().ok()?;
    let d: f64 = den.parse().ok()?;
    if d == 0.0 {
        None
    } else {
        Some(n / d)
    }
}

/// Find the latest keyframe at-or-before `target_ms` in the source's
/// video stream. Used by smart-cut to decide whether a stream-copy export
/// will land cleanly on the In mark, or whether we need to re-encode.
///
/// Implementation: ffprobe with `-skip_frame nokey` lists only keyframes;
/// `-read_intervals START%+DURATION` constrains the scan to a small window
/// before the target so this stays cheap even for long videos.
pub fn nearest_keyframe_before(source: &Path, target_ms: i64) -> Result<i64> {
    let target_s = (target_ms as f64 / 1000.0).max(0.0);
    // 5-second look-back covers typical 1–2s GOPs plus the long end of
    // most encoder defaults. Files with huge keyframe intervals (10s+)
    // would benefit from a larger window, but those are rare for editing
    // sources.
    let window_start = (target_s - 5.0).max(0.0);
    let window_dur = (target_s - window_start) + 0.2;

    let output = crate::platform::command("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-skip_frame", "nokey"])
        .args([
            "-read_intervals",
            &format!("{:.3}%+{:.3}", window_start, window_dur),
        ])
        .args(["-show_entries", "frame=pts_time"])
        .args(["-of", "csv=p=0"])
        .arg(source)
        .output()
        .context("failed to spawn ffprobe for keyframe probe")?;

    if !output.status.success() {
        return Err(anyhow!(
            "ffprobe keyframe probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut best: Option<f64> = None;
    for line in text.lines() {
        let s = line.trim().trim_end_matches(',');
        if s.is_empty() {
            continue;
        }
        if let Ok(t) = s.parse::<f64>() {
            // 1 ms slack on the upper bound — pts_time can be exactly at
            // target_s and we still want to count it as "at-or-before".
            if t <= target_s + 0.001 {
                best = Some(best.map(|b| b.max(t)).unwrap_or(t));
            }
        }
    }
    let kt = best.ok_or_else(|| anyhow!("no keyframe found at or before {target_ms}ms"))?;
    Ok((kt * 1000.0) as i64)
}

pub fn format_timestamp(ms: i64) -> String {
    let total_secs = ms / 1000;
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    let frac = ms % 1000;
    if h > 0 {
        format!("{:02}:{:02}:{:02}.{:03}", h, m, s, frac)
    } else {
        format!("{:02}:{:02}.{:03}", m, s, frac)
    }
}

#[cfg(test)]
mod layer_media_tests {
    use super::*;
    #[test]
    fn audio_cover_art_is_not_a_video_layer() {
        let stream: FfprobeStream = serde_json::from_str(
            r#"{"codec_type":"video","width":600,"height":600,"disposition":{"attached_pic":1}}"#,
        )
        .unwrap();
        assert!(!stream.is_video());
        let stream: FfprobeStream =
            serde_json::from_str(r#"{"codec_type":"video","width":600,"height":600}"#).unwrap();
        assert!(stream.is_video());
    }
}
