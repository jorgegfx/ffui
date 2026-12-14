//! Queue files (`*.ffqueue.json`): a list of videos to encode, each with its profile,
//! output and per-file overrides. Loaded into the app's queue or run by `ffui queue run`.
//!
//! [`check`] reads the whole file and returns the jobs that are ready plus one reason
//! per rejected entry, so a bad entry never blocks the others. Relative paths are
//! resolved against the queue file's folder.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::profiles::{self, Library};
use crate::queue::{self, NewJob, OutputTarget, Overrides};
use crate::steps::{self, Mode};

pub const SCHEMA_VERSION: u32 = 1;
/// File name suffix the app recognizes when a file is dropped on the window.
pub const SUFFIX: &str = ".ffqueue.json";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueFile {
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Defaults::is_empty")]
    pub defaults: Defaults,
    pub jobs: Vec<Entry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Defaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<PathBuf>,
}

impl Defaults {
    fn is_empty(&self) -> bool {
        self.profile.is_none() && self.output_dir.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Entry {
    pub input: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "EntryOverrides::is_empty")]
    pub overrides: EntryOverrides,
}

/// `Overrides` as written in a queue file (strict: an unknown key is an error).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EntryOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_short_side: Option<u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, Mode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_dar: Option<String>,
}

impl EntryOverrides {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

impl From<EntryOverrides> for Overrides {
    fn from(o: EntryOverrides) -> Self {
        Overrides { quality: o.quality, max_short_side: o.max_short_side, steps: o.steps, target_dar: o.target_dar }
    }
}

impl From<&Overrides> for EntryOverrides {
    fn from(o: &Overrides) -> Self {
        EntryOverrides {
            quality: o.quality,
            max_short_side: o.max_short_side,
            steps: o.steps.clone(),
            target_dar: o.target_dar.clone(),
        }
    }
}

/// An entry that can't be queued, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Rejected {
    /// 1-based position in `jobs`.
    pub entry: usize,
    pub input: String,
    pub reason: String,
}

/// What [`check`] found: jobs ready to add (a folder entry gives one job per video)
/// and the rejected entries.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub jobs: Vec<NewJob>,
    pub rejected: Vec<Rejected>,
}

impl Report {
    /// "3 jobs ready, 1 entry rejected:" then one line per rejected entry.
    pub fn summary(&self) -> String {
        let plural = |n: usize, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
        let mut s = format!("{} ready", plural(self.jobs.len(), "job"));
        if !self.rejected.is_empty() {
            s.push_str(&format!(", {} rejected:", plural(self.rejected.len(), "entry").replace("entrys", "entries")));
            for r in &self.rejected {
                s.push_str(&format!("\n  #{} {}: {}", r.entry, r.input, r.reason));
            }
        }
        s
    }
}

/// Parse a queue file's text (no path checks).
pub fn parse(text: &str) -> Result<QueueFile, String> {
    let f: QueueFile = serde_json::from_str(text).map_err(|e| format!("not a valid queue file: {e}"))?;
    if f.schema_version > SCHEMA_VERSION {
        return Err(format!(
            "queue file version {} is newer than this app understands ({SCHEMA_VERSION}); update ffui",
            f.schema_version
        ));
    }
    if f.schema_version == 0 {
        return Err("schemaVersion must be 1".into());
    }
    Ok(f)
}

/// Read `path` and check every entry. Fails only when the file itself can't be used.
pub fn check(path: &Path, library: &Library, default_profile: &str) -> Result<Report, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let base = std::path::absolute(&base).unwrap_or(base);
    Ok(check_text(&parse(&text)?, &base, library, default_profile))
}

/// Check a parsed queue file whose relative paths are relative to `base`.
pub fn check_text(f: &QueueFile, base: &Path, library: &Library, default_profile: &str) -> Report {
    // Rebuilt from components: "out/a.mp4" joined on Windows gets native separators.
    let abs = |p: &Path| -> PathBuf { (if p.is_absolute() { p.to_path_buf() } else { base.join(p) }).components().collect() };
    let mut report = Report::default();
    for (n, e) in f.jobs.iter().enumerate() {
        let reject = |reason: String| Rejected { entry: n + 1, input: e.input.display().to_string(), reason };
        match check_entry(e, &f.defaults, &abs, library, default_profile) {
            Ok(jobs) => report.jobs.extend(jobs),
            Err(reason) => report.rejected.push(reject(reason)),
        }
    }
    report
}

fn check_entry(
    e: &Entry,
    d: &Defaults,
    abs: &dyn Fn(&Path) -> PathBuf,
    library: &Library,
    default_profile: &str,
) -> Result<Vec<NewJob>, String> {
    let input = abs(&e.input);
    if !input.exists() {
        return Err(format!("input not found: {}", input.display()));
    }
    let profile_id = e.profile.clone().or_else(|| d.profile.clone()).unwrap_or_else(|| default_profile.to_string());
    let profile = library.get(&profile_id).map_err(|_| format!("unknown profile '{profile_id}'"))?;

    if e.output.is_some() && e.output_dir.is_some() {
        return Err("set either output or outputDir, not both".into());
    }
    let target = match (&e.output, &e.output_dir) {
        (Some(_), _) if input.is_dir() => return Err("a folder input needs outputDir, not output".into()),
        (Some(o), _) => {
            let ext = o.extension().map(|x| x.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            if ext != profile.container.format {
                return Err(format!(
                    "output extension .{ext} doesn't match the profile's container ({})",
                    profile.container.format
                ));
            }
            Some(OutputTarget::File(abs(o)))
        }
        (None, Some(dir)) => Some(OutputTarget::Dir(abs(dir))),
        (None, None) => d.output_dir.as_deref().map(|dir| OutputTarget::Dir(abs(dir))),
    };

    // Overrides: every step id must exist and the result must still be a valid profile.
    if let Some(bad) = e.overrides.steps.keys().find(|k| !steps::IDS.contains(&k.as_str())) {
        return Err(format!("unknown step '{bad}' in overrides"));
    }
    if let Some(q) = e.overrides.quality.filter(|q| *q > 100) {
        return Err(format!("quality {q} is out of range (0–100)"));
    }
    if let Some(dar) = &e.overrides.target_dar
        && steps::parse_ratio(dar).is_none()
    {
        return Err(format!("targetDar '{dar}' is not a ratio like 16:9"));
    }
    let overrides: Overrides = e.overrides.clone().into();
    profiles::validate(&overrides.apply(&profile)).map_err(|err| format!("invalid overrides: {err}"))?;

    let files = queue::expand(&input);
    if files.is_empty() {
        return Err("no videos in this folder".into());
    }
    Ok(files
        .into_iter()
        .map(|f| NewJob { input: f, profile: Some(profile_id.clone()), target: target.clone(), overrides: overrides.clone() })
        .collect())
}

/// One queue item to export.
pub struct ExportItem<'a> {
    pub input: &'a Path,
    pub profile: &'a str,
    pub target: Option<&'a OutputTarget>,
    pub overrides: &'a Overrides,
}

/// A queue file holding `items`; paths inside `base` (the queue file's folder) are
/// written relative to it, so the folder can be moved with its queue file.
pub fn export<'a>(items: impl IntoIterator<Item = ExportItem<'a>>, base: &Path) -> QueueFile {
    let rel = |p: &Path| p.strip_prefix(base).map(Path::to_path_buf).unwrap_or_else(|_| p.to_path_buf());
    let jobs = items
        .into_iter()
        .map(|it| Entry {
            input: rel(it.input),
            profile: Some(it.profile.to_string()),
            output: match it.target {
                Some(OutputTarget::File(f)) => Some(rel(f)),
                _ => None,
            },
            output_dir: match it.target {
                Some(OutputTarget::Dir(d)) => Some(rel(d)),
                _ => None,
            },
            overrides: it.overrides.into(),
        })
        .collect();
    QueueFile { schema_version: SCHEMA_VERSION, defaults: Defaults::default(), jobs }
}

/// Pretty JSON with forward slashes in relative paths, so the file works on every OS.
pub fn to_json(f: &QueueFile) -> String {
    let mut f = f.clone();
    let slash = |p: &mut PathBuf| {
        if p.is_relative() {
            *p = PathBuf::from(p.to_string_lossy().replace('\\', "/"));
        }
    };
    for e in &mut f.jobs {
        slash(&mut e.input);
        e.output.as_mut().map(slash);
        e.output_dir.as_mut().map(slash);
    }
    serde_json::to_string_pretty(&f).unwrap_or_default() + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (PathBuf, Library) {
        let dir = std::env::temp_dir().join(format!("ffui-jobfile-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("raw/trip")).unwrap();
        for f in ["raw/clip1.mov", "raw/clip2.mov", "raw/trip/a.mp4", "raw/trip/b.mkv", "raw/trip/notes.txt"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        std::fs::create_dir_all(dir.join("profiles")).unwrap();
        let lib = Library::load(&dir.join("profiles"));
        (dir, lib)
    }

    #[test]
    fn spec_example_and_rejections() {
        let (dir, lib) = setup();
        let text = r#"{
          "schemaVersion": 1,
          "defaults": { "profile": "share-720p-h264", "outputDir": "out" },
          "jobs": [
            { "input": "raw/clip1.mov" },
            { "input": "raw/clip2.mov", "profile": "small-720p-hevc", "output": "out/clip2-small.mp4" },
            { "input": "raw/trip/", "profile": "small-720p-hevc", "outputDir": "out/trip",
              "overrides": { "quality": 70, "maxShortSide": 1080, "steps": { "denoise": "on" }, "targetDar": "4:3" } },
            { "input": "raw/missing.mov" },
            { "input": "raw/clip1.mov", "profile": "nope" },
            { "input": "raw/clip1.mov", "output": "out/x.mkv" },
            { "input": "raw/trip", "output": "out/x.mp4" },
            { "input": "raw/clip1.mov", "overrides": { "steps": { "sparkle": "on" } } },
            { "input": "raw/clip1.mov", "overrides": { "targetDar": "wide" } }
          ]
        }"#;
        let f = parse(text).unwrap();
        let r = check_text(&f, &dir, &lib, "share-720p-h264");
        assert_eq!(r.jobs.len(), 4, "clip1, clip2 and the two videos in trip/");
        assert_eq!(r.jobs[0].target, Some(OutputTarget::Dir(dir.join("out"))));
        assert_eq!(r.jobs[1].target, Some(OutputTarget::File(dir.join("out").join("clip2-small.mp4"))));
        assert_eq!(r.jobs[2].input, dir.join("raw").join("trip").join("a.mp4"));
        assert_eq!(r.jobs[3].overrides.steps["denoise"], Mode::On);
        assert_eq!(r.jobs[3].overrides.target_dar.as_deref(), Some("4:3"));
        let reasons: Vec<(usize, &str)> = r.rejected.iter().map(|x| (x.entry, x.reason.as_str())).collect();
        assert_eq!(reasons.len(), 6, "{reasons:?}");
        assert!(reasons[0].1.starts_with("input not found"));
        assert_eq!(reasons[1].1, "unknown profile 'nope'");
        assert!(reasons[2].1.contains("doesn't match the profile's container (mp4)"));
        assert_eq!(reasons[3].1, "a folder input needs outputDir, not output");
        assert_eq!(reasons[4].1, "unknown step 'sparkle' in overrides");
        assert!(reasons[5].1.contains("not a ratio"));
        assert!(r.summary().starts_with("4 jobs ready, 6 entries rejected:\n  #4 raw/missing.mov: input not found"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn version_and_unknown_keys() {
        assert!(parse(r#"{"schemaVersion":2,"jobs":[]}"#).unwrap_err().contains("newer"));
        assert!(parse(r#"{"schemaVersion":1,"jobs":[{"input":"a","outptu":"b"}]}"#).is_err());
        assert!(parse(r#"{"schemaVersion":1,"jobs":[]}"#).unwrap().jobs.is_empty());
    }

    #[test]
    fn export_round_trips_with_relative_paths() {
        let (dir, lib) = setup();
        let o = Overrides { quality: Some(60), steps: [("deinterlace".to_string(), Mode::Off)].into(), ..Default::default() };
        let target = OutputTarget::File(dir.join("out").join("c1.mp4"));
        let input = dir.join("raw").join("clip1.mov");
        let f = export([ExportItem { input: &input, profile: "share-720p-h264", target: Some(&target), overrides: &o }], &dir);
        let json = to_json(&f);
        assert!(json.contains(r#""input": "raw/clip1.mov""#), "{json}");
        let back = check_text(&parse(&json).unwrap(), &dir, &lib, "x");
        assert!(back.rejected.is_empty(), "{:?}", back.rejected);
        assert_eq!(back.jobs[0].input, input);
        assert_eq!(back.jobs[0].target, Some(target));
        assert_eq!(back.jobs[0].overrides, o);
        let _ = std::fs::remove_dir_all(dir);
    }
}
