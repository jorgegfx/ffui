//! Deep analysis: the scans the improvement steps' `auto` rules need, run only when a
//! profile asks for them.
//!
//! | Scan | ffmpeg | Used by |
//! | --- | --- | --- |
//! | `interlace` | `idet` over 500 frames | deinterlace |
//! | `crop` | `cropdetect` at 5 points | crop |
//! | `black` | `blackdetect` + `silencedetect` over the whole file | black trim |
//! | `stats` | `signalstats` on 12 sampled frames | look |
//! | `loudness` | `loudnorm` first pass over the first audio track | loudnorm |
//!
//! Argument builders and parsers are pure and tested with captured ffmpeg output;
//! `analyze` runs the scans. Results are cached per file (path + size + modification
//! time), so planning a file again — or with another profile — doesn't decode it again.
//! The resolver takes an `Analysis` as input and stays pure.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::probe::MediaInfo;
use crate::process::ff_command;
use crate::profiles::Profile;
use crate::steps::Mode;

/// One scan of a sampled frame or short window; a full-file scan gets more time.
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Frames `idet` looks at.
pub const IDET_FRAMES: u32 = 500;
/// Points `cropdetect` samples, and frames at each.
const CROP_POINTS: usize = 5;
/// Frames `signalstats` samples (about one every few seconds on short clips).
const STATS_POINTS: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Scan {
    Interlace,
    Crop,
    Black,
    Stats,
    Loudness,
}

impl Scan {
    pub fn label(self) -> &'static str {
        match self {
            Scan::Interlace => "interlacing",
            Scan::Crop => "black bars",
            Scan::Black => "black frames",
            Scan::Stats => "picture levels",
            Scan::Loudness => "loudness",
        }
    }
}

/// `idet` frame counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Interlace {
    pub tff: u32,
    pub bff: u32,
    pub progressive: u32,
    pub undetermined: u32,
}

impl Interlace {
    /// Share of decided frames that are interlaced with the dominant field order, 0–1.
    pub fn ratio(&self) -> f64 {
        let total = (self.tff + self.bff + self.progressive) as f64;
        if total == 0.0 { 0.0 } else { self.tff.max(self.bff) as f64 / total }
    }

    /// Interlaced for real: a good share of frames, with one consistent field order.
    /// Fine moving detail in progressive video fools `idet` into a mix of TFF and BFF;
    /// a real interlaced source has one order (at most 1 frame in 5 of the other).
    pub fn is_interlaced(&self) -> bool {
        let (major, minor) = (self.tff.max(self.bff), self.tff.min(self.bff));
        self.ratio() > 0.3 && minor * 4 <= major
    }
}

/// A rectangle in display (auto-rotated) pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub w: u32,
    pub h: u32,
    pub x: u32,
    pub y: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CropScan {
    /// The picture area over every sample; `None` when nothing was detected.
    pub rect: Option<Rect>,
}

/// A time range in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Segment {
    pub start: f64,
    pub end: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlackScan {
    pub black: Vec<Segment>,
    pub silence: Vec<Segment>,
    /// Without audio every black segment counts as silent.
    pub has_audio: bool,
}

/// Medians of `signalstats` over the sampled frames (8-bit scale).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PictureStats {
    pub ylow: f64,
    pub yhigh: f64,
    pub yavg: f64,
    pub satavg: f64,
}

/// First-pass `loudnorm` measurements.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Loudness {
    pub input_i: f64,
    pub input_tp: f64,
    pub input_lra: f64,
    pub input_thresh: f64,
}

/// Results of the scans run on one file so far. A missing field means not scanned.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Analysis {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interlace: Option<Interlace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop: Option<CropScan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub black: Option<BlackScan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<PictureStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness: Option<Loudness>,
    /// Scans that failed, with the reason. They count as done (nothing detected), so a
    /// file that breaks a scan isn't scanned again and again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub errors: BTreeMap<Scan, String>,
}

impl Analysis {
    pub fn has(&self, s: Scan) -> bool {
        self.errors.contains_key(&s)
            || match s {
                Scan::Interlace => self.interlace.is_some(),
                Scan::Crop => self.crop.is_some(),
                Scan::Black => self.black.is_some(),
                Scan::Stats => self.stats.is_some(),
                Scan::Loudness => self.loudness.is_some(),
            }
    }

    /// Scans in `wanted` that haven't run yet.
    pub fn missing(&self, wanted: &[Scan]) -> Vec<Scan> {
        wanted.iter().copied().filter(|s| !self.has(*s)).collect()
    }

    /// Take every result `other` has.
    pub fn merge(&mut self, other: Analysis) {
        if other.interlace.is_some() {
            self.interlace = other.interlace;
        }
        if other.crop.is_some() {
            self.crop = other.crop;
        }
        if other.black.is_some() {
            self.black = other.black;
        }
        if other.stats.is_some() {
            self.stats = other.stats;
        }
        if other.loudness.is_some() {
            self.loudness = other.loudness;
        }
        self.errors.extend(other.errors);
    }
}

/// The scans `p` needs for `m`. Steps that are `on` don't need a scan to decide, except
/// crop, black trim, look and loudnorm, which need the measurements to act at all.
pub fn needs(p: &Profile, m: &MediaInfo) -> Vec<Scan> {
    let Some(v) = &m.video else { return Vec::new() };
    let mut n = Vec::new();
    if p.mode("deinterlace") == Mode::Auto {
        n.push(Scan::Interlace);
    }
    if p.mode("crop") != Mode::Off {
        n.push(Scan::Crop);
    }
    if p.mode("blacktrim") != Mode::Off && m.duration_sec > 0.0 {
        n.push(Scan::Black);
    }
    // Look is SDR only; an HDR source counts when it is tone-mapped.
    if p.mode("enhance") != Mode::Off && (!v.hdr || p.mode("tonemap") != Mode::Off) {
        n.push(Scan::Stats);
    }
    if p.mode("loudnorm") != Mode::Off && !m.audio.is_empty() {
        n.push(Scan::Loudness);
    }
    n
}

// ---------------------------------------------------------------------------
// Arguments (pure)
// ---------------------------------------------------------------------------

fn base(at: Option<f64>, input: &Path) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-nostdin"].map(String::from).to_vec();
    if let Some(t) = at {
        a.extend(["-ss".into(), format!("{t:.3}")]);
    }
    a.extend(["-i".into(), input.to_string_lossy().into_owned()]);
    a
}

fn null_out(a: &mut Vec<String>) {
    a.extend(["-f", "null", "-"].map(String::from));
}

/// `idet` from 10% in (skips black intros).
pub fn interlace_args(input: &Path, duration_sec: f64) -> Vec<String> {
    let mut a = base((duration_sec > 20.0).then_some(duration_sec * 0.1), input);
    a.extend(["-map", "0:v:0", "-vf", "idet", "-frames:v", &IDET_FRAMES.to_string(), "-an", "-sn"].map(String::from));
    null_out(&mut a);
    a
}

/// Times to sample: `n` points spread over the middle 80% of the file.
pub fn sample_times(duration_sec: f64, n: usize) -> Vec<f64> {
    if duration_sec <= 0.0 {
        return vec![0.0];
    }
    (0..n).map(|i| duration_sec * (0.1 + 0.8 * i as f64 / (n.max(2) - 1) as f64)).collect()
}

pub fn crop_args(input: &Path, at: f64) -> Vec<String> {
    let mut a = base(Some(at), input);
    a.extend(["-map", "0:v:0", "-vf", "cropdetect=round=2:reset=0", "-frames:v", "10", "-an", "-sn"].map(String::from));
    null_out(&mut a);
    a
}

/// One decode of the whole file on a downscaled copy; silence measured in the same run
/// so a voice-over playing over black is never treated as silent.
pub fn black_args(input: &Path, has_audio: bool) -> Vec<String> {
    let mut a = base(None, input);
    let video = "scale=320:-2,blackdetect=d=0.1:pix_th=0.10:pic_th=0.98";
    if has_audio {
        a.extend([
            "-filter_complex".into(),
            format!("[0:v:0]{video}[v];[0:a:0]silencedetect=n=-50dB:d=0.1[a]"),
            "-map".into(),
            "[v]".into(),
            "-map".into(),
            "[a]".into(),
        ]);
    } else {
        a.extend(["-map".into(), "0:v:0".into(), "-vf".into(), video.into(), "-an".into()]);
    }
    a.push("-sn".into());
    null_out(&mut a);
    a
}

pub fn stats_args(input: &Path, at: f64) -> Vec<String> {
    let mut a = base(Some(at), input);
    a.extend(["-map", "0:v:0", "-frames:v", "1", "-vf", "scale=320:-2,signalstats,metadata=print", "-an", "-sn"].map(String::from));
    null_out(&mut a);
    a
}

pub fn loudness_args(input: &Path) -> Vec<String> {
    let mut a = base(None, input);
    a.extend(["-map", "0:a:0", "-af", "loudnorm=I=-16:TP=-1.5:LRA=11:print_format=json", "-vn", "-sn"].map(String::from));
    null_out(&mut a);
    a
}

// ---------------------------------------------------------------------------
// Parsers (pure)
// ---------------------------------------------------------------------------

/// Number after `key` in `line` (e.g. `TFF:` → `  12`).
fn number_after(line: &str, key: &str) -> Option<f64> {
    let rest = &line[line.find(key)? + key.len()..];
    let rest = rest.trim_start();
    let end = rest.find(|c: char| !(c.is_ascii_digit() || "+-.eE".contains(c))).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// The last `Multi frame detection:` line of `idet`'s summary.
pub fn parse_idet(stderr: &str) -> Option<Interlace> {
    let line = stderr.lines().rev().find(|l| l.contains("Multi frame detection:"))?;
    let n = |k: &str| number_after(line, k).map(|v| v as u32);
    Some(Interlace { tff: n("TFF:")?, bff: n("BFF:")?, progressive: n("Progressive:")?, undetermined: n("Undetermined:").unwrap_or(0) })
}

/// The last `crop=W:H:X:Y` that `cropdetect` printed.
pub fn parse_crop(stderr: &str) -> Option<Rect> {
    let line = stderr.lines().rev().find(|l| l.contains("cropdetect") && l.contains("crop="))?;
    let spec = &line[line.rfind("crop=")? + 5..];
    let mut it = spec.split(|c: char| c == ':' || c.is_whitespace()).map(|x| x.parse::<i64>());
    let (w, h, x, y) = (it.next()?.ok()?, it.next()?.ok()?, it.next()?.ok()?, it.next()?.ok()?);
    (w > 0 && h > 0 && x >= 0 && y >= 0).then_some(Rect { w: w as u32, h: h as u32, x: x as u32, y: y as u32 })
}

/// The smallest rectangle containing every sample (picture area anywhere in the file).
pub fn union(rects: &[Rect]) -> Option<Rect> {
    let x0 = rects.iter().map(|r| r.x).min()?;
    let y0 = rects.iter().map(|r| r.y).min()?;
    let x1 = rects.iter().map(|r| r.x + r.w).max()?;
    let y1 = rects.iter().map(|r| r.y + r.h).max()?;
    Some(Rect { w: x1 - x0, h: y1 - y0, x: x0, y: y0 })
}

/// `blackdetect` and `silencedetect` segments. A silence still open at the end (no
/// `silence_end` line) runs to `duration_sec`.
pub fn parse_black(stderr: &str, duration_sec: f64, has_audio: bool) -> BlackScan {
    let mut scan = BlackScan { has_audio, ..Default::default() };
    let mut open_silence: Option<f64> = None;
    for line in stderr.lines() {
        if line.contains("black_start:") {
            if let (Some(start), Some(end)) = (number_after(line, "black_start:"), number_after(line, "black_end:")) {
                scan.black.push(Segment { start, end });
            }
        } else if line.contains("silence_start:") {
            open_silence = number_after(line, "silence_start:");
        } else if line.contains("silence_end:")
            && let Some(end) = number_after(line, "silence_end:")
        {
            let start = open_silence.take().unwrap_or_else(|| {
                (end - number_after(line, "silence_duration:").unwrap_or(0.0)).max(0.0)
            });
            scan.silence.push(Segment { start, end });
        }
    }
    if let Some(start) = open_silence {
        scan.silence.push(Segment { start, end: duration_sec.max(start) });
    }
    scan
}

/// One frame's `signalstats` values from `metadata=print` lines.
pub fn parse_stats(stderr: &str) -> Option<PictureStats> {
    let get = |k: &str| {
        stderr
            .lines()
            .rev()
            .find(|l| l.contains(&format!("lavfi.signalstats.{k}=")))
            .and_then(|l| l.rsplit('=').next())
            .and_then(|v| v.trim().parse::<f64>().ok())
    };
    Some(PictureStats { ylow: get("YLOW")?, yhigh: get("YHIGH")?, yavg: get("YAVG")?, satavg: get("SATAVG")? })
}

/// Median of each value over the samples.
pub fn median_stats(samples: &[PictureStats]) -> Option<PictureStats> {
    if samples.is_empty() {
        return None;
    }
    let med = |f: fn(&PictureStats) -> f64| {
        let mut v: Vec<f64> = samples.iter().map(f).collect();
        v.sort_by(|a, b| a.total_cmp(b));
        let n = v.len();
        if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
    };
    Some(PictureStats { ylow: med(|s| s.ylow), yhigh: med(|s| s.yhigh), yavg: med(|s| s.yavg), satavg: med(|s| s.satavg) })
}

/// The JSON block `loudnorm=print_format=json` prints at the end. `None` for silent
/// audio (`-inf`) or when there is no block.
pub fn parse_loudness(stderr: &str) -> Option<Loudness> {
    let end = stderr.rfind('}')?;
    let start = stderr[..end].rfind('{')?;
    let j: serde_json::Value = serde_json::from_str(&stderr[start..=end]).ok()?;
    let f = |k: &str| j[k].as_str().and_then(|s| s.trim().parse::<f64>().ok()).filter(|v| v.is_finite());
    Some(Loudness { input_i: f("input_i")?, input_tp: f("input_tp")?, input_lra: f("input_lra")?, input_thresh: f("input_thresh")? })
}

// ---------------------------------------------------------------------------
// Running scans
// ---------------------------------------------------------------------------

/// Run ffmpeg and return its stderr (it succeeds or not; the parsers decide).
async fn run(ffmpeg: &Path, args: &[String], timeout: Duration) -> Result<String, String> {
    let child = ff_command(ffmpeg).args(args).spawn().map_err(|e| format!("cannot run ffmpeg: {e}"))?;
    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("timed out after {} s", timeout.as_secs()))?
        .map_err(|e| e.to_string())?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    // metadata=print without a file writes to the log, but some builds use stdout.
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(if stdout.is_empty() { stderr } else { format!("{stderr}\n{stdout}") })
}

/// Time a full-file scan may take: decoding runs well above real time on any machine
/// that can encode, so twice the duration plus a minute is generous.
fn full_timeout(duration_sec: f64) -> Duration {
    Duration::from_secs_f64(duration_sec.max(0.0) * 2.0 + 60.0)
}

async fn scan_one(ffmpeg: &Path, input: &Path, m: &MediaInfo, s: Scan, out: &mut Analysis) -> Result<(), String> {
    let d = m.duration_sec;
    match s {
        Scan::Interlace => {
            let err = run(ffmpeg, &interlace_args(input, d), full_timeout(30.0)).await?;
            out.interlace = Some(parse_idet(&err).ok_or("idet printed no summary")?);
        }
        Scan::Crop => {
            let mut rects = Vec::new();
            for t in sample_times(d, CROP_POINTS) {
                if let Ok(err) = run(ffmpeg, &crop_args(input, t), SAMPLE_TIMEOUT).await {
                    rects.extend(parse_crop(&err));
                }
            }
            out.crop = Some(CropScan { rect: union(&rects) });
        }
        Scan::Black => {
            let has_audio = !m.audio.is_empty();
            let err = run(ffmpeg, &black_args(input, has_audio), full_timeout(d)).await?;
            out.black = Some(parse_black(&err, d, has_audio));
        }
        Scan::Stats => {
            let mut samples = Vec::new();
            for t in sample_times(d, STATS_POINTS) {
                if let Ok(err) = run(ffmpeg, &stats_args(input, t), SAMPLE_TIMEOUT).await {
                    samples.extend(parse_stats(&err));
                }
            }
            out.stats = Some(median_stats(&samples).ok_or("signalstats returned no values")?);
        }
        Scan::Loudness => {
            let err = run(ffmpeg, &loudness_args(input), full_timeout(d)).await?;
            out.loudness = Some(parse_loudness(&err).ok_or("no loudness measured (silent audio?)")?);
        }
    }
    Ok(())
}

/// Run the `scans` not already in the cache, save the cache, and return everything
/// known about the file. A failed scan is recorded in `errors`, not returned as an error.
pub async fn analyze(ffmpeg: &Path, input: &Path, m: &MediaInfo, scans: &[Scan], cache: Option<&Path>) -> Analysis {
    let cache_file = cache.and_then(|dir| cache_file(dir, input));
    let mut a = cache_file.as_deref().and_then(load).unwrap_or_default();
    let todo = a.missing(scans);
    if todo.is_empty() {
        return a;
    }
    for s in todo {
        if let Err(e) = scan_one(ffmpeg, input, m, s, &mut a).await {
            a.errors.insert(s, e);
        }
    }
    if let Some(f) = cache_file {
        // Failures aren't cached: a retry runs the scan again.
        let ok = Analysis { errors: Default::default(), ..a.clone() };
        save(&f, &ok);
    }
    a
}

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

/// `<OS app-data dir>/ffui/analysis`.
pub fn default_cache_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("ffui").join("analysis"))
}

/// FNV-1a: stable across builds (std's hasher isn't), which a disk cache needs.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3))
}

/// Cache file for `input`: keyed by path, size and modification time, so any change to
/// the file makes a new entry.
pub fn cache_file(dir: &Path, input: &Path) -> Option<PathBuf> {
    let meta = std::fs::metadata(input).ok()?;
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let key = format!("{}|{}|{mtime}", input.to_string_lossy(), meta.len());
    Some(dir.join(format!("{:016x}.json", fnv1a(key.as_bytes()))))
}

fn load(path: &Path) -> Option<Analysis> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn save(path: &Path, a: &Analysis) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_vec_pretty(a) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// Delete cache entries not used for `max_age` (they belong to files that changed or
/// are gone).
pub fn prune_cache(dir: &Path, max_age: Duration) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > max_age);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_field_orders_are_not_interlacing() {
        let i = |tff, bff, progressive| Interlace { tff, bff, progressive, undetermined: 0 };
        assert!(i(400, 3, 90).is_interlaced());
        assert!(i(0, 300, 200).is_interlaced());
        assert!(!i(49, 31, 10).is_interlaced(), "testsrc2: idet misreads fine moving lines");
        assert!(!i(10, 0, 480).is_interlaced(), "a few frames are noise");
    }
    use crate::probe::{AudioInfo, VideoInfo};
    use crate::profiles;
    use crate::steps::Step;

    #[test]
    fn idet_summary() {
        let err = "[Parsed_idet_0 @ 0x1] Repeated Fields: Neither:   500 Top:     0 Bottom:     0\n\
                   [Parsed_idet_0 @ 0x1] Single frame detection: TFF:    40 BFF:     0 Progressive:   400 Undetermined:    60\n\
                   [Parsed_idet_0 @ 0x1] Multi frame detection: TFF:   420 BFF:     0 Progressive:    70 Undetermined:    10\n";
        let i = parse_idet(err).unwrap();
        assert_eq!(i, Interlace { tff: 420, bff: 0, progressive: 70, undetermined: 10 });
        assert!(i.ratio() > 0.85);
        assert_eq!(parse_idet("nothing"), None);
        assert_eq!(Interlace::default().ratio(), 0.0);
    }

    #[test]
    fn cropdetect_last_line_and_union() {
        let err = "[Parsed_cropdetect_0 @ 0x1] x1:0 x2:1919 y1:138 y2:941 w:1920 h:800 x:0 y:140 pts:1 t:0.04 limit:0.094 crop=1920:800:0:140\n\
                   [Parsed_cropdetect_0 @ 0x1] x1:0 x2:1919 y1:132 y2:947 w:1920 h:816 x:0 y:132 pts:2 t:0.08 limit:0.094 crop=1920:816:0:132\n";
        assert_eq!(parse_crop(err), Some(Rect { w: 1920, h: 816, x: 0, y: 132 }));
        assert_eq!(parse_crop("no crop here"), None);
        let u = union(&[Rect { w: 1920, h: 800, x: 0, y: 140 }, Rect { w: 1900, h: 816, x: 10, y: 132 }]).unwrap();
        assert_eq!(u, Rect { w: 1920, h: 816, x: 0, y: 132 });
        assert_eq!(union(&[]), None);
    }

    #[test]
    fn black_and_silence_segments() {
        let err = "[blackdetect @ 0x1] black_start:0 black_end:1.52 black_duration:1.52\n\
                   [silencedetect @ 0x2] silence_start: 0\n\
                   [silencedetect @ 0x2] silence_end: 1.48 | silence_duration: 1.48\n\
                   [blackdetect @ 0x1] black_start:30.5 black_end:31 black_duration:0.5\n\
                   [blackdetect @ 0x1] black_start:58 black_end:60 black_duration:2\n\
                   [silencedetect @ 0x2] silence_start: 57.9\n";
        let b = parse_black(err, 60.0, true);
        assert_eq!(b.black.len(), 3);
        assert_eq!(b.black[0], Segment { start: 0.0, end: 1.52 });
        assert_eq!(b.silence, vec![Segment { start: 0.0, end: 1.48 }, Segment { start: 57.9, end: 60.0 }], "open silence runs to the end");
    }

    #[test]
    fn signalstats_samples_and_median() {
        let err = "[Parsed_metadata_2 @ 0x1] frame:0    pts:0       pts_time:0\n\
                   [Parsed_metadata_2 @ 0x1] lavfi.signalstats.YMIN=16\n\
                   [Parsed_metadata_2 @ 0x1] lavfi.signalstats.YLOW=40\n\
                   [Parsed_metadata_2 @ 0x1] lavfi.signalstats.YAVG=90.5\n\
                   [Parsed_metadata_2 @ 0x1] lavfi.signalstats.YHIGH=150\n\
                   [Parsed_metadata_2 @ 0x1] lavfi.signalstats.SATAVG=12.25\n";
        let s = parse_stats(err).unwrap();
        assert_eq!(s, PictureStats { ylow: 40.0, yhigh: 150.0, yavg: 90.5, satavg: 12.25 });
        assert_eq!(parse_stats("lavfi.signalstats.YLOW=1"), None, "incomplete");
        let a = PictureStats { ylow: 10.0, yhigh: 200.0, yavg: 50.0, satavg: 30.0 };
        let b = PictureStats { ylow: 30.0, yhigh: 100.0, yavg: 70.0, satavg: 10.0 };
        let c = PictureStats { ylow: 20.0, yhigh: 120.0, yavg: 60.0, satavg: 20.0 };
        assert_eq!(median_stats(&[a, b, c]), Some(c));
        assert_eq!(median_stats(&[]), None);
    }

    #[test]
    fn loudnorm_json_block() {
        let err = "[Parsed_loudnorm_0 @ 0x1] \n{\n\t\"input_i\" : \"-27.61\",\n\t\"input_tp\" : \"-4.47\",\n\t\"input_lra\" : \"18.06\",\n\t\"input_thresh\" : \"-39.20\",\n\t\"output_i\" : \"-16.58\",\n\t\"normalization_type\" : \"dynamic\",\n\t\"target_offset\" : \"0.58\"\n}\n";
        let l = parse_loudness(err).unwrap();
        assert_eq!(l, Loudness { input_i: -27.61, input_tp: -4.47, input_lra: 18.06, input_thresh: -39.2 });
        let silent = err.replace("\"-27.61\"", "\"-inf\"");
        assert_eq!(parse_loudness(&silent), None);
    }

    #[test]
    fn args_shapes() {
        let a = black_args(Path::new("in.mp4"), true);
        assert!(a.iter().any(|x| x.contains("silencedetect")));
        assert_eq!(a[a.len() - 3..], ["-f", "null", "-"]);
        assert!(!black_args(Path::new("in.mp4"), false).iter().any(|x| x.contains("silencedetect")));
        let c = crop_args(Path::new("in.mp4"), 12.5);
        let pos = |a: &[String], s: &str| a.iter().position(|x| x == s).unwrap();
        assert!(pos(&c, "-ss") < pos(&c, "-i"), "fast seek");
        let t = sample_times(100.0, 5);
        assert!(t.iter().zip([10.0, 30.0, 50.0, 70.0, 90.0]).all(|(a, b)| (a - b).abs() < 1e-9), "{t:?}");
        assert_eq!(sample_times(0.0, 5), vec![0.0]);
    }

    #[test]
    fn needs_follow_step_modes() {
        let m = MediaInfo {
            duration_sec: 60.0,
            video: Some(VideoInfo { width: 1920, height: 1080, ..Default::default() }),
            audio: vec![AudioInfo::default()],
            ..Default::default()
        };
        let mut p = profiles::load("share-720p-h264").unwrap();
        assert!(needs(&p, &m).is_empty(), "compression profiles scan nothing");
        p.steps = ["deinterlace", "crop", "blacktrim", "enhance", "loudnorm"].iter().map(|id| Step::new(id, Mode::Auto)).collect();
        assert_eq!(needs(&p, &m), vec![Scan::Interlace, Scan::Crop, Scan::Black, Scan::Stats, Scan::Loudness]);
        p.set_mode("deinterlace", Mode::On);
        assert!(!needs(&p, &m).contains(&Scan::Interlace), "on needs no detection");
        let mut hdr = m.clone();
        hdr.video.as_mut().unwrap().hdr = true;
        assert!(!needs(&p, &hdr).contains(&Scan::Stats), "look is SDR only");
    }

    #[test]
    fn merge_and_missing() {
        let mut a = Analysis { interlace: Some(Interlace::default()), ..Default::default() };
        a.merge(Analysis { errors: [(Scan::Black, "boom".to_string())].into(), ..Default::default() });
        assert_eq!(a.missing(&[Scan::Interlace, Scan::Black, Scan::Crop]), vec![Scan::Crop]);
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(serde_json::from_str::<Analysis>(&json).unwrap(), a);
    }

    #[test]
    fn cache_key_changes_with_the_file() {
        let dir = std::env::temp_dir().join(format!("ffui-analysis-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("clip.mp4");
        std::fs::write(&f, b"abc").unwrap();
        let k1 = cache_file(&dir, &f).unwrap();
        std::fs::write(&f, b"abcd").unwrap();
        let k2 = cache_file(&dir, &f).unwrap();
        assert_ne!(k1, k2, "size is part of the key");
        assert!(cache_file(&dir, &dir.join("missing.mp4")).is_none());
        let a = Analysis { crop: Some(CropScan { rect: None }), ..Default::default() };
        save(&k2, &a);
        assert_eq!(load(&k2), Some(a));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
