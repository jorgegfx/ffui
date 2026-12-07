//! Thin CLI over ffui-core (M1 test harness).
//!
//!   ffui caps [--refresh] [--json]            detect what this machine's FFmpeg can do
//!   ffui plan <profile> <input>... [--json]   show the resolved plan and command
//!   ffui run  <profile> <input>...            resolve, then encode (Ctrl+C cancels)
//!   ffui profiles [list|show|new|edit|reset|dir] …   manage profiles
//!
//! Global: --ffmpeg <path>        use this ffmpeg binary (or its folder)
//!         --profiles-dir <path>  profiles folder (default: $FFUI_PROFILES_DIR or app data)

use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

use ffui_core::capabilities::{self, Capabilities, HwStatus};
use ffui_core::locator::{self, Binaries};
use ffui_core::probe::{self, MediaInfo};
use ffui_core::profiles::{self, Library, Profile, Source};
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
        refresh: false,
        json: false,
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--ffmpeg" => a.ffmpeg = Some(it.next().ok_or("--ffmpeg needs a path")?.into()),
            "--profiles-dir" => a.profiles_dir = Some(it.next().ok_or("--profiles-dir needs a path")?.into()),
            "--from" => a.from = Some(it.next().ok_or("--from needs a profile id")?),
            "--name" => a.name = Some(it.next().ok_or("--name needs a value")?),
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

async fn resolve_one(
    bins: &Binaries,
    caps: &Capabilities,
    prof: &Profile,
    input: &Path,
) -> Result<Resolved, Box<dyn Error>> {
    let media = probe::probe(&bins.ffprobe, input).await?;
    let output = runner::output_path(input, None, &prof.id, &prof.container.format);
    let partial = runner::partial_path(&output);
    let plan = resolver::resolve(prof, caps, &media, input, &partial)?;
    Ok(Resolved { media, plan, output, partial })
}

async fn plan_one(bins: &Binaries, caps: &Capabilities, prof: &Profile, input: &Path, json: bool) -> Result<(), Box<dyn Error>> {
    let r = resolve_one(bins, caps, prof, input).await?;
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
        PlanKind::Skip => println!("skip: already within every limit of this profile"),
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
            println!("ffmpeg {}", r.plan.args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" "));
        }
    }
}

async fn run_one(bins: &Binaries, caps: &Capabilities, prof: &Profile, input: &Path) -> Result<(), Box<dyn Error>> {
    let r = resolve_one(bins, caps, prof, input).await?;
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
        args: r.plan.args.clone(),
        input: input.to_path_buf(),
        partial: r.partial.clone(),
        output: r.output.clone(),
        duration_sec: r.media.duration_sec,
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
                    print!("\r{:5.1}%  speed {speed:<7} ETA {eta:<8}", p.percent);
                    std::io::stdout().flush().ok();
                }
                Event::Cancelling => print!("\rcancelling...                          "),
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
                "done: {}  ({} -> {}, {:.0}% saved)",
                output.display(),
                fmt_mb(in_size),
                fmt_mb(out_size),
                100.0 - out_size as f64 * 100.0 / in_size.max(1) as f64
            );
            if let Some(v) = verification {
                let fmt = |d: Option<f64>| d.map_or("?".into(), |d| format!("{d:.2} s"));
                let audio = v.audio_sec.iter().map(|a| fmt(*a)).collect::<Vec<_>>().join(", ");
                let lengths = format!("video {}, audio {}", fmt(v.video_sec), if audio.is_empty() { "none".into() } else { audio });
                if v.ok() {
                    println!("verified: {lengths}");
                } else {
                    return Err(format!(
                        "verification failed for {} ({lengths}):
  - {}",
                        output.display(),
                        v.issues.join("
  - ")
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
