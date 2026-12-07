//! Capability detection.
//!
//! Pass 1 lists what the build claims (`-encoders`, `-filters`, …). Pass 2 proves which
//! hardware encoders actually work with a 1-second trial encode, because a listed
//! encoder is no proof: `h264_nvenc` is in every NVENC-enabled build, GPU or not.
//! Results are cached as JSON, keyed by binary path + version + mtime.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Semaphore, mpsc};

use crate::locator::Binaries;
use crate::process::ff_command;

/// Trial encodes run at most this many at once.
pub const MAX_PARALLEL_TESTS: usize = 3;
pub const TEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Cached results older than this are re-detected on launch.
pub const MAX_CACHE_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// Codecs shown in the capabilities matrix and tested in Pass 2.
pub const CODECS: [&str; 4] = ["h264", "hevc", "av1", "vp9"];
/// All hardware backends the app knows about.
pub const HW_FAMILIES: [&str; 5] = ["nvenc", "qsv", "vaapi", "videotoolbox", "amf"];

/// Bundled 1 s 1280x720 clip, used for Pass 2 when the build has no `lavfi` device.
const TEST_CLIP: &[u8] = include_bytes!("../assets/testsrc-720p-1s.mp4");

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub ffmpeg: FfmpegInfo,
    pub ffprobe: FfprobeInfo,
    pub configure_flags: Vec<String>,
    pub encoders: EncoderLists,
    pub decoders: Vec<String>,
    pub filters: Vec<String>,
    pub hwaccels: Vec<String>,
    pub pix_fmts: Vec<String>,
    pub bsfs: Vec<String>,
    pub has_lavfi: bool,
    pub hw_encoders: Vec<HwEncoder>,
    /// UTC, RFC 3339, e.g. "2026-12-02T21:40:00Z".
    pub detected_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FfmpegInfo {
    pub path: PathBuf,
    pub version: String,
    pub mtime: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FfprobeInfo {
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncoderLists {
    pub video: Vec<String>,
    pub audio: Vec<String>,
    pub subtitle: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HwStatus {
    /// Listed by the build, trial encode not run yet.
    #[default]
    Untested,
    Ok,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HwEncoder {
    pub name: String,
    pub family: String,
    pub codec: String,
    pub status: HwStatus,
    /// `None` until tested (or when the 8-bit test failed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_10bit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// VAAPI render node that worked, e.g. "/dev/dri/renderD128".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

impl Capabilities {
    pub fn has_video_encoder(&self, name: &str) -> bool {
        self.encoders.video.iter().any(|e| e == name)
    }

    pub fn has_audio_encoder(&self, name: &str) -> bool {
        self.encoders.audio.iter().any(|e| e == name)
    }

    pub fn has_filter(&self, name: &str) -> bool {
        self.filters.iter().any(|f| f == name)
    }

    pub fn has_bsf(&self, name: &str) -> bool {
        self.bsfs.iter().any(|f| f == name)
    }

    pub fn hw_encoder(&self, name: &str) -> Option<&HwEncoder> {
        self.hw_encoders.iter().find(|h| h.name == name)
    }

    /// True when this cache entry was made from exactly these binaries.
    pub fn matches(&self, bins: &Binaries) -> bool {
        self.ffmpeg.path == bins.ffmpeg
            && self.ffmpeg.version == bins.version
            && self.ffmpeg.mtime == bins.mtime
            && self.ffprobe.path == bins.ffprobe
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CapsError {
    #[error("cannot run ffmpeg: {0}")]
    Io(#[from] std::io::Error),
    #[error("`ffmpeg {0}` failed: {1}")]
    Failed(String, String),
}

// ---------------------------------------------------------------------------
// Detection entry points
// ---------------------------------------------------------------------------

/// Pass 1 + Pass 2. Each tested hardware encoder is also sent on `progress` as soon as
/// its test finishes, so a UI can enable it right away.
pub async fn detect(
    bins: &Binaries,
    progress: Option<mpsc::UnboundedSender<HwEncoder>>,
) -> Result<Capabilities, CapsError> {
    let mut caps = list(bins).await?;
    caps.hw_encoders = test_hw(bins, &caps, progress).await;
    Ok(caps)
}

/// Cached capabilities when still valid for these binaries, otherwise a fresh detection
/// (saved back to the cache). Returns `(caps, from_cache)`.
pub async fn detect_cached(bins: &Binaries, force: bool) -> Result<(Capabilities, bool), CapsError> {
    let path = cache_path();
    if !force
        && let Some(caps) = path.as_deref().and_then(|p| load_cache(p, bins)) {
            return Ok((caps, true));
        }
    let caps = detect(bins, None).await?;
    if let Some(p) = &path {
        // A cache that can't be written only costs a re-detect next time.
        let _ = save_cache(p, &caps);
    }
    Ok((caps, false))
}

/// Pass 1: what the build claims. Hardware encoders come back `Untested`.
pub async fn list(bins: &Binaries) -> Result<Capabilities, CapsError> {
    let ff = bins.ffmpeg.as_path();
    let (buildconf, encoders, decoders, filters, hwaccels, pix_fmts, bsfs, devices) = tokio::try_join!(
        listing(ff, "-buildconf"),
        listing(ff, "-encoders"),
        listing(ff, "-decoders"),
        listing(ff, "-filters"),
        listing(ff, "-hwaccels"),
        listing(ff, "-pix_fmts"),
        listing(ff, "-bsfs"),
        listing(ff, "-devices"),
    )?;

    let mut caps = Capabilities {
        ffmpeg: FfmpegInfo { path: bins.ffmpeg.clone(), version: bins.version.clone(), mtime: bins.mtime },
        ffprobe: FfprobeInfo { path: bins.ffprobe.clone() },
        configure_flags: parse_buildconf(&buildconf),
        decoders: parse_codec_list(&decoders).into_iter().map(|(_, n)| n).collect(),
        filters: parse_filters(&filters),
        hwaccels: parse_plain_list(&hwaccels),
        pix_fmts: parse_pix_fmts(&pix_fmts),
        bsfs: parse_plain_list(&bsfs),
        has_lavfi: parse_has_lavfi(&devices),
        detected_at: rfc3339_utc(SystemTime::now()),
        ..Default::default()
    };
    for (kind, name) in parse_codec_list(&encoders) {
        match kind {
            'V' => caps.encoders.video.push(name),
            'A' => caps.encoders.audio.push(name),
            'S' => caps.encoders.subtitle.push(name),
            _ => {}
        }
    }
    caps.hw_encoders = hw_candidates(&caps.encoders.video, families_for_this_os());
    Ok(caps)
}

async fn listing(ffmpeg: &Path, flag: &str) -> Result<String, CapsError> {
    let mut cmd = ff_command(ffmpeg);
    cmd.args(["-hide_banner", flag]).stdin(Stdio::null());
    let out = tokio::time::timeout(TEST_TIMEOUT, cmd.spawn()?.wait_with_output())
        .await
        .map_err(|_| CapsError::Failed(flag.into(), "timed out".into()))??;
    if !out.status.success() {
        return Err(CapsError::Failed(flag.into(), String::from_utf8_lossy(&out.stderr).trim().into()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

// ---------------------------------------------------------------------------
// Pass 2: trial encodes
// ---------------------------------------------------------------------------

/// Families whose drivers can exist on this OS. VAAPI is Linux-only; VideoToolbox
/// macOS-only; AMF is tested on Windows only.
pub fn families_for_this_os() -> &'static [&'static str] {
    if cfg!(windows) {
        &["nvenc", "qsv", "amf"]
    } else if cfg!(target_os = "macos") {
        &["videotoolbox"]
    } else {
        &["nvenc", "qsv", "vaapi"]
    }
}

/// Hardware encoders from the video encoder list worth testing: `<codec>_<family>` for
/// the codecs in the matrix and the given families.
pub fn hw_candidates(video_encoders: &[String], families: &[&str]) -> Vec<HwEncoder> {
    video_encoders
        .iter()
        .filter_map(|name| {
            let (codec, family) = name.split_once('_')?;
            (CODECS.contains(&codec) && families.contains(&family)).then(|| HwEncoder {
                name: name.clone(),
                family: family.into(),
                codec: codec.into(),
                ..Default::default()
            })
        })
        .collect()
}

/// Run every candidate's trial encode (max `MAX_PARALLEL_TESTS` at once).
pub async fn test_hw(
    bins: &Binaries,
    caps: &Capabilities,
    progress: Option<mpsc::UnboundedSender<HwEncoder>>,
) -> Vec<HwEncoder> {
    let source = match test_source(caps.has_lavfi) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            return caps
                .hw_encoders
                .iter()
                .map(|h| HwEncoder { status: HwStatus::Failed, error: Some(format!("no test source: {e}")), ..h.clone() })
                .collect();
        }
    };
    let devices = Arc::new(vaapi_render_nodes());
    let sem = Arc::new(Semaphore::new(MAX_PARALLEL_TESTS));
    let mut set = tokio::task::JoinSet::new();

    for (i, hw) in caps.hw_encoders.iter().cloned().enumerate() {
        let (ffmpeg, source, devices, sem, progress) =
            (bins.ffmpeg.clone(), source.clone(), devices.clone(), sem.clone(), progress.clone());
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.expect("semaphore is never closed");
            let tested = test_one(&ffmpeg, &source, &devices, hw).await;
            if let Some(tx) = progress {
                let _ = tx.send(tested.clone());
            }
            (i, tested)
        });
    }

    let mut results = set.join_all().await;
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, h)| h).collect()
}

async fn test_one(ffmpeg: &Path, source: &[String], devices: &[String], mut hw: HwEncoder) -> HwEncoder {
    // VAAPI: try each render node until one works; others need no device.
    let device_options: Vec<Option<&str>> = if hw.family == "vaapi" {
        devices.iter().map(|d| Some(d.as_str())).collect()
    } else {
        vec![None]
    };
    if device_options.is_empty() {
        hw.status = HwStatus::Failed;
        hw.error = Some("no /dev/dri render node found".into());
        return hw;
    }

    let mut last_error = String::new();
    for device in device_options {
        match trial(ffmpeg, source, &hw, false, device).await {
            Ok(ms) => {
                hw.status = HwStatus::Ok;
                hw.test_ms = Some(ms);
                hw.device = device.map(str::to_string);
                hw.error = None;
                // 10-bit: tested for HEVC/AV1/VP9; H.264 10-bit hardware encoding is rare.
                hw.supports_10bit = Some(hw.codec != "h264" && trial(ffmpeg, source, &hw, true, device).await.is_ok());
                return hw;
            }
            Err(e) => last_error = e,
        }
    }
    hw.status = HwStatus::Failed;
    hw.error = Some(last_error);
    hw
}

/// Trial encode arguments for one encoder (without the program name).
pub fn trial_args(source: &[String], hw: &HwEncoder, ten_bit: bool, device: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-v", "error", "-nostdin"].map(String::from).to_vec();
    let sw_fmt = if ten_bit { "p010" } else { "nv12" };
    match hw.family.as_str() {
        "qsv" => a.extend(["-init_hw_device", "qsv=hw", "-filter_hw_device", "hw"].map(String::from)),
        "vaapi" => a.extend(["-vaapi_device".into(), device.unwrap_or("/dev/dri/renderD128").into()]),
        _ => {}
    }
    a.extend(source.iter().cloned());
    a.extend(["-t", "1"].map(String::from));
    match hw.family.as_str() {
        "qsv" => a.extend(["-vf".into(), format!("format={sw_fmt},hwupload=extra_hw_frames=64")]),
        "vaapi" => a.extend(["-vf".into(), format!("format={sw_fmt},hwupload")]),
        _ if ten_bit => a.extend(["-pix_fmt", "p010le"].map(String::from)),
        _ => {}
    }
    a.extend(["-c:v".into(), hw.name.clone(), "-f".into(), "null".into(), "-".into()]);
    a
}

async fn trial(ffmpeg: &Path, source: &[String], hw: &HwEncoder, ten_bit: bool, device: Option<&str>) -> Result<u64, String> {
    let mut cmd = ff_command(ffmpeg);
    cmd.args(trial_args(source, hw, ten_bit, device)).stdin(Stdio::null());
    let start = Instant::now();
    let child = cmd.spawn().map_err(|e| e.to_string())?;
    let out = tokio::time::timeout(TEST_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| format!("timed out after {} s", TEST_TIMEOUT.as_secs()))?
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(start.elapsed().as_millis() as u64)
    } else {
        Err(first_error_line(&String::from_utf8_lossy(&out.stderr))
            .unwrap_or_else(|| format!("exit code {:?}", out.status.code())))
    }
}

/// Input arguments for trial encodes: lavfi when available, else the bundled clip.
fn test_source(has_lavfi: bool) -> std::io::Result<Vec<String>> {
    if has_lavfi {
        return Ok(["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30"].map(String::from).to_vec());
    }
    let path = std::env::temp_dir().join("ffui-testsrc-720p-1s.mp4");
    if std::fs::metadata(&path).map(|m| m.len()).ok() != Some(TEST_CLIP.len() as u64) {
        std::fs::write(&path, TEST_CLIP)?;
    }
    Ok(vec!["-i".into(), path.to_string_lossy().into_owned()])
}

fn vaapi_render_nodes() -> Vec<String> {
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    let mut nodes: Vec<String> = std::fs::read_dir("/dev/dri")
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("renderD")))
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    nodes.sort();
    nodes
}

/// First non-empty stderr line, without the "[h264_qsv @ 0000022055fd6440] " prefix.
pub fn first_error_line(stderr: &str) -> Option<String> {
    let line = stderr.lines().map(str::trim).find(|l| !l.is_empty())?;
    let msg = match (line.starts_with('['), line.find("] ")) {
        (true, Some(i)) => &line[i + 2..],
        _ => line,
    };
    Some(msg.trim().to_string())
}

// ---------------------------------------------------------------------------
// Pass 1 parsers (pure; tested against golden output in tests/fixtures)
// ---------------------------------------------------------------------------

/// `-encoders` / `-decoders`: rows after the ` ------` line, " V....D libx264  desc".
/// Returns (type char, name).
pub fn parse_codec_list(text: &str) -> Vec<(char, String)> {
    text.lines()
        .skip_while(|l| l.trim() != "------")
        .skip(1)
        .filter_map(|l| {
            let mut t = l.split_whitespace();
            let flags = t.next()?;
            let name = t.next()?;
            (flags.len() == 6).then(|| (flags.chars().next().unwrap_or('.'), name.to_string()))
        })
        .collect()
}

/// `-filters`: rows " TS nlmeans  V->V  desc"; the third column has "->".
pub fn parse_filters(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let t: Vec<&str> = l.split_whitespace().take(3).collect();
            (t.len() == 3 && t[2].contains("->")).then(|| t[1].to_string())
        })
        .collect()
}

/// `-hwaccels` / `-bsfs`: a "Title:" line, then one name per line.
pub fn parse_plain_list(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.ends_with(':'))
        .map(str::to_string)
        .collect()
}

/// `-pix_fmts`: rows after "-----", "IO... yuv420p  3  12  8-8-8".
pub fn parse_pix_fmts(text: &str) -> Vec<String> {
    text.lines()
        .skip_while(|l| l.trim() != "-----")
        .skip(1)
        .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
        .collect()
}

/// `-devices`: is there a demuxing (`D`) `lavfi` device?
pub fn parse_has_lavfi(text: &str) -> bool {
    text.lines().skip_while(|l| l.trim() != "---").skip(1).any(|l| {
        let t: Vec<&str> = l.split_whitespace().collect();
        t.len() >= 2 && t[0].contains('D') && t[1] == "lavfi"
    })
}

/// `-buildconf`: every `--flag` token.
pub fn parse_buildconf(text: &str) -> Vec<String> {
    text.split_whitespace().filter(|t| t.starts_with("--")).map(str::to_string).collect()
}

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

/// `<OS app-data dir>/ffui/capabilities.json`.
pub fn cache_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("ffui").join("capabilities.json"))
}

/// Cached capabilities if the file is younger than `MAX_CACHE_AGE` and matches `bins`.
pub fn load_cache(path: &Path, bins: &Binaries) -> Option<Capabilities> {
    let age = std::fs::metadata(path).ok()?.modified().ok()?.elapsed().ok()?;
    if age > MAX_CACHE_AGE {
        return None;
    }
    let caps: Capabilities = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    caps.matches(bins).then_some(caps)
}

pub fn save_cache(path: &Path, caps: &Capabilities) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(caps).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, path)
}

/// UTC timestamp as "YYYY-MM-DDTHH:MM:SSZ".
pub fn rfc3339_utc(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Civil-from-days (Howard Hinnant), proleptic Gregorian calendar.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600, rem % 3600 / 60, rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!("../tests/fixtures/ffmpeg-9.0-windows/", $name, ".txt"))
        };
    }

    #[test]
    fn parses_encoders() {
        let list = parse_codec_list(fixture!("encoders"));
        let has = |k: char, n: &str| list.iter().any(|(t, name)| *t == k && name == n);
        assert!(has('V', "libx264"));
        assert!(has('V', "h264_nvenc"));
        assert!(has('V', "libsvtav1"));
        assert!(has('A', "aac"));
        assert!(has('A', "libopus"));
        assert!(has('S', "mov_text"));
        assert!(!list.iter().any(|(_, n)| n == "=" || n == "Video"), "legend lines are skipped");
    }

    #[test]
    fn parses_decoders() {
        let list = parse_codec_list(fixture!("decoders"));
        assert!(list.iter().any(|(t, n)| *t == 'V' && n == "hevc"));
        assert!(list.len() > 300);
    }

    #[test]
    fn parses_filters() {
        let f = parse_filters(fixture!("filters"));
        for name in ["scale", "zscale", "nlmeans", "hqdn3d", "bwdif", "loudnorm", "blackdetect", "signalstats", "vidstabdetect", "testsrc2"] {
            assert!(f.iter().any(|x| x == name), "missing {name}");
        }
        assert!(!f.iter().any(|x| x == "="), "legend lines are skipped");
    }

    #[test]
    fn parses_hwaccels_bsfs_pixfmts_devices_buildconf() {
        let hw = parse_plain_list(fixture!("hwaccels"));
        assert_eq!(hw, ["cuda", "vaapi", "dxva2", "qsv", "d3d11va", "opencl", "vulkan", "d3d12va", "amf"]);

        let bsfs = parse_plain_list(fixture!("bsfs"));
        assert!(bsfs.iter().any(|b| b == "h264_metadata"));
        assert!(bsfs.iter().any(|b| b == "hevc_metadata"));

        let pix = parse_pix_fmts(fixture!("pix_fmts"));
        assert_eq!(pix[0], "yuv420p");
        assert!(pix.iter().any(|p| p == "p010le"));

        assert!(parse_has_lavfi(fixture!("devices")));
        assert!(!parse_has_lavfi("Devices:\n ---\n  E caca   output\n"));

        let flags = parse_buildconf(fixture!("buildconf"));
        assert!(flags.iter().any(|f| f == "--enable-libx264"));
        assert!(flags.iter().any(|f| f == "--enable-nvenc"));
    }

    #[test]
    fn hw_candidates_follow_codecs_and_families() {
        let video: Vec<String> = parse_codec_list(fixture!("encoders"))
            .into_iter()
            .filter(|(t, _)| *t == 'V')
            .map(|(_, n)| n)
            .collect();
        let names: Vec<String> =
            hw_candidates(&video, &["nvenc", "qsv", "amf"]).into_iter().map(|h| h.name).collect();
        assert!(names.contains(&"h264_nvenc".to_string()));
        assert!(names.contains(&"av1_qsv".to_string()));
        assert!(names.contains(&"vp9_qsv".to_string()));
        assert!(!names.iter().any(|n| n.starts_with("mjpeg") || n.starts_with("mpeg2")), "codec not in matrix");
        assert!(!names.iter().any(|n| n.ends_with("_vaapi") || n.ends_with("_mf")), "family not requested");

        let h = &hw_candidates(&["hevc_vaapi".into()], &["vaapi"])[0];
        assert_eq!((h.codec.as_str(), h.family.as_str(), h.status), ("hevc", "vaapi", HwStatus::Untested));
    }

    #[test]
    fn trial_args_per_family() {
        let src: Vec<String> = ["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30"].map(String::from).to_vec();
        let hw = |name: &str, family: &str| HwEncoder { name: name.into(), family: family.into(), ..Default::default() };

        let a = trial_args(&src, &hw("h264_nvenc", "nvenc"), false, None).join(" ");
        assert_eq!(a, "-hide_banner -v error -nostdin -f lavfi -i testsrc2=size=1280x720:rate=30 -t 1 -c:v h264_nvenc -f null -");

        let a = trial_args(&src, &hw("hevc_nvenc", "nvenc"), true, None).join(" ");
        assert!(a.contains("-pix_fmt p010le"));

        let a = trial_args(&src, &hw("h264_qsv", "qsv"), false, None).join(" ");
        assert!(a.starts_with("-hide_banner -v error -nostdin -init_hw_device qsv=hw -filter_hw_device hw -f lavfi"));
        assert!(a.contains("-vf format=nv12,hwupload=extra_hw_frames=64"));

        let a = trial_args(&src, &hw("hevc_vaapi", "vaapi"), true, Some("/dev/dri/renderD129")).join(" ");
        assert!(a.contains("-vaapi_device /dev/dri/renderD129"));
        assert!(a.contains("-vf format=p010,hwupload"));
    }

    #[test]
    fn error_line_prefix_is_stripped() {
        let e = "\n[h264_qsv @ 0000022055fd6440] Error creating a MFX session: -9.\n[h264_qsv @ 0] other\n";
        assert_eq!(first_error_line(e).as_deref(), Some("Error creating a MFX session: -9."));
        assert_eq!(first_error_line("plain message").as_deref(), Some("plain message"));
        assert_eq!(first_error_line("  \n"), None);
    }

    #[test]
    fn json_shape_matches_spec() {
        let caps = Capabilities {
            hw_encoders: vec![HwEncoder {
                name: "h264_nvenc".into(),
                family: "nvenc".into(),
                codec: "h264".into(),
                status: HwStatus::Ok,
                supports_10bit: Some(false),
                test_ms: Some(412),
                ..Default::default()
            }],
            ..Default::default()
        };
        let j = serde_json::to_value(&caps).unwrap();
        assert_eq!(j["hwEncoders"][0]["supports10bit"], false);
        assert_eq!(j["hwEncoders"][0]["testMs"], 412);
        assert_eq!(j["hwEncoders"][0]["status"], "ok");
        assert!(j["hwEncoders"][0].get("error").is_none());
        assert!(j.get("configureFlags").is_some());
        let back: Capabilities = serde_json::from_value(j).unwrap();
        assert_eq!(back, caps);
    }

    #[test]
    fn cache_round_trip_and_key() {
        let bins = Binaries {
            ffmpeg: "/usr/bin/ffmpeg".into(),
            ffprobe: "/usr/bin/ffprobe".into(),
            version: "7.1".into(),
            version_num: Some((7, 1)),
            mtime: 1_733_000_000,
        };
        let caps = Capabilities {
            ffmpeg: FfmpegInfo { path: bins.ffmpeg.clone(), version: "7.1".into(), mtime: bins.mtime },
            ffprobe: FfprobeInfo { path: bins.ffprobe.clone() },
            filters: vec!["scale".into()],
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("ffui-cache-test-{}", std::process::id()));
        let path = dir.join("capabilities.json");
        save_cache(&path, &caps).unwrap();
        assert_eq!(load_cache(&path, &bins), Some(caps));

        let upgraded = Binaries { version: "7.1.1".into(), ..bins.clone() };
        assert_eq!(load_cache(&path, &upgraded), None, "new version invalidates");
        let touched = Binaries { mtime: bins.mtime + 1, ..bins };
        assert_eq!(load_cache(&path, &touched), None, "new mtime invalidates");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn timestamps_are_rfc3339_utc() {
        assert_eq!(rfc3339_utc(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(1_764_711_600); // 2025-12-02T21:40:00Z
        assert_eq!(rfc3339_utc(t), "2025-12-02T21:40:00Z");
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_400); // 2000-02-29
        assert_eq!(rfc3339_utc(leap), "2000-02-29T00:00:00Z");
    }
}
