//! Runner: execute one plan with ffmpeg, report progress, cancel / pause / resume.
//!
//! ffmpeg writes to `<name>.partial.<ext>`; only a successful job is renamed to the final
//! name, so a crash never leaves a half file that looks finished. Inputs are never
//! overwritten.

use serde::Serialize;
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::probe::MediaInfo;
use crate::process::ff_command;
use crate::verify::{self, Verification};

/// After `q`, how long ffmpeg gets to finalize before it is terminated…
pub const CANCEL_GRACE: Duration = Duration::from_secs(3);
/// …and how long after the cancel request it is killed outright.
pub const CANCEL_KILL: Duration = Duration::from_secs(10);
/// stderr lines kept in memory for the failure message (the log has everything).
const STDERR_TAIL: usize = 40;

#[derive(Debug, Clone)]
pub struct Job {
    pub ffmpeg: PathBuf,
    /// `Plan::args`; must write to `partial`.
    pub args: Vec<String>,
    pub input: PathBuf,
    pub partial: PathBuf,
    pub output: PathBuf,
    /// Media duration being written, for percent and ETA.
    pub duration_sec: f64,
    pub discard_if_not_smaller: bool,
    /// Full stderr goes here when set.
    pub log: Option<PathBuf>,
    /// Check stream lengths in the finished file (against `duration_sec`) before renaming it.
    pub verify: Option<VerifyWith>,
}

#[derive(Debug, Clone)]
pub struct VerifyWith {
    pub ffprobe: PathBuf,
    /// Probe result of the input: an audio/video gap it already had isn't reported.
    pub source: Option<MediaInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub percent: f64,
    pub out_time_sec: f64,
    pub fps: Option<f64>,
    /// Encoding speed as a multiple of real time (1.5 = "1.5x").
    pub speed: Option<f64>,
    pub total_size: Option<u64>,
    pub eta_sec: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum Event {
    Progress(Progress),
    Paused,
    Resumed,
    /// Cancel requested; ffmpeg is being stopped.
    Cancelling,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum Outcome {
    /// The output is kept even when `verification` found issues; the caller decides
    /// how to surface them.
    Done { output: PathBuf, in_size: u64, out_size: u64, verification: Option<Verification> },
    /// `discardIfNotSmaller`: the output was not smaller, so it was deleted.
    KeptOriginal { in_size: u64, out_size: u64 },
    Cancelled,
    Failed { message: String, stderr_tail: String },
}

#[derive(Debug, Clone, Copy)]
enum Control {
    Pause,
    Resume,
    Cancel,
}

/// Handle to a running job. Cheap to clone; dropping every handle doesn't stop the job.
#[derive(Debug, Clone)]
pub struct JobControl {
    tx: mpsc::UnboundedSender<Control>,
    pid: Option<u32>,
}

impl JobControl {
    pub fn pause(&self) {
        let _ = self.tx.send(Control::Pause);
    }
    pub fn resume(&self) {
        let _ = self.tx.send(Control::Resume);
    }
    pub fn cancel(&self) {
        let _ = self.tx.send(Control::Cancel);
    }
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }
}

/// Spawn ffmpeg for `job`. Progress and state changes go to `events` (if any); the
/// returned task resolves to the job's outcome.
pub fn start(job: Job, events: Option<mpsc::UnboundedSender<Event>>) -> io::Result<(JobControl, JoinHandle<Outcome>)> {
    let mut child = ff_command(&job.ffmpeg).args(&job.args).spawn()?;
    let pid = child.id();
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        let outcome = drive(&mut child, pid, &job, rx, events).await;
        if !matches!(outcome, Outcome::Done { .. }) {
            let _ = std::fs::remove_file(&job.partial);
        }
        outcome
    });
    Ok((JobControl { tx, pid }, handle))
}

async fn drive(
    child: &mut tokio::process::Child,
    pid: Option<u32>,
    job: &Job,
    mut control: mpsc::UnboundedReceiver<Control>,
    events: Option<mpsc::UnboundedSender<Event>>,
) -> Outcome {
    let send = |e: Event| {
        if let Some(tx) = &events {
            let _ = tx.send(e);
        }
    };
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("ff_command pipes stdout");
    let stderr = child.stderr.take().expect("ff_command pipes stderr");
    let stderr_task = tokio::spawn(collect_stderr(stderr, job.log.clone()));

    let mut lines = BufReader::new(stdout).lines();
    let mut parser = ProgressParser::new(job.duration_sec);
    let mut paused = false;
    let mut cancelled = false;
    let mut control_open = true;

    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(l)) => {
                    if let Some(p) = parser.feed(&l) {
                        send(Event::Progress(p));
                    }
                }
                _ => break, // stdout closed: ffmpeg is exiting
            },
            c = control.recv(), if control_open => match c {
                None => control_open = false,
                Some(Control::Pause) if !paused => {
                    if let Some(pid) = pid
                        && set_suspended(pid, true).is_ok() {
                            paused = true;
                            send(Event::Paused);
                        }
                }
                Some(Control::Resume) if paused => {
                    if let Some(pid) = pid {
                        let _ = set_suspended(pid, false);
                    }
                    paused = false;
                    send(Event::Resumed);
                }
                Some(Control::Cancel) => {
                    cancelled = true;
                    send(Event::Cancelling);
                    if paused
                        && let Some(pid) = pid {
                            let _ = set_suspended(pid, false);
                        }
                    break;
                }
                Some(_) => {}
            },
        }
    }

    let status = if cancelled {
        // Keep draining stdout so ffmpeg never blocks on a full pipe while finalizing.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        stop_gracefully(child, pid, stdin.take()).await
    } else {
        drop(stdin);
        child.wait().await
    };
    let tail = stderr_task.await.unwrap_or_default();

    if cancelled {
        return Outcome::Cancelled;
    }
    match status {
        Ok(s) if s.success() => finish(job).await,
        Ok(s) => Outcome::Failed {
            message: explain_error(&tail)
                .map(str::to_string)
                .unwrap_or_else(|| format!("ffmpeg exited with code {}", s.code().map_or("?".into(), |c| c.to_string()))),
            stderr_tail: tail,
        },
        Err(e) => Outcome::Failed { message: format!("waiting for ffmpeg failed: {e}"), stderr_tail: tail },
    }
}

/// `q` on stdin (ffmpeg finalizes and exits), terminate after `CANCEL_GRACE`, kill at `CANCEL_KILL`.
async fn stop_gracefully(
    child: &mut tokio::process::Child,
    pid: Option<u32>,
    stdin: Option<tokio::process::ChildStdin>,
) -> io::Result<std::process::ExitStatus> {
    if let Some(mut stdin) = stdin {
        let _ = stdin.write_all(b"q").await;
        let _ = stdin.flush().await;
    }
    if let Ok(s) = tokio::time::timeout(CANCEL_GRACE, child.wait()).await {
        return s;
    }
    if let Some(pid) = pid {
        terminate(pid);
    }
    if let Ok(s) = tokio::time::timeout(CANCEL_KILL - CANCEL_GRACE, child.wait()).await {
        return s;
    }
    let _ = child.start_kill();
    child.wait().await
}

/// Rename the partial file, or delete it when it isn't smaller and the profile says so.
/// Verification runs on the partial file, so a failed rename never hides its result.
async fn finish(job: &Job) -> Outcome {
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len());
    let (in_size, out_size) = match (size(&job.input), size(&job.partial)) {
        (Ok(i), Ok(o)) => (i, o),
        (_, Err(e)) | (Err(e), _) => {
            return Outcome::Failed { message: format!("output missing after encode: {e}"), stderr_tail: String::new() };
        }
    };
    if job.discard_if_not_smaller && out_size >= in_size {
        let _ = std::fs::remove_file(&job.partial);
        return Outcome::KeptOriginal { in_size, out_size };
    }
    let verification = match &job.verify {
        Some(v) => Some(verify::verify(&v.ffprobe, &job.partial, job.duration_sec, v.source.as_ref()).await),
        None => None,
    };
    match std::fs::rename(&job.partial, &job.output) {
        Ok(()) => Outcome::Done { output: job.output.clone(), in_size, out_size, verification },
        Err(e) => Outcome::Failed {
            message: format!("cannot rename to {}: {e}", job.output.display()),
            stderr_tail: String::new(),
        },
    }
}

/// Copy stderr to the log file (if any) and return the last `STDERR_TAIL` lines.
async fn collect_stderr(stderr: tokio::process::ChildStderr, log: Option<PathBuf>) -> String {
    let mut log_file = match log {
        Some(p) => {
            if let Some(dir) = p.parent() {
                let _ = tokio::fs::create_dir_all(dir).await;
            }
            tokio::fs::File::create(p).await.ok()
        }
        None => None,
    };
    let mut tail: VecDeque<String> = VecDeque::with_capacity(STDERR_TAIL);
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(f) = log_file.as_mut() {
            let _ = f.write_all(format!("{line}\n").as_bytes()).await;
        }
        if tail.len() == STDERR_TAIL {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    if let Some(f) = log_file.as_mut() {
        let _ = f.flush().await;
    }
    Vec::from(tail).join("\n")
}

// ---------------------------------------------------------------------------
// Progress (`-progress pipe:1` key=value blocks)
// ---------------------------------------------------------------------------

pub struct ProgressParser {
    duration_sec: f64,
    cur: Progress,
}

impl ProgressParser {
    pub fn new(duration_sec: f64) -> Self {
        Self { duration_sec, cur: Progress::default() }
    }

    /// Feed one stdout line; returns a snapshot at the end of each block (`progress=…`).
    pub fn feed(&mut self, line: &str) -> Option<Progress> {
        let (key, val) = line.trim().split_once('=')?;
        let val = val.trim();
        match key {
            // out_time_ms is also in microseconds (a long-standing ffmpeg quirk).
            "out_time_us" | "out_time_ms" => {
                if let Ok(us) = val.parse::<f64>() {
                    self.cur.out_time_sec = (us / 1e6).max(0.0);
                }
            }
            "fps" => self.cur.fps = val.parse().ok(),
            "speed" => self.cur.speed = val.trim_end_matches('x').trim().parse().ok(),
            "total_size" => self.cur.total_size = val.parse().ok(),
            "progress" => {
                let d = self.duration_sec;
                self.cur.percent = if val == "end" {
                    100.0
                } else if d > 0.0 {
                    (self.cur.out_time_sec / d * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                self.cur.eta_sec = match self.cur.speed {
                    Some(s) if s > 0.0 && d > 0.0 => Some(((d - self.cur.out_time_sec) / s).max(0.0)),
                    _ => None,
                };
                return Some(self.cur.clone());
            }
            _ => {}
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Errors: common stderr patterns → plain language
// ---------------------------------------------------------------------------

const ERROR_PATTERNS: &[(&[&str], &str)] = &[
    (
        &["Cannot load libcuda", "Cannot load nvcuda", "No NVENC capable devices found"],
        "NVIDIA encoder not usable — update the driver or use software encoding.",
    ),
    (
        &["No VA display found", "Failed to initialise VAAPI"],
        "VAAPI device unavailable — check /dev/dri permissions.",
    ),
    (
        &["Unknown encoder", "Encoder not found"],
        "This FFmpeg build lacks the encoder — re-run detection or pick another profile.",
    ),
    (&["height not divisible by 2", "width not divisible by 2"], "Internal bug: scale must use even sizes — please report it."),
    (&["No space left on device"], "Output disk is full."),
    (&["Invalid data found when processing input"], "Input file is corrupt or not media."),
];

/// Plain-language message for a known failure in `stderr`.
pub fn explain_error(stderr: &str) -> Option<&'static str> {
    ERROR_PATTERNS
        .iter()
        .find(|(needles, _)| needles.iter().any(|n| stderr.contains(n)))
        .map(|(_, msg)| *msg)
}

// ---------------------------------------------------------------------------
// Output naming and logs
// ---------------------------------------------------------------------------

/// `{name}.{profileSlug}.{ext}` in `out_dir` (default: next to the input), with `-1`,
/// `-2`, … when the name is taken.
pub fn output_path(input: &Path, out_dir: Option<&Path>, profile_slug: &str, ext: &str) -> PathBuf {
    output_path_avoiding(input, out_dir, DEFAULT_TEMPLATE, profile_slug, ext, |_| false)
}

/// Default output file name.
pub const DEFAULT_TEMPLATE: &str = "{name}.{profileSlug}.{ext}";

/// File name from a naming template: `{name}` = input file name without extension,
/// `{profileSlug}` (or `{profile}`) = profile id, `{ext}` = container extension.
pub fn render_name(template: &str, input: &Path, profile_slug: &str, ext: &str) -> String {
    let stem = input.file_stem().unwrap_or_default().to_string_lossy();
    template
        .replace("{name}", &stem)
        .replace("{profileSlug}", profile_slug)
        .replace("{profile}", profile_slug)
        .replace("{ext}", ext)
}

/// Why a naming template can't be used, if it can't.
pub fn template_problem(template: &str) -> Option<&'static str> {
    if !template.contains("{name}") {
        Some("must contain {name}")
    } else if !template.ends_with(".{ext}") {
        Some("must end with .{ext}")
    } else if template.contains(['/', '\\']) {
        Some("must be a file name, not a path")
    } else {
        None
    }
}

/// `output_path` with a naming template (invalid templates fall back to the default),
/// also treating a name as taken when `taken` says so (e.g. outputs of jobs still
/// running, which may not exist on disk yet). Collisions add `-1`, `-2`, … before the
/// extension.
pub fn output_path_avoiding(
    input: &Path,
    out_dir: Option<&Path>,
    template: &str,
    profile_slug: &str,
    ext: &str,
    taken: impl Fn(&Path) -> bool,
) -> PathBuf {
    let template = if template_problem(template).is_none() { template } else { DEFAULT_TEMPLATE };
    let dir = out_dir.map(Path::to_path_buf).or_else(|| input.parent().map(Path::to_path_buf)).unwrap_or_default();
    let name = render_name(template, input, profile_slug, ext);
    let base = name.strip_suffix(&format!(".{ext}")).unwrap_or(&name).to_string();
    let mut out = dir.join(&name);
    let mut n = 1;
    while out.exists() || out == input || taken(&out) {
        out = dir.join(format!("{base}-{n}.{ext}"));
        n += 1;
    }
    out
}

/// `name.ext` → `name.partial.ext`.
pub fn partial_path(output: &Path) -> PathBuf {
    let ext = output.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
    output.with_extension(format!("partial.{ext}"))
}

/// `<OS app-data dir>/ffui/logs`.
pub fn log_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("ffui").join("logs"))
}

/// Delete `.log` files older than `max_age` in `dir`. Returns how many were removed.
pub fn prune_logs(dir: &Path, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "log"))
        .filter(|e| {
            e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > max_age)
        })
        .filter(|e| std::fs::remove_file(e.path()).is_ok())
        .count()
}

// ---------------------------------------------------------------------------
// Platform: pause / resume / terminate
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn set_suspended(pid: u32, suspend: bool) -> io::Result<()> {
    let sig = if suspend { libc::SIGSTOP } else { libc::SIGCONT };
    // SAFETY: plain syscall on a pid we spawned.
    if unsafe { libc::kill(pid as libc::pid_t, sig) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(unix)]
fn terminate(pid: u32) {
    // SAFETY: plain syscall on a pid we spawned.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
}

/// Windows has no SIGSTOP: suspend or resume every thread of the process.
///
/// A thread snapshot can miss threads the process starts while we walk it, and those
/// keep running. So suspending repeats the walk until one finds no thread it hasn't
/// already suspended; each thread is suspended exactly once, so one resume pass undoes it.
#[cfg(windows)]
fn set_suspended(pid: u32, suspend: bool) -> io::Result<()> {
    use std::collections::HashSet;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, SuspendThread, THREAD_SUSPEND_RESUME};

    /// One snapshot walk: apply to each thread of `pid` not in `done`, record it there.
    /// Returns how many threads it touched.
    fn pass(pid: u32, suspend: bool, done: &mut HashSet<u32>) -> io::Result<usize> {
        // SAFETY: documented Win32 calls; every handle opened here is closed here.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut touched = 0;
            let mut more = Thread32First(snap, &mut entry);
            while more != 0 {
                let tid = entry.th32ThreadID;
                if entry.th32OwnerProcessID == pid && !done.contains(&tid) {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, tid);
                    if !thread.is_null() {
                        let prev = if suspend { SuspendThread(thread) } else { ResumeThread(thread) };
                        CloseHandle(thread);
                        if prev != u32::MAX {
                            done.insert(tid);
                            touched += 1;
                        }
                    }
                }
                more = Thread32Next(snap, &mut entry);
            }
            CloseHandle(snap);
            Ok(touched)
        }
    }

    let mut done = HashSet::new();
    if pass(pid, suspend, &mut done)? == 0 {
        return Err(io::Error::other(format!("no threads found for process {pid}")));
    }
    if suspend {
        // Bounded: a process can't start threads once all of its threads are suspended.
        for _ in 0..16 {
            if pass(pid, true, &mut done)? == 0 {
                break;
            }
        }
    }
    Ok(())
}

/// Windows has no SIGTERM for console-less children; the kill step handles it.
#[cfg(windows)]
fn terminate(_pid: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_blocks_give_percent_and_eta() {
        let mut p = ProgressParser::new(100.0);
        let block = "frame=250\nfps=50.00\nstream_0_0_q=28.0\nbitrate= 800.0kbits/s\ntotal_size=1000000\n\
                     out_time_us=25000000\nout_time_ms=25000000\nout_time=00:00:25.000000\ndup_frames=0\n\
                     drop_frames=0\nspeed=2.5x\nprogress=continue";
        let snaps: Vec<Progress> = block.lines().filter_map(|l| p.feed(l)).collect();
        assert_eq!(snaps.len(), 1);
        let s = &snaps[0];
        assert_eq!(s.percent, 25.0);
        assert_eq!(s.out_time_sec, 25.0);
        assert_eq!(s.fps, Some(50.0));
        assert_eq!(s.speed, Some(2.5));
        assert_eq!(s.total_size, Some(1_000_000));
        assert_eq!(s.eta_sec, Some(30.0)); // 75 s left at 2.5x

        assert_eq!(p.feed("out_time_us=N/A"), None);
        assert_eq!(p.feed("speed=N/A"), None);
        let end = p.feed("progress=end").unwrap();
        assert_eq!(end.percent, 100.0);
        assert_eq!(end.out_time_sec, 25.0, "N/A keeps the last value");
        assert_eq!(end.eta_sec, None);
    }

    #[test]
    fn known_errors_are_explained() {
        let e = "[h264_nvenc @ 000] No NVENC capable devices found\nError while opening encoder";
        assert!(explain_error(e).unwrap().starts_with("NVIDIA encoder not usable"));
        assert_eq!(explain_error("in.mp4: Invalid data found when processing input"), Some("Input file is corrupt or not media."));
        assert_eq!(explain_error("av_interleaved_write_frame(): No space left on device"), Some("Output disk is full."));
        assert_eq!(explain_error("something new"), None);
    }

    #[test]
    fn output_names_never_collide() {
        let dir = std::env::temp_dir().join(format!("ffui-naming-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("clip one.mov");
        let first = output_path(&input, None, "share-720p-h264", "mp4");
        assert_eq!(first, dir.join("clip one.share-720p-h264.mp4"));
        std::fs::write(&first, b"x").unwrap();
        assert_eq!(output_path(&input, None, "share-720p-h264", "mp4"), dir.join("clip one.share-720p-h264-1.mp4"));
        assert_eq!(partial_path(&first), dir.join("clip one.share-720p-h264.partial.mp4"));
        let other = std::env::temp_dir().join("elsewhere");
        assert_eq!(output_path(&input, Some(&other), "p", "mkv"), other.join("clip one.p.mkv"));
        let custom = output_path_avoiding(&input, None, "small_{name}.{ext}", "p", "mp4", |_| false);
        assert_eq!(custom, dir.join("small_clip one.mp4"));
        std::fs::write(&custom, b"x").unwrap();
        let taken = dir.join("small_clip one-1.mp4");
        let next = output_path_avoiding(&input, None, "small_{name}.{ext}", "p", "mp4", |p| p == taken);
        assert_eq!(next, dir.join("small_clip one-2.mp4"));
        let bad = output_path_avoiding(&input, None, "no-name.{ext}", "p", "mp4", |_| false);
        assert_eq!(bad, dir.join("clip one.p.mp4"), "invalid template falls back to the default");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn templates_are_checked() {
        assert_eq!(template_problem(DEFAULT_TEMPLATE), None);
        assert_eq!(template_problem("{name}.{profile}.{ext}"), None);
        assert!(template_problem("{profile}.{ext}").is_some());
        assert!(template_problem("{name}.mp4").is_some());
        assert!(template_problem("out/{name}.{ext}").is_some());
    }
}
