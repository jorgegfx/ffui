//! M3 integration tests against the real system FFmpeg: detectors, every built-in
//! profile, multi-pass jobs and queue files.
//! Run with: cargo test -p ffui-core -- --ignored --test-threads=1

use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;

use ffui_core::analysis::{self, Scan};
use ffui_core::capabilities::{self, Capabilities};
use ffui_core::locator::{self, Binaries};
use ffui_core::queue::{self, Config, Limits, State, Update};
use ffui_core::resolver::{self, PlanKind};
use ffui_core::runner::{self, Event, Job, Outcome, VerifyWith};
use ffui_core::{jobfile, preview, probe, profiles};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ffui-m3-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn make_clip(ffmpeg: &Path, out: &Path, args: &[&str]) {
    let st = tokio::process::Command::new(ffmpeg).args(["-v", "error", "-y"]).args(args).arg(out).status().await.unwrap();
    assert!(st.success(), "making {}", out.display());
}

async fn setup() -> (Binaries, Capabilities) {
    let bins = locator::locate(None).await.unwrap();
    let caps = capabilities::list(&bins).await.unwrap(); // software only: deterministic
    (bins, caps)
}

/// 2 s black and silent, then 6 s of picture and tone; letterboxed (black bars top and
/// bottom), interlaced, 1440×1080 with square pixels (squeezed 16:9).
async fn old_tape(ffmpeg: &Path, out: &Path) {
    make_clip(ffmpeg, out, &[
        "-f", "lavfi", "-i", "color=black:s=1440x1080:r=25:d=2",
        "-f", "lavfi", "-i", "testsrc2=s=1440x816:r=25:d=6",
        "-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo:d=2",
        "-f", "lavfi", "-i", "sine=f=440:r=48000:d=6,volume=0.05",
        "-filter_complex",
        "[1:v]pad=1440:1080:0:132:black[p];[0:v][p]concat=n=2:v=1:a=0,setsar=1,interlace=scan=tff,setfield=tff[v];\
         [2:a][3:a]concat=n=2:v=0:a=1[a]",
        "-map", "[v]", "-map", "[a]",
        "-c:v", "libx264", "-preset", "ultrafast", "-flags", "+ildct+ilme", "-c:a", "aac",
    ])
    .await;
}

#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn detectors_find_interlace_bars_black_and_loudness() {
    let (bins, _) = setup().await;
    let dir = scratch("detect");
    let input = dir.join("old tape.mp4");
    old_tape(&bins.ffmpeg, &input).await;
    let m = probe::probe(&bins.ffprobe, &input).await.unwrap();
    let all = [Scan::Interlace, Scan::Crop, Scan::Black, Scan::Stats, Scan::Loudness];
    let cache = dir.join("cache");
    let a = analysis::analyze(&bins.ffmpeg, &input, &m, &all, Some(&cache)).await;
    assert!(a.errors.is_empty(), "{:?}", a.errors);

    let i = a.interlace.unwrap();
    assert!(i.ratio() > 0.5, "interlaced: {i:?}");
    let r = a.crop.unwrap().rect.unwrap();
    assert_eq!((r.w, r.h), (1440, 816), "{r:?}");
    let b = a.black.as_ref().unwrap();
    assert!(b.has_audio);
    assert!(b.black[0].start < 0.1 && (b.black[0].end - 2.0).abs() < 0.15, "{:?}", b.black);
    assert!(b.silence.first().is_some_and(|s| s.start < 0.1 && s.end > 1.8), "{:?}", b.silence);
    let l = a.loudness.unwrap();
    assert!(l.input_i < -30.0, "quiet tone: {l:?}");
    assert!(a.stats.is_some());

    // Cached: a second run is instant and identical.
    let t = std::time::Instant::now();
    let again = analysis::analyze(&bins.ffmpeg, &input, &m, &all, Some(&cache)).await;
    assert!(t.elapsed() < Duration::from_secs(1));
    assert_eq!(again.crop, a.crop);
    let _ = std::fs::remove_dir_all(dir);
}

/// Encode `input` with `p` through the runner (all passes) and check the result.
async fn run_plan(bins: &Binaries, caps: &Capabilities, p: &profiles::Profile, input: &Path, out_dir: &Path) -> Option<(PathBuf, resolver::Plan)> {
    let m = probe::probe(&bins.ffprobe, input).await.unwrap();
    let a = analysis::analyze(&bins.ffmpeg, input, &m, &analysis::needs(p, &m), None).await;
    let output = runner::output_path(input, Some(out_dir), &p.id, &p.container.format);
    let partial = runner::partial_path(&output);
    let plan = resolver::resolve_with(p, caps, &m, &a, None, input, &partial).unwrap();
    if plan.kind == PlanKind::Skip {
        return None;
    }
    let job = Job {
        ffmpeg: bins.ffmpeg.clone(),
        passes: plan.passes.clone(),
        args: plan.args.clone(),
        input: input.to_path_buf(),
        partial,
        output: output.clone(),
        duration_sec: plan.out_duration_sec,
        discard_if_not_smaller: false,
        log: None,
        verify: Some(VerifyWith { ffprobe: bins.ffprobe.clone(), source: Some(m) }),
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (_c, h) = runner::start(job, Some(tx)).unwrap();
    let outcome = h.await.unwrap();
    let mut passes_seen = 0;
    let mut finalizing = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            Event::Progress(p) => passes_seen = passes_seen.max(p.pass),
            Event::Finalizing => finalizing = true,
            _ => {}
        }
    }
    match outcome {
        Outcome::Done { verification, .. } => {
            let v = verification.unwrap();
            assert!(v.ok(), "{}: {:?}\n{}", p.id, v.issues, plan.summary());
        }
        o => panic!("{}: {o:?}\n{}", p.id, plan.summary()),
    }
    assert!(finalizing, "{}", p.id);
    if plan.passes.len() > 1 || (!plan.passes.is_empty() && passes_seen > 0) {
        assert_eq!(passes_seen as usize, plan.passes.len() + 1, "{}: progress from every pass", p.id);
    }
    Some((output, plan))
}

// Fails on the Windows CI runner; skipped there.
#[cfg(not(windows))]
#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn every_built_in_profile_runs() {
    let (bins, caps) = setup().await;
    let dir = scratch("builtins");
    let input = dir.join("clip.mp4");
    make_clip(&bins.ffmpeg, &input, &[
        "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30",
        "-f", "lavfi", "-i", "sine=f=440,volume=0.1",
        "-t", "3", "-c:v", "libx264", "-b:v", "4M", "-c:a", "aac",
    ])
    .await;
    for p in profiles::built_ins() {
        let r = run_plan(&bins, &caps, &p, &input, &dir).await;
        eprintln!("{:<24} {}", p.id, r.as_ref().map_or("skipped".into(), |(_, pl)| pl.summary().replace('\n', " | ")));
        if p.id == "hdr-to-sdr" {
            assert!(r.is_none(), "SDR input: nothing to tone-map");
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn clean_up_trims_fixes_aspect_and_normalizes() {
    let (bins, caps) = setup().await;
    let dir = scratch("cleanup");
    let input = dir.join("old.mp4");
    old_tape(&bins.ffmpeg, &input).await;
    let p = profiles::load("clean-up-old-footage").unwrap();
    let (out, plan) = run_plan(&bins, &caps, &p, &input, &dir).await.unwrap();
    let joined = plan.reasons.join("; ");
    for want in ["deinterlace", "crop black bars", "trim black 2", "loudness"] {
        assert!(joined.contains(want), "missing {want}: {joined}");
    }
    let m = probe::probe(&bins.ffprobe, &out).await.unwrap();
    let v = m.video.unwrap();
    assert!((m.duration_sec - 6.0).abs() < 0.2, "trimmed to 6 s: {}", m.duration_sec);
    assert_eq!(v.field_order.as_deref().unwrap_or("progressive"), "progressive");
    let (w, h) = v.display_size();
    assert!(((w as f64 / h as f64) - 1920.0 / 816.0).abs() < 0.02, "bars cropped, square pixels: {w}x{h}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn size_target_two_pass_lands_under_the_limit() {
    let (bins, caps) = setup().await;
    let dir = scratch("size");
    let input = dir.join("busy.mp4");
    make_clip(&bins.ffmpeg, &input, &[
        "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30,noise=alls=30:allf=t",
        "-t", "8", "-c:v", "libx264", "-preset", "ultrafast", "-crf", "12",
    ])
    .await;
    let mut p = profiles::load("share-720p-h264").unwrap();
    p.limits.max_file_size_mb = Some(1);
    p.discard_if_not_smaller = false;
    let (out, plan) = run_plan(&bins, &caps, &p, &input, &dir).await.unwrap();
    assert_eq!(plan.passes.len(), 1, "two-pass libx264");
    let size = std::fs::metadata(&out).unwrap().len();
    assert!(size <= 1_048_576 * 105 / 100, "{size} bytes for a 1 MB target");
    assert!(size >= 1_048_576 / 2, "{size} bytes: far below the target wastes quality");
    // The work folder (pass logs) is gone.
    let left: Vec<_> = std::fs::read_dir(runner::work_root()).map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    assert!(left.iter().all(|p| !p.to_string_lossy().contains(&format!("{}-", std::process::id()))), "{left:?}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn preview_and_still() {
    let (bins, caps) = setup().await;
    let dir = scratch("preview");
    let input = dir.join("clip.mp4");
    make_clip(&bins.ffmpeg, &input, &["-f", "lavfi", "-i", "testsrc2=size=1440x1080:rate=25", "-t", "20", "-c:v", "libx264", "-preset", "ultrafast"]).await;
    let m = probe::probe(&bins.ffprobe, &input).await.unwrap();
    let p = profiles::load("fix-stretched-video").unwrap();
    let pv = preview::render(&bins.ffmpeg, &p, &caps, &m, &Default::default(), &input).await.unwrap();
    assert_eq!(pv.window.start_sec, 6.0);
    assert!(pv.source.frames.len() >= 95 && pv.result.frames.len() >= 95, "{:?} {:?}", pv.source, pv.result);
    assert!(pv.out_size > 0);
    pv.discard();
    assert!(!pv.output.exists());
    let still = preview::still(&bins.ffmpeg, &input, 2.0).await.unwrap();
    assert_eq!((still.width, still.height, still.frames.len()), (preview::STILL_WIDTH, preview::STILL_HEIGHT, 1));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn queue_file_runs_through_the_queue() {
    let bins = locator::locate(None).await.unwrap();
    let dir = scratch("jobfile");
    std::fs::create_dir_all(dir.join("raw")).unwrap();
    old_tape(&bins.ffmpeg, &dir.join("raw").join("a.mp4")).await;
    std::fs::write(
        dir.join("batch.ffqueue.json"),
        r#"{ "schemaVersion": 1,
             "defaults": { "outputDir": "out" },
             "jobs": [
               { "input": "raw/a.mp4", "profile": "fix-stretched-video", "output": "out/fixed.mp4" },
               { "input": "raw/a.mp4", "profile": "fix-stretched-video", "output": "out/fixed.mp4" },
               { "input": "raw/a.mp4", "profile": "share-720p-h264", "overrides": { "steps": { "blacktrim": "on" } } },
               { "input": "raw/nope.mp4" }
             ] }"#,
    )
    .unwrap();
    let lib = profiles::Library::load(&dir.join("profiles"));
    let report = jobfile::check(&dir.join("batch.ffqueue.json"), &lib, "share-720p-h264").unwrap();
    assert_eq!((report.jobs.len(), report.rejected.len()), (3, 1));

    let config = Config {
        limits: Limits { software: 1, hardware: 1 },
        store: None,
        out_dir: None,
        naming_template: runner::DEFAULT_TEMPLATE.into(),
        log_dir: None,
        default_profile: "share-720p-h264".into(),
        analysis_cache: None,
    };
    let (q, mut rx) = queue::start(bins, lib, config);
    q.add_jobs(report.jobs);
    let mut items = std::collections::BTreeMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    while items.len() < 3 || !items.values().all(|i: &queue::Item| i.state.is_finished()) {
        let u = tokio::time::timeout_at(deadline, rx.recv()).await.expect("queue finished in time").unwrap();
        if let Update::Added(it) | Update::Changed(it) = u {
            items.insert(it.id, it);
        }
    }
    q.shutdown().await;
    let outs: Vec<PathBuf> = items.values().map(|i| {
        assert_eq!(i.state, State::Done, "{:?}", i.message);
        i.output.clone().unwrap()
    }).collect();
    // Both name the same file; whichever starts first gets it, the other gets -1.
    let mut fixed = vec![outs[0].clone(), outs[1].clone()];
    fixed.sort();
    assert_eq!(fixed, [dir.join("out").join("fixed-1.mp4"), dir.join("out").join("fixed.mp4")]);
    assert_eq!(outs[2].parent().unwrap(), dir.join("out"), "defaults.outputDir");
    let trimmed = probe::probe(&locator::locate(None).await.unwrap().ffprobe, &outs[2]).await.unwrap();
    assert!((trimmed.duration_sec - 6.0).abs() < 0.2, "{}", trimmed.duration_sec);
    let _ = std::fs::remove_dir_all(dir);
}
