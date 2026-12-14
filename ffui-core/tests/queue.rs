//! Queue integration tests against the real system FFmpeg.
//! Run with: cargo test -p ffui-core --test queue -- --ignored --test-threads=1

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

use ffui_core::locator;
use ffui_core::profiles::Library;
use ffui_core::queue::{self, Config, Item, ItemId, Limits, State, Update, store};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ffui-qit-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn make_clip(ffmpeg: &Path, out: &Path, args: &[&str]) {
    let st = tokio::process::Command::new(ffmpeg).args(["-v", "error", "-y"]).args(args).arg(out).status().await.unwrap();
    assert!(st.success());
}

fn config(dir: &Path, limits: Limits, default_profile: &str) -> Config {
    Config {
        limits,
        store: Some(dir.join("queue.json")),
        out_dir: None,
        naming_template: ffui_core::runner::DEFAULT_TEMPLATE.into(),
        log_dir: Some(dir.join("logs")),
        default_profile: default_profile.into(),
        analysis_cache: None,
    }
}

/// Latest state of every item, kept up to date from the update stream.
struct View {
    rx: UnboundedReceiver<Update>,
    items: HashMap<ItemId, Item>,
    order: Vec<ItemId>,
}

impl View {
    fn new(rx: UnboundedReceiver<Update>) -> View {
        View { rx, items: HashMap::new(), order: Vec::new() }
    }

    /// Apply updates until `done` holds, or panic after `within`.
    async fn until(&mut self, within: Duration, what: &str, done: impl Fn(&View) -> bool) {
        let deadline = tokio::time::Instant::now() + within;
        while !done(self) {
            match tokio::time::timeout_at(deadline, self.rx.recv()).await {
                Ok(Some(u)) => self.apply(u),
                Ok(None) => panic!("queue ended while waiting for: {what}"),
                Err(_) => panic!("timed out waiting for: {what}\n{:#?}", self.states()),
            }
        }
    }

    fn apply(&mut self, u: Update) {
        match u {
            Update::Added(it) => {
                self.order.push(it.id);
                self.items.insert(it.id, it);
            }
            Update::Changed(it) => {
                self.items.insert(it.id, it);
            }
            Update::Removed(id) => {
                self.items.remove(&id);
                self.order.retain(|&i| i != id);
            }
            Update::Order(o) => self.order = o,
            Update::Notice(n) => eprintln!("notice: {n}"),
            Update::Detection(_) => {}
        }
    }

    fn by_order(&self) -> Vec<&Item> {
        self.order.iter().map(|id| &self.items[id]).collect()
    }

    fn states(&self) -> Vec<(String, State, Option<String>)> {
        self.by_order()
            .iter()
            .map(|i| (i.input.file_name().unwrap().to_string_lossy().into_owned(), i.state, i.message.clone()))
            .collect()
    }

    fn all_finished(&self, n: usize) -> bool {
        self.order.len() == n && self.items.values().all(|i| i.state.is_finished())
    }
}

#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn runs_a_batch_with_unique_outputs() {
    let bins = locator::locate(None).await.unwrap();
    let dir = scratch("batch");
    let big = dir.join("big clip.mp4");
    make_clip(&bins.ffmpeg, &big, &[
        "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30", "-f", "lavfi", "-i", "sine=f=440",
        "-t", "2", "-c:v", "libx264", "-b:v", "6M", "-c:a", "aac",
    ])
    .await;
    let small = dir.join("small.mp4");
    make_clip(&bins.ffmpeg, &small, &[
        "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=30", "-f", "lavfi", "-i", "sine=f=440",
        "-t", "2", "-c:v", "libx264", "-b:v", "200k", "-c:a", "aac", "-b:a", "96k", "-ac", "2",
    ])
    .await;
    let junk = dir.join("notes.txt");
    std::fs::write(&junk, "not a video").unwrap();

    let lib = Library::load(&dir.join("profiles"));
    // Enough slots that both copies of the big clip run at once, whatever encoder wins.
    let limits = Limits { software: 2, hardware: 2 };
    let (q, rx) = queue::start(bins.clone(), lib, config(&dir, limits, "share-720p-h264"));
    let mut view = View::new(rx);
    q.add(vec![big.clone(), big.clone(), small.clone(), junk.clone()]);
    view.until(Duration::from_secs(120), "all four finished", |v| v.all_finished(4)).await;

    let items = view.by_order();
    eprintln!("{:#?}", view.states());
    assert_eq!(items[0].state, State::Done, "{:?}", items[0].message);
    assert_eq!(items[1].state, State::Done, "{:?}", items[1].message);
    let (a, b) = (items[0].output.clone().unwrap(), items[1].output.clone().unwrap());
    assert_ne!(a, b, "two jobs of the same input never share an output");
    assert!(a.exists() && b.exists());
    assert!(items[0].result.as_ref().is_some_and(|r| r.out_size < r.in_size && r.issues.is_empty()));
    assert!(dir.join("logs").join(format!("{}.log", items[0].id)).exists());
    assert!(items[0].thumbnail.as_ref().is_some_and(|t| t.rgba.len() == 160 * 90 * 4), "thumbnail grabbed");
    assert!(items[0].plan.as_ref().and_then(|p| p.estimate).is_some(), "size estimate");
    assert_eq!(items[2].state, State::Skipped, "{:?}", items[2].message);
    assert_eq!(items[3].state, State::Failed);
    assert!(items[3].message.as_deref().unwrap().contains("Not a readable media file"));

    // Clear finished, then reorder and remove on a fresh pair.
    q.clear_finished();
    view.until(Duration::from_secs(5), "cleared", |v| v.order.is_empty()).await;
    q.shutdown().await;
    let saved = store::load(&dir.join("queue.json")).saved;
    assert!(saved.items.is_empty());
    assert!(saved.next_id > 4, "ids are never reused");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
#[ignore = "needs ffmpeg on PATH"]
async fn pause_cancel_and_restart_after_shutdown() {
    let bins = locator::locate(None).await.unwrap();
    let dir = scratch("restart");
    let input = dir.join("long.mp4");
    make_clip(&bins.ffmpeg, &input, &[
        "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30", "-t", "40", "-c:v", "libx264", "-preset", "ultrafast",
    ])
    .await;
    // A slow software-only profile so the encode is still running when we act on it.
    let profiles = dir.join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    let mut p = Library::load(&profiles).get("share-720p-h264").unwrap();
    p.id = "user.slow".into();
    p.video.backends = vec!["software".into()];
    p.video.speed = "small".into();
    std::fs::write(profiles.join("user.slow.ffprofile.json"), serde_json::to_string(&p).unwrap()).unwrap();

    let cfg = config(&dir, Limits::default(), "user.slow");
    let (q, rx) = queue::start(bins.clone(), Library::load(&profiles), cfg.clone());
    let mut view = View::new(rx);
    q.add(vec![input.clone(), input.clone()]);
    let progressed = |v: &View| {
        v.order.len() == 2
            && v.items.values().any(|i| i.state == State::Running && i.progress.as_ref().is_some_and(|p| p.percent > 0.0))
            && v.items.values().any(|i| i.state == State::Waiting)
    };
    view.until(Duration::from_secs(60), "one job progressing, one waiting (one software job at a time)", progressed).await;
    let first = *view.order.iter().find(|id| view.items[id].state == State::Running).unwrap();
    let second = *view.order.iter().find(|&&id| id != first).unwrap();

    // Reorder: moving the waiting item first doesn't stop the running one.
    q.move_to(second, 0);
    view.until(Duration::from_secs(5), "reordered", |v| v.order == [second, first]).await;

    q.pause(first);
    view.until(Duration::from_secs(5), "paused", |v| v.items[&first].state == State::Paused).await;
    q.resume(first);
    view.until(Duration::from_secs(5), "resumed", |v| v.items[&first].state == State::Running).await;
    assert_ne!(view.items[&first].output, view.items[&second].output, "waiting item shows a different output name");

    // Close the app mid-encode: the job stops, its partial file goes, and it is saved
    // to restart on the next launch.
    let partial = ffui_core::runner::partial_path(view.items[&first].output.as_ref().unwrap());
    q.shutdown().await;
    assert!(!partial.exists(), "partial deleted on shutdown");
    let saved = store::load(&dir.join("queue.json")).saved;
    assert_eq!(saved.items.len(), 2);
    assert!(saved.items.iter().all(|i| i.state == State::Probing), "{:?}", saved.items);
    assert_eq!(saved.items[0].id, second, "order is saved");
    let note = saved.items.iter().find(|i| i.id == first).and_then(|i| i.message.clone()).unwrap_or_default();
    assert!(note.contains("Restarted"), "the interrupted job says why it runs again: {note:?}");

    // Next launch: both come back and start again by themselves, in the saved order.
    let (q, rx) = queue::start(bins.clone(), Library::load(&profiles), cfg);
    let mut view = View::new(rx);
    // (Order decides among planned items; whichever probe finishes first may start first.)
    view.until(Duration::from_secs(60), "one restarted job running, one waiting", |v| {
        let s: Vec<State> = v.by_order().iter().map(|i| i.state).collect();
        s.len() == 2 && s.contains(&State::Running) && s.contains(&State::Waiting)
    })
    .await;
    assert_eq!(view.order, [second, first], "saved order restored");
    let running = *view.order.iter().find(|id| view.items[id].state == State::Running).unwrap();
    let waiting = if running == first { second } else { first };

    // Cancel the waiting one, then the running one; neither leaves files behind.
    q.cancel(waiting);
    view.until(Duration::from_secs(5), "waiting item cancelled", |v| v.items[&waiting].state == State::Cancelled).await;
    q.cancel(running);
    view.until(Duration::from_secs(15), "running item cancelled", |v| v.items[&running].state == State::Cancelled).await;
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("user.slow"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // Retry puts a cancelled item back in the queue.
    q.retry(vec![first]);
    view.until(Duration::from_secs(30), "retried item running", |v| v.items[&first].state == State::Running).await;
    q.shutdown().await;
    std::fs::remove_dir_all(dir).unwrap();
}
