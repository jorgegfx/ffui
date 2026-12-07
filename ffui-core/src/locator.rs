//! Find and validate the system ffmpeg / ffprobe binaries.
//!
//! Order: explicit path (from settings or `--ffmpeg`), then `PATH`, then known install
//! folders for the OS. ffprobe is looked for next to ffmpeg first. FFmpeg is never bundled.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, UNIX_EPOCH};

use crate::process::ff_command;

/// Oldest FFmpeg the app supports without a warning (some filter/option names differ below).
pub const MIN_VERSION: (u32, u32) = (6, 0);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Binaries {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    /// Full version string, e.g. "7.1" or "9.0-full_build-www.gyan.dev" or "N-118000-g…".
    pub version: String,
    /// Major.minor when the version starts with a number; `None` for git builds.
    pub version_num: Option<(u32, u32)>,
    /// ffmpeg file mtime (unix seconds), part of the capabilities cache key.
    pub mtime: u64,
}

impl Binaries {
    /// Warning text when the build is older than `MIN_VERSION`.
    pub fn version_warning(&self) -> Option<String> {
        match self.version_num {
            Some(v) if v < MIN_VERSION => Some(format!(
                "FFmpeg {} is older than {}.{}; some profiles may fail",
                self.version, MIN_VERSION.0, MIN_VERSION.1
            )),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LocateError {
    #[error("{0} not found. Install FFmpeg with: {hint}", hint = install_hint())]
    NotFound(&'static str),
    #[error("{0} is not a working FFmpeg binary: {1}")]
    Broken(PathBuf, String),
}

/// One-line install command for the current OS (shown in onboarding).
pub fn install_hint() -> &'static str {
    if cfg!(windows) {
        "winget install Gyan.FFmpeg"
    } else if cfg!(target_os = "macos") {
        "brew install ffmpeg"
    } else {
        "sudo apt install ffmpeg"
    }
}

/// Locate and validate both binaries. `ffmpeg_override` may be the ffmpeg file or its folder.
pub async fn locate(ffmpeg_override: Option<&Path>) -> Result<Binaries, LocateError> {
    let ffmpeg = match ffmpeg_override {
        Some(p) if p.is_dir() => find_in(p, "ffmpeg").ok_or(LocateError::NotFound("ffmpeg"))?,
        Some(p) if p.is_file() => p.to_path_buf(),
        Some(p) => return Err(LocateError::Broken(p.to_path_buf(), "file does not exist".into())),
        None => find("ffmpeg", None).ok_or(LocateError::NotFound("ffmpeg"))?,
    };
    let ffprobe = find("ffprobe", ffmpeg.parent()).ok_or(LocateError::NotFound("ffprobe"))?;

    let first_line = version_line(&ffmpeg).await?;
    version_line(&ffprobe).await?; // validate it runs
    let (version, version_num) = parse_version(&first_line)
        .ok_or_else(|| LocateError::Broken(ffmpeg.clone(), format!("unexpected -version output: {first_line}")))?;
    let mtime = std::fs::metadata(&ffmpeg)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());

    Ok(Binaries { ffmpeg, ffprobe, version, version_num, mtime })
}

/// `name` next to `prefer_dir` first, then on PATH, then in known install folders.
fn find(name: &str, prefer_dir: Option<&Path>) -> Option<PathBuf> {
    prefer_dir
        .and_then(|d| find_in(d, name))
        .or_else(|| which::which(name).ok())
        .or_else(|| known_dirs().iter().find_map(|d| find_in(d, name)))
}

fn find_in(dir: &Path, name: &str) -> Option<PathBuf> {
    let p = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    p.is_file().then_some(p)
}

fn known_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        if let Some(local) = dirs::data_local_dir() {
            dirs.push(local.join(r"Microsoft\WinGet\Links"));
        }
        if let Some(home) = dirs::home_dir() {
            dirs.push(home.join(r"scoop\shims"));
        }
        dirs.extend(
            [r"C:\ProgramData\chocolatey\bin", r"C:\Program Files\ffmpeg\bin", r"C:\ffmpeg\bin"].map(PathBuf::from),
        );
    } else if cfg!(target_os = "macos") {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"].map(PathBuf::from));
    } else {
        dirs.extend(["/usr/bin", "/usr/local/bin", "/snap/bin"].map(PathBuf::from));
    }
    dirs
}

async fn version_line(exe: &Path) -> Result<String, LocateError> {
    let mut cmd = ff_command(exe);
    cmd.args(["-hide_banner", "-version"]).stdin(Stdio::null());
    let broken = |m: String| LocateError::Broken(exe.to_path_buf(), m);
    let child = cmd.spawn().map_err(|e| broken(e.to_string()))?;
    let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .map_err(|_| broken("timed out".into()))?
        .map_err(|e| broken(e.to_string()))?;
    if !out.status.success() {
        return Err(broken(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or_default().to_string())
}

/// "ffmpeg version 7.1.1-full_build Copyright …" → ("7.1.1-full_build", Some((7, 1))).
/// Git builds ("N-118000-g…") have no number. Also accepts an "n7.1" tag prefix.
pub fn parse_version(first_line: &str) -> Option<(String, Option<(u32, u32)>)> {
    let mut words = first_line.split_whitespace();
    words.find(|w| *w == "version")?;
    let version = words.next()?.to_string();
    let digits = version.strip_prefix('n').unwrap_or(&version);
    let mut nums = digits.split(|c: char| !c.is_ascii_digit());
    let major = nums.next().and_then(|n| n.parse().ok());
    let minor = nums.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    Some((version.clone(), major.map(|m| (m, minor))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parsing() {
        let v = |l: &str| parse_version(l).unwrap();
        assert_eq!(
            v("ffmpeg version 9.0-full_build-www.gyan.dev Copyright (c) 2000-2026 the FFmpeg developers"),
            ("9.0-full_build-www.gyan.dev".into(), Some((9, 0)))
        );
        assert_eq!(v("ffmpeg version 7.1.1 Copyright"), ("7.1.1".into(), Some((7, 1))));
        assert_eq!(v("ffmpeg version 6 Copyright").1, Some((6, 0)));
        assert_eq!(v("ffmpeg version n6.1.2 Copyright").1, Some((6, 1)));
        assert_eq!(v("ffmpeg version N-118000-gabc123 Copyright").1, None);
        assert!(parse_version("garbage").is_none());
    }

    #[test]
    fn fixture_version_line_parses() {
        let text = include_str!("../tests/fixtures/ffmpeg-9.0-windows/version.txt");
        let (_, num) = parse_version(text.lines().next().unwrap()).unwrap();
        assert_eq!(num, Some((9, 0)));
    }

    #[test]
    fn old_versions_warn() {
        let mut b = Binaries {
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            version: "5.1".into(),
            version_num: Some((5, 1)),
            mtime: 0,
        };
        assert!(b.version_warning().is_some());
        b.version_num = Some((6, 0));
        assert!(b.version_warning().is_none());
        b.version_num = None;
        assert!(b.version_warning().is_none(), "git builds are assumed recent");
    }
}
