//! Thin CLI over ffui-core.
//!
//!   ffui caps [--refresh] [--json]            detect what this machine's FFmpeg can do
//!   ffui plan <profile> <input>... [--json]   show the resolved plan and command
//!   ffui run  <profile> <input>...            resolve, then encode (Ctrl+C cancels)
//!   ffui queue check|run <file.ffqueue.json>  check or encode a queue file
//!   ffui profiles [list|show|new|edit|reset|dir] …   manage profiles
//!   ffui calibrate <clip>... [--encoder <e>]  developer tool: fit the quality table to VMAF
//!
//! Global: --ffmpeg <path>        use this ffmpeg binary (or its folder)
//!         --profiles-dir <path>  profiles folder (default: $FFUI_PROFILES_DIR or app data)

use std::collections::HashMap;
use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

use ffui_core::analysis::{self, Analysis};
use ffui_core::capabilities::{self, Capabilities, HwStatus};
use ffui_core::encoders;
use ffui_core::jobfile;
use ffui_core::locator::{self, Binaries};
use ffui_core::probe::{self, MediaInfo};
use ffui_core::profiles::{self, Library, Profile, Source};
use ffui_core::queue::{self, Detection, Item, ItemId, OutputTarget, State, Update};
use ffui_core::settings::{self, Settings};
use ffui_core::resolver::{self, PlanKind};
use ffui_core::runner::{self, Event, Job, Outcome, VerifyWith};

/// Logs older than this are deleted at startup (spec: 30 days).
const LOG_RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);

struct Args {
    command: String,
    positional: Vec<String>,
    ffmpeg: Option<PathBuf>,
    profiles_dir: Option<PathBuf>,
    from: Option<String>,
    name: Option<String>,
    encoders: Vec<String>,
    refresh: bool,
    json: bool,
}

#[tokio::main]
async fn main() {
    let code = match real_main().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    };
    std::process::exit(code);
}

async fn real_main() -> Result<i32, Box<dyn Error>> {
    let args = parse_args()?;
    let library = match &args.profiles_dir {
        Some(d) => Library::load(d),
        None => Library::load_default(),
    };
    for (path, why) in &library.problems {
        eprintln!("warning: skipped profile {}: {why}", path.display());
    }
    if args.command == "profiles" {
        return profiles_command(&args, library);
    }

    let bins = locator::locate(args.ffmpeg.as_deref()).await?;
    if let Some(w) = bins.version_warning() {
        eprintln!("warning: {w}");
    }
    let (caps, from_cache) = detect(&bins, args.refresh).await?;

    match args.command.as_str() {
        "caps" => {
            if args.json {
                println!("{}", serde_json::to_string_pretty(&caps)?);
            } else {
                print_caps(&caps, from_cache);
            }
            Ok(0)
        }
        "plan" | "run" => {
            let [profile_arg, inputs @ ..] = args.positional.as_slice() else { usage() };
            if inputs.is_empty() {
                usage();
            }
            let prof = library.resolve(profile_arg)?;
            if let Some(dir) = runner::log_dir() {
                runner::prune_logs(&dir, LOG_RETENTION);
            }
            let mut failures = 0;
            for input in inputs {
                let input = PathBuf::from(input);
                if inputs.len() > 1 {
                    println!("\n== {}", input.display());
                }
                let ok = if args.command == "plan" {
                    plan_one(&bins, &caps, &prof, &input, args.json).await
                } else {
                    run_one(&bins, &caps, &prof, &input).await
                };
                if let Err(e) = ok {
                    eprintln!("error: {}: {e}", input.display());
                    failures += 1;
                }
            }
            Ok(if failures > 0 { 1 } else { 0 })
        }
        "queue" => {
            let [sub, file] = args.positional.as_slice() else { usage() };
            if let Some(dir) = runner::log_dir() {
                runner::prune_logs(&dir, LOG_RETENTION);
            }
            match sub.as_str() {
                "check" => queue_check(&bins, &caps, &library, Path::new(file), args.json).await,
                "run" => queue_run(bins, library, Path::new(file)).await,
                _ => usage(),
            }
        }
        "calibrate" => {
            if args.positional.is_empty() {
                usage();
            }
            calibrate(&bins, &caps, &args.positional, &args.encoders).await
        }
        _ => usage(),
    }
}

fn parse_args() -> Result<Args, Box<dyn Error>> {
    let mut it = std::env::args().skip(1);
    let mut a = Args {
        command: String::new(),
        positional: Vec::new(),
        ffmpeg: None,
        profiles_dir: None,
        from: None,
        name: None,
        encoders: Vec::new(),
        refresh: false,
        json: false,
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--ffmpeg" => a.ffmpeg = Some(it.next().ok_or("--ffmpeg needs a path")?.into()),
            "--profiles-dir" => a.profiles_dir = Some(it.next().ok_or("--profiles-dir needs a path")?.into()),
            "--from" => a.from = Some(it.next().ok_or("--from needs a profile id")?),
            "--name" => a.name = Some(it.next().ok_or("--name needs a value")?),
            "--encoder" => a.encoders.push(it.next().ok_or("--encoder needs a name")?),
            "--refresh" => a.refresh = true,
            "--json" => a.json = true,
            "-h" | "--help" => usage(),
            s if s.starts_with("--") => return Err(format!("unknown option {s}").into()),
            _ if a.command.is_empty() => a.command = arg,
            _ => a.positional.push(arg),
        }
    }
    if a.command.is_empty() {
        usage();
    }
    Ok(a)
}

fn usage() -> ! {
    eprintln!(
        "usage:
  ffui caps [--refresh] [--json]
  ffui plan <profile> <input>... [--json]
  ffui run  <profile> <input>...
  ffui queue check <file.ffqueue.json> [--json]   validate a queue file and print every plan
  ffui queue run   <file.ffqueue.json>            encode it; non-zero exit if any job fails
  ffui calibrate <clip>... [--encoder <name>]...  (developer) fit quality to VMAF; needs libvmaf
  ffui profiles [list] [--json]      list all profiles
  ffui profiles show <id>            print a profile as JSON
  ffui profiles new <new-id> [--from <id>] [--name <name>]
                                     create a profile (copy of --from, default share-720p-h264)
  ffui profiles edit <id>            print the file to edit (copies a factory default first)
  ffui profiles reset <id>           delete a user profile, or restore a factory default
  ffui profiles dir                  print the profiles folder

options:
  --ffmpeg <path>         ffmpeg binary or folder to use
  --profiles-dir <path>   profiles folder (default: ${} or the app-data folder)

<profile> is a profile id or a path to a .ffprofile.json file",
        profiles::PROFILES_DIR_ENV
    );
    std::process::exit(2);
}

// ---------------------------------------------------------------------------
// profiles
// ---------------------------------------------------------------------------

fn profiles_command(args: &Args, mut lib: Library) -> Result<i32, Box<dyn Error>> {
    let sub = args.positional.first().map_or("list", String::as_str);
    let id = || args.positional.get(1).map(String::as_str).ok_or("missing profile id");
    match sub {
        "list" if args.json => println!("{}", serde_json::to_string_pretty(lib.entries())?),
        "list" => {
            println!("profiles folder: {}\n", lib.dir.display());
            for e in lib.entries() {
                let source = match e.source {
                    Source::BuiltIn => "default",
                    Source::Modified => "default (modified)",
                    Source::User => "user",
                };
                println!("{:<22} {:<30} {:<9} {source}", e.profile.id, e.profile.name, e.profile.category);
                if let Some(p) = &e.path {
                    println!("{:<22} {}", "", p.display());
                }
            }
        }
        "show" => println!("{}", serde_json::to_string_pretty(&lib.get(id()?)?)?),
        "new" => {
            let from = args.from.as_deref().unwrap_or("share-720p-h264");
            let path = lib.duplicate(from, id()?, args.name.as_deref())?;
            println!("created {} from {from}\nedit: {}", id()?, path.display());
        }
        "edit" => {
            let was_default = lib.entry(id()?).is_some_and(|e| e.source == Source::BuiltIn);
            let path = lib.customize(id()?)?;
            if was_default {
                eprintln!("copied the factory default; changes to this file now replace it");
            }
            println!("{}", path.display());
        }
        "reset" | "delete" => {
            let restored = lib.entry(id()?).is_some_and(|e| e.source == Source::Modified);
            let path = lib.remove(id()?)?;
            if restored {
                println!("restored factory default {} (removed {})", id()?, path.display());
            } else {
                println!("deleted {} ({})", id()?, path.display());
            }
        }
        "dir" => println!("{}", lib.dir.display()),
        _ => usage(),
    }
    Ok(0)
}

/// Cached capabilities, or a fresh detection with a short notice.
async fn detect(bins: &Binaries, force: bool) -> Result<(Capabilities, bool), Box<dyn Error>> {
    let cached = (!force)
        .then(|| capabilities::cache_path().and_then(|p| capabilities::load_cache(&p, bins)))
        .flatten();
    if let Some(c) = cached {
        return Ok((c, true));
    }
    eprintln!("detecting FFmpeg capabilities (testing hardware encoders)...");
    Ok(capabilities::detect_cached(bins, true).await?)
}

// ---------------------------------------------------------------------------
// caps
// ---------------------------------------------------------------------------

fn print_caps(caps: &Capabilities, from_cache: bool) {
    println!("ffmpeg  {}  ({})", caps.ffmpeg.version, caps.ffmpeg.path.display());
    println!("ffprobe {}", caps.ffprobe.path.display());
    println!(
        "detected {}{}",
        caps.detected_at,
        if from_cache { " (cached; --refresh to re-detect)" } else { "" }
    );
    println!("hwaccels: {}", caps.hwaccels.join(", "));
    println!();

    let columns = [
        ("Software", "software"),
        ("NVENC", "nvenc"),
        ("QSV", "qsv"),
        ("VAAPI", "vaapi"),
        ("VideoToolbox", "videotoolbox"),
        ("AMF", "amf"),
    ];
    print!("{:<6}", "");
    for (title, _) in columns {
        print!("{title:<15}");
    }
    println!();
    for codec in capabilities::CODECS {
        print!("{codec:<6}");
        for (_, family) in columns {
            let cell = if family == "software" {
                let enc = ffui_core::encoders::software_encoder(codec).unwrap_or("");
                if caps.has_video_encoder(enc) { "ok".to_string() } else { "-".to_string() }
            } else {
                match caps.hw_encoder(&format!("{codec}_{family}")) {
                    Some(h) if h.status == HwStatus::Ok => format!(
                        "ok {}ms{}",
                        h.test_ms.unwrap_or(0),
                        if h.supports_10bit == Some(true) { " 10b" } else { "" }
                    ),
                    Some(h) if h.status == HwStatus::Failed => "failed".into(),
                    Some(_) => "untested".into(),
                    None => "-".into(),
                }
            };
            print!("{cell:<15}");
        }
        println!();
    }

    let failed: Vec<_> = caps.hw_encoders.iter().filter(|h| h.status == HwStatus::Failed).collect();
    if !failed.is_empty() {
        println!("\nlisted but not working:");
        for h in failed {
            println!("  {:<14} {}", h.name, h.error.as_deref().unwrap_or(""));
        }
    }

    println!("\nimprovement filters:");
    let steps: [(&str, &[&str]); 9] = [
        ("deinterlace", &["bwdif", "yadif", "idet"]),
        ("blacktrim", &["blackdetect", "silencedetect"]),
        ("aspect", &["setsar", "scale"]),
        ("crop", &["cropdetect", "crop"]),
        ("denoise", &["hqdn3d", "nlmeans", "nlmeans_opencl"]),
        ("stabilize", &["vidstabdetect", "vidstabtransform", "deshake"]),
        ("tonemap", &["zscale", "tonemap"]),
        ("enhance", &["signalstats", "normalize", "eq", "cas"]),
        ("loudnorm", &["loudnorm"]),
    ];
    for (step, filters) in steps {
        let marks: Vec<String> = filters
            .iter()
            .map(|f| format!("{f} {}", if caps.has_filter(f) { "ok" } else { "missing" }))
            .collect();
        println!("  {step:<12} {}", marks.join(", "));
    }
}

// ---------------------------------------------------------------------------
// plan / run
// ---------------------------------------------------------------------------

struct Resolved {
    media: MediaInfo,
    plan: resolver::Plan,
    output: PathBuf,
    partial: PathBuf,
}

/// Probe, analyze (when the profile's steps need it) and resolve one file. Paths are
/// made absolute: pre-passes run with a work folder as the current directory.
async fn resolve_one(
    bins: &Binaries,
    caps: &Capabilities,
    prof: &Profile,
    input: &Path,
    target: Option<&OutputTarget>,
) -> Result<Resolved, Box<dyn Error>> {
    let input = std::path::absolute(input)?;
    let media = probe::probe(&bins.ffprobe, &input).await?;
    let scans = analysis::needs(prof, &media);
    let a = if scans.is_empty() {
        Analysis::default()
    } else {
        let names: Vec<&str> = scans.iter().map(|s| s.label()).collect();
        eprintln!("analyzing: {}...", names.join(", "));
        analysis::analyze(&bins.ffmpeg, &input, &media, &scans, analysis::default_cache_dir().as_deref()).await
    };
    let output = match target {
        Some(OutputTarget::File(f)) => runner::exact_path_avoiding(f, &input, |_| false),
        Some(OutputTarget::Dir(d)) => runner::output_path(&input, Some(d), &prof.id, &prof.container.format),
        None => runner::output_path(&input, None, &prof.id, &prof.container.format),
    };
    let output = std::path::absolute(&output)?;
    let partial = runner::partial_path(&output);
    let plan = resolver::resolve_with(prof, caps, &media, &a, None, &input, &partial)?;
    Ok(Resolved { media, plan, output, partial })
}

async fn plan_one(bins: &Binaries, caps: &Capabilities, prof: &Profile, input: &Path, json: bool) -> Result<(), Box<dyn Error>> {
    let r = resolve_one(bins, caps, prof, input, None).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&r.plan)?);
    } else {
        print_plan(prof, &r);
    }
    Ok(())
}

fn print_plan(prof: &Profile, r: &Resolved) {
    println!("profile: {} ({})", prof.name, prof.id);
    let m = &r.media;
    match &m.video {
        Some(v) => {
            let (w, h) = v.display_size();
            println!(
                "input: {w}x{h} {} {:.2} fps {} at {} kb/s{}, {} audio, {} subtitle, {} other, {:.1} s",
                v.codec, v.fps, v.pix_fmt, v.bitrate_k,
                if v.hdr { " HDR" } else { "" },
                m.audio.len(), m.subtitles.len(), m.other_streams, m.duration_sec
            );
        }
        None => println!("input: no video, {} audio, {:.1} s", m.audio.len(), m.duration_sec),
    }
    for w in &r.plan.warnings {
        println!("warning: {w}");
    }
    match r.plan.kind {
        PlanKind::Skip => println!("skip: nothing in this profile applies to this file"),
        kind => {
            let label = if kind == PlanKind::Encode {
                format!("encode with {}", r.plan.encoder.as_deref().unwrap_or("?"))
            } else {
                "remux (video copied)".into()
            };
            println!("plan: {label}");
            for reason in &r.plan.reasons {
                println!("  - {reason}");
            }
            println!("output: {}", r.output.display());
            let passes = r.plan.all_passes();
            for (i, args) in passes.iter().enumerate() {
                let head = if passes.len() > 1 { format!("pass {}/{}: ", i + 1, passes.len()) } else { String::new() };
                println!("{head}ffmpeg {}", args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" "));
            }
        }
    }
}

async fn run_one(bins: &Binaries, caps: &Capabilities, prof: &Profile, input: &Path) -> Result<(), Box<dyn Error>> {
    let r = resolve_one(bins, caps, prof, input, None).await?;
    print_plan(prof, &r);
    if r.plan.kind == PlanKind::Skip {
        return Ok(());
    }

    let log = runner::log_dir().map(|d| {
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_millis());
        d.join(format!("{ms}.log"))
    });
    let job = Job {
        ffmpeg: bins.ffmpeg.clone(),
        passes: r.plan.passes.clone(),
        args: r.plan.args.clone(),
        input: std::path::absolute(input)?,
        partial: r.partial.clone(),
        output: r.output.clone(),
        duration_sec: r.plan.out_duration_sec,
        discard_if_not_smaller: prof.discard_if_not_smaller,
        log: log.clone(),
        verify: Some(VerifyWith { ffprobe: bins.ffprobe.clone(), source: Some(r.media.clone()) }),
    };
    let (tx, mut events) = mpsc::unbounded_channel();
    let (control, mut handle) = runner::start(job, Some(tx))?;

    let outcome = loop {
        tokio::select! {
            Some(ev) = events.recv() => match ev {
                Event::Progress(p) => {
                    let eta = p.eta_sec.map_or("-".into(), fmt_duration);
                    let speed = p.speed.map_or("-".into(), |s| format!("{s:.2}x"));
                    let pass = if p.passes > 1 { format!("pass {}/{}  ", p.pass, p.passes) } else { String::new() };
                    print!("\r{pass}{:5.1}%  speed {speed:<7} ETA {eta:<8}", p.percent);
                    std::io::stdout().flush().ok();
                }
                Event::Finalizing => print!("\rverifying...                                    "),
                Event::Cancelling => print!("\rcancelling...                                   "),
                Event::Paused | Event::Resumed => {}
            },
            _ = tokio::signal::ctrl_c() => control.cancel(),
            res = &mut handle => break res?,
        }
    };
    println!();

    match outcome {
        Outcome::Done { output, in_size, out_size, verification } => {
            println!(
                "done: {}  ({} -> {}, {:+.0}%)",
                output.display(),
                fmt_mb(in_size),
                fmt_mb(out_size),
                out_size as f64 * 100.0 / in_size.max(1) as f64 - 100.0
            );
            if let Some(v) = verification {
                let fmt = |d: Option<f64>| d.map_or("?".into(), |d| format!("{d:.2} s"));
                let audio = v.audio_sec.iter().map(|a| fmt(*a)).collect::<Vec<_>>().join(", ");
                let lengths = format!("video {}, audio {}", fmt(v.video_sec), if audio.is_empty() { "none".into() } else { audio });
                if v.ok() {
                    println!("verified: {lengths}");
                } else {
                    return Err(format!(
                        "verification failed for {} ({lengths}):\n  - {}",
                        output.display(),
                        v.issues.join("\n  - ")
                    )
                    .into());
                }
            }
        }
        Outcome::KeptOriginal { in_size, out_size } => println!(
            "kept original: output was {} vs {} original",
            fmt_mb(out_size),
            fmt_mb(in_size)
        ),
        Outcome::Cancelled => println!("cancelled; partial output deleted"),
        Outcome::Failed { message, stderr_tail } => {
            let log_note = log.map(|l| format!("\nfull log: {}", l.display())).unwrap_or_default();
            return Err(format!("{message}\n{stderr_tail}{log_note}").into());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// queue check / run
// ---------------------------------------------------------------------------

fn load_settings() -> Settings {
    settings::default_path().map(|p| settings::load(&p).0).unwrap_or_default()
}

async fn queue_check(bins: &Binaries, caps: &Capabilities, library: &Library, file: &Path, json: bool) -> Result<i32, Box<dyn Error>> {
    let s = load_settings();
    let report = jobfile::check(file, library, &s.default_profile)?;
    println!("{}", report.summary());
    let mut failures = report.rejected.len();
    let mut plans = Vec::new();
    for job in &report.jobs {
        let prof = library.get(job.profile.as_deref().unwrap_or(&s.default_profile))?;
        let prof = job.overrides.apply(&prof);
        let target = job.target.clone().or_else(|| s.output_dir.clone().map(OutputTarget::Dir));
        println!("\n== {}", job.input.display());
        match resolve_one(bins, caps, &prof, &job.input, target.as_ref()).await {
            Ok(r) if json => plans.push(serde_json::json!({ "input": job.input, "output": r.output, "plan": r.plan })),
            Ok(r) => print_plan(&prof, &r),
            Err(e) => {
                eprintln!("error: {e}");
                failures += 1;
            }
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&plans)?);
    }
    Ok(if failures > 0 { 1 } else { 0 })
}

async fn queue_run(bins: Binaries, library: Library, file: &Path) -> Result<i32, Box<dyn Error>> {
    let s = load_settings();
    let report = jobfile::check(file, &library, &s.default_profile)?;
    println!("{}", report.summary());
    if report.jobs.is_empty() {
        return Ok(1);
    }
    let config = queue::Config {
        limits: s.concurrency,
        store: None,
        out_dir: s.output_dir.clone(),
        naming_template: s.naming_template.clone(),
        log_dir: runner::log_dir(),
        default_profile: s.default_profile.clone(),
        analysis_cache: analysis::default_cache_dir(),
    };
    let total = report.jobs.len();
    let (handle, mut updates) = queue::start(bins, library, config);
    handle.add_jobs(report.jobs);

    let mut items: HashMap<ItemId, Item> = HashMap::new();
    let mut shown: HashMap<ItemId, (State, i32, Option<String>)> = HashMap::new();
    loop {
        tokio::select! {
            u = updates.recv() => {
                let Some(u) = u else { break };
                let it = match u {
                    Update::Added(it) | Update::Changed(it) => it,
                    Update::Notice(n) => { eprintln!("note: {n}"); continue }
                    Update::Detection(Detection::Failed { error, .. }) => { eprintln!("error: {error}"); continue }
                    _ => continue,
                };
                let file = it.input.file_name().map_or_else(|| it.input.display().to_string(), |n| n.to_string_lossy().into_owned());
                let name = format!("#{} {file} [{}]", it.id, it.profile_id);
                // One line per state change, activity, and every 10% of progress.
                let step = it.progress.as_ref().map_or(-1, |p| (p.percent / 10.0).floor() as i32);
                let key = (it.state, step, it.activity.clone());
                if shown.get(&it.id) != Some(&key) {
                    let detail = match (&it.activity, &it.progress) {
                        (Some(a), _) => a.clone(),
                        (None, Some(p)) if p.finalizing => "verifying".into(),
                        (None, Some(p)) if p.passes > 1 => format!("{:.0}% (pass {}/{})", p.percent, p.pass, p.passes),
                        (None, Some(p)) => format!("{:.0}%", p.percent),
                        _ => it.message.clone().unwrap_or_default().lines().next().unwrap_or("").to_string(),
                    };
                    println!("{name}: {:?} {detail}", it.state);
                    shown.insert(it.id, key);
                }
                items.insert(it.id, it);
                if items.len() == total && items.values().all(|i| i.state.is_finished()) {
                    break;
                }
            }
            _ = tokio::signal::ctrl_c() => {
                eprintln!("stopping: cancelling running jobs...");
                handle.shutdown().await;
                return Ok(130);
            }
        }
    }
    handle.shutdown().await;

    println!("\nsummary:");
    let mut bad = report.rejected.len();
    let mut done: Vec<&Item> = items.values().collect();
    done.sort_by_key(|i| i.id);
    for it in done {
        let issues = it.result.as_ref().map_or(0, |r| r.issues.len());
        let failed = it.state == State::Failed || issues > 0;
        bad += failed as usize;
        let out = it.output.as_ref().map(|o| format!(" -> {}", o.display())).unwrap_or_default();
        let note = if issues > 0 { format!(" (verification: {})", it.result.as_ref().unwrap().issues.join("; ")) } else { String::new() };
        println!("  #{} {:?} [{}] {}{out}{note}", it.id, it.state, it.profile_id, it.input.display());
    }
    Ok(if bad > 0 { 1 } else { 0 })
}

// ---------------------------------------------------------------------------
// calibrate (developer tool)
// ---------------------------------------------------------------------------

/// VMAF the quality scale aims for: q60 ≈ "good for sharing", q80 ≈ "visually lossless".
const VMAF_AT_Q60: f64 = 93.0;
const VMAF_AT_Q80: f64 = 96.0;
const CALIBRATE_QUALITIES: [u32; 10] = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100];

/// Encode 10 s of each clip at several qualities with each encoder, score with VMAF,
/// and print the `quality_value` anchors (q60, q80) that hit the target scores.
async fn calibrate(bins: &Binaries, caps: &Capabilities, inputs: &[String], encoders_wanted: &[String]) -> Result<i32, Box<dyn Error>> {
    if !caps.has_filter("libvmaf") {
        return Err("this FFmpeg has no libvmaf filter; calibration needs a build with --enable-libvmaf".into());
    }
    let encs: Vec<String> = if encoders_wanted.is_empty() {
        ["libx264", "libx265", "libsvtav1", "libvpx-vp9"].iter().filter(|e| caps.has_video_encoder(e)).map(|e| e.to_string()).collect()
    } else {
        encoders_wanted.to_vec()
    };
    let work = std::env::temp_dir().join(format!("ffui-calibrate-{}", std::process::id()));
    std::fs::create_dir_all(&work)?;
    println!("targets: q60 = VMAF {VMAF_AT_Q60}, q80 = VMAF {VMAF_AT_Q80}; 10 s per clip\n");
    for enc in &encs {
        let hw = caps.hw_encoder(enc);
        if hw.is_some_and(|h| h.status != HwStatus::Ok) {
            eprintln!("skipping {enc}: not working on this machine");
            continue;
        }
        let device = hw.and_then(|h| h.device.clone());
        // (native value, mean VMAF over clips)
        let mut points: Vec<(f64, f64)> = Vec::new();
        for q in CALIBRATE_QUALITIES {
            let native = encoders::quality_value(enc, q) as f64;
            let mut scores = Vec::new();
            for (n, input) in inputs.iter().enumerate() {
                let input = std::path::absolute(input)?;
                let m = probe::probe(&bins.ffprobe, &input).await?;
                let start = (m.duration_sec * 0.3).min((m.duration_sec - 10.0).max(0.0));
                let out = work.join(format!("{n}-{q}.mkv"));
                let mut a: Vec<String> = vec!["-hide_banner".into(), "-y".into(), "-v".into(), "error".into()];
                a.extend(encoders::input_args(enc, device.as_deref()));
                a.extend(["-ss".into(), format!("{start:.3}"), "-i".into(), input.to_string_lossy().into_owned(), "-t".into(), "10".into()]);
                a.extend(["-map".into(), "0:v:0".into(), "-an".into(), "-sn".into()]);
                if let Some(f) = encoders::upload_filter(enc, false) {
                    a.extend(["-vf".into(), format!("format=yuv420p,{f}")]);
                } else {
                    a.extend(["-pix_fmt".into(), "yuv420p".into()]);
                }
                a.extend(encoders::video_args(enc, q, "balanced", false, false));
                a.push(out.to_string_lossy().into_owned());
                run_quiet(&bins.ffmpeg, &a).await?;
                let vmaf = [
                    "-hide_banner", "-v", "info", "-i", &out.to_string_lossy(),
                    "-ss", &format!("{start:.3}"), "-t", "10", "-i", &input.to_string_lossy(),
                    "-lavfi", "[0:v]setpts=PTS-STARTPTS[d];[1:v]setpts=PTS-STARTPTS,format=yuv420p[r];[d][r]scale2ref=flags=bicubic[d2][r2];[d2][r2]libvmaf=n_threads=4",
                    "-f", "null", "-",
                ]
                .map(String::from)
                .to_vec();
                let err = run_quiet(&bins.ffmpeg, &vmaf).await?;
                let score = err
                    .lines()
                    .find_map(|l| l.split("VMAF score:").nth(1).and_then(|v| v.trim().parse::<f64>().ok()))
                    .ok_or("libvmaf printed no score")?;
                scores.push(score);
            }
            let mean = scores.iter().sum::<f64>() / scores.len() as f64;
            println!("{enc:<14} q{q:<3} value {native:>4}  VMAF {mean:6.2}");
            points.push((native, mean));
        }
        let at = |target: f64| interpolate(&points, target).map_or("?".into(), |v| format!("{v:.1}"));
        println!("{enc:<14} -> (q60, q80) = ({}, {})  [current table: ({}, {})]\n", at(VMAF_AT_Q60), at(VMAF_AT_Q80),
            encoders::quality_value(enc, 60), encoders::quality_value(enc, 80));
    }
    let _ = std::fs::remove_dir_all(&work);
    Ok(0)
}

/// Native value where the VMAF curve crosses `target` (points in any order).
fn interpolate(points: &[(f64, f64)], target: f64) -> Option<f64> {
    let mut p = points.to_vec();
    p.sort_by(|a, b| a.1.total_cmp(&b.1));
    p.windows(2).find(|w| w[0].1 <= target && target <= w[1].1).map(|w| {
        let (a, b) = (w[0], w[1]);
        if (b.1 - a.1).abs() < 1e-9 { a.0 } else { a.0 + (target - a.1) * (b.0 - a.0) / (b.1 - a.1) }
    })
}

/// Run ffmpeg, fail with its last stderr line, return stderr.
async fn run_quiet(ffmpeg: &Path, args: &[String]) -> Result<String, Box<dyn Error>> {
    let out = ffui_core::process::ff_command(ffmpeg).args(args).output().await?;
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        return Err(format!("ffmpeg failed: {}", err.lines().last().unwrap_or("")).into());
    }
    Ok(err)
}

/// Quote an argument for display so the printed command can be pasted into a shell.
fn shell_quote(a: &str) -> String {
    if !a.is_empty() && !a.chars().any(|c| c.is_whitespace() || "\"'()&|;<>*?$`!".contains(c)) {
        a.to_string()
    } else {
        format!("\"{}\"", a.replace('"', "\\\""))
    }
}

fn fmt_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

fn fmt_duration(secs: f64) -> String {
    let s = secs.round() as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolates_vmaf_crossing() {
        let pts = [(28.0, 90.0), (23.0, 93.0), (19.0, 96.5)];
        assert_eq!(interpolate(&pts, 93.0), Some(23.0));
        assert!((interpolate(&pts, 96.0).unwrap() - 19.571).abs() < 0.01);
        assert_eq!(interpolate(&pts, 99.0), None);
    }
}
