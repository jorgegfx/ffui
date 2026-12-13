//! `settings.json`: app settings edited on the Settings screen.
//!
//! Missing fields take their defaults, so older files keep working; an unreadable
//! file gives the defaults (and says why) instead of blocking the app.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

use crate::queue::Limits;
use crate::runner;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Theme {
    /// Follow the OS light/dark setting.
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// Output folder; `None` writes next to each input.
    pub output_dir: Option<PathBuf>,
    /// See `runner::render_name`.
    pub naming_template: String,
    /// Encodes running at once.
    pub concurrency: Limits,
    pub theme: Theme,
    /// Profile for newly added files.
    pub default_profile: String,
    /// `ffmpeg` binary (or its folder) chosen by the user; `None` = find it.
    pub ffmpeg_path: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            output_dir: None,
            naming_template: runner::DEFAULT_TEMPLATE.into(),
            concurrency: Limits::default(),
            theme: Theme::System,
            default_profile: "share-720p-h264".into(),
            ffmpeg_path: None,
        }
    }
}

impl Settings {
    /// Problems that would make these settings unusable, one per field.
    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if let Some(why) = runner::template_problem(&self.naming_template) {
            p.push(format!("Naming template {why}"));
        }
        if self.concurrency.software == 0 || self.concurrency.hardware == 0 {
            p.push("Concurrency must be at least 1".into());
        }
        if self.output_dir.as_ref().is_some_and(|d| !d.is_dir()) {
            p.push("Output folder doesn't exist".into());
        }
        p
    }
}

/// `<OS app-data dir>/ffui/settings.json`.
pub fn default_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("ffui").join("settings.json"))
}

/// Settings from `path`, or the defaults (with the reason when the file existed but
/// couldn't be read).
pub fn load(path: &Path) -> (Settings, Option<String>) {
    match std::fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => (Settings::default(), None),
        Err(e) => (Settings::default(), Some(format!("Couldn't read {}: {e}", path.display()))),
        Ok(b) => match serde_json::from_slice(&b) {
            Ok(s) => (s, None),
            Err(e) => (Settings::default(), Some(format!("Settings file {} is damaged ({e}); using defaults", path.display()))),
        },
    }
}

/// Write atomically (temp file + rename).
pub fn save(path: &Path, s: &Settings) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(s).map_err(io::Error::other)?)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ffui-settings-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn round_trip_and_partial_files() {
        let dir = scratch("rt");
        let path = dir.join("settings.json");
        assert_eq!(load(&path), (Settings::default(), None));

        let s = Settings {
            output_dir: Some(dir.clone()),
            theme: Theme::Dark,
            concurrency: Limits { software: 2, hardware: 3 },
            ..Default::default()
        };
        save(&path, &s).unwrap();
        assert_eq!(load(&path).0, s);

        std::fs::write(&path, br#"{"theme":"light"}"#).unwrap();
        let (s, problem) = load(&path);
        assert!(problem.is_none());
        assert_eq!(s.theme, Theme::Light);
        assert_eq!(s.naming_template, runner::DEFAULT_TEMPLATE, "missing fields default");

        std::fs::write(&path, b"nope").unwrap();
        let (s, problem) = load(&path);
        assert_eq!(s, Settings::default());
        assert!(problem.unwrap().contains("damaged"));
    }

    #[test]
    fn problems() {
        assert!(Settings::default().problems().is_empty());
        let s = Settings {
            naming_template: "x.mp4".into(),
            concurrency: Limits { software: 0, hardware: 1 },
            output_dir: Some(PathBuf::from("/definitely/not/here")),
            ..Default::default()
        };
        assert_eq!(s.problems().len(), 3);
    }
}
