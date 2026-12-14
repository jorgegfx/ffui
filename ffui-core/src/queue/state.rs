//! Queue items and the pure rules over them: states, scheduling, output names and
//! recovery after a restart. No I/O, so every rule is unit-tested without FFmpeg.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::analysis::Analysis;
use crate::capabilities::HW_FAMILIES;
use crate::steps::{self, Mode};
use crate::probe::MediaInfo;
use crate::profiles::Profile;
use crate::resolver::Plan;
use crate::runner::{self, Progress};
use crate::thumbnail::Thumbnail;

/// Stable id of a queue item; never reused within one queue file.
pub type ItemId = u64;

/// Times a run may be cut off by the app closing unexpectedly before the item is
/// marked failed instead of being restarted (guards against a file that crashes the app).
pub const MAX_INTERRUPTIONS: u32 = 2;

/// ```text
/// Probing → Waiting → Running ⇄ Paused → Done | Kept | Failed | Cancelled
///        ↘ Skipped | Failed (probe or plan error)
/// ```
/// Items start on their own: `Waiting` means planned and waiting for a free slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    /// Being probed, or waiting for capability detection before it can be planned.
    Probing,
    Waiting,
    Running,
    Paused,
    Cancelling,
    Done,
    /// The output wasn't smaller, so it was deleted and the original kept.
    Kept,
    Skipped,
    Failed,
    Cancelled,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Probing => "probing",
            State::Waiting => "waiting",
            State::Running => "running",
            State::Paused => "paused",
            State::Cancelling => "cancelling",
            State::Done => "done",
            State::Kept => "kept",
            State::Skipped => "skipped",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
        }
    }

    /// An ffmpeg process exists for the item (it holds an encode slot).
    pub fn is_active(self) -> bool {
        matches!(self, State::Running | State::Paused | State::Cancelling)
    }

    pub fn is_finished(self) -> bool {
        matches!(self, State::Done | State::Kept | State::Skipped | State::Failed | State::Cancelled)
    }

    /// The profile can still be changed, which plans the item again.
    pub fn can_replan(self) -> bool {
        matches!(self, State::Probing | State::Waiting | State::Skipped | State::Failed)
    }

    /// Retry probes and plans the item again from scratch.
    pub fn can_retry(self) -> bool {
        matches!(self, State::Failed | State::Cancelled)
    }
}

/// Which concurrency limit a job counts against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Class {
    Software,
    Hardware,
}

/// Jobs that may run at once, per class. Spec default: 1 software, 2 hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub software: usize,
    pub hardware: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { software: 1, hardware: 2 }
    }
}

/// Sizes and verification issues of a finished job.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobResult {
    pub in_size: u64,
    pub out_size: u64,
    /// Problems found by post-encode verification; empty when it passed.
    #[serde(default)]
    pub issues: Vec<String>,
}

/// Per-file changes to its profile, set in File detail (or by a queue file).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Overrides {
    /// 0–100 instead of the profile's quality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<u32>,
    /// Short-side limit instead of the profile's; `Some(0)` = keep the source resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_short_side: Option<u32>,
    /// Step id → mode, instead of the profile's mode (a step the profile lacks is added).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, Mode>,
    /// Display aspect ratio chosen in the "Looks stretched?" picker (`W:H`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_dar: Option<String>,
}

/// Where a job's output goes when it shouldn't follow the app's output settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OutputTarget {
    /// This exact file (a taken name still gets `-1`, `-2`, …).
    File(PathBuf),
    /// This folder, with the file name from the naming template.
    Dir(PathBuf),
}

impl Overrides {
    pub fn is_empty(&self) -> bool {
        *self == Overrides::default()
    }

    /// The profile with these overrides applied.
    pub fn apply(&self, p: &Profile) -> Profile {
        let mut p = p.clone();
        if let Some(q) = self.quality {
            p.video.quality = q.min(100);
        }
        for (id, mode) in &self.steps {
            if steps::IDS.contains(&id.as_str()) {
                p.set_mode(id, *mode);
            }
        }
        if let Some(dar) = self.target_dar.as_ref().filter(|d| steps::parse_ratio(d).is_some()) {
            if p.mode("aspect") == Mode::Off && !self.steps.contains_key("aspect") {
                p.set_mode("aspect", Mode::On);
            }
            if let Some(s) = p.steps.iter_mut().find(|s| s.id == "aspect") {
                s.params.insert("targetDar".into(), dar.clone().into());
            }
        }
        match self.max_short_side {
            Some(0) => {
                p.limits.max_short_side = None;
                p.limits.max_long_side = None;
            }
            Some(n) => p.limits.max_short_side = Some(n),
            None => {}
        }
        p
    }
}

/// One file in the queue. Fields marked `serde(skip)` live only in memory: on load the
/// file is probed and planned again, since it, the profile or the machine may have changed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub id: ItemId,
    pub input: PathBuf,
    pub profile_id: String,
    pub state: State,
    /// Where the output will be written (`Waiting`, `Running`) or was written (`Done`).
    #[serde(default)]
    pub output: Option<PathBuf>,
    #[serde(default)]
    pub result: Option<JobResult>,
    /// Why the item failed or was skipped, or a note such as "restarted after …".
    #[serde(default)]
    pub message: Option<String>,
    /// ffmpeg's full stderr for the last run.
    #[serde(default)]
    pub log: Option<PathBuf>,
    #[serde(default)]
    pub interruptions: u32,
    #[serde(default, skip_serializing_if = "Overrides::is_empty")]
    pub overrides: Overrides,
    /// Output path or folder for this file only (from a queue file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<OutputTarget>,
    #[serde(skip)]
    pub media: Option<MediaInfo>,
    /// Deep-analysis results gathered so far (re-read from the disk cache after a restart).
    #[serde(skip)]
    pub analysis: Option<Analysis>,
    /// What the queue is doing for the item right now, e.g. "Analyzing black frames…".
    #[serde(skip)]
    pub activity: Option<String>,
    #[serde(skip)]
    pub thumbnail: Option<Arc<Thumbnail>>,
    #[serde(skip)]
    pub plan: Option<Plan>,
    #[serde(skip)]
    pub progress: Option<Progress>,
}

impl Item {
    pub fn new(id: ItemId, input: PathBuf, profile_id: String) -> Item {
        Item {
            id,
            input,
            profile_id,
            state: State::Probing,
            output: None,
            result: None,
            message: None,
            log: None,
            interruptions: 0,
            overrides: Overrides::default(),
            target: None,
            media: None,
            analysis: None,
            activity: None,
            thumbnail: None,
            plan: None,
            progress: None,
        }
    }

    pub fn class(&self) -> Class {
        encoder_class(self.plan.as_ref().and_then(|p| p.encoder.as_deref()))
    }

    /// Back to `Probing` with the plan and any previous result cleared. Keeps `media`
    /// (clear it too to force a new probe).
    pub fn reset(&mut self) {
        self.state = State::Probing;
        self.output = None;
        self.result = None;
        self.message = None;
        self.plan = None;
        self.progress = None;
    }
}

/// Hardware encoders are named `<codec>_<family>` (`h264_nvenc`, `hevc_qsv`, …).
/// Remuxes (no encoder) count as software.
pub fn encoder_class(encoder: Option<&str>) -> Class {
    let hw = encoder.is_some_and(|e| {
        HW_FAMILIES.iter().any(|f| e.strip_suffix(f).is_some_and(|rest| rest.ends_with('_')))
    });
    if hw { Class::Hardware } else { Class::Software }
}

/// `Waiting` items to start now, in queue order, without exceeding `limits` (jobs
/// already running or paused count; a limit of 0 is treated as 1).
pub fn next_to_start(items: &[Item], limits: Limits) -> Vec<ItemId> {
    let slot = |c: Class| match c {
        Class::Software => 0,
        Class::Hardware => 1,
    };
    let cap = [limits.software.max(1), limits.hardware.max(1)];
    let mut used = [0usize; 2];
    for it in items.iter().filter(|i| i.state.is_active()) {
        used[slot(it.class())] += 1;
    }
    let mut start = Vec::new();
    for it in items.iter().filter(|i| i.state == State::Waiting && i.plan.is_some()) {
        let c = slot(it.class());
        if used[c] < cap[c] {
            used[c] += 1;
            start.push(it.id);
        }
    }
    start
}

/// Output and `.partial` paths held by jobs in flight. A new job must not pick them,
/// even though the final output doesn't exist on disk yet.
pub fn reserved_paths(items: &[Item]) -> HashSet<PathBuf> {
    items
        .iter()
        .filter(|i| i.state.is_active())
        .filter_map(|i| i.output.as_ref())
        .flat_map(|o| [o.clone(), runner::partial_path(o)])
        .collect()
}

/// After loading a saved queue: put every item in a state this run can continue from.
/// Returns the `.partial` files of runs that were cut off, which the caller deletes.
///
/// - Running or paused (the app crashed): restart, unless it was already cut off
///   `MAX_INTERRUPTIONS` times; then it fails instead.
/// - Cancelling: it was going to be cancelled anyway.
/// - Probing or waiting: probe and plan again.
pub fn recover(items: &mut [Item]) -> Vec<PathBuf> {
    let mut partials = Vec::new();
    for it in items.iter_mut() {
        match it.state {
            State::Running | State::Paused | State::Cancelling => {
                partials.extend(it.output.as_deref().map(runner::partial_path));
                if it.state == State::Cancelling {
                    it.state = State::Cancelled;
                    it.output = None;
                    continue;
                }
                it.interruptions += 1;
                if it.interruptions >= MAX_INTERRUPTIONS {
                    it.state = State::Failed;
                    it.output = None;
                    it.message = Some(format!(
                        "The app closed unexpectedly during this encode {} times, so it isn't restarted automatically. Use Retry to run it again.",
                        it.interruptions
                    ));
                } else {
                    it.reset();
                    it.message = Some("Restarted: the app closed unexpectedly during the encode.".into());
                }
            }
            State::Probing | State::Waiting => {
                let note = it.message.take();
                it.reset();
                it.message = note;
            }
            _ => {}
        }
    }
    partials
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::PlanKind;

    fn plan(encoder: Option<&str>) -> Plan {
        Plan {
            kind: if encoder.is_some() { PlanKind::Encode } else { PlanKind::Remux },
            reasons: vec![],
            warnings: vec![],
            encoder: encoder.map(str::to_string),
            passes: vec![],
            args: vec![],
            estimate: None,
            out_duration_sec: 0.0,
        }
    }

    fn item(id: ItemId, state: State, encoder: Option<&str>) -> Item {
        let mut it = Item::new(id, PathBuf::from(format!("in{id}.mp4")), "p".into());
        it.state = state;
        it.plan = Some(plan(encoder));
        it.output = Some(PathBuf::from(format!("in{id}.p.mp4")));
        it
    }

    #[test]
    fn classifies_encoders() {
        assert_eq!(encoder_class(Some("h264_nvenc")), Class::Hardware);
        assert_eq!(encoder_class(Some("hevc_videotoolbox")), Class::Hardware);
        assert_eq!(encoder_class(Some("av1_qsv")), Class::Hardware);
        assert_eq!(encoder_class(Some("libx264")), Class::Software);
        assert_eq!(encoder_class(Some("libsvtav1")), Class::Software);
        assert_eq!(encoder_class(Some("nvenc")), Class::Software, "needs the _ separator");
        assert_eq!(encoder_class(None), Class::Software, "remux");
    }

    #[test]
    fn starts_in_queue_order_within_each_limit() {
        let items = vec![
            item(1, State::Waiting, Some("libx264")),
            item(2, State::Waiting, Some("libx264")),
            item(3, State::Waiting, Some("h264_nvenc")),
            item(4, State::Waiting, Some("hevc_nvenc")),
            item(5, State::Waiting, Some("h264_nvenc")),
        ];
        assert_eq!(next_to_start(&items, Limits::default()), vec![1, 3, 4]);
        assert_eq!(next_to_start(&items, Limits { software: 2, hardware: 1 }), vec![1, 2, 3]);
    }

    #[test]
    fn running_and_paused_jobs_hold_their_slot() {
        let items = vec![
            item(1, State::Paused, Some("libx264")),
            item(2, State::Running, Some("h264_nvenc")),
            item(3, State::Cancelling, Some("h264_nvenc")),
            item(4, State::Waiting, Some("libx264")),
            item(5, State::Waiting, Some("h264_nvenc")),
        ];
        assert!(next_to_start(&items, Limits::default()).is_empty());
        assert_eq!(next_to_start(&items, Limits { software: 2, hardware: 3 }), vec![4, 5]);
    }

    #[test]
    fn ignores_items_that_are_not_waiting_or_have_no_plan() {
        let mut no_plan = item(2, State::Waiting, None);
        no_plan.plan = None;
        let items = vec![
            item(1, State::Probing, Some("libx264")),
            no_plan,
            item(3, State::Done, Some("libx264")),
            item(4, State::Waiting, None),
        ];
        assert_eq!(next_to_start(&items, Limits::default()), vec![4], "remux counts as software");
    }

    #[test]
    fn zero_limit_still_runs_one_job() {
        let items = vec![item(1, State::Waiting, Some("libx264"))];
        assert_eq!(next_to_start(&items, Limits { software: 0, hardware: 0 }), vec![1]);
    }

    #[test]
    fn reserves_outputs_of_jobs_in_flight_only() {
        let items = vec![
            item(1, State::Running, Some("libx264")),
            item(2, State::Waiting, Some("libx264")),
            item(3, State::Done, Some("libx264")),
        ];
        let r = reserved_paths(&items);
        assert_eq!(r.len(), 2);
        assert!(r.contains(&PathBuf::from("in1.p.mp4")));
        assert!(r.contains(&PathBuf::from("in1.p.partial.mp4")));
    }

    #[test]
    fn recover_restarts_interrupted_runs_once_then_fails_them() {
        let mut items = vec![
            item(1, State::Running, Some("libx264")),
            item(2, State::Paused, Some("libx264")),
            item(3, State::Cancelling, Some("libx264")),
            item(4, State::Waiting, Some("libx264")),
            item(5, State::Done, Some("libx264")),
        ];
        items[1].interruptions = MAX_INTERRUPTIONS - 1;
        items[3].message = Some("note".into());

        let partials = recover(&mut items);
        assert_eq!(
            partials,
            vec![PathBuf::from("in1.p.partial.mp4"), PathBuf::from("in2.p.partial.mp4"), PathBuf::from("in3.p.partial.mp4")]
        );

        assert_eq!(items[0].state, State::Probing);
        assert_eq!(items[0].interruptions, 1);
        assert!(items[0].output.is_none() && items[0].plan.is_none());
        assert!(items[0].message.as_deref().unwrap().starts_with("Restarted"));

        assert_eq!(items[1].state, State::Failed);
        assert!(items[1].message.as_deref().unwrap().contains("Retry"));

        assert_eq!(items[2].state, State::Cancelled);
        assert_eq!(items[3].state, State::Probing);
        assert_eq!(items[3].message.as_deref(), Some("note"), "keeps an earlier note");
        assert_eq!(items[4].state, State::Done, "finished items are untouched");
        assert!(items[4].output.is_some());
    }

    #[test]
    fn overrides_change_only_what_they_set() {
        let p = crate::profiles::load("share-720p-h264").unwrap();
        assert_eq!(Overrides::default().apply(&p).video.quality, p.video.quality);
        let o = Overrides { quality: Some(80), max_short_side: Some(0), ..Default::default() };
        let q = o.apply(&p);
        assert_eq!(q.video.quality, 80);
        assert_eq!(q.limits.max_short_side, None, "keep source resolution");
        assert_eq!(q.limits.max_fps, p.limits.max_fps);
        let q = Overrides { max_short_side: Some(1080), ..Default::default() }.apply(&p);
        assert_eq!(q.limits.max_short_side, Some(1080));
    }

    #[test]
    fn step_and_aspect_overrides() {
        let p = crate::profiles::load("share-720p-h264").unwrap();
        let o = Overrides {
            steps: [("denoise".to_string(), Mode::On), ("bogus".to_string(), Mode::On)].into(),
            target_dar: Some("4:3".into()),
            ..Default::default()
        };
        let q = o.apply(&p);
        assert_eq!(q.mode("denoise"), Mode::On);
        assert_eq!(q.mode("aspect"), Mode::On, "a picked ratio turns the aspect step on");
        assert_eq!(q.step("aspect").unwrap().params["targetDar"], "4:3");
        assert!(q.step("bogus").is_none(), "unknown ids are ignored");
        crate::profiles::validate(&q).unwrap();
        // "Looks right as it is": aspect off wins over a stale ratio.
        let o = Overrides { steps: [("aspect".to_string(), Mode::Off)].into(), target_dar: Some("4:3".into()), ..Default::default() };
        assert_eq!(o.apply(&p).mode("aspect"), Mode::Off);
    }

    #[test]
    fn state_groups() {
        assert!(State::Paused.is_active() && !State::Waiting.is_active());
        assert!(State::Kept.is_finished() && !State::Cancelling.is_finished());
        assert!(State::Skipped.can_replan() && !State::Done.can_replan() && !State::Running.can_replan());
        assert!(State::Cancelled.can_retry() && !State::Done.can_retry());
    }
}
