//! Post-encode verification: probe the finished file and check that the video and audio
//! streams have the same length, and that the file is as long as expected.
//!
//! `check` is pure (MediaInfo in, report out) so it can be tested without ffmpeg;
//! `verify` is the async wrapper that runs ffprobe on the output.

use serde::Serialize;
use std::path::Path;

use crate::probe::{self, MediaInfo};

/// Audio and video may differ by this much more than they already did in the source
/// (encoder priming / padding is a few tens of milliseconds).
pub const AV_TOLERANCE_SEC: f64 = 0.25;
/// The output may be this much shorter or longer than expected…
pub const LENGTH_TOLERANCE_SEC: f64 = 0.5;
/// …plus this fraction of the expected length (container rounding on long files).
pub const LENGTH_TOLERANCE_RATIO: f64 = 0.001;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Verification {
    /// Length the output should have (the source length, unless a step trims it).
    pub expected_sec: f64,
    /// Container length of the output.
    pub output_sec: f64,
    pub video_sec: Option<f64>,
    /// One entry per output audio track, in order.
    pub audio_sec: Vec<Option<f64>>,
    /// Empty when everything matches.
    pub issues: Vec<String>,
}

impl Verification {
    pub fn ok(&self) -> bool {
        self.issues.is_empty()
    }
}

/// Probe `output` and compare it with `expected_sec` and with `source` (if known).
pub async fn verify(ffprobe: &Path, output: &Path, expected_sec: f64, source: Option<&MediaInfo>) -> Verification {
    match probe::probe(ffprobe, output).await {
        Ok(out) => check(&out, expected_sec, source),
        Err(e) => Verification {
            expected_sec,
            issues: vec![format!("cannot read the output to verify it: {e}")],
            ..Default::default()
        },
    }
}

/// Compare stream lengths in `out`. A gap the source already had is not blamed on the encode.
pub fn check(out: &MediaInfo, expected_sec: f64, source: Option<&MediaInfo>) -> Verification {
    let video_sec = out.video.as_ref().and_then(|v| v.duration_sec);
    let audio_sec: Vec<Option<f64>> = out.audio.iter().map(|a| a.duration_sec).collect();
    let mut issues = Vec::new();
    let source_gap = source.map_or(0.0, av_gap);

    // 1. Audio vs video, per track.
    if let Some(v) = video_sec {
        for (i, a) in audio_sec.iter().enumerate() {
            let Some(a) = *a else { continue };
            let gap = (v - a).abs();
            if gap > source_gap + AV_TOLERANCE_SEC {
                let longer = if a > v { "audio" } else { "video" };
                issues.push(format!(
                    "audio track {} is {a:.2} s but video is {v:.2} s ({longer} longer by {gap:.2} s)",
                    i + 1
                ));
            }
        }
    }

    // 2. Each stream (and the container) vs the expected length: catches truncated encodes.
    // A stream the source already had shorter may stay that much shorter.
    if expected_sec > 0.0 {
        let tolerance = LENGTH_TOLERANCE_SEC + expected_sec * LENGTH_TOLERANCE_RATIO + source_gap;
        let mut lengths: Vec<(String, f64)> = Vec::new();
        if let Some(v) = video_sec {
            lengths.push(("video".into(), v));
        }
        for (i, a) in audio_sec.iter().enumerate() {
            if let Some(a) = *a {
                lengths.push((format!("audio track {}", i + 1), a));
            }
        }
        if lengths.is_empty() {
            lengths.push(("output".into(), out.duration_sec));
        }
        for (what, len) in lengths {
            if (len - expected_sec).abs() > tolerance {
                issues.push(format!("{what} is {len:.2} s, expected {expected_sec:.2} s"));
            }
        }
    }

    Verification { expected_sec, output_sec: out.duration_sec, video_sec, audio_sec, issues }
}

/// Largest audio/video length difference in a file (0 when not measurable).
fn av_gap(m: &MediaInfo) -> f64 {
    let Some(v) = m.video.as_ref().and_then(|v| v.duration_sec) else { return 0.0 };
    m.audio.iter().filter_map(|a| a.duration_sec).map(|a| (v - a).abs()).fold(0.0, f64::max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{AudioInfo, VideoInfo};

    fn media(video: Option<f64>, audio: &[Option<f64>]) -> MediaInfo {
        MediaInfo {
            duration_sec: video.into_iter().chain(audio.iter().flatten().copied()).fold(0.0, f64::max),
            video: video.map(|d| VideoInfo { duration_sec: Some(d), ..Default::default() }),
            audio: audio.iter().map(|d| AudioInfo { duration_sec: *d, ..Default::default() }).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn matching_streams_pass() {
        let r = check(&media(Some(60.0), &[Some(60.02)]), 60.0, None);
        assert!(r.ok(), "{:?}", r.issues);
        assert_eq!(r.video_sec, Some(60.0));
        assert_eq!(r.audio_sec, vec![Some(60.02)]);
    }

    #[test]
    fn audio_shorter_than_video_fails() {
        let r = check(&media(Some(60.0), &[Some(42.0)]), 60.0, None);
        assert_eq!(r.issues.len(), 2, "{:?}", r.issues);
        assert_eq!(r.issues[0], "audio track 1 is 42.00 s but video is 60.00 s (video longer by 18.00 s)");
        assert_eq!(r.issues[1], "audio track 1 is 42.00 s, expected 60.00 s");
    }

    #[test]
    fn only_the_bad_track_is_reported() {
        let r = check(&media(Some(10.0), &[Some(10.0), Some(11.0)]), 10.0, None);
        assert!(r.issues[0].starts_with("audio track 2 is 11.00 s"), "{:?}", r.issues);
        assert!(r.issues[0].ends_with("(audio longer by 1.00 s)"));
    }

    #[test]
    fn gap_already_in_the_source_is_tolerated() {
        let src = media(Some(30.0), &[Some(29.0)]);
        let out = media(Some(30.0), &[Some(29.05)]);
        assert!(check(&out, 30.0, Some(&src)).ok());
        assert!(!check(&out, 30.0, None).ok(), "without the source the 1 s gap is an issue");
    }

    #[test]
    fn truncated_output_fails() {
        let r = check(&media(Some(12.0), &[Some(12.0)]), 95.0, None);
        assert_eq!(r.issues, vec!["video is 12.00 s, expected 95.00 s", "audio track 1 is 12.00 s, expected 95.00 s"]);
    }

    #[test]
    fn long_files_get_a_proportional_tolerance() {
        // 2 h: 0.5 s + 7.2 s allowed.
        assert!(check(&media(Some(7203.0), &[Some(7203.0)]), 7200.0, None).ok());
        assert!(!check(&media(Some(7190.0), &[Some(7190.0)]), 7200.0, None).ok());
    }

    #[test]
    fn falls_back_to_container_length_when_streams_have_none() {
        let mut out = media(None, &[None]);
        out.duration_sec = 3.0;
        assert_eq!(check(&out, 10.0, None).issues, vec!["output is 3.00 s, expected 10.00 s"]);
        out.duration_sec = 10.0;
        assert!(check(&out, 10.0, None).ok());
    }
}
