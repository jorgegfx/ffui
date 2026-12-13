//! Resolver: profile + media facts → `Plan` (ordered ffmpeg args, reasons, warnings).
//!
//! Pure function, no I/O, so every case can be table-tested without FFmpeg.
//!
//! Not yet implemented (each reported as a plan warning when a profile asks for it):
//! `maxFileSizeMB` (two-pass), improvement `steps` (M3), `audio.loudnorm` (M3).

use serde::Serialize;
use std::path::Path;

use crate::capabilities::{Capabilities, HwStatus};
use crate::encoders;
use crate::probe::{AudioInfo, MediaInfo};
use crate::profiles::Profile;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PlanKind {
    /// Nothing the profile can reduce applies: leave the file alone.
    Skip,
    /// Video copied; only streams change (audio tracks, subtitles, data).
    Remux,
    /// Video re-encoded.
    Encode,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub kind: PlanKind,
    /// Reduction factors that apply, e.g. "frame rate 60 -> 30".
    pub reasons: Vec<String>,
    /// Fallbacks, dropped streams and unsupported options; shown as chips in the UI.
    pub warnings: Vec<String>,
    /// Video encoder when `kind == Encode`.
    pub encoder: Option<String>,
    /// ffmpeg arguments (without the program name). Empty when `kind == Skip`.
    pub args: Vec<String>,
    /// Rough output size in bytes, low and high: a range, not a promise.
    pub estimate: Option<(u64, u64)>,
}

impl Plan {
    /// One line for the UI: "Encode with h264_nvenc: resolution 1920x1080 -> 1280x720; …",
    /// then one "⚠ …" line per warning.
    pub fn summary(&self) -> String {
        let mut s = match self.kind {
            PlanKind::Encode => format!("Encode with {}", self.encoder.as_deref().unwrap_or("?")),
            PlanKind::Remux => "Remux (video copied)".to_string(),
            PlanKind::Skip => "Already within every limit of the profile".to_string(),
        };
        if !self.reasons.is_empty() {
            s.push_str(": ");
            s.push_str(&self.reasons.join("; "));
        }
        for w in &self.warnings {
            s.push_str(&format!("\n⚠ {w}"));
        }
        s
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("input has no video stream")]
    NoVideo,
    #[error("no usable encoder for {0}")]
    NoEncoder(String),
}

/// The encoder picked for a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderChoice {
    pub codec: String,
    pub encoder: String,
    /// VAAPI render node, when the encoder needs one.
    pub device: Option<String>,
}

/// Walk `codecs × backends` in profile order and take the first encoder that works on
/// this machine and supports the needed bit depth. Also returns the fallback warnings
/// (hardware encoders the build lists but that failed their test, codec fallback).
pub fn choose_encoder(p: &Profile, caps: &Capabilities) -> (Option<EncoderChoice>, Vec<String>) {
    let ten_bit = p.video.bit_depth >= 10;
    let software_only = vec!["software".to_string()];
    let backends = if p.video.backends.is_empty() { &software_only } else { &p.video.backends };
    let mut unusable: Vec<String> = Vec::new();

    for codec in &p.video.codecs {
        for backend in backends {
            if backend == "software" {
                if let Some(enc) = encoders::software_encoder(codec).filter(|e| caps.has_video_encoder(e)) {
                    return (Some(choice(codec, enc, None)), fallback_warnings(p, codec, enc, &unusable));
                }
                continue;
            }
            let name = format!("{codec}_{backend}");
            let Some(hw) = caps.hw_encoder(&name) else { continue }; // not in this build/OS
            if hw.status == HwStatus::Ok && (!ten_bit || hw.supports_10bit == Some(true)) {
                return (Some(choice(codec, &name, hw.device.clone())), fallback_warnings(p, codec, &name, &unusable));
            }
            unusable.push(if hw.status == HwStatus::Ok { format!("{name} (no 10-bit)") } else { name });
        }
    }
    (None, Vec::new())
}

fn choice(codec: &str, encoder: &str, device: Option<String>) -> EncoderChoice {
    EncoderChoice { codec: codec.into(), encoder: encoder.into(), device }
}

fn fallback_warnings(p: &Profile, codec: &str, encoder: &str, unusable: &[String]) -> Vec<String> {
    let mut w = Vec::new();
    if codec != p.video.codecs[0] {
        w.push(format!("no usable {} encoder; using {codec}", p.video.codecs[0]));
    }
    if !unusable.is_empty() {
        w.push(format!("{} unavailable; using {encoder}", unusable.join(", ")));
    }
    w
}

/// Build the plan for one file. `output` is the path ffmpeg writes to (the runner
/// passes the `.partial` name and renames on success).
pub fn resolve(
    p: &Profile,
    caps: &Capabilities,
    m: &MediaInfo,
    input: &Path,
    output: &Path,
) -> Result<Plan, ResolveError> {
    let v = m.video.as_ref().ok_or(ResolveError::NoVideo)?;
    let lim = &p.limits;
    let ext = p.container.format.as_str();
    let mut reasons: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut vf: Vec<String> = Vec::new();
    let mut reencode = false;

    if lim.max_file_size_mb.is_some() {
        warnings.push("maxFileSizeMB is not applied yet".into());
    }
    if !p.steps.is_empty() {
        warnings.push("improvement steps are not applied yet".into());
    }
    if p.audio.loudnorm {
        warnings.push("loudness normalization is not applied yet".into());
    }

    // ---- Encoder: decided up front, required only if the video is re-encoded -------
    let ten_bit = p.video.bit_depth >= 10;
    let (choice, fallback) = choose_encoder(p, caps);
    let codec = choice.as_ref().map_or(p.video.codecs[0].as_str(), |c| c.codec.as_str());

    // ---- 1. Resolution (on the displayed, rotated size) ----------------------------
    let (dw, dh) = v.display_size();
    if let Some((tw, th)) = scaled_size(dw, dh, lim.max_short_side, lim.max_long_side) {
        vf.push(format!("scale={tw}:{th}:flags=lanczos"));
        reasons.push(format!("resolution {dw}x{dh} -> {tw}x{th}"));
        reencode = true;
    }

    // ---- 2. Frame rate -------------------------------------------------------------
    if let Some(max_fps) = lim.max_fps
        && v.fps > max_fps + 0.5 {
            vf.push(format!("fps={}", fmt_num(max_fps)));
            reasons.push(format!("frame rate {} -> {}", fmt_num(v.fps), fmt_num(max_fps)));
            reencode = true;
        }

    // ---- 3. Codec (a source codec the profile prefers over the target is kept) -------
    let rank = |c: &str| p.video.codecs.iter().position(|x| x == c);
    let source_preferred = matches!((rank(&v.codec), rank(codec)), (Some(s), Some(t)) if s <= t);
    if v.codec != codec && !source_preferred {
        reasons.push(format!("codec {} -> {codec}", v.codec));
        reencode = true;
    }

    // ---- 4. Bit depth / chroma -----------------------------------------------------
    if v.bit_depth > p.video.bit_depth || !v.pix_fmt.starts_with("yuv420p") {
        reasons.push(format!("pixel format {} -> {}-bit 4:2:0", v.pix_fmt, p.video.bit_depth));
        reencode = true;
    }
    if v.hdr && p.video.bit_depth < 10 {
        warnings.push("HDR source: output is 8-bit SDR without tone mapping; colors may look washed out".into());
    }

    // ---- 5. Video bitrate: relative cap with floor, absolute cap -------------------
    // The floor keeps the cap at or above it, so a source already below the floor never
    // gets a cap below its own bitrate (filtered out just below).
    let mut cap_k: Option<u64> = None;
    if v.bitrate_k > 0
        && let Some(r) = lim.max_bitrate_ratio {
            let floor = lim.min_video_bitrate_k.unwrap_or(0);
            cap_k = Some(((v.bitrate_k as f64 * r) as u64).max(floor));
        }
    if let Some(abs) = lim.max_video_bitrate_k {
        cap_k = Some(cap_k.map_or(abs, |c| c.min(abs)));
    }
    let cap_k = cap_k.filter(|c| v.bitrate_k == 0 || *c < v.bitrate_k);
    if let Some(c) = cap_k {
        reasons.push(format!("video bitrate {} -> max {c} kb/s", v.bitrate_k));
        reencode = true;
    }

    // ---- 6. Audio tracks -----------------------------------------------------------
    let keep_audio = p.audio.max_tracks.map_or(m.audio.len(), |n| n.min(m.audio.len()));
    if m.audio.len() > keep_audio {
        reasons.push(format!("drop {} extra audio track(s)", m.audio.len() - keep_audio));
    }

    // ---- 7. Audio codec / bitrate / channels, per kept track -----------------------
    let mut audio_args: Vec<String> = Vec::new();
    for (i, a) in m.audio.iter().take(keep_audio).enumerate() {
        if audio_within(p, a) {
            audio_args.extend([format!("-c:a:{i}"), "copy".into()]);
        } else {
            let ch = a.channels.min(p.audio.max_channels); // never upmix: mono stays mono
            let enc = if p.audio.codec == "opus" { "libopus" } else { p.audio.codec.as_str() };
            reasons.push(format!(
                "audio track {} {} {}ch {} kb/s -> {} {ch}ch {} kb/s",
                i + 1, a.codec, a.channels, a.bitrate_k, p.audio.codec, p.audio.bitrate_k
            ));
            audio_args.extend([
                format!("-c:a:{i}"), enc.into(),
                format!("-b:a:{i}"), format!("{}k", p.audio.bitrate_k),
                format!("-ac:a:{i}"), ch.to_string(),
            ]);
        }
    }

    // ---- 8. Subtitles, data tracks, cover art ----------------------------------------
    let mp4_like = matches!(ext, "mp4" | "mov");
    let mut subs_kept: Vec<usize> = Vec::new();
    let mut image_dropped = 0;
    for s in &m.subtitles {
        let keep = match p.subtitles.as_str() {
            "drop-all" => false,
            "copy" => !(s.image_based && (mp4_like || ext == "webm")),
            _ => !s.image_based, // drop-image-based
        };
        if keep {
            subs_kept.push(s.index);
        } else if s.image_based && p.subtitles != "drop-all" {
            image_dropped += 1;
        }
    }
    let subs_dropped = m.subtitles.len() - subs_kept.len();
    if subs_dropped > 0 {
        reasons.push(format!("drop {subs_dropped} subtitle track(s)"));
    }
    if image_dropped > 0 {
        warnings.push(format!("{image_dropped} image-based subtitle track(s) dropped (can't be stored in {ext})"));
    }
    if m.other_streams > 0 {
        reasons.push(format!("drop {} data/cover-art stream(s)", m.other_streams));
    }

    // ---- Skip check ----------------------------------------------------------------
    if reasons.is_empty() {
        if p.skip_if.within_all_limits {
            return Ok(Plan { kind: PlanKind::Skip, reasons, warnings, encoder: None, args: Vec::new(), estimate: None });
        }
        reencode = true; // the profile asks to always encode
    }
    let choice = if reencode {
        let c = choice.ok_or_else(|| ResolveError::NoEncoder(p.video.codecs.join(", ")))?;
        warnings.extend(fallback);
        if let Some(f) = encoders::upload_filter(&c.encoder, ten_bit) {
            vf.push(f);
        }
        if cap_k.is_some() && !encoders::honors_maxrate(&c.encoder) {
            warnings.push(format!("{} ignores the bitrate cap in constant-quality mode", c.encoder));
        }
        Some(c)
    } else {
        None
    };

    // ---- Arguments -----------------------------------------------------------------
    let mut a: Vec<String> = ["-hide_banner", "-y", "-nostats", "-progress", "pipe:1"].map(String::from).to_vec();
    if let Some(c) = &choice {
        a.extend(encoders::input_args(&c.encoder, c.device.as_deref()));
    }
    a.extend(["-i".into(), input.to_string_lossy().into_owned()]);
    a.extend(["-map".into(), format!("0:{}", v.index)]);
    for t in m.audio.iter().take(keep_audio) {
        a.extend(["-map".into(), format!("0:{}", t.index)]);
    }
    for idx in &subs_kept {
        a.extend(["-map".into(), format!("0:{idx}")]);
    }
    a.extend(["-map_metadata", "0"].map(String::from));

    if let Some(c) = &choice {
        if !vf.is_empty() {
            a.extend(["-vf".into(), vf.join(",")]);
        }
        a.extend(encoders::video_args(&c.encoder, p.video.quality, &p.video.speed, ten_bit, mp4_like));
        if let Some(k) = p.video.keyframe_sec {
            let out_fps = lim.max_fps.map_or(v.fps, |m| v.fps.min(m));
            a.extend(["-g".into(), ((out_fps * k).round() as u64).max(1).to_string()]);
        }
        if let Some(k) = cap_k.filter(|_| encoders::honors_maxrate(&c.encoder)) {
            a.extend(["-maxrate".into(), format!("{k}k"), "-bufsize".into(), format!("{}k", k * 2)]);
        }
    } else {
        a.extend(["-c:v", "copy"].map(String::from));
    }

    a.extend(audio_args);

    if !subs_kept.is_empty() {
        let sub_codec = match ext {
            "mp4" | "mov" => "mov_text",
            "webm" => "webvtt",
            _ => "copy",
        };
        a.extend(["-c:s".into(), sub_codec.into()]);
    }
    if p.container.faststart && mp4_like {
        a.extend(["-movflags", "+faststart"].map(String::from));
    }
    a.extend(p.extra_args.iter().cloned());
    a.push(output.to_string_lossy().into_owned());

    // ---- Size estimate ----------------------------------------------------------------
    let audio_k: u64 = m
        .audio
        .iter()
        .take(keep_audio)
        .map(|t| if audio_within(p, t) { if t.bitrate_k > 0 { t.bitrate_k } else { p.audio.bitrate_k } } else { p.audio.bitrate_k })
        .sum();
    let source_video_k = if v.bitrate_k > 0 { v.bitrate_k } else { m.bitrate_k.saturating_sub(audio_k) };
    let (video_k, spread) = match &choice {
        None => (source_video_k as f64, 0.05),
        Some(c) => {
            let (w, h) = scaled_size(dw, dh, lim.max_short_side, lim.max_long_side).unwrap_or((dw, dh));
            let fps = lim.max_fps.map_or(v.fps, |f| v.fps.min(f)).max(1.0);
            let mut k = estimate_video_k(&c.codec, p.video.quality, w, h, fps);
            if let Some(cap) = cap_k {
                k = k.min(cap as f64);
            }
            if source_video_k > 0 {
                k = k.min(source_video_k as f64 * 1.1); // re-encoding rarely needs more than the source
            }
            (k, 0.4)
        }
    };
    let bytes = |f: f64| ((video_k * f + audio_k as f64) * 1000.0 / 8.0 * m.duration_sec) as u64;
    let estimate = (m.duration_sec > 0.0).then(|| (bytes(1.0 - spread), bytes(1.0 + spread)));

    Ok(Plan {
        kind: if choice.is_some() { PlanKind::Encode } else { PlanKind::Remux },
        reasons,
        warnings,
        encoder: choice.map(|c| c.encoder),
        args: a,
        estimate,
    })
}

/// The command as one line that can be pasted into a terminal on this OS
/// (PowerShell or cmd on Windows, a POSIX shell elsewhere).
pub fn command_line(program: &Path, args: &[String]) -> String {
    let prog = program.to_string_lossy();
    let mut line = if cfg!(windows) && prog.contains(' ') {
        format!("& {}", quote_arg(&prog, true)) // PowerShell needs & to run a quoted path
    } else {
        quote_arg(&prog, cfg!(windows))
    };
    for a in args {
        line.push(' ');
        line.push_str(&quote_arg(a, cfg!(windows)));
    }
    line
}

/// Quote one argument when needed: double quotes for Windows shells, single quotes for
/// POSIX shells.
pub fn quote_arg(a: &str, windows: bool) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "-_+=/.,:@%".contains(c) || (windows && c == '\\');
    if !a.is_empty() && a.chars().all(safe) {
        return a.to_string();
    }
    if windows {
        format!("\"{}\"", a.replace('"', "\\\""))
    } else {
        format!("'{}'", a.replace('\'', "'\\''"))
    }
}

/// Typical video bitrate (kb/s) for a codec at a profile quality: bits per pixel per
/// frame at q60, doubling about every 15 quality points. Rough by design; content
/// changes it a lot, which is why the plan shows a range.
pub fn estimate_video_k(codec: &str, quality: u32, w: u32, h: u32, fps: f64) -> f64 {
    let bpp = match codec {
        "hevc" => 0.045,
        "av1" => 0.035,
        "vp9" => 0.04,
        _ => 0.07, // h264
    };
    let q = 2f64.powf((quality as f64 - 60.0) / 15.0);
    bpp * q * w as f64 * h as f64 * fps / 1000.0
}

/// Copy the track untouched when it already meets the profile.
fn audio_within(p: &Profile, a: &AudioInfo) -> bool {
    p.audio.codec == "copy"
        || (p.audio.copy_if_within
            && a.codec == p.audio.codec
            && a.channels <= p.audio.max_channels
            && (a.bitrate_k == 0 || a.bitrate_k <= p.audio.bitrate_k + 8))
}

/// Target size when the short/long side limits require a downscale; `None` otherwise.
/// Keeps aspect ratio and even dimensions. Never upscales.
pub fn scaled_size(w: u32, h: u32, max_short: Option<u32>, max_long: Option<u32>) -> Option<(u32, u32)> {
    if w == 0 || h == 0 {
        return None;
    }
    let mut f: f64 = 1.0;
    if let Some(n) = max_short {
        f = f.min(n as f64 / w.min(h) as f64);
    }
    if let Some(n) = max_long {
        f = f.min(n as f64 / w.max(h) as f64);
    }
    if f >= 1.0 {
        return None;
    }
    let even = |x: f64| (((x / 2.0).round() * 2.0) as u32).max(2);
    Some((even(w as f64 * f), even(h as f64 * f)))
}

/// 30 → "30", 29.97 → "29.97".
fn fmt_num(x: f64) -> String {
    if x.fract() == 0.0 {
        format!("{x:.0}")
    } else {
        format!("{x:.3}").trim_end_matches('0').to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::HwEncoder;
    use crate::probe::{SubtitleInfo, VideoInfo};
    use crate::profiles;

    fn share() -> Profile {
        profiles::load("share-720p-h264").unwrap()
    }

    /// Software encoders only (no GPU).
    fn sw_caps() -> Capabilities {
        let mut c = Capabilities::default();
        c.encoders.video = ["libx264", "libx265", "libsvtav1"].map(String::from).to_vec();
        c.encoders.audio = ["aac", "libopus"].map(String::from).to_vec();
        c
    }

    fn hw(name: &str, status: HwStatus, ten_bit: Option<bool>) -> HwEncoder {
        let (codec, family) = name.split_once('_').unwrap();
        HwEncoder {
            name: name.into(),
            codec: codec.into(),
            family: family.into(),
            status,
            supports_10bit: ten_bit,
            ..Default::default()
        }
    }

    fn video(codec: &str, w: u32, h: u32, fps: f64, bitrate_k: u64) -> VideoInfo {
        VideoInfo {
            index: 0,
            codec: codec.into(),
            width: w,
            height: h,
            fps,
            pix_fmt: "yuv420p".into(),
            bit_depth: 8,
            bitrate_k,
            ..Default::default()
        }
    }

    fn aac(index: usize, channels: u32, bitrate_k: u64) -> AudioInfo {
        AudioInfo { index, codec: "aac".into(), channels, sample_rate: 48000, bitrate_k, ..Default::default() }
    }

    fn media(v: VideoInfo, audio: Vec<AudioInfo>) -> MediaInfo {
        MediaInfo { duration_sec: 60.0, video: Some(v), audio, ..Default::default() }
    }

    fn plan(p: &Profile, m: &MediaInfo) -> Plan {
        plan_with(p, &sw_caps(), m)
    }

    fn plan_with(p: &Profile, caps: &Capabilities, m: &MediaInfo) -> Plan {
        resolve(p, caps, m, Path::new("in.mov"), Path::new("out.partial.mp4")).unwrap()
    }

    /// Value following `flag` in the args.
    fn arg<'a>(pl: &'a Plan, flag: &str) -> Option<&'a str> {
        pl.args.iter().position(|a| a == flag).map(|i| pl.args[i + 1].as_str())
    }

    #[test]
    fn landscape_4k_60fps_is_scaled_capped_and_reencoded() {
        let m = media(video("hevc", 3840, 2160, 60.0, 40_000), vec![aac(1, 2, 128)]);
        let pl = plan(&share(), &m);
        assert_eq!(pl.kind, PlanKind::Encode);
        assert_eq!(pl.encoder.as_deref(), Some("libx264"));
        assert_eq!(arg(&pl, "-vf"), Some("scale=1280:720:flags=lanczos,fps=30"));
        assert_eq!(arg(&pl, "-crf"), Some("23"));
        assert_eq!(arg(&pl, "-preset"), Some("medium"));
        assert_eq!(arg(&pl, "-maxrate"), Some("28000k"));
        assert_eq!(arg(&pl, "-bufsize"), Some("56000k"));
        assert_eq!(arg(&pl, "-c:a:0"), Some("copy"));
        assert_eq!(arg(&pl, "-movflags"), Some("+faststart"));
        assert_eq!(pl.args.last().unwrap(), "out.partial.mp4");
    }

    #[test]
    fn estimate_is_a_range_capped_by_the_bitrate_cap() {
        let m = media(video("hevc", 3840, 2160, 60.0, 40_000), vec![aac(1, 2, 128)]);
        let pl = plan(&share(), &m);
        let (lo, hi) = pl.estimate.unwrap();
        assert!(lo < hi);
        // 720p30 H.264 q60 ≈ 1.9 Mb/s video + 128 kb/s audio.
        let mid = estimate_video_k("h264", 60, 1280, 720, 30.0) + 128.0;
        let expect = mid * 1000.0 / 8.0 * m.duration_sec;
        assert!((lo as f64) < expect && expect < hi as f64, "{lo} {expect} {hi}");

        // A low-bitrate source: never estimated above ~the source.
        let m = media(video("h264", 1920, 1080, 30.0, 1500), vec![aac(1, 2, 128)]);
        let (_, hi) = plan(&share(), &m).estimate.unwrap();
        assert!((hi as f64) < (1500.0 * 1.1 * 1.4 + 128.0) * 125.0 * m.duration_sec + 1.0);
    }

    #[test]
    fn keyframe_interval_follows_output_frame_rate() {
        let mut p = share();
        p.video.keyframe_sec = Some(10.0);
        let m = media(video("h264", 1920, 1080, 60.0, 8000), vec![aac(1, 2, 128)]);
        assert_eq!(arg(&plan(&p, &m), "-g"), Some("300"), "capped to 30 fps");
        assert_eq!(arg(&plan(&share(), &m), "-g"), None);
    }

    #[test]
    fn new_built_in_profiles_resolve() {
        let m = media(video("h264", 1920, 1080, 30.0, 8000), vec![aac(1, 2, 192)]);
        let av1 = crate::profiles::load("smallest-720p-av1").unwrap();
        let mut caps = sw_caps();
        caps.encoders.video.push("libsvtav1".into());
        caps.encoders.audio.push("libopus".into());
        let pl = plan_with(&av1, &caps, &m);
        assert_eq!(pl.encoder.as_deref(), Some("libsvtav1"));
        assert_eq!(arg(&pl, "-c:a:0"), Some("libopus"));
        let screen = crate::profiles::load("screen-recording").unwrap();
        let pl = plan(&screen, &m);
        assert_eq!(arg(&pl, "-g"), Some("300"));
        assert_eq!(arg(&pl, "-ac:a:0"), Some("1"));
    }

    #[test]
    fn quoting_for_each_shell() {
        assert_eq!(quote_arg("-c:v", false), "-c:v");
        assert_eq!(quote_arg("in put.mp4", false), "'in put.mp4'");
        assert_eq!(quote_arg("it's", false), "'it'\\''s'");
        assert_eq!(quote_arg("scale=1280:720:flags=lanczos", false), "scale=1280:720:flags=lanczos");
        assert_eq!(quote_arg("pipe:1", true), "pipe:1");
        assert_eq!(quote_arg(r"C:\a b\c.mp4", true), r#""C:\a b\c.mp4""#);
        assert_eq!(quote_arg(r"C:\ab\c.mp4", true), r"C:\ab\c.mp4");
        assert_eq!(quote_arg("", true), "\"\"");
    }

    #[test]
    fn portrait_phone_keeps_720_short_side() {
        // Stored 1920x1080 with a -90° display matrix → shown as 1080x1920.
        let mut v = video("h264", 1920, 1080, 30.0, 12_000);
        v.rotation = -90;
        let pl = plan(&share(), &media(v, vec![aac(1, 2, 128)]));
        assert_eq!(arg(&pl, "-vf"), Some("scale=720:1280:flags=lanczos"));
    }

    #[test]
    fn already_small_file_is_skipped() {
        let m = media(video("h264", 1280, 720, 30.0, 650), vec![aac(1, 2, 128)]);
        let pl = plan(&share(), &m);
        assert_eq!(pl.kind, PlanKind::Skip, "reasons: {:?}", pl.reasons);
        assert!(pl.args.is_empty());
    }

    #[test]
    fn source_below_bitrate_floor_is_not_capped() {
        // 900 kb/s * 0.7 = 630 < floor 700 → cap 700, still below source → capped at 700.
        let pl = plan(&share(), &media(video("h264", 1280, 720, 30.0, 900), vec![]));
        assert_eq!(arg(&pl, "-maxrate"), Some("700k"));
        // 690 kb/s is below the floor → bitrate is no reason to re-encode.
        let pl = plan(&share(), &media(video("h264", 1280, 720, 30.0, 690), vec![]));
        assert_eq!(pl.kind, PlanKind::Skip);
    }

    #[test]
    fn extra_audio_tracks_only_means_remux() {
        let m = media(video("h264", 1280, 720, 30.0, 600), vec![aac(1, 2, 128), aac(2, 2, 128)]);
        let pl = plan(&share(), &m);
        assert_eq!(pl.kind, PlanKind::Remux);
        assert_eq!(arg(&pl, "-c:v"), Some("copy"));
        assert_eq!(pl.args.iter().filter(|a| *a == "-map").count(), 2, "video + 1 audio");
        assert!(pl.encoder.is_none());
    }

    #[test]
    fn mono_audio_is_never_upmixed_and_surround_is_downmixed() {
        let mut m = media(video("h264", 1280, 720, 30.0, 600), vec![AudioInfo {
            index: 1, codec: "mp3".into(), channels: 1, bitrate_k: 192, ..Default::default()
        }]);
        assert_eq!(arg(&plan(&share(), &m), "-ac:a:0"), Some("1"));
        m.audio[0].channels = 6;
        let pl = plan(&share(), &m);
        assert_eq!(arg(&pl, "-ac:a:0"), Some("2"));
        assert_eq!(arg(&pl, "-c:a:0"), Some("aac"));
        assert_eq!(arg(&pl, "-b:a:0"), Some("128k"));
    }

    #[test]
    fn subtitles_in_mp4_text_converted_image_dropped() {
        let mut m = media(video("h264", 1920, 1080, 24.0, 8000), vec![aac(1, 2, 128)]);
        m.subtitles = vec![
            SubtitleInfo { index: 2, codec: "subrip".into(), image_based: false, ..Default::default() },
            SubtitleInfo { index: 3, codec: "hdmv_pgs_subtitle".into(), image_based: true, ..Default::default() },
        ];
        let pl = plan(&share(), &m);
        assert!(pl.args.windows(2).any(|w| w == ["-map", "0:2"]));
        assert!(!pl.args.windows(2).any(|w| w == ["-map", "0:3"]));
        assert_eq!(arg(&pl, "-c:s"), Some("mov_text"));
        assert!(pl.warnings.iter().any(|w| w.contains("image-based")));
    }

    #[test]
    fn cover_art_or_data_streams_prevent_skip() {
        let mut m = media(video("h264", 1280, 720, 30.0, 650), vec![aac(1, 2, 128)]);
        m.other_streams = 1;
        assert_eq!(plan(&share(), &m).kind, PlanKind::Remux);
    }

    #[test]
    fn ten_bit_source_is_converted_to_8_bit() {
        let mut v = video("h264", 1280, 720, 30.0, 600);
        v.pix_fmt = "yuv420p10le".into();
        v.bit_depth = 10;
        let pl = plan(&share(), &media(v, vec![]));
        assert_eq!(pl.kind, PlanKind::Encode);
        assert_eq!(arg(&pl, "-pix_fmt"), Some("yuv420p"));
    }

    #[test]
    fn hevc_profile_tags_hvc1_and_uses_hevc_crf() {
        let p = profiles::load("small-720p-hevc").unwrap();
        let pl = plan(&p, &media(video("h264", 1920, 1080, 30.0, 8000), vec![]));
        assert_eq!(pl.encoder.as_deref(), Some("libx265"));
        assert_eq!(arg(&pl, "-tag:v"), Some("hvc1"));
        assert_eq!(arg(&pl, "-crf"), Some("26"));
        assert_eq!(arg(&pl, "-maxrate"), Some("4800k"));
    }

    #[test]
    fn unknown_first_codec_falls_back_with_warning() {
        let mut p = share();
        p.video.codecs = vec!["vvc".into(), "h264".into()];
        let pl = plan(&p, &media(video("hevc", 1920, 1080, 30.0, 8000), vec![]));
        assert_eq!(pl.encoder.as_deref(), Some("libx264"));
        assert!(pl.warnings.iter().any(|w| w.contains("vvc")));

        p.video.codecs = vec!["vvc".into()];
        let m = media(video("hevc", 1920, 1080, 30.0, 8000), vec![]);
        let err = resolve(&p, &sw_caps(), &m, Path::new("a"), Path::new("b"));
        assert!(matches!(err, Err(ResolveError::NoEncoder(_))));
    }

    #[test]
    fn audio_only_input_is_an_error() {
        let m = MediaInfo { audio: vec![aac(0, 2, 128)], ..Default::default() };
        assert!(matches!(
            resolve(&share(), &sw_caps(), &m, Path::new("a"), Path::new("b")),
            Err(ResolveError::NoVideo)
        ));
    }

    #[test]
    fn working_nvenc_is_preferred_without_warnings() {
        let mut caps = sw_caps();
        caps.hw_encoders = vec![hw("h264_nvenc", HwStatus::Ok, Some(false))];
        let m = media(video("hevc", 3840, 2160, 60.0, 40_000), vec![aac(1, 2, 128)]);
        let pl = plan_with(&share(), &caps, &m);
        assert_eq!(pl.encoder.as_deref(), Some("h264_nvenc"));
        assert!(pl.warnings.is_empty(), "{:?}", pl.warnings);
        // Spec example: -c:v h264_nvenc -preset p5 -rc vbr -cq 26 -pix_fmt yuv420p
        assert_eq!(arg(&pl, "-preset"), Some("p5"));
        assert_eq!(arg(&pl, "-cq"), Some("26"));
        assert_eq!(arg(&pl, "-maxrate"), Some("28000k"));
    }

    #[test]
    fn failed_hardware_falls_back_to_software_with_warning() {
        let mut caps = sw_caps();
        caps.hw_encoders = vec![
            hw("h264_nvenc", HwStatus::Failed, None),
            hw("h264_qsv", HwStatus::Failed, None),
        ];
        let pl = plan_with(&share(), &caps, &media(video("hevc", 1920, 1080, 30.0, 8000), vec![]));
        assert_eq!(pl.encoder.as_deref(), Some("libx264"));
        assert_eq!(pl.warnings, ["h264_nvenc, h264_qsv unavailable; using libx264"]);
    }

    #[test]
    fn qsv_gets_device_setup_and_upload_filter() {
        let mut caps = sw_caps();
        caps.hw_encoders = vec![hw("h264_qsv", HwStatus::Ok, Some(false))];
        let pl = plan_with(&share(), &caps, &media(video("hevc", 1920, 1080, 30.0, 8000), vec![]));
        let i = pl.args.iter().position(|a| a == "-i").unwrap();
        assert_eq!(pl.args[i - 4..i], ["-init_hw_device", "qsv=hw", "-filter_hw_device", "hw"]);
        assert_eq!(arg(&pl, "-vf"), Some("scale=1280:720:flags=lanczos,format=nv12,hwupload=extra_hw_frames=64"));
        assert_eq!(arg(&pl, "-global_quality"), Some("25"));
        assert_eq!(arg(&pl, "-maxrate"), None, "QSV ICQ ignores maxrate");
        assert!(pl.warnings.iter().any(|w| w.contains("ignores the bitrate cap")));
    }

    #[test]
    fn ten_bit_profile_skips_8_bit_only_hardware() {
        let mut p = profiles::load("small-720p-hevc").unwrap();
        p.video.bit_depth = 10;
        let mut caps = sw_caps();
        caps.hw_encoders = vec![hw("hevc_nvenc", HwStatus::Ok, Some(false))];
        let pl = plan_with(&p, &caps, &media(video("h264", 1920, 1080, 30.0, 8000), vec![]));
        assert_eq!(pl.encoder.as_deref(), Some("libx265"));
        assert_eq!(arg(&pl, "-pix_fmt"), Some("yuv420p10le"));
        assert!(pl.warnings[0].contains("hevc_nvenc (no 10-bit)"));

        caps.hw_encoders[0].supports_10bit = Some(true);
        let pl = plan_with(&p, &caps, &media(video("h264", 1920, 1080, 30.0, 8000), vec![]));
        assert_eq!(pl.encoder.as_deref(), Some("hevc_nvenc"));
        assert_eq!(arg(&pl, "-pix_fmt"), Some("p010le"));
    }

    #[test]
    fn source_codec_preferred_by_profile_is_kept() {
        // Profile prefers HEVC but this machine can only make H.264: an HEVC source
        // must not be "reduced" to H.264 just because of the codec.
        let mut p = profiles::load("small-720p-hevc").unwrap();
        p.video.codecs = vec!["hevc".into(), "h264".into()];
        let mut caps = sw_caps();
        caps.encoders.video.retain(|e| e != "libx265");
        let pl = plan_with(&p, &caps, &media(video("hevc", 1280, 720, 30.0, 400), vec![]));
        assert_eq!(pl.kind, PlanKind::Skip, "{:?}", pl.reasons);
    }

    #[test]
    fn remux_needs_no_encoder() {
        let m = media(video("h264", 1280, 720, 30.0, 600), vec![aac(1, 2, 128), aac(2, 2, 128)]);
        let pl = plan_with(&share(), &Capabilities::default(), &m);
        assert_eq!(pl.kind, PlanKind::Remux);
    }

    #[test]
    fn scaled_size_rules() {
        assert_eq!(scaled_size(1280, 720, Some(720), None), None);
        assert_eq!(scaled_size(640, 360, Some(720), None), None, "never upscale");
        assert_eq!(scaled_size(1440, 1080, Some(720), None), Some((960, 720)));
        assert_eq!(scaled_size(3840, 2160, None, Some(1920)), Some((1920, 1080)));
        assert_eq!(scaled_size(1920, 816, Some(720), Some(1280)), Some((1280, 544)));
    }

    #[test]
    fn fps_formatting() {
        assert_eq!(fmt_num(30.0), "30");
        assert_eq!(fmt_num(29.97), "29.97");
    }
}
