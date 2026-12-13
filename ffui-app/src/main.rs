//! M2 spike: drop (or add) files; each is probed, planned with the default profile and
//! encoded next to the input, one encode at a time.
//!
//! Proves the wiring the real app depends on:
//! 1. OS file drops reach the app (winit `DroppedFile` hook; Slint's `DropArea` doesn't
//!    receive OS drops with the winit backend).
//! 2. ffui-core on a tokio runtime feeds the Slint UI through throttled
//!    `upgrade_in_event_loop` calls without stalling the event loop.
//! 3. The widget style chosen in build.rs per target OS.
//!
//! The real queue (persistence, concurrency, per-file profiles) replaces this in phase 1/4.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ffui_core::capabilities::{self, Capabilities};
use ffui_core::locator::{self, Binaries};
use ffui_core::probe;
use ffui_core::profiles::{Library, Profile};
use ffui_core::resolver::{self, Plan, PlanKind};
use ffui_core::runner::{self, Event, Job, JobControl, Outcome, VerifyWith};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use slint::{ComponentHandle, Model, VecModel, Weak};
use tokio::sync::{OnceCell, Semaphore};

slint::include_modules!();

/// The spec's default profile for newly added files.
const DEFAULT_PROFILE: &str = "share-720p-h264";
/// Most progress updates sent to the UI per job per second.
const UI_UPDATE_EVERY: Duration = Duration::from_millis(250);
const MEDIA_EXTS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "mts", "m2ts", "3gp", "vob",
];

/// Everything a job task needs; shared across tasks.
struct Ctx {
    bins: Binaries,
    profile: Profile,
    caps: OnceCell<Capabilities>,
    /// One encode at a time (the real queue makes this configurable).
    run_slot: Semaphore,
    /// Running jobs by row index, for pause/resume/cancel.
    controls: Mutex<HashMap<usize, JobControl>>,
    /// Rows cancelled before their encode started.
    cancelled: Mutex<Vec<usize>>,
    ui: Weak<MainWindow>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Runtime::new()?;
    let bins = rt.block_on(locator::locate(None))?;
    let lib = Library::load_default();
    let profile = lib.get(DEFAULT_PROFILE)?;

    let ui = MainWindow::new()?;
    ui.set_header(
        format!(
            "Profile: {}  ·  FFmpeg {}  ·  style: {}",
            profile.name,
            bins.version,
            env!("FFUI_SLINT_STYLE")
        )
        .into(),
    );
    let rows = Rc::new(VecModel::<FileRow>::default());
    ui.set_files(rows.clone().into());

    let ctx = Arc::new(Ctx {
        bins,
        profile,
        caps: OnceCell::new(),
        run_slot: Semaphore::new(1),
        controls: Mutex::default(),
        cancelled: Mutex::default(),
        ui: ui.as_weak(),
    });
    // Start detection now (cached unless stale) so the first file doesn't wait for it.
    {
        let ctx = ctx.clone();
        rt.spawn(async move {
            let _ = caps(&ctx).await;
        });
    }

    let add = {
        let rows = rows.clone();
        let ctx = ctx.clone();
        let handle = rt.handle().clone();
        move |path: PathBuf| {
            for input in expand(&path) {
                let i = rows.row_count();
                rows.push(FileRow {
                    name: input.file_name().unwrap_or_default().to_string_lossy().to_string().into(),
                    state: "queued".into(),
                    percent: 0.0,
                    status: input.display().to_string().into(),
                    output: "".into(),
                });
                handle.spawn(process(ctx.clone(), i, input));
            }
        }
    };

    // File drops from the OS file manager.
    {
        let weak = ui.as_weak();
        let add = add.clone();
        ui.window().on_winit_window_event(move |_, ev| {
            let Some(ui) = weak.upgrade() else { return EventResult::Propagate };
            match ev {
                WindowEvent::HoveredFile(_) => ui.set_hovering(true),
                WindowEvent::HoveredFileCancelled => ui.set_hovering(false),
                WindowEvent::DroppedFile(p) => {
                    ui.set_hovering(false);
                    add(p.clone());
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }
    // "Add files…": the path that works everywhere, including Wayland.
    let add_for_test = add.clone();
    ui.on_add_files(move || {
        let picked = rfd::FileDialog::new()
            .add_filter("Video", MEDIA_EXTS)
            .add_filter("All files", &["*"])
            .pick_files()
            .unwrap_or_default();
        picked.into_iter().for_each(&add);
    });
    {
        let ctx = ctx.clone();
        ui.on_pause_or_resume(move |i| {
            let Some(ui) = ctx.ui.upgrade() else { return };
            let Some(row) = ui.get_files().row_data(i as usize) else { return };
            if let Some(c) = ctx.controls.lock().unwrap().get(&(i as usize)) {
                if row.state == "paused" { c.resume() } else { c.pause() }
            }
        });
    }
    {
        let ctx = ctx.clone();
        ui.on_cancel(move |i| {
            let i = i as usize;
            // Mark first: a job that starts right now sees it and stops itself.
            ctx.cancelled.lock().unwrap().push(i);
            let running = ctx.controls.lock().unwrap().get(&i).cloned();
            let Some(ui) = ctx.ui.upgrade() else { return };
            match running {
                Some(c) => {
                    c.cancel();
                    set_row(&ui, i, Some("cancelling"), None, None, None);
                }
                None => set_row(&ui, i, Some("cancelled"), None, Some("Cancelled before it started".into()), Some(String::new())),
            }
        });
    }
    ui.on_show_output(move |i| {
        if let Some(row) = rows.row_data(i as usize) {
            reveal(Path::new(row.output.as_str()));
        }
    });

    // Test hook: FFUI_SPIKE_ADD="a.mp4;b.mkv" adds files at startup and quits once
    // every row has finished, printing each row to stderr.
    let _autotest = slint::Timer::default();
    if let Some(list) = std::env::var_os("FFUI_SPIKE_ADD") {
        for p in std::env::split_paths(&list) {
            add_for_test(p);
        }
        let weak = ui.as_weak();
        _autotest.start(slint::TimerMode::Repeated, Duration::from_millis(200), move || {
            let Some(ui) = weak.upgrade() else { return };
            let rows = ui.get_files();
            let finished = |s: &str| matches!(s, "done" | "kept" | "skipped" | "cancelled" | "failed");
            if rows.iter().all(|r| finished(&r.state)) {
                for r in rows.iter() {
                    eprintln!("[{}] {}\n  {}\n  -> {}", r.state, r.name, r.status.replace('\n', "\n  "), r.output);
                }
                let _ = slint::quit_event_loop();
            }
        });
    }

    ui.run()?;
    // Leave nothing running behind the closed window; the runner deletes partial files.
    ctx.controls.lock().unwrap().values().for_each(JobControl::cancel);
    rt.shutdown_timeout(Duration::from_secs(12));
    Ok(())
}

/// A dropped folder adds the media files directly inside it (not recursive).
fn expand(path: &Path) -> Vec<PathBuf> {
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

async fn caps(ctx: &Ctx) -> Result<&Capabilities, String> {
    ctx.caps
        .get_or_try_init(|| async {
            capabilities::detect_cached(&ctx.bins, false)
                .await
                .map(|(c, _)| c)
                .map_err(|e| format!("capability detection failed: {e}"))
        })
        .await
}

/// Probe → plan → (wait for a slot) → encode → result, updating row `i` throughout.
async fn process(ctx: Arc<Ctx>, i: usize, input: PathBuf) {
    let post = |state: Option<&'static str>, percent: Option<f32>, status: Option<String>, output: Option<String>| {
        let _ = ctx.ui.upgrade_in_event_loop(move |ui| set_row(&ui, i, state, percent, status, output));
    };
    let fail = |msg: String| post(Some("failed"), None, Some(msg), None);

    post(Some("probing"), None, None, None);
    let caps = match caps(&ctx).await {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let media = match probe::probe(&ctx.bins.ffprobe, &input).await {
        Ok(m) => m,
        Err(e) => return fail(format!("not a readable media file: {e}")),
    };
    let p = &ctx.profile;
    let plan_for = |output: &Path| resolver::resolve(p, caps, &media, &input, &runner::partial_path(output));
    let output = runner::output_path(&input, None, &p.id, &p.container.format);
    let plan = match plan_for(&output) {
        Ok(plan) => plan,
        Err(e) => return fail(e.to_string()),
    };
    if plan.kind == PlanKind::Skip {
        return post(Some("skipped"), None, Some(format!("Nothing to do: {}", summary(&plan))), None);
    }
    post(Some("waiting"), None, Some(summary(&plan)), Some(output.display().to_string()));

    let _slot = ctx.run_slot.acquire().await.expect("semaphore is never closed");
    if ctx.cancelled.lock().unwrap().contains(&i) {
        return;
    }
    // An earlier job may have taken the name meanwhile: pick again, re-plan if it changed.
    let (output, plan) = match runner::output_path(&input, None, &p.id, &p.container.format) {
        o if o == output => (output, plan),
        o => match plan_for(&o) {
            Ok(plan) => (o, plan),
            Err(e) => return fail(e.to_string()),
        },
    };
    let log = runner::log_dir().map(|d| {
        let _ = std::fs::create_dir_all(&d);
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_millis());
        d.join(format!("{ms}-{i}.log"))
    });
    let job = Job {
        ffmpeg: ctx.bins.ffmpeg.clone(),
        args: plan.args.clone(),
        input: input.clone(),
        partial: runner::partial_path(&output),
        output: output.clone(),
        duration_sec: media.duration_sec,
        discard_if_not_smaller: p.discard_if_not_smaller,
        log: log.clone(),
        verify: Some(VerifyWith { ffprobe: ctx.bins.ffprobe.clone(), source: Some(media.clone()) }),
    };
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let (control, mut done) = match runner::start(job, Some(tx)) {
        Ok(x) => x,
        Err(e) => return fail(format!("could not start ffmpeg: {e}")),
    };
    ctx.controls.lock().unwrap().insert(i, control.clone());
    if ctx.cancelled.lock().unwrap().contains(&i) {
        control.cancel();
    }
    post(Some("running"), Some(0.0), None, Some(output.display().to_string()));

    let mut last = Instant::now() - UI_UPDATE_EVERY;
    let outcome = loop {
        tokio::select! {
            Some(ev) = events.recv() => match ev {
                Event::Progress(pr) => {
                    // Throttle here, on the tokio side, so the UI thread only wakes when needed.
                    if last.elapsed() < UI_UPDATE_EVERY {
                        continue;
                    }
                    last = Instant::now();
                    let speed = pr.speed.map_or(String::new(), |s| format!("  ·  {s:.2}x"));
                    let eta = pr.eta_sec.map_or(String::new(), |e| format!("  ·  ETA {}", fmt_duration(e)));
                    post(None, Some(pr.percent as f32), Some(format!("{:.1}%{speed}{eta}", pr.percent)), None);
                }
                Event::Paused => post(Some("paused"), None, None, None),
                Event::Resumed => post(Some("running"), None, None, None),
                Event::Cancelling => post(Some("cancelling"), None, None, None),
            },
            res = &mut done => break res,
        }
    };
    ctx.controls.lock().unwrap().remove(&i);

    let log_note = log.map(|l| format!("\nFull log: {}", l.display())).unwrap_or_default();
    match outcome {
        Ok(Outcome::Done { output, in_size, out_size, verification }) => {
            let saved = 100.0 - out_size as f64 * 100.0 / in_size.max(1) as f64;
            let mut status = format!("{} → {} ({saved:.0}% saved)", fmt_mb(in_size), fmt_mb(out_size));
            if let Some(v) = verification.filter(|v| !v.ok()) {
                status.push_str(&format!("\nVerification found problems:\n  - {}", v.issues.join("\n  - ")));
            }
            post(Some("done"), Some(100.0), Some(status), Some(output.display().to_string()));
        }
        Ok(Outcome::KeptOriginal { in_size, out_size }) => post(
            Some("kept"),
            None,
            Some(format!(
                "Kept the original: the output ({}) wasn't smaller than the input ({}), so it was deleted",
                fmt_mb(out_size),
                fmt_mb(in_size)
            )),
            Some(String::new()),
        ),
        Ok(Outcome::Cancelled) => post(Some("cancelled"), None, Some("Cancelled; partial output deleted".into()), Some(String::new())),
        Ok(Outcome::Failed { message, stderr_tail }) => {
            let hint = runner::explain_error(&stderr_tail).map(|h| format!("{h}\n")).unwrap_or_default();
            fail(format!("{hint}{message}{log_note}"))
        }
        Err(e) => fail(format!("internal error: {e}")),
    }
}

fn set_row(ui: &MainWindow, i: usize, state: Option<&str>, percent: Option<f32>, status: Option<String>, output: Option<String>) {
    let rows = ui.get_files();
    let Some(mut row) = rows.row_data(i) else { return };
    // After Cancel, a late update must not flip the row back to an active state.
    let active = |s: &str| matches!(s, "probing" | "waiting" | "running" | "paused");
    if matches!(row.state.as_str(), "cancelling" | "cancelled") && state.is_none_or(active) {
        return;
    }
    if let Some(s) = state {
        row.state = s.into();
    }
    if let Some(p) = percent {
        row.percent = p;
    }
    if let Some(s) = status {
        row.status = s.into();
    }
    if let Some(o) = output {
        row.output = o.into();
    }
    rows.set_row_data(i, row);
}

/// "Encode with h264_nvenc: resolution 1920x1080 -> 1280x720; …" plus warnings.
fn summary(plan: &Plan) -> String {
    let mut s = match plan.kind {
        PlanKind::Encode => format!("Encode with {}", plan.encoder.as_deref().unwrap_or("?")),
        PlanKind::Remux => "Remux (video copied)".to_string(),
        PlanKind::Skip => "already within every limit of the profile".to_string(),
    };
    if !plan.reasons.is_empty() {
        s.push_str(": ");
        s.push_str(&plan.reasons.join("; "));
    }
    for w in &plan.warnings {
        s.push_str(&format!("\n⚠ {w}"));
    }
    s
}

/// Open the OS file manager with `path` selected.
fn reveal(path: &Path) {
    #[cfg(windows)]
    let result = {
        // explorer.exe does its own command-line parsing: it needs `/select,"C:\a b\c.mp4"`.
        // `Command::arg` would quote the whole argument (`"/select,C:\a b\c.mp4"`) when the
        // path has spaces, and explorer then ignores it and opens Documents.
        use std::os::windows::process::CommandExt;
        let mut arg = std::ffi::OsString::from("/select,\"");
        arg.push(path);
        arg.push("\"");
        std::process::Command::new("explorer").raw_arg(arg).spawn()
    };
    #[cfg(not(windows))]
    let result = if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg("-R").arg(path).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(path.parent().unwrap_or(path)).spawn()
    };
    if let Err(e) = result {
        eprintln!("could not open the file manager: {e}");
    }
}

fn fmt_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_048_576.0)
}

fn fmt_duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}
