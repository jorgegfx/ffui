//! Queue: probe → plan → run many files, a configurable number at a time, saved to
//! `queue.json` between runs.
//!
//! One tokio task owns all queue state. Callers send commands through a cheap,
//! cloneable [`QueueHandle`] and receive [`Update`]s on a channel (throttled while
//! jobs run), so a UI never shares locks with the queue. Files start as soon as they
//! are added and planned; [`state::next_to_start`] decides what runs next.
//!
//! Planning may need deep analysis first (interlace, crop, black frames, picture
//! stats, loudness: see [`crate::analysis`]); it runs while the item shows as
//! probing, a few files at a time, and its results are cached on disk.

pub mod state;
pub mod store;

pub use state::{Class, Item, ItemId, JobResult, Limits, OutputTarget, Overrides, State};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::analysis::{self, Analysis};
use crate::capabilities::{self, Capabilities};
use crate::locator::Binaries;
use crate::probe::{self, MediaInfo};
use crate::profiles::{Library, Profile};
use crate::thumbnail::{self, Thumbnail};
use crate::resolver::{self, PlanKind};
use crate::runner::{self, Event, Job, JobControl, Outcome, VerifyWith};

/// Files probed at once (spec: 4).
pub const PROBE_PARALLEL: usize = 4;
/// Files analyzed at once (each scan decodes a lot of the file).
pub const ANALYZE_PARALLEL: usize = 2;
/// Most progress updates per running job per second.
pub const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// How often a changed queue is written to disk.
const SAVE_EVERY: Duration = Duration::from_millis(500);

/// File extensions treated as video when a folder is added.
pub const MEDIA_EXTS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "mts", "m2ts", "3gp", "vob",
];

/// A file stays a file; a folder becomes the media files directly inside it (not
/// recursive), sorted by name.
pub fn expand(path: &Path) -> Vec<PathBuf> {
    if !path.is_dir() {
        return vec![path.to_path_buf()];
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(path)
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    files.retain(|p| {
        p.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| MEDIA_EXTS.contains(&e.to_ascii_lowercase().as_str()))
    });
    files.sort();
    files
}

#[derive(Debug, Clone)]
pub struct Config {
    pub limits: Limits,
    /// Where the queue is saved; `None` keeps it in memory only.
    pub store: Option<PathBuf>,
    /// Output folder; `None` writes next to each input.
    pub out_dir: Option<PathBuf>,
    /// Output file name template (`runner::render_name`).
    pub naming_template: String,
    /// Per-job ffmpeg logs (`<itemId>.log`); `None` keeps no logs.
    pub log_dir: Option<PathBuf>,
    /// Profile for files added without one.
    pub default_profile: String,
    /// Deep-analysis cache (`analysis::default_cache_dir`); `None` keeps no cache.
    pub analysis_cache: Option<PathBuf>,
}

/// A file to add with its own settings (from a queue file).
#[derive(Debug, Clone, Default)]
pub struct NewJob {
    pub input: PathBuf,
    /// `None`: the default profile.
    pub profile: Option<String>,
    /// `None`: the app's output folder and naming template.
    pub target: Option<OutputTarget>,
    pub overrides: Overrides,
}

#[derive(Debug, Clone)]
pub enum Update {
    /// A new item, appended at the end. Sent for every saved item at start too.
    Added(Item),
    Changed(Item),
    Removed(ItemId),
    /// The new order of every item.
    Order(Vec<ItemId>),
    /// Something that isn't about one item, e.g. the saved queue couldn't be loaded.
    Notice(String),
    /// Capability detection state; sent at start and on every `redetect`.
    Detection(Detection),
}

#[derive(Debug, Clone)]
pub enum Detection {
    Running,
    Ready { bins: Binaries, caps: Arc<Capabilities> },
    Failed { bins: Binaries, error: String },
}

#[derive(Debug)]
enum Command {
    Add(Vec<PathBuf>, Option<String>),
    AddJobs(Vec<NewJob>),
    Remove(Vec<ItemId>),
    Move(ItemId, usize),
    SetProfile(Vec<ItemId>, String),
    Retry(Vec<ItemId>),
    Pause(ItemId),
    Resume(ItemId),
    Cancel(ItemId),
    ClearFinished,
    SetLimits(Limits),
    SetDefaultProfile(String),
    SetOverrides(ItemId, Overrides),
    SetOutput(Option<PathBuf>, String),
    Redetect(Option<Binaries>),
    ReloadProfiles,
    Shutdown(oneshot::Sender<()>),
}

/// Sends commands to the queue. Cheap to clone. Commands are applied in order;
/// their effects arrive as [`Update`]s.
#[derive(Debug, Clone)]
pub struct QueueHandle {
    tx: mpsc::UnboundedSender<Command>,
}

impl QueueHandle {
    fn send(&self, c: Command) {
        let _ = self.tx.send(c);
    }
    /// Add files with the default profile. Pass folders through [`expand`] first.
    pub fn add(&self, files: Vec<PathBuf>) {
        self.send(Command::Add(files, None));
    }
    /// Add files, each with its own profile, output and overrides (a queue file).
    pub fn add_jobs(&self, jobs: Vec<NewJob>) {
        self.send(Command::AddJobs(jobs));
    }
    pub fn add_with_profile(&self, files: Vec<PathBuf>, profile_id: &str) {
        self.send(Command::Add(files, Some(profile_id.to_string())));
    }
    /// Remove items that aren't running (cancel those first).
    pub fn remove(&self, ids: Vec<ItemId>) {
        self.send(Command::Remove(ids));
    }
    /// Move an item to position `to` (0 = first); this changes which waiting file runs next.
    pub fn move_to(&self, id: ItemId, to: usize) {
        self.send(Command::Move(id, to));
    }
    /// Change the profile of items that haven't started (also skipped and failed ones),
    /// which plans them again.
    pub fn set_profile(&self, ids: Vec<ItemId>, profile_id: &str) {
        self.send(Command::SetProfile(ids, profile_id.to_string()));
    }
    /// Probe and plan failed or cancelled items again.
    pub fn retry(&self, ids: Vec<ItemId>) {
        self.send(Command::Retry(ids));
    }
    pub fn pause(&self, id: ItemId) {
        self.send(Command::Pause(id));
    }
    pub fn resume(&self, id: ItemId) {
        self.send(Command::Resume(id));
    }
    /// Cancel a waiting or running item; a running job's partial output is deleted.
    pub fn cancel(&self, id: ItemId) {
        self.send(Command::Cancel(id));
    }
    /// Remove every finished item (done, kept, skipped, failed, cancelled).
    pub fn clear_finished(&self) {
        self.send(Command::ClearFinished);
    }
    pub fn set_limits(&self, limits: Limits) {
        self.send(Command::SetLimits(limits));
    }
    pub fn set_default_profile(&self, profile_id: &str) {
        self.send(Command::SetDefaultProfile(profile_id.to_string()));
    }
    /// Per-file quality / resolution overrides; plans the item again if it hasn't started.
    pub fn set_overrides(&self, id: ItemId, overrides: Overrides) {
        self.send(Command::SetOverrides(id, overrides));
    }
    /// Output folder (`None` = next to each input) and naming template for jobs that
    /// haven't started.
    pub fn set_output(&self, out_dir: Option<PathBuf>, naming_template: &str) {
        self.send(Command::SetOutput(out_dir, naming_template.to_string()));
    }
    /// Run capability detection again (ignoring the cache), optionally with other
    /// ffmpeg/ffprobe binaries; then plan every item that hasn't started again.
    /// Running jobs keep the binaries they started with.
    pub fn redetect(&self, bins: Option<Binaries>) {
        self.send(Command::Redetect(bins));
    }
    /// Re-read the profiles folder and plan every item that hasn't started again.
    pub fn reload_profiles(&self) {
        self.send(Command::ReloadProfiles);
    }
    /// Stop running jobs (they restart on the next launch), save, and end the queue.
    /// Returns when done, at most about `runner::CANCEL_KILL` later.
    pub async fn shutdown(&self) {
        let (tx, rx) = oneshot::channel();
        self.send(Command::Shutdown(tx));
        let _ = rx.await;
    }
}

/// Load the saved queue (if `config.store` is set) and start the queue task. Must be
/// called inside a tokio runtime. Saved items arrive first as `Update::Added`.
pub fn start(bins: Binaries, library: Library, config: Config) -> (QueueHandle, mpsc::UnboundedReceiver<Update>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (upd_tx, upd_rx) = mpsc::unbounded_channel();
    let (int_tx, int_rx) = mpsc::unbounded_channel();

    let loaded = config.store.as_deref().map(store::load).unwrap_or_default();
    let mut q = Queue {
        bins,
        library,
        config,
        caps: None,
        caps_error: None,
        items: loaded.saved.items,
        next_id: loaded.saved.next_id,
        controls: HashMap::new(),
        updates: upd_tx,
        internal: int_tx,
        probe_slots: Arc::new(Semaphore::new(PROBE_PARALLEL)),
        analyze_slots: Arc::new(Semaphore::new(ANALYZE_PARALLEL)),
        analyzing: HashSet::new(),
        detect_gen: 0,
        dirty: false,
        shutdown: None,
        shutting_down: false,
    };
    if let Some(p) = loaded.problem {
        q.emit(Update::Notice(p));
        q.dirty = true; // write a fresh file in place of the one moved aside
    }
    for i in 0..q.items.len() {
        q.emit(Update::Added(q.items[i].clone()));
        // Finished items are probed too (info and thumbnail only), if the file is still there.
        if q.items[i].state == State::Probing || q.items[i].input.is_file() {
            q.spawn_probe(i);
        }
    }
    q.spawn_detect(false);
    tokio::spawn(q.run(cmd_rx, int_rx));
    (QueueHandle { tx: cmd_tx }, upd_rx)
}

/// Results of work the queue task started.
enum Internal {
    /// Detection result, tagged with the `detect_gen` it was started for.
    Caps(u64, Result<Capabilities, String>),
    Probed(ItemId, Result<MediaInfo, String>),
    Thumb(ItemId, Option<Thumbnail>),
    Analyzed(ItemId, Analysis),
    Job(ItemId, Event),
    Finished(ItemId, Outcome),
}

struct Queue {
    bins: Binaries,
    library: Library,
    config: Config,
    caps: Option<Arc<Capabilities>>,
    caps_error: Option<String>,
    items: Vec<Item>,
    next_id: ItemId,
    controls: HashMap<ItemId, JobControl>,
    updates: mpsc::UnboundedSender<Update>,
    internal: mpsc::UnboundedSender<Internal>,
    probe_slots: Arc<Semaphore>,
    analyze_slots: Arc<Semaphore>,
    /// Items with an analysis running.
    analyzing: HashSet<ItemId>,
    /// Bumped by every detection run, so a stale result is ignored.
    detect_gen: u64,
    /// The saved file is out of date.
    dirty: bool,
    shutdown: Option<oneshot::Sender<()>>,
    shutting_down: bool,
}

impl Queue {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>, mut internal: mpsc::UnboundedReceiver<Internal>) {
        let mut save_tick = tokio::time::interval(SAVE_EVERY);
        save_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                cmd = commands.recv(), if !self.shutting_down => match cmd {
                    Some(c) => self.command(c),
                    // Every handle dropped: stop as if shut down.
                    None => self.begin_shutdown(None),
                },
                Some(msg) = internal.recv() => self.internal(msg),
                _ = save_tick.tick() => self.save_if_dirty(),
            }
            if self.shutting_down && self.controls.is_empty() {
                self.dirty = true;
                self.save_if_dirty();
                if let Some(done) = self.shutdown.take() {
                    let _ = done.send(());
                }
                return;
            }
        }
    }

    // --- helpers -----------------------------------------------------------

    fn emit(&self, u: Update) {
        let _ = self.updates.send(u);
    }

    fn index(&self, id: ItemId) -> Option<usize> {
        self.items.iter().position(|i| i.id == id)
    }

    /// Send the item's new state and mark the queue for saving.
    fn changed(&mut self, i: usize) {
        self.dirty = true;
        self.emit(Update::Changed(self.items[i].clone()));
    }

    fn fail(&mut self, i: usize, message: String) {
        let it = &mut self.items[i];
        it.state = State::Failed;
        it.message = Some(message);
        it.output = None;
        it.progress = None;
        self.changed(i);
    }

    fn save_if_dirty(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let Some(path) = &self.config.store else { return };
        let saved = store::Saved { version: store::FILE_VERSION, next_id: self.next_id, items: self.items.clone() };
        if let Err(e) = store::save(path, &saved) {
            self.emit(Update::Notice(format!("Couldn't save the queue to {}: {e}", path.display())));
        }
    }

    fn spawn_detect(&mut self, force: bool) {
        self.detect_gen += 1;
        let generation = self.detect_gen;
        self.emit(Update::Detection(Detection::Running));
        let bins = self.bins.clone();
        let tx = self.internal.clone();
        tokio::spawn(async move {
            let r = capabilities::detect_cached(&bins, force)
                .await
                .map(|(c, _)| c)
                .map_err(|e| format!("Capability detection failed: {e}"));
            let _ = tx.send(Internal::Caps(generation, r));
        });
    }

    fn spawn_thumbnail(&self, i: usize) {
        let it = &self.items[i];
        let Some(m) = it.media.as_ref().filter(|m| m.video.is_some()) else { return };
        let (id, input, at) = (it.id, it.input.clone(), thumbnail::pick_time(m.duration_sec));
        let ffmpeg = self.bins.ffmpeg.clone();
        let slots = self.probe_slots.clone();
        let tx = self.internal.clone();
        tokio::spawn(async move {
            let _slot = slots.acquire_owned().await;
            let t = thumbnail::grab(&ffmpeg, &input, at).await;
            let _ = tx.send(Internal::Thumb(id, t));
        });
    }

    /// The item's profile with its overrides applied.
    fn profile_for(&self, i: usize) -> Result<Profile, String> {
        let it = &self.items[i];
        self.library.get(&it.profile_id).map(|p| it.overrides.apply(&p)).map_err(|e| e.to_string())
    }

    fn spawn_probe(&self, i: usize) {
        let id = self.items[i].id;
        let input = self.items[i].input.clone();
        let ffprobe = self.bins.ffprobe.clone();
        let slots = self.probe_slots.clone();
        let tx = self.internal.clone();
        tokio::spawn(async move {
            let _slot = slots.acquire_owned().await;
            let r = probe::probe(&ffprobe, &input).await.map_err(|e| format!("Not a readable media file: {e}"));
            let _ = tx.send(Internal::Probed(id, r));
        });
    }

    /// Back to `Probing`, then plan from the earlier probe, or probe again when
    /// `reprobe` is set or there is no earlier probe.
    fn requeue(&mut self, i: usize, reprobe: bool) {
        let it = &mut self.items[i];
        it.reset();
        if reprobe {
            it.media = None;
            it.analysis = None;
        }
        if self.items[i].media.is_some() {
            self.plan(i);
        } else {
            self.changed(i);
            self.spawn_probe(i);
        }
    }

    /// Probing → Waiting | Skipped | Failed, once both the probe and capabilities are in.
    fn plan(&mut self, i: usize) {
        if let Some(e) = self.caps_error.clone() {
            return self.fail(i, e);
        }
        let (Some(caps), Some(media)) = (self.caps.clone(), self.items[i].media.clone()) else {
            return self.changed(i); // still waiting for one of them
        };
        let media = &media;
        let profile = match self.profile_for(i) {
            Ok(p) => p,
            Err(e) => return self.fail(i, e),
        };
        // Deep analysis first, when the profile's steps need it.
        let wanted = analysis::needs(&profile, media);
        let have = self.items[i].analysis.clone().unwrap_or_default();
        let missing = have.missing(&wanted);
        if !missing.is_empty() {
            let names: Vec<&str> = missing.iter().map(|s| s.label()).collect();
            self.items[i].activity = Some(format!("Analyzing {}…", names.join(", ")));
            self.spawn_analysis(i, wanted);
            return self.changed(i);
        }
        self.items[i].activity = None;
        let it = &self.items[i];
        // Tentative: shown while waiting, picked again when the job starts.
        let reserved = state::reserved_paths(&self.items);
        let output = self.output_for(i, &profile, &reserved);
        let result = resolver::resolve_with(&profile, &caps, media, &have, None, &it.input, &runner::partial_path(&output));
        match result {
            Err(e) => self.fail(i, e.to_string()),
            Ok(plan) => {
                let it = &mut self.items[i];
                if plan.kind == PlanKind::Skip {
                    it.state = State::Skipped;
                    it.message = Some(plan.summary());
                    it.output = None;
                } else {
                    it.state = State::Waiting;
                    it.output = Some(output);
                }
                it.plan = Some(plan);
                self.changed(i);
            }
        }
    }

    /// Where item `i` writes: its own target if it has one, else the app's settings.
    fn output_for(&self, i: usize, profile: &Profile, reserved: &HashSet<PathBuf>) -> PathBuf {
        let it = &self.items[i];
        let taken = |p: &Path| reserved.contains(p);
        match &it.target {
            Some(OutputTarget::File(f)) => runner::exact_path_avoiding(f, &it.input, taken),
            Some(OutputTarget::Dir(d)) => runner::output_path_avoiding(
                &it.input,
                Some(d),
                &self.config.naming_template,
                &profile.id,
                &profile.container.format,
                taken,
            ),
            None => runner::output_path_avoiding(
                &it.input,
                self.config.out_dir.as_deref(),
                &self.config.naming_template,
                &profile.id,
                &profile.container.format,
                taken,
            ),
        }
    }

    fn spawn_analysis(&mut self, i: usize, scans: Vec<analysis::Scan>) {
        let it = &self.items[i];
        let Some(media) = it.media.clone() else { return };
        if !self.analyzing.insert(it.id) {
            return; // already running; its result plans the item again
        }
        let (id, input) = (it.id, it.input.clone());
        let ffmpeg = self.bins.ffmpeg.clone();
        let cache = self.config.analysis_cache.clone();
        let slots = self.analyze_slots.clone();
        let tx = self.internal.clone();
        tokio::spawn(async move {
            let _slot = slots.acquire_owned().await;
            let a = analysis::analyze(&ffmpeg, &input, &media, &scans, cache.as_deref()).await;
            let _ = tx.send(Internal::Analyzed(id, a));
        });
    }

    /// Start every waiting item that has a free slot.
    fn schedule(&mut self) {
        if self.shutting_down {
            return;
        }
        let started = state::next_to_start(&self.items, self.config.limits);
        for &id in &started {
            if let Some(i) = self.index(id) {
                self.launch(i);
            }
        }
        if started.is_empty() {
            return;
        }
        // Waiting items whose tentative name a job just took: plan them again, so the
        // name shown (and the plan's `.partial` path) stays unique.
        let reserved = state::reserved_paths(&self.items);
        for i in 0..self.items.len() {
            let it = &self.items[i];
            if it.state == State::Waiting && it.output.as_ref().is_some_and(|o| reserved.contains(o)) {
                self.plan(i);
            }
        }
    }

    fn launch(&mut self, i: usize) {
        let reserved = state::reserved_paths(&self.items);
        let (Some(caps), Some(media), Some(plan)) =
            (self.caps.clone(), self.items[i].media.clone(), self.items[i].plan.clone())
        else {
            return;
        };
        let profile = match self.profile_for(i) {
            Ok(p) => p,
            Err(e) => return self.fail(i, e),
        };
        // Pick the name now: an earlier job may have taken the tentative one.
        let output = self.output_for(i, &profile, &reserved);
        let it = &self.items[i];
        let partial = runner::partial_path(&output);
        let plan = if it.output.as_ref() == Some(&output) {
            plan
        } else {
            let a = it.analysis.clone().unwrap_or_default();
            match resolver::resolve_with(&profile, &caps, &media, &a, None, &it.input, &partial) {
                Ok(p) => p,
                Err(e) => return self.fail(i, e.to_string()),
            }
        };
        let log = self.config.log_dir.as_ref().map(|d| {
            let _ = std::fs::create_dir_all(d);
            d.join(format!("{}.log", it.id))
        });
        let job = Job {
            ffmpeg: self.bins.ffmpeg.clone(),
            passes: plan.passes.clone(),
            args: plan.args.clone(),
            input: it.input.clone(),
            partial,
            output: output.clone(),
            duration_sec: plan.out_duration_sec,
            discard_if_not_smaller: profile.discard_if_not_smaller,
            log: log.clone(),
            verify: Some(VerifyWith { ffprobe: self.bins.ffprobe.clone(), source: Some(media) }),
        };
        let id = it.id;
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let (control, mut done) = match runner::start(job, Some(ev_tx)) {
            Ok(x) => x,
            Err(e) => return self.fail(i, format!("Could not start ffmpeg: {e}")),
        };
        self.controls.insert(id, control);
        let it = &mut self.items[i];
        it.state = State::Running;
        it.output = Some(output);
        it.plan = Some(plan);
        it.log = log;
        it.message = None;
        it.progress = Some(Default::default());
        self.changed(i);

        // Forward the job's events, throttling progress here rather than in the queue task.
        let tx = self.internal.clone();
        tokio::spawn(async move {
            let mut last: Option<Instant> = None;
            loop {
                tokio::select! {
                    Some(ev) = ev_rx.recv() => {
                        if matches!(ev, Event::Progress(_)) {
                            if last.is_some_and(|t| t.elapsed() < PROGRESS_EVERY) {
                                continue;
                            }
                            last = Some(Instant::now());
                        }
                        let _ = tx.send(Internal::Job(id, ev));
                    }
                    res = &mut done => {
                        let outcome = res.unwrap_or_else(|e| Outcome::Failed {
                            message: format!("internal error: {e}"),
                            stderr_tail: String::new(),
                        });
                        let _ = tx.send(Internal::Finished(id, outcome));
                        return;
                    }
                }
            }
        });
    }

    fn begin_shutdown(&mut self, reply: Option<oneshot::Sender<()>>) {
        self.shutting_down = true;
        self.shutdown = reply;
        for i in 0..self.items.len() {
            let id = self.items[i].id;
            if let Some(c) = self.controls.get(&id) {
                c.cancel();
                // Saved as waiting: it starts again on the next launch.
                let it = &mut self.items[i];
                it.state = State::Waiting;
                it.output = None;
                it.progress = None;
                it.message = Some("Restarted: the app was closed during the encode.".into());
            }
        }
    }

    // --- commands ----------------------------------------------------------

    fn command(&mut self, c: Command) {
        match c {
            Command::Add(files, profile) => {
                let profile = profile.unwrap_or_else(|| self.config.default_profile.clone());
                for input in files {
                    // Absolute: pre-passes run with a work folder as the current directory.
                    let input = std::path::absolute(&input).unwrap_or(input);
                    let id = self.next_id;
                    self.next_id += 1;
                    self.items.push(Item::new(id, input, profile.clone()));
                    let i = self.items.len() - 1;
                    self.dirty = true;
                    self.emit(Update::Added(self.items[i].clone()));
                    if self.library.entry(&profile).is_none() {
                        self.fail(i, format!("Profile '{profile}' not found"));
                    } else {
                        self.spawn_probe(i);
                    }
                }
            }
            Command::AddJobs(jobs) => {
                for j in jobs {
                    let profile = j.profile.unwrap_or_else(|| self.config.default_profile.clone());
                    let id = self.next_id;
                    self.next_id += 1;
                    let input = std::path::absolute(&j.input).unwrap_or(j.input);
                    let mut it = Item::new(id, input, profile.clone());
                    it.target = j.target;
                    it.overrides = j.overrides;
                    self.items.push(it);
                    let i = self.items.len() - 1;
                    self.dirty = true;
                    self.emit(Update::Added(self.items[i].clone()));
                    if self.library.entry(&profile).is_none() {
                        self.fail(i, format!("Profile '{profile}' not found"));
                    } else {
                        self.spawn_probe(i);
                    }
                }
            }
            Command::Remove(ids) => {
                let (gone, keep): (Vec<Item>, Vec<Item>) =
                    std::mem::take(&mut self.items).into_iter().partition(|i| ids.contains(&i.id) && !i.state.is_active());
                self.items = keep;
                for it in gone {
                    self.dirty = true;
                    self.emit(Update::Removed(it.id));
                }
            }
            Command::Move(id, to) => {
                if let Some(i) = self.index(id) {
                    let it = self.items.remove(i);
                    self.items.insert(to.min(self.items.len()), it);
                    self.dirty = true;
                    self.emit(Update::Order(self.items.iter().map(|i| i.id).collect()));
                }
            }
            Command::SetProfile(ids, profile) => {
                if self.library.entry(&profile).is_none() {
                    return self.emit(Update::Notice(format!("Profile '{profile}' not found")));
                }
                for id in ids {
                    let Some(i) = self.index(id) else { continue };
                    if self.items[i].state.can_replan() {
                        self.items[i].profile_id = profile.clone();
                        self.requeue(i, false);
                    }
                }
                self.schedule();
            }
            Command::Retry(ids) => {
                for id in ids {
                    let Some(i) = self.index(id) else { continue };
                    if self.items[i].state.can_retry() {
                        self.items[i].interruptions = 0;
                        self.requeue(i, true);
                    }
                }
                self.schedule();
            }
            Command::Pause(id) => {
                if let Some(c) = self.controls.get(&id) {
                    c.pause();
                }
            }
            Command::Resume(id) => {
                if let Some(c) = self.controls.get(&id) {
                    c.resume();
                }
            }
            Command::Cancel(id) => {
                let Some(i) = self.index(id) else { return };
                match self.items[i].state {
                    State::Probing | State::Waiting => {
                        let it = &mut self.items[i];
                        it.state = State::Cancelled;
                        it.output = None;
                        it.message = Some("Cancelled before it started".into());
                        self.changed(i);
                    }
                    State::Running | State::Paused => {
                        if let Some(c) = self.controls.get(&id) {
                            c.cancel();
                        }
                        self.items[i].state = State::Cancelling;
                        self.changed(i);
                    }
                    _ => {}
                }
            }
            Command::ClearFinished => {
                let finished: Vec<ItemId> = self.items.iter().filter(|i| i.state.is_finished()).map(|i| i.id).collect();
                self.command(Command::Remove(finished));
            }
            Command::SetLimits(l) => {
                self.config.limits = l;
                self.schedule();
            }
            Command::SetDefaultProfile(p) => self.config.default_profile = p,
            Command::SetOverrides(id, o) => {
                let Some(i) = self.index(id) else { return };
                if self.items[i].state.is_active() || self.items[i].state == State::Done {
                    return;
                }
                self.items[i].overrides = o;
                if self.items[i].state.can_replan() {
                    self.requeue(i, false);
                    self.schedule();
                } else {
                    self.changed(i);
                }
            }
            Command::SetOutput(dir, template) => {
                self.config.out_dir = dir;
                self.config.naming_template = template;
                for i in 0..self.items.len() {
                    if self.items[i].state == State::Waiting {
                        self.plan(i);
                    }
                }
            }
            Command::Redetect(bins) => {
                if let Some(b) = bins {
                    self.bins = b;
                }
                self.caps = None;
                self.caps_error = None;
                // Wait for the new capabilities before planning (and starting) anything.
                for i in 0..self.items.len() {
                    if self.items[i].state.can_replan() && self.items[i].media.is_some() {
                        self.requeue(i, false);
                    }
                }
                self.spawn_detect(true);
            }
            Command::ReloadProfiles => {
                self.library = Library::load(&self.library.dir.clone());
                for i in 0..self.items.len() {
                    if self.items[i].state.can_replan() {
                        self.requeue(i, false);
                    }
                }
                self.schedule();
            }
            Command::Shutdown(reply) => self.begin_shutdown(Some(reply)),
        }
    }

    // --- results of background work -----------------------------------------

    fn internal(&mut self, msg: Internal) {
        match msg {
            Internal::Caps(generation, r) => {
                if generation != self.detect_gen {
                    return;
                }
                let bins = self.bins.clone();
                match r {
                    Ok(c) => {
                        let caps = Arc::new(c);
                        self.caps = Some(caps.clone());
                        self.emit(Update::Detection(Detection::Ready { bins, caps }));
                    }
                    Err(e) => {
                        self.emit(Update::Detection(Detection::Failed { bins, error: e.clone() }));
                        self.caps_error = Some(e);
                    }
                }
                for i in 0..self.items.len() {
                    if self.items[i].state == State::Probing && self.items[i].media.is_some() {
                        self.plan(i);
                    }
                }
                self.schedule();
            }
            Internal::Probed(id, r) => {
                let Some(i) = self.index(id) else { return };
                if self.items[i].state != State::Probing {
                    // A finished item from an earlier run: keep the info for File detail.
                    if let (Ok(m), None) = (r, &self.items[i].media) {
                        self.items[i].media = Some(m);
                        self.emit(Update::Changed(self.items[i].clone()));
                        self.spawn_thumbnail(i);
                    }
                    return;
                }
                match r {
                    Ok(m) => {
                        self.items[i].media = Some(m);
                        if self.items[i].thumbnail.is_none() {
                            self.spawn_thumbnail(i);
                        }
                        self.plan(i);
                        self.schedule();
                    }
                    Err(e) => self.fail(i, e),
                }
            }
            Internal::Analyzed(id, a) => {
                self.analyzing.remove(&id);
                let Some(i) = self.index(id) else { return };
                let it = &mut self.items[i];
                it.analysis.get_or_insert_with(Analysis::default).merge(a);
                if it.state == State::Probing && it.media.is_some() {
                    self.plan(i);
                    self.schedule();
                } else {
                    self.items[i].activity = None;
                    self.changed(i);
                }
            }
            Internal::Thumb(id, t) => {
                let (Some(i), Some(t)) = (self.index(id), t) else { return };
                self.items[i].thumbnail = Some(Arc::new(t));
                self.emit(Update::Changed(self.items[i].clone()));
            }
            Internal::Job(id, ev) => {
                let Some(i) = self.index(id) else { return };
                if self.shutting_down {
                    return;
                }
                let it = &mut self.items[i];
                match ev {
                    Event::Progress(p) => {
                        // Not worth a save: progress isn't persisted.
                        it.progress = Some(p);
                        self.emit(Update::Changed(self.items[i].clone()));
                        return;
                    }
                    Event::Finalizing => {
                        let p = it.progress.get_or_insert_with(Default::default);
                        p.finalizing = true;
                        p.percent = 100.0;
                        p.eta_sec = None;
                        self.emit(Update::Changed(self.items[i].clone()));
                        return;
                    }
                    Event::Paused if it.state == State::Running => it.state = State::Paused,
                    Event::Resumed if it.state == State::Paused => it.state = State::Running,
                    Event::Cancelling => it.state = State::Cancelling,
                    _ => return,
                }
                self.changed(i);
            }
            Internal::Finished(id, outcome) => {
                self.controls.remove(&id);
                if self.shutting_down {
                    return; // state was set when the shutdown began
                }
                let Some(i) = self.index(id) else { return };
                let it = &mut self.items[i];
                it.progress = None;
                match outcome {
                    Outcome::Done { output, in_size, out_size, verification } => {
                        it.state = State::Done;
                        it.output = Some(output);
                        let issues = verification.map(|v| v.issues).unwrap_or_default();
                        it.result = Some(JobResult { in_size, out_size, issues });
                    }
                    Outcome::KeptOriginal { in_size, out_size } => {
                        it.state = State::Kept;
                        it.output = None;
                        it.result = Some(JobResult { in_size, out_size, issues: vec![] });
                    }
                    Outcome::Cancelled => {
                        it.state = State::Cancelled;
                        it.output = None;
                        it.message = Some("Cancelled; partial output deleted".into());
                    }
                    Outcome::Failed { message, stderr_tail } => {
                        let hint = runner::explain_error(&stderr_tail).map(|h| format!("{h}\n")).unwrap_or_default();
                        it.state = State::Failed;
                        it.output = None;
                        it.message = Some(format!("{hint}{message}"));
                    }
                }
                self.changed(i);
                self.schedule();
            }
        }
    }
}
