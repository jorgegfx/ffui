//! Resolver: profile + media facts + analysis → `Plan` (ordered ffmpeg args, reasons,
//! warnings, and any passes that must run first).
//!
//! Pure function, no I/O, so every case can be table-tested without FFmpeg. It works in
//! two phases: first decide what applies (limits, improvement steps, trims) and whether
//! the video must be re-encoded; then build the filter graph in the spec's fixed order,
//! tracking the frame size through it so scaling and the estimate use the real geometry:
//!
//! deinterlace → aspect (square pixels) → crop → denoise → stabilize → tonemap → look
//! (levels, color) → scale → sharpen → frame (crop/pad to ratio) → fps → format.
//!
//! Black trim is not a filter: it becomes `-ss` before `-i` and `-t` on the output.
//! Passes that must run first (vidstab detection, the first pass of a two-pass encode)
//! write their files with relative names, so the runner runs every pass of a job in
//! the job's own work folder.

use serde::Serialize;
use std::path::Path;

use crate::analysis::{Analysis, BlackScan, PictureStats, Rect, Scan};
use crate::aspect::{self, Check};
use crate::capabilities::{Capabilities, HwStatus};
use crate::encoders::{self, Rate};
use crate::probe::{AudioInfo, MediaInfo};
use crate::profiles::Profile;
use crate::steps::{self, AspectParams, DenoiseParams, EnhanceParams, LoudnormParams, Mode, StabilizeParams, TonemapParams, UpscaleParams};

/// vidstab's motion file, relative to the job's work folder.
pub const TRF: &str = "ffui-stab.trf";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PlanKind {
    /// Nothing the profile can reduce applies: leave the file alone.
    Skip,
    /// Video copied; only streams change (audio tracks, subtitles, data, aspect flag).
    Remux,
    /// Video re-encoded.
    Encode,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub kind: PlanKind,
    /// Reduction factors and steps that apply, e.g. "frame rate 60 -> 30".
    pub reasons: Vec<String>,
    /// Fallbacks, dropped streams and unsupported options; shown as chips in the UI.
    pub warnings: Vec<String>,
    /// Video encoder when `kind == Encode`.
    pub encoder: Option<String>,
    /// Passes run before `args`, in order (vidstab detection, first encode pass). They
    /// and `args` use relative names for their work files: run them all in one folder.
    pub passes: Vec<Vec<String>>,
    /// ffmpeg arguments of the final pass (without the program name). Empty when
    /// `kind == Skip`.
    pub args: Vec<String>,
    /// Rough output size in bytes, low and high: a range, not a promise.
    pub estimate: Option<(u64, u64)>,
    /// Length of the output: the source length minus anything trimmed.
    pub out_duration_sec: f64,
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

    /// Every pass in order, the final one last.
    pub fn all_passes(&self) -> Vec<&[String]> {
        self.passes.iter().map(Vec::as_slice).chain([self.args.as_slice()]).filter(|a| !a.is_empty()).collect()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("input has no video stream")]
    NoVideo,
    #[error("no usable encoder for {0}")]
    NoEncoder(String),
    #[error("{0}")]
    MissingFilter(String),
}

/// A window of the input to encode instead of the whole file (the 10-second preview).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub start_sec: f64,
    pub len_sec: f64,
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

/// Build the plan for one file without deep analysis (compression profiles need none).
/// `output` is the path ffmpeg writes to (the runner passes the `.partial` name and
/// renames on success).
pub fn resolve(p: &Profile, caps: &Capabilities, m: &MediaInfo, input: &Path, output: &Path) -> Result<Plan, ResolveError> {
    resolve_with(p, caps, m, &Analysis::default(), None, input, output)
}

/// Even size, at least 2 (most encoders need even dimensions).
fn even(x: f64) -> u32 {
    (((x / 2.0).round() * 2.0) as u32).max(2)
}

/// What to trim from the start and the end, from the black-frame scan.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Trim {
    pub lead: f64,
    pub tail: f64,
    /// Black segments in the middle: reported, never cut.
    pub middle: Vec<(f64, f64)>,
    /// Black covers more than 90% of the file: nothing is trimmed.
    pub too_much: bool,
}

/// Leading and trailing parts that are both black and silent (pure).
pub fn black_trim(b: &BlackScan, duration: f64) -> Trim {
    let mut t = Trim::default();
    if duration <= 0.0 {
        return t;
    }
    let total: f64 = b.black.iter().map(|s| (s.end - s.start).max(0.0)).sum();
    if total > duration * 0.9 {
        t.too_much = true;
        return t;
    }
    const EDGE: f64 = 0.1;
    // Silence that covers [from, to]; without audio everything is silent.
    let silent_from_start = |end: f64| -> f64 {
        if !b.has_audio {
            return end;
        }
        b.silence.iter().find(|s| s.start <= EDGE).map_or(0.0, |s| s.end.min(end))
    };
    let silent_to_end = |start: f64| -> f64 {
        if !b.has_audio {
            return start;
        }
        b.silence.iter().rev().find(|s| s.end >= duration - 0.25).map_or(duration, |s| s.start.max(start))
    };
    for s in &b.black {
        if s.start <= EDGE && t.lead == 0.0 {
            t.lead = silent_from_start(s.end);
        } else if s.end >= duration - 0.25 {
            t.tail = (duration - silent_to_end(s.start)).max(0.0);
        } else {
            t.middle.push((s.start, s.end));
        }
    }
    if t.lead < 0.05 {
        t.lead = 0.0;
    }
    if t.tail < 0.05 {
        t.tail = 0.0;
    }
    t
}

/// Look (`enhance`) decided from the picture stats.
#[derive(Debug, Clone, Default, PartialEq)]
struct Look {
    normalize: Option<f64>,
    eq: Vec<(String, f64)>,
    sharpen: Option<f64>,
    notes: Vec<String>,
}

fn look(mode: Mode, p: &EnhanceParams, stats: Option<&PictureStats>) -> Look {
    let mut l = Look::default();
    let (low_contrast, dark, dull, contrast_def, dark_def, sat_def) = match stats {
        Some(s) => {
            let range = s.yhigh - s.ylow;
            (
                range < 150.0,
                s.yavg < 60.0,
                s.satavg < 20.0,
                ((150.0 - range) / 150.0).clamp(0.0, 1.0),
                ((60.0 - s.yavg) / 60.0).clamp(0.0, 1.0),
                ((20.0 - s.satavg) / 20.0).clamp(0.0, 1.0),
            )
        }
        None => (false, false, false, 0.0, 0.0, 0.0),
    };
    let correct = mode == Mode::On || low_contrast || dark;
    if p.levels == "auto" && stats.is_some() && correct {
        let s = (0.3 + 0.3 * contrast_def.max(dark_def)).clamp(0.3, 0.6);
        l.normalize = Some((s * 100.0).round() / 100.0);
        l.notes.push(if low_contrast { "low contrast".into() } else if dark { "dark".into() } else { "levels".into() });
    }
    let sat = match p.saturation {
        Some(x) => x,
        None if dull => ((1.1 + 0.15 * sat_def) * 100.0).round() / 100.0,
        None => 1.0,
    };
    if dull && p.saturation.is_none() {
        l.notes.push("dull colors".into());
    }
    for (k, v, neutral) in
        [("contrast", p.contrast, 1.0), ("brightness", p.brightness, 0.0), ("gamma", p.gamma, 1.0), ("saturation", sat, 1.0)]
    {
        if (v - neutral).abs() > 1e-6 {
            l.eq.push((k.to_string(), v));
        }
    }
    let changed = l.normalize.is_some() || !l.eq.is_empty();
    l.sharpen = match p.sharpen {
        Some(x) if x > 0.0 => Some(x),
        Some(_) => None,
        None if changed || mode == Mode::On => Some(0.3),
        None => None,
    };
    l
}

/// Pieces of the plan the argument builder needs.
struct Build<'a> {
    input: &'a Path,
    output: &'a Path,
    seek: Option<f64>,
    len: Option<f64>,
    /// Filters before stabilization (vidstab detection runs on these).
    pre_stab: Vec<String>,
    stab_detect: Option<String>,
    /// The whole chain.
    vf: Vec<String>,
}

fn base_args(b: &Build, hw_input: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-y", "-nostats", "-progress", "pipe:1"].map(String::from).to_vec();
    a.extend(hw_input.iter().cloned());
    if let Some(s) = b.seek {
        a.extend(["-ss".into(), fmt_sec(s)]);
    }
    a.extend(["-i".into(), b.input.to_string_lossy().into_owned()]);
    a
}

fn null_tail(a: &mut Vec<String>, len: Option<f64>) {
    if let Some(l) = len {
        a.extend(["-t".into(), fmt_sec(l)]);
    }
    a.extend(["-an", "-sn", "-f", "null", "-"].map(String::from));
}

/// Build the plan for one file. `a` holds the deep-analysis results the profile's
/// steps need (see `analysis::needs`); `window` encodes only part of the file (preview).
#[allow(clippy::too_many_arguments)]
pub fn resolve_with(
    p: &Profile,
    caps: &Capabilities,
    m: &MediaInfo,
    a: &Analysis,
    window: Option<Window>,
    input: &Path,
    output: &Path,
) -> Result<Plan, ResolveError> {
    let v = m.video.as_ref().ok_or(ResolveError::NoVideo)?;
    let lim = &p.limits;
    let ext = p.container.format.as_str();
    let mp4_like = matches!(ext, "mp4" | "mov");
    let mut reasons: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut reencode = false;
    let has = |f: &str| caps.has_filter(f);
    let scan_error = |s: Scan| a.errors.get(&s).map(|e| format!("{} scan failed: {e}", s.label()));

    // ---- Encoder: decided up front, required only if the video is re-encoded -------
    let ten_bit = p.video.bit_depth >= 10;
    let (choice, fallback) = choose_encoder(p, caps);
    let codec = choice.as_ref().map_or(p.video.codecs[0].as_str(), |c| c.codec.as_str());

    // =================================================================================
    // Phase 1: decide
    // =================================================================================
    let (dw, dh) = v.display_size();
    let rotated = v.rotation.rem_euclid(180) == 90;
    let asp = aspect::check(v);

    // ---- Deinterlace ---------------------------------------------------------------
    let interlaced_tag = v.field_order.as_deref().is_some_and(|f| matches!(f, "tt" | "bb" | "tb" | "bt"));
    let deint = match p.mode("deinterlace") {
        Mode::Off => false,
        Mode::On => true,
        Mode::Auto => a.interlace.map_or(interlaced_tag, |i| i.is_interlaced()),
    };
    let deint_filter = if !deint {
        None
    } else if has("bwdif") {
        Some("bwdif=mode=send_frame:parity=auto:deint=all")
    } else if has("yadif") {
        warnings.push("bwdif not in this FFmpeg build; deinterlacing with yadif".into());
        Some("yadif=mode=send_frame:parity=auto:deint=all")
    } else {
        warnings.push("no deinterlace filter (bwdif, yadif) in this FFmpeg build; not deinterlaced".into());
        None
    };
    if deint_filter.is_some() {
        let why = a.interlace.map(|i| format!(", {:.0}% of frames interlaced", i.ratio() * 100.0)).unwrap_or_default();
        reasons.push(format!("deinterlace{why}"));
        reencode = true;
    }
    if p.mode("deinterlace") == Mode::Auto
        && let Some(e) = scan_error(Scan::Interlace)
    {
        warnings.push(e);
    }

    // ---- Crop (detected in display pixels, before the aspect fix) -------------------
    let crop: Option<Rect> = if p.mode("crop") == Mode::Off {
        None
    } else {
        if let Some(e) = scan_error(Scan::Crop) {
            warnings.push(e);
        }
        a.crop.and_then(|c| c.rect).filter(|r| {
            let bars = r.w + 16 <= dw || r.h + 16 <= dh;
            let sane = r.w >= 64 && r.h >= 64 && (r.w as f64 * r.h as f64) >= 0.3 * dw as f64 * dh as f64;
            bars && sane && r.x + r.w <= dw && r.y + r.h <= dh
        })
    };
    if crop.is_some() && !has("crop") {
        warnings.push("crop filter missing; black bars kept".into());
    }
    let crop = crop.filter(|_| has("crop"));
    if let Some(r) = crop {
        reasons.push(format!("crop black bars {dw}x{dh} -> {}x{}", r.w, r.h));
        reencode = true;
    }

    // ---- Denoise ---------------------------------------------------------------------
    let denoise: Option<String> = match p.mode("denoise") {
        Mode::Off => None,
        _ => {
            let dp: DenoiseParams = p.params("denoise");
            match dp.strength.as_str() {
                "strong" if has("nlmeans") => Some("nlmeans=s=3:p=7:r=15".into()),
                "strong" if has("hqdn3d") => {
                    warnings.push("nlmeans not in this FFmpeg build; using a strong hqdn3d instead".into());
                    Some("hqdn3d=6:4.5:9:6.75".into())
                }
                "light" if has("hqdn3d") => Some("hqdn3d=2:1.5:3:2.25".into()),
                _ if has("hqdn3d") => Some("hqdn3d=4:3:6:4.5".into()),
                _ => {
                    warnings.push("no denoise filter (hqdn3d) in this FFmpeg build; not denoised".into());
                    None
                }
            }
        }
    };
    if denoise.is_some() {
        reasons.push(format!("denoise ({})", p.params::<DenoiseParams>("denoise").strength));
        reencode = true;
    }

    // ---- Stabilize -------------------------------------------------------------------
    let sp: StabilizeParams = p.params("stabilize");
    let (stab_detect, stab_apply): (Option<String>, Option<String>) = match p.mode("stabilize") {
        Mode::Off => (None, None),
        _ if has("vidstabdetect") && has("vidstabtransform") => (
            Some(format!("vidstabdetect=shakiness={}:accuracy=15:result={TRF}", sp.shakiness)),
            Some(format!("vidstabtransform=input={TRF}:smoothing={}:zoom=0:optzoom=1,unsharp=5:5:0.8:3:3:0.4", sp.smoothing)),
        ),
        _ if has("deshake") => {
            warnings.push("libvidstab not in this FFmpeg build; stabilizing with deshake (weaker)".into());
            (None, Some("deshake".into()))
        }
        _ => {
            warnings.push("no stabilization filter (vidstab, deshake) in this FFmpeg build; not stabilized".into());
            (None, None)
        }
    };
    if stab_apply.is_some() {
        reasons.push(if stab_detect.is_some() { "stabilize (two passes)".into() } else { "stabilize (deshake)".into() });
        reencode = true;
    }

    // ---- HDR → SDR -------------------------------------------------------------------
    let tonemap_mode = p.mode("tonemap");
    let mut tonemap = match tonemap_mode {
        Mode::Off => false,
        Mode::On => v.hdr,
        Mode::Auto => v.hdr && p.video.bit_depth < 10,
    };
    if tonemap && !(has("zscale") && has("tonemap")) {
        let msg = "HDR → SDR needs the zscale and tonemap filters (an FFmpeg built with libzimg)";
        if tonemap_mode == Mode::On {
            return Err(ResolveError::MissingFilter(msg.into()));
        }
        warnings.push(format!("{msg}; not tone-mapped, colors may look washed out"));
        tonemap = false;
    }
    if tonemap {
        let alg = p.params::<TonemapParams>("tonemap").algorithm;
        reasons.push(format!("HDR -> SDR ({alg} tone mapping)"));
        reencode = true;
    } else if v.hdr && p.video.bit_depth < 10 && tonemap_mode == Mode::Off {
        warnings.push("HDR source: output is 8-bit SDR without tone mapping; colors may look washed out".into());
    }

    // ---- Look ------------------------------------------------------------------------
    let sdr_out = !v.hdr || tonemap;
    let look_mode = p.mode("enhance");
    let mut lk = Look::default();
    if look_mode != Mode::Off {
        if !sdr_out {
            if look_mode == Mode::On {
                warnings.push("look enhancement is for SDR video only; skipped".into());
            }
        } else {
            if let Some(e) = scan_error(Scan::Stats) {
                warnings.push(e);
            }
            lk = look(look_mode, &p.params("enhance"), a.stats.as_ref());
            if lk.normalize.is_some() && !has("normalize") {
                warnings.push("normalize filter missing; levels not adjusted".into());
                lk.normalize = None;
            }
            if !lk.eq.is_empty() && !has("eq") {
                warnings.push("eq filter missing; color not adjusted".into());
                lk.eq.clear();
            }
            if lk.sharpen.is_some() && !has("cas") {
                warnings.push("cas filter missing; not sharpened".into());
                lk.sharpen = None;
            }
            let mut parts = Vec::new();
            if let Some(s) = lk.normalize {
                parts.push(format!("levels {s}"));
            }
            for (k, v) in &lk.eq {
                parts.push(format!("{k} {v}"));
            }
            if let Some(s) = lk.sharpen {
                parts.push(format!("sharpen {s}"));
            }
            if !parts.is_empty() {
                let why = if lk.notes.is_empty() { String::new() } else { format!(" ({})", lk.notes.join(", ")) };
                reasons.push(format!("look: {}{why}", parts.join(", ")));
                reencode = true;
            }
        }
    }

    // ---- Aspect: which ratio the picture should be shown at --------------------------
    let ap: AspectParams = p.params("aspect");
    let aspect_mode = p.mode("aspect");
    let explicit_dar = steps::parse_ratio(&ap.target_dar);
    let fix_dar: Option<f64> = match (aspect_mode, explicit_dar) {
        (Mode::Off, _) => None,
        _ if rotated => None,
        (_, Some(r)) => Some(r),
        (_, None) if asp.check == Check::SuspectSqueezed && asp.strong => Some(16.0 / 9.0),
        _ => None,
    }
    .filter(|r| (r / asp.shown - 1.0).abs() > 0.01);
    if aspect_mode != Mode::Off && explicit_dar.is_none() && !asp.reason.is_empty() && fix_dar.is_none() {
        warnings.push(format!("aspect may be wrong ({}) — check it with “Looks stretched?”", asp.reason));
    }
    let frame = steps::parse_frame(&ap.frame).filter(|_| aspect_mode != Mode::Off);

    // ---- Geometry: frame size through the chain --------------------------------------
    // Square pixels (and the aspect fix) change the width; the height is kept.
    let mut gw = dw as f64;
    let gh = dh as f64;
    let square = !rotated && (asp.sar - 1.0).abs() > 0.01;
    if let Some(r) = fix_dar {
        gw = gh * r;
    } else if square {
        gw = dw as f64 * asp.sar;
    }
    let (mut w, mut h) = (even(gw), even(gh));
    let fx = w as f64 / dw as f64;
    let crop_filter = crop.map(|r| {
        let (cw, cx) = (even(r.w as f64 * fx).min(w), (((r.x as f64 * fx) / 2.0).floor() * 2.0) as u32);
        let (ch, cy) = (even(r.h as f64).min(h), (r.y / 2) * 2);
        let cx = cx.min(w - cw);
        let cy = cy.min(h - ch);
        (w, h) = (cw, ch);
        format!("crop={cw}:{ch}:{cx}:{cy}")
    });

    let base_size = (w, h);

    // Upscale (an improvement step), then the profile's size limits.
    let mut up_note = None;
    if p.mode("upscale") != Mode::Off {
        let up: UpscaleParams = p.params("upscale");
        let short = w.min(h) as f64;
        let f = up.max_short_side.map_or(up.factor, |m| up.factor.min(m as f64 / short));
        if f > 1.01 {
            let (uw, uh) = (even(w as f64 * f), even(h as f64 * f));
            up_note = Some(format!("upscale {w}x{h} -> {uw}x{uh}"));
            (w, h) = (uw, uh);
        } else {
            warnings.push("already at the upscale step's size limit; not upscaled".into());
        }
    }
    let size_before_limits = (w, h);
    if let Some((tw, th)) = scaled_size(w, h, lim.max_short_side, lim.max_long_side) {
        (w, h) = (tw, th);
    }
    let scaled = (w, h);
    if let Some(n) = &up_note {
        reasons.push(n.clone());
        reencode = true;
    }
    if size_before_limits != (w, h) {
        let (bw, bh) = size_before_limits;
        reasons.push(format!("resolution {bw}x{bh} -> {w}x{h}"));
        reencode = true;
    }

    // Frame: crop or pad to a ratio after scaling.
    let frame_filter = frame.map(|(kind, r)| {
        let cur = w as f64 / h as f64;
        let (nw, nh) = match kind {
            "crop" if cur > r => (even(h as f64 * r), h),
            "crop" => (w, even(w as f64 / r)),
            _ if cur < r => (even(h as f64 * r), h),
            _ => (w, even(w as f64 / r)),
        };
        let f = if kind == "crop" { format!("crop={nw}:{nh}") } else { format!("pad={nw}:{nh}:(ow-iw)/2:(oh-ih)/2:black") };
        reasons.push(format!("{} to {} ({w}x{h} -> {nw}x{nh})", if kind == "crop" { "crop" } else { "pad" }, aspect::ratio_label(r)));
        (w, h) = (nw, nh);
        f
    });
    if frame_filter.is_some() {
        reencode = true;
    }

    // ---- Frame rate -------------------------------------------------------------------
    let fps_cap = lim.max_fps.filter(|max| v.fps > max + 0.5);
    if let Some(max_fps) = fps_cap {
        reasons.push(format!("frame rate {} -> {}", fmt_num(v.fps), fmt_num(max_fps)));
        reencode = true;
    }

    // ---- Codec (a source codec the profile prefers over the target is kept) -------------
    let rank = |c: &str| p.video.codecs.iter().position(|x| x == c);
    // An improve profile is about the picture and sound: any codec it lists is fine as is.
    let source_preferred = matches!((rank(&v.codec), rank(codec)), (Some(s), Some(t)) if s <= t)
        || (p.category == "improve" && rank(&v.codec).is_some());
    if v.codec != codec && !source_preferred {
        reasons.push(format!("codec {} -> {codec}", v.codec));
        reencode = true;
    }

    // ---- Bit depth / chroma -----------------------------------------------------------
    if v.bit_depth > p.video.bit_depth || !v.pix_fmt.starts_with("yuv420p") {
        reasons.push(format!("pixel format {} -> {}-bit 4:2:0", v.pix_fmt, p.video.bit_depth));
        reencode = true;
    }

    // ---- Video bitrate: relative cap with floor, absolute cap -------------------------
    // The floor keeps the cap at or above it, so a source already below the floor never
    // gets a cap below its own bitrate (filtered out just below).
    let mut cap_k: Option<u64> = None;
    if v.bitrate_k > 0
        && let Some(r) = lim.max_bitrate_ratio
    {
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

    // ---- Aspect: filter when re-encoding anyway, else lossless metadata ---------------
    let mut aspect_meta: Option<(f64, Option<(u64, u64)>)> = None; // (DAR, codec SAR)
    if let Some(r) = fix_dar {
        let label = format!("aspect {} -> {}", aspect::ratio_label(asp.shown), aspect::ratio_label(r));
        let metadata_ok = matches!(v.codec.as_str(), "h264" | "hevc" | "mpeg4" | "mpeg2video") || ext == "mkv";
        let metadata = match ap.method.as_str() {
            "metadata" => !reencode,
            "reencode" => false,
            _ => !reencode && metadata_ok,
        };
        if metadata {
            let sar = aspect::fraction(r * v.height as f64 / v.width as f64, 1000);
            let bsf = format!("{}_metadata", v.codec);
            aspect_meta = Some((r, has_bsf(caps, &bsf).then_some(sar)));
            reasons.push(format!("{label} (metadata only, lossless)"));
        } else {
            reasons.push(label);
            reencode = true;
        }
    }

    // ---- Black trim --------------------------------------------------------------------
    let mut trim = Trim::default();
    if window.is_none() && p.mode("blacktrim") != Mode::Off {
        if let Some(e) = scan_error(Scan::Black) {
            warnings.push(e);
        }
        if let Some(b) = &a.black {
            let t = black_trim(b, m.duration_sec);
            if t.too_much {
                warnings.push("black covers more than 90% of the video; nothing trimmed".into());
            }
            for (s, e) in &t.middle {
                warnings.push(format!("black from {} to {} (kept; only the start and end are trimmed)", fmt_clock(*s), fmt_clock(*e)));
            }
            if t.lead + t.tail > 0.0 {
                if reencode || p.mode("blacktrim") == Mode::On {
                    let mut parts = Vec::new();
                    if t.lead > 0.0 {
                        parts.push(format!("{:.2} s at the start", t.lead));
                    }
                    if t.tail > 0.0 {
                        parts.push(format!("{:.2} s at the end", t.tail));
                    }
                    reasons.push(format!("trim black {}", parts.join(" and ")));
                    reencode = true;
                    trim = t;
                } else {
                    warnings.push("black at the start or end not trimmed: it needs a re-encode (set black trim to On)".into());
                }
            }
        }
    }
    let (seek, len) = match window {
        Some(w) => (Some(w.start_sec.max(0.0)), Some(w.len_sec)),
        None => {
            let len = (trim.lead + trim.tail > 0.0).then(|| (m.duration_sec - trim.lead - trim.tail).max(0.1));
            ((trim.lead > 0.0).then_some(trim.lead), len)
        }
    };
    let out_duration = match window {
        Some(w) => w.len_sec.min((m.duration_sec - w.start_sec).max(0.0)),
        None => (m.duration_sec - trim.lead - trim.tail).max(0.0),
    };

    // ---- Audio tracks -------------------------------------------------------------------
    let keep_audio = p.audio.max_tracks.map_or(m.audio.len(), |n| n.min(m.audio.len()));
    if m.audio.len() > keep_audio {
        reasons.push(format!("drop {} extra audio track(s)", m.audio.len() - keep_audio));
    }

    // ---- Loudness (first kept track) ------------------------------------------------------
    let ln_mode = p.mode("loudnorm");
    let mut loudnorm: Option<String> = None;
    if ln_mode != Mode::Off && keep_audio > 0 {
        let lp: LoudnormParams = p.params("loudnorm");
        if !has("loudnorm") {
            warnings.push("loudnorm filter missing; loudness not normalized".into());
        } else if let Some(l) = a.loudness {
            let off = (l.input_i - lp.i).abs() > 1.0 || l.input_tp > lp.tp;
            if ln_mode == Mode::On || off {
                reasons.push(format!("loudness {:.1} -> {} LUFS", l.input_i, fmt_num(lp.i)));
                loudnorm = Some(format!(
                    "loudnorm=I={}:TP={}:LRA={}:measured_I={}:measured_TP={}:measured_LRA={}:measured_thresh={}:linear=true:print_format=summary",
                    fmt_num(lp.i), fmt_num(lp.tp), fmt_num(lp.lra), l.input_i, l.input_tp, l.input_lra, l.input_thresh
                ));
            }
        } else if let Some(e) = scan_error(Scan::Loudness) {
            warnings.push(e);
        }
    }

    // ---- Audio codec / bitrate / channels, per kept track -----------------------------------
    let mut audio_args: Vec<String> = Vec::new();
    let mut audio_k_total: u64 = 0;
    for (i, t) in m.audio.iter().take(keep_audio).enumerate() {
        let normalize = i == 0 && loudnorm.is_some();
        if !normalize && audio_within(p, t) {
            audio_args.extend([format!("-c:a:{i}"), "copy".into()]);
            audio_k_total += if t.bitrate_k > 0 { t.bitrate_k } else { p.audio.bitrate_k };
            continue;
        }
        let ch = t.channels.min(p.audio.max_channels).max(1); // never upmix: mono stays mono
        let (codec_name, enc) = match p.audio.codec.as_str() {
            "opus" => ("opus", "libopus"),
            "copy" => ("aac", "aac"), // a normalized track can't be copied
            c => (c, c),
        };
        if !normalize {
            reasons.push(format!(
                "audio track {} {} {}ch {} kb/s -> {codec_name} {ch}ch {} kb/s",
                i + 1, t.codec, t.channels, t.bitrate_k, p.audio.bitrate_k
            ));
        }
        audio_args.extend([
            format!("-c:a:{i}"), enc.into(),
            format!("-b:a:{i}"), format!("{}k", p.audio.bitrate_k),
            format!("-ac:a:{i}"), ch.to_string(),
        ]);
        if normalize {
            // loudnorm works at 192 kHz; resample to the source rate.
            let rate = if t.sample_rate > 0 { t.sample_rate } else { 48000 };
            audio_args.extend([format!("-filter:a:{i}"), loudnorm.clone().unwrap_or_default(), format!("-ar:a:{i}"), rate.to_string()]);
        }
        audio_k_total += p.audio.bitrate_k;
    }

    // ---- File size target --------------------------------------------------------------
    let mut size_k: Option<u64> = None;
    if let Some(mb) = lim.max_file_size_mb
        && out_duration > 0.0
    {
        let limit_bytes = mb as f64 * 1_048_576.0;
        let expected = m.size_bytes as f64 * (out_duration / m.duration_sec.max(0.001)).min(1.0);
        if expected > limit_bytes {
            let total_k = mb as f64 * 8192.0 / out_duration;
            let video_k = (total_k * 0.97 - audio_k_total as f64).floor();
            let video_k = video_k.max(100.0) as u64;
            let video_k = cap_k.map_or(video_k, |c| video_k.min(c));
            if total_k * 0.97 - (audio_k_total as f64) < 150.0 {
                warnings.push(format!("{mb} MB is very small for {}: expect low quality", fmt_clock(out_duration)));
            }
            reasons.push(format!("file size {:.0} MB -> max {mb} MB (video {video_k} kb/s)", expected / 1_048_576.0));
            size_k = Some(video_k);
            reencode = true;
        }
    }

    // ---- Subtitles, data tracks, cover art ------------------------------------------------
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

    // ---- Skip check ------------------------------------------------------------------------
    if reasons.is_empty() {
        if p.skip_if.within_all_limits && window.is_none() {
            return Ok(Plan {
                kind: PlanKind::Skip,
                reasons,
                warnings,
                encoder: None,
                passes: Vec::new(),
                args: Vec::new(),
                estimate: None,
                out_duration_sec: m.duration_sec,
            });
        }
        reencode = true; // the profile asks to always encode (or this is a preview)
    }
    let choice = if reencode {
        let c = choice.ok_or_else(|| ResolveError::NoEncoder(p.video.codecs.join(", ")))?;
        warnings.extend(fallback);
        if cap_k.is_some() && size_k.is_none() && !encoders::honors_maxrate(&c.encoder) {
            warnings.push(format!("{} ignores the bitrate cap in constant-quality mode", c.encoder));
        }
        Some(c)
    } else {
        None
    };

    // =================================================================================
    // Phase 2: build the filter graph and the arguments
    // =================================================================================
    let mut b = Build { input, output, seek, len, pre_stab: Vec::new(), stab_detect: None, vf: Vec::new() };
    if let Some(c) = &choice {
        let mut vf: Vec<String> = Vec::new();
        vf.extend(deint_filter.map(String::from));
        // Square pixels: early when a crop follows (it works on the true geometry),
        // otherwise folded into the one scale below.
        let aspect_scale = fix_dar.is_some() || square;
        if aspect_scale && crop_filter.is_some() {
            vf.push(format!("scale={}:{}:flags=lanczos,setsar=1", even(gw), even(gh)));
        }
        let fold_aspect = aspect_scale && crop_filter.is_none();
        vf.extend(crop_filter);
        vf.extend(denoise);
        b.pre_stab = vf.clone();
        b.stab_detect = stab_detect;
        vf.extend(stab_apply);
        if tonemap {
            let alg = p.params::<TonemapParams>("tonemap").algorithm;
            vf.push(format!(
                "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap={alg}:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p"
            ));
        }
        if let Some(s) = lk.normalize {
            vf.push(format!("normalize=smoothing=50:strength={s}"));
        }
        if !lk.eq.is_empty() {
            let kv: Vec<String> = lk.eq.iter().map(|(k, v)| format!("{k}={v}")).collect();
            vf.push(format!("eq={}", kv.join(":")));
        }
        if scaled != base_size || fold_aspect {
            let sar = if fold_aspect { ",setsar=1" } else { "" };
            vf.push(format!("scale={}:{}:flags=lanczos{sar}", scaled.0, scaled.1));
        }
        if up_note.is_some() && has("unsharp") {
            vf.push("unsharp=5:5:0.5:5:5:0".into());
        }
        if let Some(s) = lk.sharpen {
            vf.push(format!("cas=strength={s}"));
        }
        vf.extend(frame_filter.clone());
        if let Some(f) = fps_cap {
            vf.push(format!("fps={}", fmt_num(f)));
        }
        if let Some(f) = encoders::upload_filter(&c.encoder, ten_bit) {
            vf.push(f);
        }
        b.vf = vf;
    }

    let hw_input: Vec<String> = choice.as_ref().map(|c| encoders::input_args(&c.encoder, c.device.as_deref())).unwrap_or_default();
    let mut passes: Vec<Vec<String>> = Vec::new();
    if let Some(detect) = &b.stab_detect {
        let mut a = base_args(&b, &[]);
        let mut chain = b.pre_stab.clone();
        chain.push(detect.clone());
        a.extend(["-map".into(), format!("0:{}", v.index), "-vf".into(), chain.join(",")]);
        null_tail(&mut a, b.len);
        passes.push(a);
    }
    let two_pass = size_k.is_some() && choice.as_ref().is_some_and(|c| encoders::two_pass(&c.encoder));
    if size_k.is_some() && !two_pass {
        warnings.push("file size target with a one-pass encoder: the size may be off by 10–20%".into());
    }
    let video_rate = |pass: Option<u8>| match size_k {
        Some(kbps) => Rate::Bitrate { kbps, pass },
        None => Rate::Quality(p.video.quality),
    };
    let video_out = |a: &mut Vec<String>, c: &EncoderChoice, pass: Option<u8>| {
        if !b.vf.is_empty() {
            a.extend(["-vf".into(), b.vf.join(",")]);
        }
        a.extend(encoders::video_args_rate(&c.encoder, video_rate(pass), &p.video.speed, ten_bit, mp4_like));
        if let Some(k) = p.video.keyframe_sec {
            let out_fps = fps_cap.map_or(v.fps, |m| v.fps.min(m));
            a.extend(["-g".into(), ((out_fps * k).round() as u64).max(1).to_string()]);
        }
        if size_k.is_none()
            && let Some(k) = cap_k.filter(|_| encoders::honors_maxrate(&c.encoder))
        {
            a.extend(["-maxrate".into(), format!("{k}k"), "-bufsize".into(), format!("{}k", k * 2)]);
        }
        if tonemap {
            a.extend(["-color_primaries", "bt709", "-color_trc", "bt709", "-colorspace", "bt709"].map(String::from));
        }
    };
    if two_pass && let Some(c) = &choice {
        let mut a = base_args(&b, &hw_input);
        a.extend(["-map".into(), format!("0:{}", v.index)]);
        video_out(&mut a, c, Some(1));
        null_tail(&mut a, b.len);
        passes.push(a);
    }

    let mut args = base_args(&b, &hw_input);
    args.extend(["-map".into(), format!("0:{}", v.index)]);
    for t in m.audio.iter().take(keep_audio) {
        args.extend(["-map".into(), format!("0:{}", t.index)]);
    }
    for idx in &subs_kept {
        args.extend(["-map".into(), format!("0:{idx}")]);
    }
    args.extend(["-map_metadata", "0"].map(String::from));
    match &choice {
        Some(c) => video_out(&mut args, c, two_pass.then_some(2)),
        None => {
            args.extend(["-c:v", "copy"].map(String::from));
            if let Some((r, sar)) = aspect_meta {
                args.extend(["-aspect".into(), aspect::ratio_label(r).replace(":1", "")]);
                if let Some((n, d)) = sar {
                    args.extend(["-bsf:v".into(), format!("{}_metadata=sample_aspect_ratio={n}/{d}", v.codec)]);
                }
            }
        }
    }
    args.extend(audio_args);
    if !subs_kept.is_empty() {
        let sub_codec = match ext {
            "mp4" | "mov" => "mov_text",
            "webm" => "webvtt",
            _ => "copy",
        };
        args.extend(["-c:s".into(), sub_codec.into()]);
    }
    if p.container.faststart && mp4_like {
        args.extend(["-movflags", "+faststart"].map(String::from));
    }
    if let Some(l) = b.len {
        args.extend(["-t".into(), fmt_sec(l)]);
    }
    args.extend(p.extra_args.iter().cloned());
    args.push(b.output.to_string_lossy().into_owned());

    // ---- Size estimate ------------------------------------------------------------------------
    let source_video_k = if v.bitrate_k > 0 { v.bitrate_k } else { m.bitrate_k.saturating_sub(audio_k_total) };
    let (video_k, spread) = match (&choice, size_k) {
        (None, _) => (source_video_k as f64, 0.05),
        (Some(_), Some(k)) => (k as f64, if two_pass { 0.05 } else { 0.15 }),
        (Some(c), None) => {
            let fps = fps_cap.map_or(v.fps, |f| v.fps.min(f)).max(1.0);
            let mut k = estimate_video_k(&c.codec, p.video.quality, w, h, fps);
            if let Some(cap) = cap_k {
                k = k.min(cap as f64);
            }
            if source_video_k > 0 && up_note.is_none() {
                k = k.min(source_video_k as f64 * 1.1); // re-encoding rarely needs more than the source
            }
            (k, 0.4)
        }
    };
    let bytes = |f: f64| ((video_k * f + audio_k_total as f64) * 1000.0 / 8.0 * out_duration) as u64;
    let estimate = (out_duration > 0.0).then(|| (bytes(1.0 - spread), bytes(1.0 + spread)));

    Ok(Plan {
        kind: if choice.is_some() { PlanKind::Encode } else { PlanKind::Remux },
        reasons,
        warnings,
        encoder: choice.map(|c| c.encoder),
        passes,
        args,
        estimate,
        out_duration_sec: out_duration,
    })
}

fn has_bsf(caps: &Capabilities, name: &str) -> bool {
    caps.has_bsf(name)
}

/// Seconds for `-ss` / `-t`: millisecond precision, no trailing zeros.
fn fmt_sec(s: f64) -> String {
    let t = format!("{s:.3}");
    t.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// 75.5 → "1:15.5".
fn fmt_clock(s: f64) -> String {
    let m = (s / 60.0).floor();
    let sec = s - m * 60.0;
    format!("{}:{:04.1}", m as u64, sec)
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

    // ---- M3: improvement steps -----------------------------------------------------

    use crate::analysis::{BlackScan, CropScan, Interlace, Loudness, PictureStats, Segment};
    use crate::steps::Step;

    /// Software encoders plus every filter the improvement steps use.
    fn full_caps() -> Capabilities {
        let mut c = sw_caps();
        c.filters = [
            "scale", "setsar", "bwdif", "yadif", "crop", "hqdn3d", "nlmeans", "vidstabdetect", "vidstabtransform",
            "deshake", "zscale", "tonemap", "normalize", "eq", "cas", "unsharp", "loudnorm", "fps",
        ]
        .map(String::from)
        .to_vec();
        c.bsfs = ["h264_metadata", "hevc_metadata"].map(String::from).to_vec();
        c
    }

    /// An improve-style profile: H.264 q80, no limits, never skipped for being small.
    fn improve(steps: &[(&str, Mode)]) -> Profile {
        let mut p = share();
        p.category = "improve".into();
        p.video.quality = 80;
        p.limits = Default::default();
        p.discard_if_not_smaller = false;
        p.steps = steps.iter().map(|(id, m)| Step::new(id, *m)).collect();
        p
    }

    fn plan_a(p: &Profile, m: &MediaInfo, a: &Analysis) -> Plan {
        resolve_with(p, &full_caps(), m, a, None, Path::new("in.mov"), Path::new("out.partial.mp4")).unwrap()
    }

    fn vf(pl: &Plan) -> &str {
        arg(pl, "-vf").unwrap_or("")
    }

    #[test]
    fn interlaced_input_is_deinterlaced_from_idet_or_field_order() {
        let p = improve(&[("deinterlace", Mode::Auto)]);
        let m = media(video("h264", 720, 576, 25.0, 5000), vec![aac(1, 2, 128)]);
        let a = Analysis { interlace: Some(Interlace { tff: 400, bff: 0, progressive: 90, undetermined: 10 }), ..Default::default() };
        let pl = plan_a(&p, &m, &a);
        assert!(vf(&pl).starts_with("bwdif=mode=send_frame:parity=auto:deint=all"), "{}", vf(&pl));
        assert!(pl.reasons.iter().any(|r| r.starts_with("deinterlace, 82%")), "{:?}", pl.reasons);

        let progressive = Analysis { interlace: Some(Interlace { tff: 2, bff: 0, progressive: 490, undetermined: 8 }), ..Default::default() };
        assert!(!vf(&plan_a(&p, &m, &progressive)).contains("bwdif"));

        // No scan: the field_order tag decides.
        let mut tagged = m.clone();
        tagged.video.as_mut().unwrap().field_order = Some("tt".into());
        assert!(vf(&plan_a(&p, &tagged, &Analysis::default())).contains("bwdif"));
        // yadif when bwdif is missing.
        let mut caps = full_caps();
        caps.filters.retain(|f| f != "bwdif");
        let pl = resolve_with(&p, &caps, &m, &a, None, Path::new("a"), Path::new("b")).unwrap();
        assert!(arg(&pl, "-vf").unwrap().starts_with("yadif"));
        assert!(pl.warnings.iter().any(|w| w.contains("yadif")));
    }

    #[test]
    fn hdr_is_tone_mapped_or_fails_clearly_without_zscale() {
        let mut v = video("hevc", 3840, 2160, 30.0, 40_000);
        v.hdr = true;
        v.pix_fmt = "yuv420p10le".into();
        v.bit_depth = 10;
        let m = media(v, vec![aac(1, 2, 128)]);
        let mut p = improve(&[("tonemap", Mode::On)]);
        p.limits.max_short_side = Some(720);
        let pl = plan_a(&p, &m, &Analysis::default());
        let chain = vf(&pl);
        let tm = chain.find("tonemap=tonemap=hable").unwrap();
        assert!(tm < chain.find("scale=1280:720").unwrap(), "tone map before scaling: {chain}");
        assert_eq!(arg(&pl, "-color_primaries"), Some("bt709"));
        assert!(pl.warnings.iter().all(|w| !w.contains("washed out")));

        let mut caps = full_caps();
        caps.filters.retain(|f| f != "zscale");
        let err = resolve_with(&p, &caps, &m, &Analysis::default(), None, Path::new("a"), Path::new("b")).unwrap_err();
        assert!(err.to_string().contains("libzimg"));
        // auto just warns.
        p.set_mode("tonemap", Mode::Auto);
        let pl = resolve_with(&p, &caps, &m, &Analysis::default(), None, Path::new("a"), Path::new("b")).unwrap();
        assert!(pl.warnings.iter().any(|w| w.contains("libzimg")));
    }

    #[test]
    fn squeezed_hdv_is_fixed_to_16_9_with_square_pixels() {
        let mut v = video("h264", 1440, 1080, 25.0, 20_000);
        v.sar = Some("1:1".into());
        let m = media(v, vec![aac(1, 2, 128)]);
        let mut p = improve(&[("aspect", Mode::Auto)]);
        p.limits.max_short_side = Some(720);
        let pl = plan_a(&p, &m, &Analysis::default());
        assert!(pl.reasons.iter().any(|r| r == "aspect 4:3 -> 16:9"), "{:?}", pl.reasons);
        assert_eq!(vf(&pl), "scale=1280:720:flags=lanczos,setsar=1", "fix and 720p limit in one scale");
        assert_eq!(pl.reasons.iter().find(|r| r.starts_with("resolution")).unwrap(), "resolution 1920x1080 -> 1280x720");
    }

    #[test]
    fn aspect_fix_alone_is_a_lossless_metadata_remux() {
        let mut v = video("h264", 1440, 1080, 25.0, 6000);
        v.sar = Some("1:1".into());
        let m = media(v, vec![aac(1, 2, 128)]);
        let p = improve(&[("aspect", Mode::Auto)]);
        let mut p2 = p.clone();
        p2.video.codecs = vec!["h264".into()];
        let pl = plan_a(&p2, &m, &Analysis::default());
        assert_eq!(pl.kind, PlanKind::Remux, "{:?}", pl.reasons);
        assert_eq!(arg(&pl, "-aspect"), Some("16:9"));
        assert_eq!(arg(&pl, "-bsf:v"), Some("h264_metadata=sample_aspect_ratio=4/3"));
        assert!(pl.reasons[0].contains("metadata only"));
    }

    #[test]
    fn ambiguous_sd_is_flagged_not_changed_unless_the_user_picks() {
        let m = media(video("mpeg2video", 720, 480, 29.97, 8000), vec![aac(1, 2, 128)]);
        let p = improve(&[("aspect", Mode::Auto)]);
        let pl = plan_a(&p, &m, &Analysis::default());
        assert!(pl.warnings.iter().any(|w| w.contains("Looks stretched")), "{:?}", pl.warnings);
        assert!(!vf(&pl).contains("setsar"));

        // The picker's choice arrives as targetDar.
        let mut picked = p.clone();
        picked.steps[0].params.insert("targetDar".into(), "4:3".into());
        let pl = plan_a(&picked, &m, &Analysis::default());
        assert!(vf(&pl).contains("scale=640:480:flags=lanczos,setsar=1"), "{}", vf(&pl));
        assert!(pl.warnings.iter().all(|w| !w.contains("Looks stretched")));
    }

    #[test]
    fn black_lead_in_is_trimmed_only_while_silent() {
        let m = media(video("h264", 1920, 1080, 30.0, 8000), vec![aac(1, 2, 128)]);
        let p = improve(&[("blacktrim", Mode::On)]);
        let black = vec![Segment { start: 0.0, end: 2.0 }, Segment { start: 58.5, end: 60.0 }];
        // Silent intro and outro: both trimmed.
        let a = Analysis {
            black: Some(BlackScan {
                black: black.clone(),
                silence: vec![Segment { start: 0.0, end: 2.5 }, Segment { start: 58.0, end: 60.0 }],
                has_audio: true,
            }),
            ..Default::default()
        };
        let pl = plan_a(&p, &m, &a);
        let i = pl.args.iter().position(|x| x == "-i").unwrap();
        assert_eq!(pl.args[i - 2..i], ["-ss", "2"], "seek before -i");
        assert_eq!(arg(&pl, "-t"), Some("56.5"));
        assert!((pl.out_duration_sec - 56.5).abs() < 1e-9);

        // A voice-over over the black intro: speech starts at 0.8 s, so only 0.8 s goes.
        let a = Analysis {
            black: Some(BlackScan { black, silence: vec![Segment { start: 0.0, end: 0.8 }], has_audio: true }),
            ..Default::default()
        };
        let pl = plan_a(&p, &m, &a);
        let i = pl.args.iter().position(|x| x == "-i").unwrap();
        assert_eq!(pl.args[i - 2..i], ["-ss", "0.8"]);
        assert!(pl.reasons.iter().any(|r| r.contains("0.80 s at the start")), "{:?}", pl.reasons);
        assert!(!pl.reasons.iter().any(|r| r.contains("at the end")), "no silence at the end: kept");
    }

    #[test]
    fn almost_all_black_and_middle_segments_are_never_cut() {
        let m = media(video("h264", 1920, 1080, 30.0, 8000), vec![]);
        let p = improve(&[("blacktrim", Mode::On)]);
        let a = Analysis {
            black: Some(BlackScan { black: vec![Segment { start: 0.0, end: 57.0 }], silence: vec![], has_audio: false }),
            ..Default::default()
        };
        let pl = plan_a(&p, &m, &a);
        assert!(pl.warnings.iter().any(|w| w.contains("more than 90%")));
        assert_eq!(arg(&pl, "-t"), None);
        let a = Analysis {
            black: Some(BlackScan { black: vec![Segment { start: 20.0, end: 22.0 }], silence: vec![], has_audio: false }),
            ..Default::default()
        };
        let pl = plan_a(&p, &m, &a);
        assert!(pl.warnings.iter().any(|w| w.starts_with("black from 0:20.0 to 0:22.0")), "{:?}", pl.warnings);
        assert_eq!(arg(&pl, "-t"), None);
    }

    #[test]
    fn trim_in_auto_keeps_a_remux_a_remux() {
        let mut p = improve(&[("blacktrim", Mode::Auto)]);
        p.skip_if.within_all_limits = true;
        let m = media(video("h264", 1280, 720, 30.0, 600), vec![aac(1, 2, 128), aac(2, 2, 128)]);
        let a = Analysis {
            black: Some(BlackScan { black: vec![Segment { start: 0.0, end: 1.0 }], silence: vec![], has_audio: false }),
            ..Default::default()
        };
        let pl = plan_a(&p, &m, &a);
        assert_eq!(pl.kind, PlanKind::Remux);
        assert!(pl.warnings.iter().any(|w| w.contains("needs a re-encode")));
    }

    #[test]
    fn low_contrast_clip_gets_levels_color_and_sharpen_after_scaling() {
        let mut p = improve(&[("enhance", Mode::Auto)]);
        p.limits.max_short_side = Some(720);
        let m = media(video("h264", 1920, 1080, 30.0, 8000), vec![]);
        let flat = PictureStats { ylow: 60.0, yhigh: 150.0, yavg: 100.0, satavg: 10.0 };
        let pl = plan_a(&p, &m, &Analysis { stats: Some(flat), ..Default::default() });
        let chain = vf(&pl);
        assert!(chain.contains("normalize=smoothing=50:strength=0.42"), "{chain}");
        assert!(chain.contains("eq=saturation=1.18"), "{chain}");
        assert!(chain.find("scale=").unwrap() < chain.find("cas=strength=0.3").unwrap(), "sharpen after scaling: {chain}");

        let good = PictureStats { ylow: 16.0, yhigh: 235.0, yavg: 110.0, satavg: 40.0 };
        let pl = plan_a(&p, &m, &Analysis { stats: Some(good), ..Default::default() });
        assert!(!vf(&pl).contains("normalize") && !vf(&pl).contains("cas"), "auto leaves a good picture alone");
    }

    #[test]
    fn crop_bars_then_scale() {
        let mut p = improve(&[("crop", Mode::Auto)]);
        p.limits.max_short_side = Some(720);
        let m = media(video("h264", 1920, 1080, 24.0, 8000), vec![]);
        let a = Analysis { crop: Some(CropScan { rect: Some(Rect { w: 1920, h: 816, x: 0, y: 132 }) }), ..Default::default() };
        let pl = plan_a(&p, &m, &a);
        assert_eq!(vf(&pl), "crop=1920:816:0:132,scale=1694:720:flags=lanczos");
        // Tiny differences are noise, not bars.
        let a = Analysis { crop: Some(CropScan { rect: Some(Rect { w: 1920, h: 1072, x: 0, y: 4 }) }), ..Default::default() };
        assert!(!vf(&plan_a(&p, &m, &a)).contains("crop="));
    }

    #[test]
    fn stabilize_adds_a_detect_pass_with_the_same_pre_filters() {
        let p = improve(&[("denoise", Mode::On), ("stabilize", Mode::On)]);
        let m = media(video("h264", 1920, 1080, 30.0, 8000), vec![aac(1, 2, 128)]);
        let pl = plan_a(&p, &m, &Analysis::default());
        assert_eq!(pl.passes.len(), 1);
        let detect = &pl.passes[0];
        let dvf = detect[detect.iter().position(|x| x == "-vf").unwrap() + 1].as_str();
        assert_eq!(dvf, format!("hqdn3d=4:3:6:4.5,vidstabdetect=shakiness=5:accuracy=15:result={TRF}"));
        assert_eq!(detect[detect.len() - 3..], ["-f", "null", "-"]);
        assert!(vf(&pl).contains(&format!("vidstabtransform=input={TRF}:smoothing=10")));
        assert_eq!(pl.all_passes().len(), 2);

        let mut caps = full_caps();
        caps.filters.retain(|f| !f.starts_with("vidstab"));
        let pl = resolve_with(&p, &caps, &m, &Analysis::default(), None, Path::new("a"), Path::new("b")).unwrap();
        assert!(pl.passes.is_empty());
        assert!(arg(&pl, "-vf").unwrap().contains("deshake"));
    }

    #[test]
    fn file_size_target_uses_two_pass_on_software_encoders() {
        let mut p = share();
        p.limits.max_file_size_mb = Some(10);
        // 60 s, 100 MB source.
        let mut m = media(video("h264", 1920, 1080, 30.0, 13_000), vec![aac(1, 2, 128)]);
        m.size_bytes = 100 * 1_048_576;
        let pl = plan(&p, &m);
        assert_eq!(pl.passes.len(), 1, "first pass");
        let p1 = pl.passes[0].join(" ");
        assert!(p1.contains("-pass 1 -passlogfile ffui2pass") && p1.ends_with("-an -sn -f null -"), "{p1}");
        // 10 MiB over 60 s = 1365 kb/s total, ×0.97 − 128 audio = 1196.
        assert_eq!(arg(&pl, "-b:v"), Some("1196k"));
        assert_eq!(arg(&pl, "-pass"), Some("2"));
        assert_eq!(arg(&pl, "-crf"), None, "bitrate mode replaces CRF");
        let (lo, hi) = pl.estimate.unwrap();
        assert!(hi <= 11 * 1_048_576 && lo >= 9 * 1_048_576, "{lo} {hi}");
        // Already small enough: not a reason.
        m.size_bytes = 5 * 1_048_576;
        assert!(plan(&p, &m).reasons.iter().all(|r| !r.starts_with("file size")));
    }

    #[test]
    fn loudness_is_normalized_from_the_first_pass() {
        let p = improve(&[("loudnorm", Mode::Auto)]);
        let mut p = p;
        p.video.codecs = vec!["h264".into()];
        let m = media(video("h264", 1920, 1080, 30.0, 8000), vec![aac(1, 2, 128)]);
        let quiet = Loudness { input_i: -27.6, input_tp: -4.5, input_lra: 18.1, input_thresh: -39.2 };
        let pl = plan_a(&p, &m, &Analysis { loudness: Some(quiet), ..Default::default() });
        assert_eq!(pl.kind, PlanKind::Remux, "audio only: the video is copied");
        let f = arg(&pl, "-filter:a:0").unwrap();
        assert!(f.starts_with("loudnorm=I=-16:TP=-1.5:LRA=11:measured_I=-27.6:measured_TP=-4.5"), "{f}");
        assert_eq!(arg(&pl, "-c:a:0"), Some("aac"));
        assert_eq!(arg(&pl, "-ar:a:0"), Some("48000"));
        assert!(pl.reasons.iter().any(|r| r == "loudness -27.6 -> -16 LUFS"));
        // Already right: auto does nothing.
        let ok = Loudness { input_i: -16.3, input_tp: -2.0, input_lra: 7.0, input_thresh: -26.0 };
        assert!(arg(&plan_a(&p, &m, &Analysis { loudness: Some(ok), ..Default::default() }), "-filter:a:0").is_none());
    }

    #[test]
    fn upscale_and_pad_to_a_ratio() {
        let mut p = improve(&[("upscale", Mode::On)]);
        p.limits.max_short_side = None;
        let m = media(video("h264", 640, 360, 30.0, 1500), vec![]);
        let pl = plan_a(&p, &m, &Analysis::default());
        assert!(vf(&pl).starts_with("scale=1280:720:flags=lanczos,unsharp="), "{}", vf(&pl));

        let mut p = improve(&[("aspect", Mode::On)]);
        p.steps[0].params.insert("frame".into(), "pad-to:9:16".into());
        let pl = plan_a(&p, &media(video("h264", 1280, 720, 30.0, 4000), vec![]), &Analysis::default());
        assert_eq!(vf(&pl), "pad=1280:2276:(ow-iw)/2:(oh-ih)/2:black");
    }

    #[test]
    fn preview_window_encodes_ten_seconds_even_when_nothing_changes() {
        let m = media(video("h264", 1280, 720, 30.0, 650), vec![aac(1, 2, 128)]);
        let w = Window { start_sec: 12.0, len_sec: 10.0 };
        let pl = resolve_with(&share(), &sw_caps(), &m, &Analysis::default(), Some(w), Path::new("a"), Path::new("b")).unwrap();
        assert_eq!(pl.kind, PlanKind::Encode);
        let i = pl.args.iter().position(|x| x == "-i").unwrap();
        assert_eq!(pl.args[i - 2..i], ["-ss", "12"]);
        assert_eq!(arg(&pl, "-t"), Some("10"));
        assert_eq!(pl.out_duration_sec, 10.0);
    }

    #[test]
    fn scan_failures_are_reported_not_fatal() {
        let p = improve(&[("blacktrim", Mode::Auto)]);
        let m = media(video("h264", 1920, 1080, 30.0, 8000), vec![]);
        let a = Analysis { errors: [(Scan::Black, "timed out".to_string())].into(), ..Default::default() };
        let pl = plan_a(&p, &m, &a);
        assert!(pl.warnings.iter().any(|w| w == "black frames scan failed: timed out"));
    }

    #[test]
    fn built_in_improve_profiles() {
        let lib = |id: &str| crate::profiles::load(id).unwrap();
        let mut squeezed = video("hevc", 1440, 1080, 30.0, 12_000);
        squeezed.sar = Some("1:1".into());
        let phone = media(squeezed, vec![aac(1, 2, 160)]);

        // Fix stretched: HEVC stays HEVC, aspect fixed losslessly.
        let pl = plan_a(&lib("fix-stretched-video"), &phone, &Analysis::default());
        assert_eq!(pl.kind, PlanKind::Remux, "{:?}", pl.reasons);
        assert_eq!(arg(&pl, "-bsf:v"), Some("hevc_metadata=sample_aspect_ratio=4/3"));

        // Fix audio levels: video copied, audio normalized to AAC 192k.
        let loud = Loudness { input_i: -30.0, input_tp: -8.0, input_lra: 5.0, input_thresh: -40.0 };
        let pl = plan_a(&lib("fix-audio-levels"), &phone, &Analysis { loudness: Some(loud), ..Default::default() });
        assert_eq!((pl.kind, arg(&pl, "-c:v"), arg(&pl, "-b:a:0")), (PlanKind::Remux, Some("copy"), Some("192k")));

        // Clean up: interlaced SD gets deinterlace, square pixels and denoise in that order.
        let mut sd = video("mpeg2video", 720, 576, 25.0, 8000);
        sd.sar = Some("16:15".into());
        sd.field_order = Some("tt".into());
        let pl = plan_a(&lib("clean-up-old-footage"), &media(sd, vec![aac(1, 2, 192)]), &Analysis::default());
        let chain = vf(&pl);
        assert!(chain.starts_with("bwdif="), "{chain}");
        assert!(chain.find("setsar=1").unwrap() > chain.find("bwdif").unwrap());
        assert!(chain.contains("hqdn3d=4:3:6:4.5"), "{chain}");
        assert_eq!(pl.encoder.as_deref(), Some("libx264"));

        // Stabilize: two passes. Strong denoise: nlmeans. Upscale: 1080p -> 2160p.
        let hd = media(video("h264", 1920, 1080, 30.0, 8000), vec![aac(1, 2, 128)]);
        assert_eq!(plan_a(&lib("stabilize"), &hd, &Analysis::default()).passes.len(), 1);
        assert!(vf(&plan_a(&lib("strong-denoise"), &hd, &Analysis::default())).starts_with("nlmeans"));
        assert!(vf(&plan_a(&lib("upscale-2x"), &hd, &Analysis::default())).starts_with("scale=3840:2160"));
        // Enhance look on: sharpen even without stats.
        assert!(vf(&plan_a(&lib("enhance-look"), &hd, &Analysis::default())).contains("cas="));
        // HDR -> SDR on an SDR file: nothing to do.
        let sdr720 = media(video("h264", 1280, 720, 30.0, 4000), vec![aac(1, 2, 128)]);
        assert_eq!(plan_a(&lib("hdr-to-sdr"), &sdr720, &Analysis::default()).kind, PlanKind::Skip);
    }

    #[test]
    fn fps_formatting() {
        assert_eq!(fmt_num(30.0), "30");
        assert_eq!(fmt_num(29.97), "29.97");
    }
}
