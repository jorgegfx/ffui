//! `queue.json`: the queue saved between runs.
//!
//! Written to a temporary file and renamed over the old one, so a crash mid-write
//! never leaves a half-written queue. An unreadable file is moved aside (not deleted)
//! and the app starts with an empty queue.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

use super::state::{self, Item, ItemId};

pub const FILE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Saved {
    pub version: u32,
    pub next_id: ItemId,
    pub items: Vec<Item>,
}

impl Default for Saved {
    fn default() -> Self {
        Saved { version: FILE_VERSION, next_id: 1, items: Vec::new() }
    }
}

/// `<OS app-data dir>/ffui/queue.json`.
pub fn default_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("ffui").join("queue.json"))
}

pub fn save(path: &Path, saved: &Saved) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(saved).map_err(io::Error::other)?)?;
    std::fs::rename(&tmp, path)
}

#[derive(Debug, Default)]
pub struct Loaded {
    pub saved: Saved,
    /// Set when the file existed but couldn't be used; says where it was moved.
    pub problem: Option<String>,
}

/// Read the queue and prepare it for this run (`state::recover`): interrupted runs are
/// restarted and their `.partial` files deleted. A missing file is an empty queue.
pub fn load(path: &Path) -> Loaded {
    let mut loaded = read(path);
    let saved = &mut loaded.saved;
    let max_id = saved.items.iter().map(|i| i.id).max().unwrap_or(0);
    saved.next_id = saved.next_id.max(max_id + 1);
    for partial in state::recover(&mut saved.items) {
        let _ = std::fs::remove_file(partial);
    }
    loaded
}

fn read(path: &Path) -> Loaded {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Loaded::default(),
        Err(e) => {
            return Loaded { saved: Saved::default(), problem: Some(format!("Couldn't read {}: {e}", path.display())) };
        }
    };
    let why = match serde_json::from_slice::<Saved>(&bytes) {
        Ok(saved) if saved.version <= FILE_VERSION => return Loaded { saved, problem: None },
        Ok(saved) => format!("it was written by a newer version of ffui (queue file version {})", saved.version),
        Err(e) => format!("it is damaged ({e})"),
    };
    let aside = set_aside(path);
    let where_ = aside.map_or_else(|e| format!("could not move it aside: {e}"), |p| format!("moved to {}", p.display()));
    Loaded {
        saved: Saved::default(),
        problem: Some(format!("The saved queue couldn't be loaded because {why}; starting with an empty queue ({where_}).")),
    }
}

/// `queue.json` → `queue.bad.json` (`queue.bad-1.json`, … if taken).
fn set_aside(path: &Path) -> io::Result<PathBuf> {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut target = path.with_file_name(format!("{stem}.bad.json"));
    let mut n = 1;
    while target.exists() {
        target = path.with_file_name(format!("{stem}.bad-{n}.json"));
        n += 1;
    }
    std::fs::rename(path, &target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::state::{JobResult, State};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ffui-store-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_is_an_empty_queue() {
        let dir = scratch("missing");
        let l = load(&dir.join("queue.json"));
        assert!(l.saved.items.is_empty() && l.problem.is_none());
        assert_eq!(l.saved.next_id, 1);
    }

    #[test]
    fn round_trips_and_recovers() {
        let dir = scratch("roundtrip");
        let path = dir.join("queue.json");

        let mut done = Item::new(1, dir.join("a b.mp4"), "share-720p-h264".into());
        done.state = State::Done;
        done.output = Some(dir.join("a b.share-720p-h264.mp4"));
        done.result = Some(JobResult { in_size: 10, out_size: 4, issues: vec!["audio short".into()] });

        let mut running = Item::new(7, dir.join("c.mkv"), "small-720p-hevc".into());
        running.state = State::Running;
        running.output = Some(dir.join("c.small-720p-hevc.mp4"));
        let partial = crate::runner::partial_path(running.output.as_ref().unwrap());
        std::fs::write(&partial, b"half").unwrap();

        save(&path, &Saved { version: FILE_VERSION, next_id: 3, items: vec![done.clone(), running] }).unwrap();
        assert!(!dir.join("queue.json.tmp").exists());

        let l = load(&path);
        assert!(l.problem.is_none());
        assert_eq!(l.saved.next_id, 8, "never reuses an id");
        let items = &l.saved.items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].state, State::Done);
        assert_eq!(items[0].output, done.output);
        assert_eq!(items[0].result, done.result);
        assert_eq!(items[1].state, State::Probing, "interrupted run restarts");
        assert_eq!(items[1].interruptions, 1);
        assert!(!partial.exists(), "partial of the interrupted run is deleted");
    }

    #[test]
    fn damaged_file_is_moved_aside() {
        let dir = scratch("damaged");
        let path = dir.join("queue.json");
        std::fs::write(&path, b"{ not json").unwrap();
        std::fs::write(dir.join("queue.bad.json"), b"older").unwrap();

        let l = load(&path);
        assert!(l.saved.items.is_empty());
        let problem = l.problem.unwrap();
        assert!(problem.contains("damaged"), "{problem}");
        assert!(!path.exists());
        assert_eq!(std::fs::read(dir.join("queue.bad-1.json")).unwrap(), b"{ not json");
    }

    #[test]
    fn newer_file_version_is_not_used() {
        let dir = scratch("newer");
        let path = dir.join("queue.json");
        std::fs::write(&path, br#"{"version":99,"nextId":1,"items":[]}"#).unwrap();
        let l = load(&path);
        assert!(l.problem.unwrap().contains("newer version"));
        assert!(dir.join("queue.bad.json").exists());
    }
}
