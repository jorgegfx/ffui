//! Media analysis: run ffprobe once per input and normalize its JSON into `MediaInfo`.
//!
//! `parse` is pure (JSON in, `MediaInfo` out) so it can be tested with fixtures;
//! `probe` is the thin async wrapper that spawns ffprobe.

use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use crate::process::ff_command;

/// Per-file ffprobe timeout (spec: 15 s).
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaInfo {
    pub duration_sec: f64,
    pub size_bytes: u64,
    /// Total bitrate in kb/s (from the container, or size / duration).
    pub bitrate_k: u64,
    /// `format.format_name`, e.g. "mov,mp4,m4a,3gp,3g2,mj2".
    pub container: String,
    /// First real video stream (cover art excluded). `None` for audio-only files.
    pub video: Option<VideoInfo>,
    pub audio: Vec<AudioInfo>,
    pub subtitles: Vec<SubtitleInfo>,
    /// Streams the resolver never maps: data, attachments, cover art, extra video.
    pub other_streams: usize,
    pub chapters: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoInfo {
    /// Absolute stream index in the input (used for `-map 0:<index>`).
    pub index: usize,
    pub codec: String,
    pub profile: Option<String>,
    /// Stored size, before rotation.
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub pix_fmt: String,
    pub bit_depth: u32,
    pub hdr: bool,
    pub color_transfer: Option<String>,
    pub color_primaries: Option<String>,
    /// Degrees from the display matrix / `rotate` tag; 0 when absent.
    pub rotation: i32,
    pub field_order: Option<String>,
    /// `None` when missing or `0:1` (unknown).
    pub sar: Option<String>,
    pub dar: Option<String>,
    /// Video bitrate in kb/s; estimated from the total when the stream doesn't report it.
    pub bitrate_k: u64,
    /// Stream length (MP4 `duration`, MKV `DURATION` tag); `None` when not reported.
    pub duration_sec: Option<f64>,
}

impl VideoInfo {
    /// Size as shown to the viewer: FFmpeg auto-rotates, so ±90° swaps width and height.
    pub fn display_size(&self) -> (u32, u32) {
        if self.rotation.rem_euclid(180) == 90 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioInfo {
    pub index: usize,
    pub codec: String,
    pub channels: u32,
    pub sample_rate: u32,
    pub language: Option<String>,
    /// kb/s, 0 = unknown.
    pub bitrate_k: u64,
    /// Stream length; `None` when not reported.
    pub duration_sec: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleInfo {
    pub index: usize,
    pub codec: String,
    pub language: Option<String>,
    /// PGS, VobSub, DVB: can't be stored in MP4.
    pub image_based: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error("cannot run ffprobe: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("ffprobe timed out after {} s", PROBE_TIMEOUT.as_secs())]
    Timeout,
    #[error("ffprobe failed: {0}")]
    Failed(String),
    #[error("unreadable ffprobe output: {0}")]
    Json(#[from] serde_json::Error),
}

/// Probe `input` with the ffprobe binary at `ffprobe`.
pub async fn probe(ffprobe: &Path, input: &Path) -> Result<MediaInfo, ProbeError> {
    let mut cmd = ff_command(ffprobe);
    cmd.args([
        "-v", "error",
        "-print_format", "json",
        "-show_format", "-show_streams", "-show_chapters",
    ])
    .arg(input)
    .stdin(Stdio::null());

    // On timeout the future (and the child with it) is dropped; kill_on_drop ends ffprobe.
    let out = tokio::time::timeout(PROBE_TIMEOUT, cmd.spawn()?.wait_with_output())
        .await
        .map_err(|_| ProbeError::Timeout)??;
    if !out.status.success() {
        return Err(ProbeError::Failed(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    let file_size = std::fs::metadata(input).map(|m| m.len()).unwrap_or(0);
    parse(&out.stdout, file_size)
}

/// Normalize ffprobe JSON. `file_size` is used when the container doesn't report a size.
pub fn parse(json: &[u8], file_size: u64) -> Result<MediaInfo, ProbeError> {
    let j: Value = serde_json::from_slice(json)?;
    let fmt = &j["format"];

    let duration_sec = num_f64(&fmt["duration"]).unwrap_or(0.0);
    let size_bytes = num_u64(&fmt["size"]).unwrap_or(file_size);
    let mut bitrate_k = num_u64(&fmt["bit_rate"]).unwrap_or(0) / 1000;
    if bitrate_k == 0 && duration_sec > 0.0 {
        bitrate_k = (size_bytes as f64 * 8.0 / duration_sec / 1000.0) as u64;
    }

    let mut m = MediaInfo {
        duration_sec,
        size_bytes,
        bitrate_k,
        container: text(&fmt["format_name"]).unwrap_or_default(),
        chapters: j["chapters"].as_array().map_or(0, |c| c.len()),
        ..Default::default()
    };

    for s in j["streams"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let index = s["index"].as_u64().unwrap_or(0) as usize;
        let is_cover_art = s["disposition"]["attached_pic"].as_u64() == Some(1);
        let language = text(&s["tags"]["language"]).filter(|l| l != "und");
        let stream_k = num_u64(&s["bit_rate"])
            .or_else(|| num_u64(&s["tags"]["BPS"])) // MKV puts it in tags
            .unwrap_or(0)
            / 1000;
        match s["codec_type"].as_str() {
            Some("video") if m.video.is_none() && !is_cover_art => {
                m.video = Some(parse_video(s, index, stream_k));
            }
            Some("audio") => m.audio.push(AudioInfo {
                index,
                codec: text(&s["codec_name"]).unwrap_or_default(),
                channels: s["channels"].as_u64().unwrap_or(2) as u32,
                sample_rate: num_u64(&s["sample_rate"]).unwrap_or(0) as u32,
                language,
                bitrate_k: stream_k,
                duration_sec: stream_duration(s),
            }),
            Some("subtitle") => {
                let codec = text(&s["codec_name"]).unwrap_or_default();
                m.subtitles.push(SubtitleInfo {
                    index,
                    image_based: is_image_subtitle(&codec),
                    codec,
                    language,
                });
            }
            _ => m.other_streams += 1,
        }
    }

    // MKV/WebM often don't report a per-stream video bitrate: estimate it from the total.
    if let Some(v) = m.video.as_mut()
        && v.bitrate_k == 0 && bitrate_k > 0 {
            let audio_k: u64 = m.audio.iter().map(|a| if a.bitrate_k > 0 { a.bitrate_k } else { 128 }).sum();
            v.bitrate_k = bitrate_k.saturating_sub(audio_k).max(bitrate_k / 2);
        }
    Ok(m)
}

fn parse_video(s: &Value, index: usize, bitrate_k: u64) -> VideoInfo {
    let pix_fmt = text(&s["pix_fmt"]).unwrap_or_default();
    let color_transfer = text(&s["color_transfer"]);
    let fps = [&s["avg_frame_rate"], &s["r_frame_rate"]]
        .into_iter()
        .filter_map(|r| r.as_str().map(parse_rate))
        .find(|f| *f > 0.0)
        .unwrap_or(0.0);
    let rotation = s["side_data_list"]
        .as_array()
        .and_then(|l| l.iter().find_map(|d| d["rotation"].as_f64()))
        .or_else(|| num_f64(&s["tags"]["rotate"]))
        .unwrap_or(0.0) as i32;
    let bit_depth = num_u64(&s["bits_per_raw_sample"])
        .map(|b| b as u32)
        .filter(|b| *b > 0)
        .unwrap_or_else(|| bit_depth_of(&pix_fmt));

    VideoInfo {
        index,
        codec: text(&s["codec_name"]).unwrap_or_default(),
        profile: text(&s["profile"]),
        width: s["width"].as_u64().unwrap_or(0) as u32,
        height: s["height"].as_u64().unwrap_or(0) as u32,
        fps,
        bit_depth,
        hdr: matches!(color_transfer.as_deref(), Some("smpte2084" | "arib-std-b67")),
        color_transfer,
        color_primaries: text(&s["color_primaries"]),
        rotation,
        field_order: text(&s["field_order"]),
        sar: text(&s["sample_aspect_ratio"]).filter(|r| r != "0:1"),
        dar: text(&s["display_aspect_ratio"]).filter(|r| r != "0:1"),
        bitrate_k,
        duration_sec: stream_duration(s),
        pix_fmt,
    }
}

/// Stream length in seconds: `duration` (MP4, MOV) or the `DURATION` tag MKV/WebM write
/// as `HH:MM:SS.nnnnnnnnn` (sometimes suffixed with a language, `DURATION-eng`).
fn stream_duration(s: &Value) -> Option<f64> {
    if let Some(d) = num_f64(&s["duration"]).filter(|d| *d > 0.0) {
        return Some(d);
    }
    let tags = s["tags"].as_object()?;
    tags.iter()
        .find(|(k, _)| k.to_ascii_uppercase().starts_with("DURATION"))
        .and_then(|(_, v)| v.as_str())
        .and_then(parse_clock)
        .filter(|d| *d > 0.0)
}

/// `HH:MM:SS.fff` → seconds.
fn parse_clock(t: &str) -> Option<f64> {
    let mut parts = t.trim().split(':').rev();
    let sec: f64 = parts.next()?.parse().ok()?;
    let min: f64 = parts.next().map_or(Some(0.0), |m| m.parse().ok())?;
    let hour: f64 = parts.next().map_or(Some(0.0), |h| h.parse().ok())?;
    Some(hour * 3600.0 + min * 60.0 + sec)
}

/// Bit depth from a pixel format name: yuv420p10le → 10, p010le → 10, yuv420p → 8.
pub fn bit_depth_of(pix_fmt: &str) -> u32 {
    if pix_fmt.contains("p10") || pix_fmt.starts_with("p010") {
        10
    } else if pix_fmt.contains("p12") {
        12
    } else if pix_fmt.contains("p16") || pix_fmt.starts_with("p016") {
        16
    } else {
        8
    }
}

fn is_image_subtitle(codec: &str) -> bool {
    matches!(codec, "hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" | "dvb_teletext" | "xsub")
}

pub fn parse_rate(r: &str) -> f64 {
    let mut it = r.split('/');
    let n: f64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let d: f64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(1.0);
    if d == 0.0 { 0.0 } else { n / d }
}

/// Non-empty string value; "N/A" and "unknown" count as missing.
fn text(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|s| !s.is_empty() && *s != "N/A" && *s != "unknown")
        .map(str::to_string)
}

/// ffprobe writes most numbers as strings; accept both.
fn num_f64(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())
}

fn num_u64(v: &Value) -> Option<u64> {
    num_f64(v).filter(|n| *n >= 0.0).map(|n| n as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE_MP4: &str = r#"{
      "streams": [
        { "index": 0, "codec_name": "hevc", "codec_type": "video", "profile": "Main 10",
          "width": 3840, "height": 2160, "pix_fmt": "yuv420p10le",
          "sample_aspect_ratio": "1:1", "display_aspect_ratio": "16:9",
          "color_transfer": "arib-std-b67", "color_primaries": "bt2020",
          "field_order": "progressive", "r_frame_rate": "60/1", "avg_frame_rate": "60000/1001",
          "bit_rate": "48000000", "duration": "12.512500",
          "side_data_list": [ { "side_data_type": "Display Matrix", "rotation": -90 } ] },
        { "index": 1, "codec_name": "aac", "codec_type": "audio", "sample_rate": "48000",
          "channels": 2, "bit_rate": "192000", "tags": { "language": "und" } },
        { "index": 2, "codec_type": "data", "codec_name": "none" }
      ],
      "chapters": [],
      "format": { "format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration": "12.500000",
                  "size": "75000000", "bit_rate": "48200000" }
    }"#;

    const MOVIE_MKV: &str = r#"{
      "streams": [
        { "index": 0, "codec_name": "mjpeg", "codec_type": "video", "width": 600, "height": 600,
          "disposition": { "attached_pic": 1 } },
        { "index": 1, "codec_name": "h264", "codec_type": "video", "width": 1920, "height": 1080,
          "pix_fmt": "yuv420p", "sample_aspect_ratio": "0:1", "avg_frame_rate": "24000/1001",
          "tags": { "DURATION": "00:01:40.016000000" } },
        { "index": 2, "codec_name": "ac3", "codec_type": "audio", "channels": 6,
          "sample_rate": "48000", "tags": { "language": "eng", "BPS": "640000" } },
        { "index": 3, "codec_name": "subrip", "codec_type": "subtitle", "tags": { "language": "spa" } },
        { "index": 4, "codec_name": "hdmv_pgs_subtitle", "codec_type": "subtitle" }
      ],
      "chapters": [ {}, {} ],
      "format": { "format_name": "matroska,webm", "duration": "100.0", "bit_rate": "5000000" }
    }"#;

    #[test]
    fn parses_phone_hdr_clip() {
        let m = parse(PHONE_MP4.as_bytes(), 0).unwrap();
        assert_eq!(m.duration_sec, 12.5);
        assert_eq!(m.size_bytes, 75_000_000);
        assert_eq!(m.bitrate_k, 48_200);
        let v = m.video.unwrap();
        assert_eq!((v.codec.as_str(), v.width, v.height), ("hevc", 3840, 2160));
        assert!((v.fps - 59.94).abs() < 0.01);
        assert_eq!(v.bit_depth, 10);
        assert!(v.hdr);
        assert_eq!(v.rotation, -90);
        assert_eq!(v.display_size(), (2160, 3840));
        assert_eq!(v.bitrate_k, 48_000);
        assert_eq!(v.duration_sec, Some(12.5125));
        assert_eq!(m.audio[0].duration_sec, None, "not reported");
        assert_eq!(m.audio.len(), 1);
        assert_eq!(m.audio[0].language, None, "'und' is not a language");
        assert_eq!(m.other_streams, 1);
    }

    #[test]
    fn parses_mkv_with_cover_art_and_subtitles() {
        let m = parse(MOVIE_MKV.as_bytes(), 62_500_000).unwrap();
        assert_eq!(m.size_bytes, 62_500_000, "falls back to the file size");
        let v = m.video.as_ref().unwrap();
        assert_eq!(v.index, 1, "cover art is skipped");
        assert_eq!(v.sar, None, "0:1 means unknown");
        assert_eq!(v.bit_depth, 8);
        assert!(!v.hdr);
        assert_eq!(v.bitrate_k, 5000 - 640, "estimated from total minus audio");
        assert_eq!(m.audio[0].bitrate_k, 640, "read from MKV BPS tag");
        assert!((v.duration_sec.unwrap() - 100.016).abs() < 1e-9, "read from MKV DURATION tag");
        assert_eq!(m.audio[0].channels, 6);
        assert_eq!(m.subtitles.len(), 2);
        assert!(!m.subtitles[0].image_based);
        assert!(m.subtitles[1].image_based);
        assert_eq!(m.other_streams, 1, "cover art");
        assert_eq!(m.chapters, 2);
    }

    #[test]
    fn audio_only_file_has_no_video() {
        let json = r#"{ "streams": [ { "index": 0, "codec_type": "audio", "codec_name": "mp3", "channels": 2 } ],
                        "format": { "duration": "10", "size": "160000" } }"#;
        let m = parse(json.as_bytes(), 0).unwrap();
        assert!(m.video.is_none());
        assert_eq!(m.bitrate_k, 128, "derived from size / duration");
    }

    #[test]
    fn bit_depth_from_pix_fmt() {
        assert_eq!(bit_depth_of("yuv420p"), 8);
        assert_eq!(bit_depth_of("yuv410p"), 8);
        assert_eq!(bit_depth_of("yuv422p10le"), 10);
        assert_eq!(bit_depth_of("p010le"), 10);
        assert_eq!(bit_depth_of("yuv444p12le"), 12);
    }
}
