//! Profile schema (v1), factory defaults and the runtime profile library.
//!
//! Factory defaults are embedded; at runtime every `*.ffprofile.json` in the profiles
//! folder is read on top of them. A file with a factory default's id replaces it
//! (modified default); any other id is a user profile. Deleting the file restores the
//! factory version.
//!
//! Profiles describe intent; the resolver (later) turns intent + capabilities +
//! media info into concrete ffmpeg args. Unknown JSON fields are ignored so
//! profiles written for newer versions still load.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::steps::{self, Mode, Step};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub id: String,
    pub name: String,
    #[serde(default = "default_category")]
    pub category: String, // "compress" | "improve"
    #[serde(default = "default_schema")]
    pub schema_version: u32,
    pub video: VideoSettings,
    #[serde(default)]
    pub limits: Limits,
    pub audio: AudioSettings,
    #[serde(default = "default_subtitles")]
    pub subtitles: String, // "drop-image-based" | "copy" | "drop-all"
    #[serde(default)]
    pub container: Container,
    /// Improvement steps (see `steps`), each `auto` | `on` | `off`.
    #[serde(default)]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub skip_if: SkipIf,
    /// Compression profiles: throw the output away if it isn't smaller than the input.
    #[serde(default = "yes")]
    pub discard_if_not_smaller: bool,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

impl Profile {
    pub fn step(&self, id: &str) -> Option<&Step> {
        self.steps.iter().find(|s| s.id == id)
    }

    /// The step's mode; a step the profile doesn't list is off. `audio.loudnorm: true`
    /// counts as a `loudnorm` step that is on.
    pub fn mode(&self, id: &str) -> Mode {
        match self.step(id) {
            Some(s) => s.mode,
            None if id == "loudnorm" && self.audio.loudnorm => Mode::On,
            None => Mode::Off,
        }
    }

    /// Set a step's mode, adding the step (with default parameters) if it isn't listed.
    pub fn set_mode(&mut self, id: &str, mode: Mode) {
        match self.steps.iter_mut().find(|s| s.id == id) {
            Some(s) => s.mode = mode,
            None => self.steps.push(Step::new(id, mode)),
        }
        if id == "loudnorm" && mode == Mode::Off {
            self.audio.loudnorm = false;
        }
    }

    /// Typed parameters of a step (defaults when the step isn't listed).
    pub fn params<T: serde::de::DeserializeOwned + Default>(&self, id: &str) -> T {
        self.step(id).and_then(|s| s.params().ok()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoSettings {
    /// Preference order, e.g. ["hevc", "h264"].
    pub codecs: Vec<String>,
    #[serde(default)]
    pub backends: Vec<String>,
    /// 0–100, mapped per encoder (see `encoders::quality_value`).
    #[serde(default = "default_quality")]
    pub quality: u32,
    #[serde(default = "default_bit_depth")]
    pub bit_depth: u32,
    /// "fast" | "balanced" | "small"
    #[serde(default = "default_speed")]
    pub speed: String,
    /// Keyframe interval in seconds (`-g`); `None` keeps the encoder default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyframe_sec: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub max_short_side: Option<u32>,
    pub max_long_side: Option<u32>,
    pub max_fps: Option<f64>,
    /// Absolute video bitrate ceiling (kb/s).
    pub max_video_bitrate_k: Option<u64>,
    pub max_file_size_mb: Option<u64>,
    #[serde(default)]
    pub allow_upscale: bool,
    /// Cap video bitrate at this fraction of the source's video bitrate,
    /// so already-compressed files still shrink. e.g. 0.7 = at most 70%.
    pub max_bitrate_ratio: Option<f64>,
    /// Never cap the video bitrate below this (kb/s).
    pub min_video_bitrate_k: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioSettings {
    pub codec: String, // "aac" | "opus" | "copy"
    #[serde(default = "default_audio_k")]
    pub bitrate_k: u64,
    #[serde(default = "default_channels")]
    pub max_channels: u32,
    /// Keep at most this many audio tracks (null = all).
    pub max_tracks: Option<usize>,
    /// Copy the audio untouched when it already meets codec/bitrate/channels.
    #[serde(default = "yes")]
    pub copy_if_within: bool,
    #[serde(default)]
    pub loudnorm: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Container {
    pub format: String,
    pub faststart: bool,
}

impl Default for Container {
    fn default() -> Self {
        Self { format: "mp4".into(), faststart: true }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkipIf {
    #[serde(default)]
    pub within_all_limits: bool,
}

fn yes() -> bool { true }
fn default_category() -> String { "compress".into() }
fn default_schema() -> u32 { SCHEMA_VERSION }
fn default_subtitles() -> String { "drop-image-based".into() }
fn default_quality() -> u32 { 60 }
fn default_bit_depth() -> u32 { 8 }
fn default_speed() -> String { "balanced".into() }
fn default_audio_k() -> u64 { 128 }
fn default_channels() -> u32 { 2 }

// ---------------------------------------------------------------------------
// Built-ins (factory defaults, embedded) and the runtime profile library
// ---------------------------------------------------------------------------

/// Factory defaults, compiled in so a fresh install always has them.
const BUILT_IN_JSON: &[&str] = &[
    include_str!("../../profiles/share-720p-h264.ffprofile.json"),
    include_str!("../../profiles/small-720p-hevc.ffprofile.json"),
    include_str!("../../profiles/smallest-720p-av1.ffprofile.json"),
    include_str!("../../profiles/screen-recording.ffprofile.json"),
    include_str!("../../profiles/clean-up-old-footage.ffprofile.json"),
    include_str!("../../profiles/fix-stretched-video.ffprofile.json"),
    include_str!("../../profiles/enhance-look.ffprofile.json"),
    include_str!("../../profiles/strong-denoise.ffprofile.json"),
    include_str!("../../profiles/stabilize.ffprofile.json"),
    include_str!("../../profiles/fix-audio-levels.ffprofile.json"),
    include_str!("../../profiles/hdr-to-sdr.ffprofile.json"),
    include_str!("../../profiles/upscale-2x.ffprofile.json"),
];

/// File extension of profile files.
pub const PROFILE_EXT: &str = ".ffprofile.json";

/// Environment variable that overrides the profiles folder.
pub const PROFILES_DIR_ENV: &str = "FFUI_PROFILES_DIR";

#[derive(Debug, thiserror::Error)]
pub enum ProfileError {
    #[error("unknown profile '{0}'")]
    NotFound(String),
    #[error("cannot read {0}: {1}")]
    Io(String, std::io::Error),
    #[error("invalid profile JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid profile: {0}")]
    Invalid(String),
    #[error("profile '{0}' already exists")]
    Exists(String),
    #[error("'{0}' is a factory default and has no changes to remove")]
    NotModified(String),
}

/// Factory defaults only (ignores the profiles folder).
pub fn built_ins() -> Vec<Profile> {
    BUILT_IN_JSON
        .iter()
        .map(|s| serde_json::from_str(s).expect("built-in profile JSON must be valid"))
        .collect()
}

pub fn from_json(text: &str) -> Result<Profile, ProfileError> {
    let p: Profile = serde_json::from_str(text)?;
    validate(&p)?;
    Ok(p)
}

/// Read and validate one `.ffprofile.json` file.
pub fn from_file(path: &Path) -> Result<Profile, ProfileError> {
    let text = std::fs::read_to_string(path).map_err(|e| ProfileError::Io(path.display().to_string(), e))?;
    from_json(&text)
}

/// The profiles folder: `$FFUI_PROFILES_DIR`, else `<OS app-data dir>/ffui/profiles`.
pub fn default_dir() -> Option<PathBuf> {
    std::env::var_os(PROFILES_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::data_dir().map(|d| d.join("ffui").join("profiles")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Source {
    /// Factory default, unchanged.
    BuiltIn,
    /// Factory default overridden by a file in the profiles folder.
    Modified,
    /// Created by the user.
    User,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub profile: Profile,
    pub source: Source,
    /// File the profile was read from (`None` for unchanged factory defaults).
    pub path: Option<PathBuf>,
}

/// Every profile available at runtime: factory defaults overlaid with the profiles
/// folder. Read fresh on each `load`, so edits to the files apply on the next run.
#[derive(Debug, Clone)]
pub struct Library {
    pub dir: PathBuf,
    entries: Vec<Entry>,
    /// Files that could not be used, with the reason. They are skipped, not fatal.
    pub problems: Vec<(PathBuf, String)>,
}

impl Library {
    /// Load factory defaults plus every `*.ffprofile.json` in `dir` (missing dir = none).
    pub fn load(dir: &Path) -> Library {
        let mut lib = Library {
            dir: dir.to_path_buf(),
            entries: built_ins()
                .into_iter()
                .map(|profile| Entry { profile, source: Source::BuiltIn, path: None })
                .collect(),
            problems: Vec::new(),
        };
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| is_profile_file(p)).collect())
            .unwrap_or_default();
        files.sort();

        for path in files {
            let profile = match from_file(&path) {
                Ok(p) => p,
                Err(e) => {
                    lib.problems.push((path, e.to_string()));
                    continue;
                }
            };
            match lib.entries.iter_mut().find(|e| e.profile.id == profile.id) {
                Some(e) if e.source == Source::BuiltIn => {
                    *e = Entry { profile, source: Source::Modified, path: Some(path) };
                }
                Some(e) => {
                    let first = e.path.as_deref().map_or(String::new(), |p| p.display().to_string());
                    lib.problems.push((path, format!("duplicate id '{}' (already defined in {first})", profile.id)));
                }
                None => lib.entries.push(Entry { profile, source: Source::User, path: Some(path) }),
            }
        }
        lib
    }

    /// Load from `default_dir()` (an empty library folder if there is no app-data dir).
    pub fn load_default() -> Library {
        Library::load(&default_dir().unwrap_or_else(|| PathBuf::from("profiles")))
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn entry(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.profile.id == id)
    }

    pub fn get(&self, id: &str) -> Result<Profile, ProfileError> {
        self.entry(id).map(|e| e.profile.clone()).ok_or_else(|| ProfileError::NotFound(id.to_string()))
    }

    /// A profile id from this library, or a path to a `.ffprofile.json` file.
    pub fn resolve(&self, id_or_path: &str) -> Result<Profile, ProfileError> {
        let path = Path::new(id_or_path);
        if id_or_path.ends_with(".json") || path.is_file() {
            return from_file(path);
        }
        self.get(id_or_path)
    }

    /// Validate and write `profile` to the profiles folder (its existing file if it has
    /// one, else `<id>.ffprofile.json`). Saving a factory default's id modifies it.
    pub fn save(&mut self, profile: &Profile) -> Result<PathBuf, ProfileError> {
        validate(profile)?;
        let path = self
            .entry(&profile.id)
            .and_then(|e| e.path.clone())
            .unwrap_or_else(|| self.dir.join(format!("{}{PROFILE_EXT}", profile.id)));
        let io = |e: std::io::Error| ProfileError::Io(path.display().to_string(), e);
        std::fs::create_dir_all(&self.dir).map_err(io)?;
        let mut json = serde_json::to_string_pretty(profile)?;
        json.push('\n');
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(io)?;
        std::fs::rename(&tmp, &path).map_err(io)?;

        let is_factory = built_ins().iter().any(|b| b.id == profile.id);
        let entry = Entry {
            profile: profile.clone(),
            source: if is_factory { Source::Modified } else { Source::User },
            path: Some(path.clone()),
        };
        match self.entries.iter_mut().find(|e| e.profile.id == profile.id) {
            Some(e) => *e = entry,
            None => self.entries.push(entry),
        }
        Ok(path)
    }

    /// Copy `from_id` to a new profile `new_id` (name gets "(2)", "(3)"… on a clash).
    pub fn duplicate(&mut self, from_id: &str, new_id: &str, name: Option<&str>) -> Result<PathBuf, ProfileError> {
        if self.entry(new_id).is_some() {
            return Err(ProfileError::Exists(new_id.to_string()));
        }
        let mut p = self.get(from_id)?;
        p.id = new_id.to_string();
        p.name = self.unique_name(name.unwrap_or(&p.name));
        self.save(&p)
    }

    /// Make sure `id` has a file in the profiles folder (copying a factory default if
    /// needed) and return its path, ready to be edited.
    pub fn customize(&mut self, id: &str) -> Result<PathBuf, ProfileError> {
        let e = self.entry(id).ok_or_else(|| ProfileError::NotFound(id.to_string()))?;
        match &e.path {
            Some(p) => Ok(p.clone()),
            None => {
                let p = e.profile.clone();
                self.save(&p)
            }
        }
    }

    /// Delete a user profile, or remove a factory default's changes (restoring it).
    /// Returns the removed file.
    pub fn remove(&mut self, id: &str) -> Result<PathBuf, ProfileError> {
        let i = self.entries.iter().position(|e| e.profile.id == id).ok_or_else(|| ProfileError::NotFound(id.into()))?;
        let Some(path) = self.entries[i].path.clone() else {
            return Err(ProfileError::NotModified(id.to_string()));
        };
        std::fs::remove_file(&path).map_err(|e| ProfileError::Io(path.display().to_string(), e))?;
        match self.entries[i].source {
            Source::Modified => {
                let factory = built_ins().into_iter().find(|b| b.id == id).expect("modified implies factory");
                self.entries[i] = Entry { profile: factory, source: Source::BuiltIn, path: None };
            }
            _ => {
                self.entries.remove(i);
            }
        }
        Ok(path)
    }

    fn unique_name(&self, base: &str) -> String {
        let taken = |n: &str| self.entries.iter().any(|e| e.profile.name == n);
        if !taken(base) {
            return base.to_string();
        }
        (2..).map(|i| format!("{base} ({i})")).find(|n| !taken(n)).expect("infinite range")
    }
}

fn is_profile_file(p: &Path) -> bool {
    p.is_file() && p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(PROFILE_EXT))
}

/// A factory default id, or a path to a `.ffprofile.json` (ignores the profiles folder;
/// use `Library::resolve` to include user and modified profiles).
pub fn load(name_or_path: &str) -> Result<Profile, ProfileError> {
    let path = Path::new(name_or_path);
    if name_or_path.ends_with(".json") || path.is_file() {
        return from_file(path);
    }
    built_ins()
        .into_iter()
        .find(|p| p.id == name_or_path)
        .ok_or_else(|| ProfileError::NotFound(name_or_path.to_string()))
}

pub fn validate(p: &Profile) -> Result<(), ProfileError> {
    let bad = |m: &str| Err(ProfileError::Invalid(m.to_string()));
    if p.id.is_empty() || !p.id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
        return bad("id must be non-empty and use only letters, digits, '.', '_' or '-'");
    }
    if p.name.trim().is_empty() {
        return bad("name is empty");
    }
    if p.schema_version > SCHEMA_VERSION {
        return bad("profile was made by a newer version of the app");
    }
    if p.video.codecs.is_empty() {
        return bad("video.codecs is empty");
    }
    if p.video.quality > 100 {
        return bad("video.quality must be 0–100");
    }
    if let Some(r) = p.limits.max_bitrate_ratio
        && !(0.05..=1.0).contains(&r)
    {
        return bad("limits.maxBitrateRatio must be between 0.05 and 1.0");
    }
    if p.video.keyframe_sec.is_some_and(|k| !(0.1..=60.0).contains(&k)) {
        return bad("video.keyframeSec must be between 0.1 and 60");
    }
    if !["fast", "balanced", "small"].contains(&p.video.speed.as_str()) {
        return bad("video.speed must be fast, balanced or small");
    }
    if p.limits.max_file_size_mb == Some(0) {
        return bad("limits.maxFileSizeMB must be at least 1");
    }
    if !["compress", "improve"].contains(&p.category.as_str()) {
        return bad("category must be compress or improve");
    }
    steps::validate(&p.steps).map_err(ProfileError::Invalid)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_ins_parse_and_validate() {
        for p in built_ins() {
            validate(&p).unwrap();
        }
    }

    #[test]
    fn built_in_ids_are_unique_and_default_exists() {
        let ids: Vec<String> = built_ins().into_iter().map(|p| p.id).collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(ids.len(), unique.len(), "duplicate built-in ids: {ids:?}");

        let share = load("share-720p-h264").unwrap();
        assert_eq!(share.video.codecs, ["h264"]);
        assert_eq!(share.limits.max_bitrate_ratio, Some(0.7));
        assert_eq!(share.limits.min_video_bitrate_k, Some(700));
        assert_eq!(share.audio.bitrate_k, 128);
    }

    /// Fresh temp folder per test.
    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ffui-profiles-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn missing_folder_gives_factory_defaults() {
        let lib = Library::load(Path::new("/definitely/not/here"));
        assert_eq!(lib.entries().len(), built_ins().len());
        assert!(lib.entries().iter().all(|e| e.source == Source::BuiltIn));
        assert!(lib.problems.is_empty());
    }

    #[test]
    fn folder_files_override_defaults_and_add_profiles() {
        let dir = temp_dir("overlay");
        let mut share = load("share-720p-h264").unwrap();
        share.video.quality = 70;
        std::fs::write(dir.join("share.ffprofile.json"), serde_json::to_string(&share).unwrap()).unwrap();
        let mut mine = share.clone();
        mine.id = "user.mine".into();
        mine.name = "Mine".into();
        std::fs::write(dir.join("mine.ffprofile.json"), serde_json::to_string(&mine).unwrap()).unwrap();
        std::fs::write(dir.join("broken.ffprofile.json"), "{ not json").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();

        let lib = Library::load(&dir);
        let e = lib.entry("share-720p-h264").unwrap();
        assert_eq!(e.source, Source::Modified);
        assert_eq!(e.profile.video.quality, 70, "file wins over the factory default");
        assert_eq!(lib.entry("user.mine").unwrap().source, Source::User);
        assert_eq!(lib.entry("small-720p-hevc").unwrap().source, Source::BuiltIn);
        assert_eq!(lib.problems.len(), 1, "broken file reported, not fatal");
        assert!(lib.problems[0].0.ends_with("broken.ffprofile.json"));
        assert_eq!(lib.resolve("user.mine").unwrap().name, "Mine");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn create_customize_save_and_remove() {
        let dir = temp_dir("crud");
        let mut lib = Library::load(&dir);

        // New profile from a default; name clash gets a suffix.
        let path = lib.duplicate("share-720p-h264", "user.share-1080", None).unwrap();
        assert!(path.ends_with("user.share-1080.ffprofile.json"));
        assert_eq!(lib.get("user.share-1080").unwrap().name, "Share — 720p H.264 (2)");
        assert!(matches!(lib.duplicate("share-720p-h264", "user.share-1080", None), Err(ProfileError::Exists(_))));

        // Edit and save; a fresh load sees the change.
        let mut p = lib.get("user.share-1080").unwrap();
        p.limits.max_short_side = Some(1080);
        lib.save(&p).unwrap();
        assert_eq!(Library::load(&dir).get("user.share-1080").unwrap().limits.max_short_side, Some(1080));

        // Modify a factory default, then restore it.
        let file = lib.customize("small-720p-hevc").unwrap();
        assert!(file.is_file());
        let mut hevc = from_file(&file).unwrap();
        hevc.video.quality = 75;
        lib.save(&hevc).unwrap();
        assert_eq!(Library::load(&dir).get("small-720p-hevc").unwrap().video.quality, 75);
        lib.remove("small-720p-hevc").unwrap();
        let fresh = Library::load(&dir);
        assert_eq!(fresh.entry("small-720p-hevc").unwrap().source, Source::BuiltIn);
        assert_eq!(fresh.get("small-720p-hevc").unwrap().video.quality, 60);
        assert!(matches!(lib.remove("small-720p-hevc"), Err(ProfileError::NotModified(_))));

        // Delete a user profile.
        lib.remove("user.share-1080").unwrap();
        assert!(Library::load(&dir).entry("user.share-1080").is_none());

        // Invalid profiles are never written.
        let mut bad = load("share-720p-h264").unwrap();
        bad.id = "has space".into();
        assert!(matches!(lib.save(&bad), Err(ProfileError::Invalid(_))));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
