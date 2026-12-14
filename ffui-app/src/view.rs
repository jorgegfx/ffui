//! Core data → what the screens show. No UI state here: plain conversions.

use std::path::Path;

use ffui_core::capabilities::Capabilities;
use ffui_core::diagnostics::{self, CellStatus, StepStatus};
use ffui_core::locator::Binaries;
use ffui_core::probe::MediaInfo;
use ffui_core::aspect;
use ffui_core::profiles::{Library, Profile, Source};
use ffui_core::steps::{self, Mode};
use ffui_core::queue::{Item, Overrides, State};
use ffui_core::resolver::{self, PlanKind};
use ffui_core::runner;
use slint::{ModelRc, SharedString, VecModel};

use crate::{CapCell, CapRow, Chip, FileDetail, FileRow, KeyValue, ProfileRow, StepRow, StepToggle, StreamRow};

pub fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn strings(v: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    model(v.into_iter().map(SharedString::from).collect())
}

fn kv(key: &str, value: impl Into<String>) -> KeyValue {
    KeyValue { key: key.into(), value: value.into().into() }
}

fn chip(text: impl Into<String>, kind: &str) -> Chip {
    Chip { text: text.into().into(), kind: kind.into() }
}

// --- per-file overrides ------------------------------------------------------------

pub const QUALITY_CHOICES: &[(&str, Option<u32>)] = &[
    ("Profile default", None),
    ("Smaller file (45)", Some(45)),
    ("Balanced (60)", Some(60)),
    ("Better (70)", Some(70)),
    ("High (80)", Some(80)),
    ("Very high (90)", Some(90)),
];

pub const RESOLUTION_CHOICES: &[(&str, Option<u32>)] = &[
    ("Profile default", None),
    ("Keep source", Some(0)),
    ("2160p", Some(2160)),
    ("1440p", Some(1440)),
    ("1080p", Some(1080)),
    ("720p", Some(720)),
    ("480p", Some(480)),
];

pub fn choice_labels(c: &[(&str, Option<u32>)]) -> ModelRc<SharedString> {
    strings(c.iter().map(|(l, _)| l.to_string()))
}

/// `base` (the file's current overrides) with quality and resolution from the combos.
pub fn overrides_from(quality_index: i32, resolution_index: i32, base: &Overrides) -> Overrides {
    let pick = |c: &[(&str, Option<u32>)], i: i32| c.get(i.max(0) as usize).and_then(|(_, v)| *v);
    Overrides {
        quality: pick(QUALITY_CHOICES, quality_index),
        max_short_side: pick(RESOLUTION_CHOICES, resolution_index),
        ..base.clone()
    }
}

/// Labels of the per-file step combo, in `StepToggle::choice` order.
pub const STEP_CHOICES: &[&str] = &["As in profile", "Auto", "On", "Off"];

pub fn step_choice_labels() -> ModelRc<SharedString> {
    strings(STEP_CHOICES.iter().map(|s| s.to_string()))
}

fn choice_mode(choice: i32) -> Option<Mode> {
    match choice {
        1 => Some(Mode::Auto),
        2 => Some(Mode::On),
        3 => Some(Mode::Off),
        _ => None,
    }
}

/// `base` with step `id` set to combo choice `choice` (0 = back to the profile's mode).
pub fn with_step(base: &Overrides, id: &str, choice: i32) -> Overrides {
    let mut o = base.clone();
    match choice_mode(choice) {
        Some(m) => {
            o.steps.insert(id.to_string(), m);
        }
        None => {
            o.steps.remove(id);
        }
    }
    o
}

/// `base` with the aspect picked in "Looks stretched?": a ratio, or `None` = as it is.
pub fn with_aspect(base: &Overrides, dar: Option<&str>) -> Overrides {
    let mut o = base.clone();
    match dar {
        Some(d) => {
            o.target_dar = Some(d.to_string());
            if o.steps.get("aspect") == Some(&Mode::Off) {
                o.steps.remove("aspect");
            }
        }
        None => {
            o.target_dar = None;
            o.steps.insert("aspect".into(), Mode::Off);
        }
    }
    o
}

fn step_toggles(profile: Option<&Profile>, o: &Overrides) -> Vec<StepToggle> {
    steps::IDS
        .iter()
        .map(|id| {
            let pm = profile.map_or(Mode::Off, |p| p.mode(id));
            let choice = match o.steps.get(*id) {
                Some(Mode::Auto) => 1,
                Some(Mode::On) => 2,
                Some(Mode::Off) => 3,
                None => 0,
            };
            StepToggle {
                id: (*id).into(),
                name: steps::label(id).into(),
                profile_mode: format!("profile: {}", pm.as_str()).into(),
                choice,
            }
        })
        .collect()
}

pub fn override_indices(o: &Overrides) -> (i32, i32) {
    let find = |c: &[(&str, Option<u32>)], v: Option<u32>| c.iter().position(|(_, x)| *x == v).unwrap_or(0) as i32;
    (find(QUALITY_CHOICES, o.quality), find(RESOLUTION_CHOICES, o.max_short_side))
}

// --- queue rows ----------------------------------------------------------------------

pub fn file_row(it: &Item, profile_name: &str, thumb: Option<slint::Image>) -> FileRow {
    FileRow {
        id: it.id as i32,
        name: it.input.file_name().unwrap_or_default().to_string_lossy().to_string().into(),
        state: it.state.as_str().into(),
        percent: it.progress.as_ref().map_or(0.0, |p| p.percent as f32),
        status: status(it).into(),
        output: it.output.as_ref().map(|o| o.display().to_string()).unwrap_or_default().into(),
        profile: profile_name.into(),
        has_thumb: thumb.is_some(),
        thumb: thumb.unwrap_or_default(),
        info: it.media.as_ref().map(media_line).unwrap_or_default().into(),
        plan_line: plan_line(it).into(),
        chips: model(chips(it)),
        has_log: it.log.as_ref().is_some_and(|l| l.exists()),
    }
}

/// "0:42 · 1920×1080 · h264 · 30 fps · 52.1 MB"
pub fn media_line(m: &MediaInfo) -> String {
    let mut parts = vec![fmt_duration(m.duration_sec)];
    if let Some(v) = &m.video {
        let (w, h) = v.display_size();
        parts.push(format!("{w}×{h}"));
        parts.push(v.codec.clone());
        parts.push(format!("{} fps", fmt_num(v.fps)));
    } else {
        parts.push("no video".into());
    }
    if let Some(a) = m.audio.first() {
        parts.push(format!("{} {}ch", a.codec, a.channels));
    }
    parts.push(fmt_mb(m.size_bytes));
    parts.join(" · ")
}

fn plan_line(it: &Item) -> String {
    let Some(p) = &it.plan else { return String::new() };
    if !matches!(it.state, State::Waiting | State::Running | State::Paused | State::Cancelling | State::Done) {
        return String::new();
    }
    let what = match p.kind {
        PlanKind::Encode => p.encoder.clone().unwrap_or_default(),
        PlanKind::Remux => "remux (video copied)".into(),
        PlanKind::Skip => return String::new(),
    };
    match (it.state, p.estimate) {
        (State::Done, _) | (_, None) => what,
        (_, Some((lo, hi))) => format!("{what} → about {}", fmt_range(lo, hi)),
    }
}

fn chips(it: &Item) -> Vec<Chip> {
    let mut c = Vec::new();
    if let Some(v) = it.media.as_ref().and_then(|m| m.video.as_ref()) {
        if v.hdr {
            c.push(chip("HDR", "info"));
        }
        if v.field_order.as_deref().is_some_and(|f| !matches!(f, "progressive" | "unknown")) {
            c.push(chip("interlaced", "info"));
        }
    }
    if it.overrides.quality.is_some() {
        c.push(chip("custom quality", "info"));
    }
    if it.overrides.max_short_side.is_some() {
        c.push(chip("custom resolution", "info"));
    }
    if !it.overrides.steps.is_empty() {
        c.push(chip("custom steps", "info"));
    }
    if let Some(d) = &it.overrides.target_dar {
        c.push(chip(format!("aspect {d}"), "info"));
    }
    match it.state {
        State::Skipped => c.push(chip("skipped", "info")),
        State::Kept => c.push(chip("kept original", "warn")),
        State::Done if it.result.as_ref().is_some_and(|r| !r.issues.is_empty()) => {
            c.push(chip("verification problems", "error"))
        }
        _ => {}
    }
    if let Some(p) = &it.plan {
        if p.kind == PlanKind::Remux && it.state != State::Skipped {
            c.push(chip("remux only", "info"));
        }
        for w in &p.warnings {
            c.push(chip(w.clone(), "warn"));
        }
    }
    c
}

fn status(it: &Item) -> String {
    let note = it.message.clone().unwrap_or_default();
    let with_note = |s: String| match (note.is_empty(), s.is_empty()) {
        (true, _) => s,
        (false, true) => note.clone(),
        (false, false) => format!("{note}\n{s}"),
    };
    match it.state {
        State::Probing => with_note(match (&it.activity, &it.media) {
            (Some(a), _) => a.clone(),
            (None, Some(_)) => "Waiting for capability detection…".into(),
            (None, None) => "Reading file…".into(),
        }),
        State::Waiting => with_note(match &it.plan {
            Some(p) if !p.reasons.is_empty() => format!("Waiting for a free slot · {}", p.reasons.join("; ")),
            _ => "Waiting for a free slot".into(),
        }),
        State::Running | State::Paused => {
            let Some(pr) = &it.progress else { return String::new() };
            if pr.finalizing {
                return "Checking the output…".into();
            }
            let pass = if pr.passes > 1 { format!("Pass {} of {}  ·  ", pr.pass, pr.passes) } else { String::new() };
            let speed = pr.speed.map_or(String::new(), |s| format!("  ·  {s:.2}x"));
            let eta = pr.eta_sec.map_or(String::new(), |e| format!("  ·  ETA {}", fmt_duration(e)));
            format!("{pass}{:.1}%{speed}{eta}", pr.percent)
        }
        State::Cancelling => "Cancelling…".into(),
        State::Done => {
            let Some(r) = &it.result else { return String::new() };
            let mut s = format!("{} → {} ({:.0}% saved)", fmt_mb(r.in_size), fmt_mb(r.out_size), saved(r.in_size, r.out_size));
            if !r.issues.is_empty() {
                s.push_str(&format!("\nVerification found problems:\n  - {}", r.issues.join("\n  - ")));
            }
            s
        }
        State::Kept => it.result.as_ref().map_or(String::new(), |r| {
            format!(
                "Kept the original: the output ({}) wasn't smaller than the input ({}), so it was deleted",
                fmt_mb(r.out_size),
                fmt_mb(r.in_size)
            )
        }),
        State::Skipped => format!("Nothing to do: {note}"),
        State::Failed | State::Cancelled => note,
    }
}

// --- file detail ---------------------------------------------------------------------

pub fn detail(it: &Item, ffmpeg: Option<&Path>, profile: Option<&Profile>) -> FileDetail {
    let mut general = Vec::new();
    let mut streams = Vec::new();
    if let Some(m) = &it.media {
        general.push(kv("Size", fmt_mb(m.size_bytes)));
        general.push(kv("Duration", fmt_duration(m.duration_sec)));
        general.push(kv("Container", m.container.clone()));
        if m.bitrate_k > 0 {
            general.push(kv("Overall bitrate", format!("{} kb/s", m.bitrate_k)));
        }
        if m.chapters > 0 {
            general.push(kv("Chapters", m.chapters.to_string()));
        }
        if let Some(v) = &m.video {
            let mut t = v.codec.clone();
            if let Some(p) = &v.profile {
                t.push_str(&format!(" ({p})"));
            }
            t.push_str(&format!(" · {}×{}", v.width, v.height));
            let (dw, dh) = v.display_size();
            if (dw, dh) != (v.width, v.height) {
                t.push_str(&format!(" (shown as {dw}×{dh})"));
            }
            t.push_str(&format!(" · {} fps · {} {}-bit", fmt_num(v.fps), v.pix_fmt, v.bit_depth));
            if v.bitrate_k > 0 {
                t.push_str(&format!(" · {} kb/s", v.bitrate_k));
            }
            if v.hdr {
                t.push_str(&format!(
                    " · HDR ({} / {})",
                    v.color_transfer.as_deref().unwrap_or("?"),
                    v.color_primaries.as_deref().unwrap_or("?")
                ));
            }
            if v.rotation != 0 {
                t.push_str(&format!(" · rotated {}°", v.rotation));
            }
            if let Some(f) = v.field_order.as_deref().filter(|f| *f != "progressive") {
                t.push_str(&format!(" · field order {f}"));
            }
            if let (Some(sar), Some(dar)) = (&v.sar, &v.dar) {
                t.push_str(&format!(" · SAR {sar} DAR {dar}"));
            }
            streams.push(StreamRow { kind: format!("#{} video", v.index).into(), text: t.into() });
        }
        for a in &m.audio {
            let mut t = format!("{} · {} ch · {} Hz", a.codec, a.channels, a.sample_rate);
            if a.bitrate_k > 0 {
                t.push_str(&format!(" · {} kb/s", a.bitrate_k));
            }
            if let Some(l) = &a.language {
                t.push_str(&format!(" · {l}"));
            }
            streams.push(StreamRow { kind: format!("#{} audio", a.index).into(), text: t.into() });
        }
        for s in &m.subtitles {
            let t = format!(
                "{} · {}{}",
                s.codec,
                if s.image_based { "image" } else { "text" },
                s.language.as_ref().map(|l| format!(" · {l}")).unwrap_or_default()
            );
            streams.push(StreamRow { kind: format!("#{} subtitle", s.index).into(), text: t.into() });
        }
        if m.other_streams > 0 {
            streams.push(StreamRow { kind: "other".into(), text: format!("{} data / cover-art stream(s)", m.other_streams).into() });
        }
    } else {
        general.push(kv("Info", if it.state == State::Probing { "Reading file…" } else { "Not available (file missing or unreadable)" }));
    }

    let mut result = Vec::new();
    if let Some(r) = &it.result {
        result.push(kv("Input", fmt_mb(r.in_size)));
        result.push(kv("Output", fmt_mb(r.out_size)));
        result.push(kv("Saved", format!("{:.0}%", saved(r.in_size, r.out_size))));
        if it.state == State::Done {
            let v = if r.issues.is_empty() { "passed".to_string() } else { r.issues.join("\n") };
            result.push(kv("Verification", v));
        }
    }
    if let (Some(msg), true) = (&it.message, matches!(it.state, State::Failed | State::Cancelled | State::Skipped)) {
        result.push(kv("Message", msg.clone()));
    }
    if let Some(l) = it.log.as_ref().filter(|l| l.exists()) {
        result.push(kv("Log", l.display().to_string()));
    }
    if let Some(o) = &it.output {
        result.push(kv(if it.state == State::Done { "Written to" } else { "Will write" }, o.display().to_string()));
    }

    let (plan_title, reasons, warnings, command) = match &it.plan {
        Some(p) if it.state != State::Probing => {
            let mut title = match p.kind {
                PlanKind::Encode => format!("Encode with {}", p.encoder.as_deref().unwrap_or("?")),
                PlanKind::Remux => "Remux: the video is copied, only streams change".into(),
                PlanKind::Skip => "Skip: already within every limit of the profile".into(),
            };
            if let Some((lo, hi)) = p.estimate {
                title.push_str(&format!(" · estimated {}", fmt_range(lo, hi)));
            }
            let command = match (ffmpeg, p.kind) {
                (Some(ff), PlanKind::Encode | PlanKind::Remux) => {
                    // Show the final name, not the .partial one the runner writes first, and
                    // drop the machine-readable progress the app reads.
                    let mut args = without_progress(&p.args);
                    if let (Some(last), Some(out)) = (args.last_mut(), &it.output)
                        && Path::new(last.as_str()) == runner::partial_path(out)
                    {
                        *last = out.to_string_lossy().into_owned();
                    }
                    // Passes that run first (stabilization, two-pass encode) come before it.
                    let mut lines: Vec<String> =
                        p.passes.iter().map(|a| resolver::command_line(ff, &without_progress(a))).collect();
                    lines.push(resolver::command_line(ff, &args));
                    if lines.len() > 1 {
                        lines.insert(0, "# run in an empty folder (the passes share work files)".into());
                    }
                    lines.join("\n")
                }
                _ => String::new(),
            };
            (title, p.reasons.clone(), p.warnings.clone(), command)
        }
        _ => Default::default(),
    };

    FileDetail {
        id: it.id as i32,
        name: it.input.file_name().unwrap_or_default().to_string_lossy().to_string().into(),
        path: it.input.display().to_string().into(),
        state: it.state.as_str().into(),
        general: model(general),
        streams: model(streams),
        plan_title: plan_title.into(),
        reasons: strings(reasons),
        warnings: strings(warnings),
        command: command.into(),
        result: model(result),
        can_override: !it.state.is_active() && it.state != State::Done,
        steps: model(step_toggles(profile, &it.overrides)),
        aspect_note: aspect_note(it).into(),
        can_preview: it.media.as_ref().is_some_and(|m| m.video.is_some()) && it.plan.is_some(),
    }
}

fn aspect_note(it: &Item) -> String {
    if let Some(d) = &it.overrides.target_dar {
        return format!("shown as {d} (your choice)");
    }
    if it.overrides.steps.get("aspect") == Some(&Mode::Off) {
        return "aspect kept as it is (your choice)".into();
    }
    let Some(v) = it.media.as_ref().and_then(|m| m.video.as_ref()) else { return String::new() };
    let a = aspect::check(v);
    if a.reason.is_empty() { format!("shown as {}", aspect::ratio_label(a.shown)) } else { a.reason }
}

/// "Preview 1.9 MB for 10 s → about 41 MB for the whole file · reasons"
pub fn preview_info(p: &ffui_core::preview::Preview, full_duration_sec: f64) -> String {
    let mut s = format!("Preview {} for {:.0} s", fmt_mb(p.out_size), p.window.len_sec);
    if full_duration_sec > p.window.len_sec {
        s.push_str(&format!(" → about {} for the whole file", fmt_mb(p.projected_size(full_duration_sec))));
    }
    s.push_str(&format!(" · from {}", fmt_duration(p.window.start_sec)));
    if !p.plan.reasons.is_empty() {
        s.push_str(&format!("\n{}", p.plan.reasons.join("; ")));
    }
    s
}

/// `args` without `-nostats` and `-progress <url>`, which only the app needs.
pub fn without_progress(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-nostats" => {}
            "-progress" => {
                it.next();
            }
            _ => out.push(a.clone()),
        }
    }
    out
}

// --- profiles ------------------------------------------------------------------------

pub fn profile_rows(lib: &Library, caps: Option<&Capabilities>, default_id: &str) -> Vec<ProfileRow> {
    lib.entries()
        .iter()
        .map(|e| {
            let p = &e.profile;
            let (badge, badge_text) = match caps {
                None => ("unknown", "Checking which encoders work…".to_string()),
                Some(c) => match resolver::choose_encoder(p, c) {
                    (None, _) => ("none", format!("No usable encoder for {} on this machine", p.video.codecs.join(", "))),
                    (Some(ch), w) if !w.is_empty() => ("fallback", format!("Will use {}: {}", ch.encoder, w.join("; "))),
                    (Some(ch), _) => ("ready", format!("Uses {}", ch.encoder)),
                },
            };
            ProfileRow {
                id: p.id.as_str().into(),
                name: p.name.as_str().into(),
                category: p.category.as_str().into(),
                source: match e.source {
                    Source::BuiltIn => "default",
                    Source::Modified => "default (modified)",
                    Source::User => "user",
                }
                .into(),
                badge: badge.into(),
                badge_text: badge_text.into(),
                summary: profile_summary(p).into(),
                is_default: p.id == default_id,
            }
        })
        .collect()
}

pub fn profile_summary(p: &Profile) -> String {
    let mut s = vec![format!("{} quality {}", p.video.codecs.join("/").to_uppercase(), p.video.quality)];
    if let Some(n) = p.limits.max_short_side {
        s.push(format!("≤{n}p"));
    }
    if let Some(f) = p.limits.max_fps {
        s.push(format!("≤{} fps", fmt_num(f)));
    }
    if let Some(r) = p.limits.max_bitrate_ratio {
        s.push(format!("≤{:.0}% of source bitrate", r * 100.0));
    }
    if p.audio.codec == "copy" {
        s.push("audio copied".into());
    } else {
        s.push(format!("audio {} {}k {}ch", p.audio.codec, p.audio.bitrate_k, p.audio.max_channels));
    }
    s.push(p.container.format.to_uppercase());
    s.join(" · ")
}

// --- capabilities --------------------------------------------------------------------

pub fn ffmpeg_info(bins: &Binaries, caps: Option<&Capabilities>) -> Vec<KeyValue> {
    let mut v = vec![kv("FFmpeg", bins.ffmpeg.display().to_string()), kv("Version", bins.version.clone())];
    if let Some(w) = bins.version_warning() {
        v.push(kv("Warning", w));
    }
    v.push(kv("FFprobe", bins.ffprobe.display().to_string()));
    if let Some(c) = caps {
        v.push(kv("HW accelerators", if c.hwaccels.is_empty() { "none".into() } else { c.hwaccels.join(", ") }));
        v.push(kv("Detected", c.detected_at.clone()));
    }
    v
}

pub fn backend_labels() -> ModelRc<SharedString> {
    strings(diagnostics::BACKENDS.iter().map(|b| diagnostics::label(b).to_string()))
}

pub fn matrix(caps: &Capabilities) -> Vec<CapRow> {
    diagnostics::matrix(caps)
        .into_iter()
        .map(|row| CapRow {
            codec: diagnostics::label(&row.codec).into(),
            cells: model(
                row.cells
                    .into_iter()
                    .map(|c| {
                        let mut text = c.encoder.clone().unwrap_or_default();
                        if let Some(ms) = c.test_ms {
                            text.push_str(&format!(" {ms}ms"));
                        }
                        let mut tip = Vec::new();
                        if let Some(e) = &c.encoder {
                            tip.push(e.clone());
                        }
                        if let Some(ms) = c.test_ms {
                            tip.push(format!("test encode {ms} ms"));
                        }
                        match c.supports_10bit {
                            Some(true) => tip.push("10-bit works".into()),
                            Some(false) => tip.push("8-bit only".into()),
                            None => {}
                        }
                        if let Some(e) = &c.error {
                            tip.push(e.clone());
                        }
                        CapCell {
                            text: text.into(),
                            status: match c.status {
                                CellStatus::Works => "works",
                                CellStatus::Failed => "failed",
                                CellStatus::Untested => "untested",
                                CellStatus::Absent => "absent",
                            }
                            .into(),
                            tooltip: tip.join("\n").into(),
                        }
                    })
                    .collect(),
            ),
        })
        .collect()
}

pub fn steps(caps: &Capabilities) -> Vec<StepRow> {
    diagnostics::STEP_FILTERS
        .iter()
        .map(|s| {
            let (status, detail) = match diagnostics::step_status(caps, s) {
                StepStatus::Available => ("available", s.required.join(", ")),
                StepStatus::Fallback { using, missing } => {
                    ("fallback", format!("{} missing; falls back to {}", missing.join(", "), using.join(", ")))
                }
                StepStatus::Missing { missing } => ("missing", format!("needs {}", missing.join(", "))),
            };
            StepRow { name: s.label.into(), status: status.into(), detail: detail.into() }
        })
        .collect()
}

// --- formatting ----------------------------------------------------------------------

fn saved(in_size: u64, out_size: u64) -> f64 {
    100.0 - out_size as f64 * 100.0 / in_size.max(1) as f64
}

pub fn fmt_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_048_576.0)
}

fn fmt_range(lo: u64, hi: u64) -> String {
    let mb = |b: u64| b as f64 / 1_048_576.0;
    if mb(hi) < 10.0 { format!("{:.1}–{:.1} MB", mb(lo), mb(hi)) } else { format!("{:.0}–{:.0} MB", mb(lo), mb(hi)) }
}

pub fn fmt_duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn fmt_num(x: f64) -> String {
    if (x - x.round()).abs() < 0.01 { format!("{}", x.round() as i64) } else { format!("{x:.2}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_choices_round_trip() {
        for q in 0..QUALITY_CHOICES.len() as i32 {
            for r in 0..RESOLUTION_CHOICES.len() as i32 {
                assert_eq!(override_indices(&overrides_from(q, r, &Overrides::default())), (q, r));
            }
        }
        assert_eq!(
            overrides_from(0, 1, &Overrides::default()),
            Overrides { quality: None, max_short_side: Some(0), ..Default::default() }
        );
    }

    #[test]
    fn step_and_aspect_choices_keep_the_other_overrides() {
        let base = Overrides { quality: Some(70), ..Default::default() };
        let o = with_step(&base, "denoise", 2);
        assert_eq!((o.quality, o.steps["denoise"]), (Some(70), Mode::On));
        assert!(with_step(&o, "denoise", 0).steps.is_empty());
        let picked = with_aspect(&o, Some("4:3"));
        assert_eq!(picked.target_dar.as_deref(), Some("4:3"));
        let kept = with_aspect(&picked, None);
        assert_eq!((kept.target_dar.clone(), kept.steps["aspect"]), (None, Mode::Off));
        assert_eq!(overrides_from(0, 0, &kept).steps["denoise"], Mode::On, "combos keep step choices");
    }

    #[test]
    fn progress_flags_are_dropped_from_the_shown_command() {
        let a: Vec<String> = ["-y", "-nostats", "-progress", "pipe:1", "-i", "in.mp4"].map(String::from).to_vec();
        assert_eq!(without_progress(&a), ["-y", "-i", "in.mp4"]);
    }

    #[test]
    fn formats() {
        assert_eq!(fmt_duration(42.4), "0:42");
        assert_eq!(fmt_duration(3725.0), "1:02:05");
        assert_eq!(fmt_range(1_048_576, 3_145_728), "1.0–3.0 MB");
        assert_eq!(fmt_range(20 * 1_048_576, 31 * 1_048_576), "20–31 MB");
        assert_eq!(fmt_num(29.97), "29.97");
        assert_eq!(fmt_num(30.0), "30");
    }
}
