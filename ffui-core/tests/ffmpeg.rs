//! Integration tests against the real system FFmpeg.
//! Run with: cargo test -p ffui-core -- --ignored

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use ffui_core::capabilities::{self, HwStatus};
use ffui_core::runner::{self, Event, Job, Outcome, VerifyWith};
use ffui_core::{locator, probe, profiles, resolver};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ffui-it-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Generate a test clip with the system ffmpeg.
async fn make_clip(ffmpeg: &Path, out: &Path, args: &[&str]) {
    let st = tokio::process::Command::new(ffmpeg)
        .args(["-v", "error", "-y"])
        .args(args)
        .arg(out)
        .status()
        .await
        .unwrap();
    assert!(st.success());
}

#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn detect_lists_and_tests_hardware() {
    let bins = locator::locate(None).await.unwrap();
    assert!(bins.version_num.is_some_and(|v| v >= (6, 0)), "{bins:?}");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let caps = capabilities::detect(&bins, Some(tx)).await.unwrap();
    assert!(caps.has_video_encoder("libx264"));
    assert!(caps.has_filter("scale"));
    assert!(caps.has_lavfi);
    assert!(caps.hw_encoders.iter().all(|h| h.status != HwStatus::Untested));

    let mut streamed = 0;
    while rx.try_recv().is_ok() {
        streamed += 1;
    }
    assert_eq!(streamed, caps.hw_encoders.len(), "every result is streamed");
    for h in &caps.hw_encoders {
        eprintln!("{:<20} {:?} 10bit={:?} {:?}ms {}", h.name, h.status, h.supports_10bit, h.test_ms, h.error.as_deref().unwrap_or(""));
    }
}

#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn probe_resolve_run_end_to_end() {
    let bins = locator::locate(None).await.unwrap();
    let caps = capabilities::list(&bins).await.unwrap(); // software only: deterministic
    let dir = scratch("e2e");
    let input = dir.join("in put.mp4");
    make_clip(&bins.ffmpeg, &input, &[
        "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=60",
        "-f", "lavfi", "-i", "sine=f=440",
        "-t", "2", "-c:v", "libx264", "-b:v", "8M", "-c:a", "aac", "-ac", "6",
    ])
    .await;

    let media = probe::probe(&bins.ffprobe, &input).await.unwrap();
    let prof = profiles::load("share-720p-h264").unwrap();
    let output = runner::output_path(&input, None, &prof.id, &prof.container.format);
    let partial = runner::partial_path(&output);
    let plan = resolver::resolve(&prof, &caps, &media, &input, &partial).unwrap();
    assert_eq!(plan.encoder.as_deref(), Some("libx264"));

    let (tx, mut rx) = mpsc::unbounded_channel();
    let job = Job {
        ffmpeg: bins.ffmpeg.clone(),
        passes: plan.passes,
        args: plan.args,
        input: input.clone(),
        partial: partial.clone(),
        output: output.clone(),
        duration_sec: media.duration_sec,
        discard_if_not_smaller: true,
        log: Some(dir.join("job.log")),
        verify: Some(VerifyWith { ffprobe: bins.ffprobe.clone(), source: Some(media.clone()) }),
    };
    let (_ctl, handle) = runner::start(job, Some(tx)).unwrap();
    let outcome = handle.await.unwrap();
    let Outcome::Done { verification: Some(check), .. } = &outcome else { panic!("{outcome:?}") };
    assert!(check.ok(), "{check:?}");
    assert!(check.video_sec.is_some_and(|v| (v - 2.0).abs() < 0.1), "{check:?}");
    assert_eq!(check.audio_sec.len(), 1);
    assert!(output.exists() && !partial.exists());

    let mut last = None;
    while let Ok(Event::Progress(p)) = rx.try_recv() {
        last = Some(p);
    }
    assert_eq!(last.unwrap().percent, 100.0);

    let out = probe::probe(&bins.ffprobe, &output).await.unwrap();
    let v = out.video.unwrap();
    assert_eq!((v.width, v.height), (1280, 720));
    assert!((v.fps - 30.0).abs() < 0.1);
    assert_eq!(out.audio[0].channels, 2);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Next progress event within `within`, skipping other events.
async fn next_progress(rx: &mut mpsc::UnboundedReceiver<Event>, within: Duration) -> Option<runner::Progress> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(Event::Progress(p))) => return Some(p),
            Ok(Some(_)) => continue,
            _ => return None,
        }
    }
}

#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn pause_resume_and_cancel() {
    let bins = locator::locate(None).await.unwrap();
    pause_resume_cancel_check(&bins.ffmpeg, &[], "cancel").await;
}

/// The same through a launcher that runs ffmpeg as a child process, like the Chocolatey
/// and Scoop shims (`C:\ProgramData\chocolatey\bin\ffmpeg.exe` on the CI runner):
/// pause and cancel must reach the real ffmpeg, not just the launcher.
#[cfg(windows)]
#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn pause_resume_and_cancel_through_a_launcher() {
    let bins = locator::locate(None).await.unwrap();
    let cmd = PathBuf::from(std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into()));
    let ffmpeg = bins.ffmpeg.to_string_lossy().into_owned();
    pause_resume_cancel_check(&cmd, &["/c".to_string(), ffmpeg], "launcher").await;
}

/// Run a long encode with `program` (`prefix` before ffmpeg's own args), pause, check no
/// progress arrives, resume, cancel, and check it stopped and cleaned up.
async fn pause_resume_cancel_check(program: &Path, prefix: &[String], name: &str) {
    let dir = scratch(name);
    let output = dir.join("long.mp4");
    let partial = runner::partial_path(&output);
    // A 2-minute encode read at real-time speed (`-re`), so it outlasts this test on any
    // machine. Throttling the input, not the encoder, keeps CPU load low on slow CI
    // runners and lets `q` finish quickly: a `veryslow` preset holds a deep lookahead
    // that can take longer than CANCEL_KILL to flush there.
    let args: Vec<String> = [
        "-hide_banner", "-y", "-nostats", "-progress", "pipe:1", "-stats_period", "0.2",
        "-re", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30", "-t", "120",
        "-c:v", "libx264", "-preset", "ultrafast",
    ]
    .map(String::from)
    .into_iter()
    .chain([partial.to_string_lossy().into_owned()])
    .collect();
    let args: Vec<String> = prefix.iter().cloned().chain(args).collect();
    let job = Job {
        ffmpeg: program.to_path_buf(),
        passes: vec![],
        args,
        input: dir.join("unused"),
        partial: partial.clone(),
        output: output.clone(),
        duration_sec: 120.0,
        discard_if_not_smaller: false,
        log: None,
        verify: None,
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (ctl, handle) = runner::start(job, Some(tx)).unwrap();

    assert!(next_progress(&mut rx, Duration::from_secs(10)).await.is_some(), "encode started");

    ctl.pause();
    assert_eq!(rx.recv().await, Some(Event::Paused));
    tokio::time::sleep(Duration::from_millis(500)).await; // let in-flight lines arrive
    while rx.try_recv().is_ok() {}
    assert!(next_progress(&mut rx, Duration::from_millis(1500)).await.is_none(), "no progress while paused");

    ctl.resume();
    assert!(next_progress(&mut rx, Duration::from_secs(5)).await.is_some(), "progress after resume");

    let t = Instant::now();
    ctl.cancel();
    let outcome = handle.await.unwrap();
    assert_eq!(outcome, Outcome::Cancelled);
    assert!(t.elapsed() < runner::CANCEL_KILL, "stopped in {:?}", t.elapsed());
    // On Windows a still-running ffmpeg keeps the file open, so it couldn't be deleted.
    assert!(!partial.exists(), "partial file deleted (and no ffmpeg left writing it)");
    assert!(!output.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn verification_reports_short_audio() {
    let bins = locator::locate(None).await.unwrap();
    let dir = scratch("verify");
    let input = dir.join("in.mp4");
    make_clip(&bins.ffmpeg, &input, &[
        "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=30",
        "-f", "lavfi", "-i", "sine=f=440",
        "-t", "4", "-c:v", "libx264", "-c:a", "aac",
    ])
    .await;
    let source = probe::probe(&bins.ffprobe, &input).await.unwrap();
    let output = dir.join("out.mp4");
    let partial = runner::partial_path(&output);
    // A "conversion" that cuts the audio at 1.5 s while the video runs to 4 s.
    let args: Vec<String> = ["-hide_banner", "-y", "-nostats", "-progress", "pipe:1", "-i"]
        .map(String::from)
        .into_iter()
        .chain([input.to_string_lossy().into_owned()])
        .chain(["-map", "0", "-c", "copy", "-af", "atrim=0:1.5", "-c:a", "aac"].map(String::from))
        .chain([partial.to_string_lossy().into_owned()])
        .collect();
    let job = Job {
        ffmpeg: bins.ffmpeg.clone(),
        passes: vec![],
        args,
        input: input.clone(),
        partial,
        output: output.clone(),
        duration_sec: source.duration_sec,
        discard_if_not_smaller: false,
        log: None,
        verify: Some(VerifyWith { ffprobe: bins.ffprobe.clone(), source: Some(source) }),
    };
    let (_ctl, handle) = runner::start(job, None).unwrap();
    let outcome = handle.await.unwrap();
    let Outcome::Done { verification: Some(check), .. } = &outcome else { panic!("{outcome:?}") };
    eprintln!("{check:?}");
    assert!(!check.ok());
    assert!(check.issues[0].starts_with("audio track 1 is 1.5"), "{:?}", check.issues);
    assert!(output.exists(), "the output is kept; the caller decides");
    std::fs::remove_dir_all(dir).unwrap();
}
