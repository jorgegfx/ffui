//! Test hook for checking the real app without clicking through it.
//!
//! - `FFUI_TEST_ADD="a.mp4;some\folder"` (separator `;` on Windows, `:` elsewhere): add
//!   the files at startup on an in-memory queue with default settings, print every row
//!   (and the first file's command) to stderr once all are finished, then quit.
//! - `FFUI_TEST_SNAPSHOT=<dir>`: before quitting, save a snapshot of every screen as raw
//!   RGBA (`<screen>-<w>x<h>.rgba`; convert with
//!   `ffmpeg -f rawvideo -pix_fmt rgba -s <w>x<h> -i f.rgba f.png`). The last shot,
//!   `detail`, shows File detail of the first file with a preview and the
//!   "Looks stretched?" picker open.

use std::path::PathBuf;
use std::time::Duration;

use ffui_core::queue::{self, ItemId};
use slint::{ComponentHandle, Model};

use crate::{Bridge, MainWindow, with_app};

pub struct TestHook {
    files: Vec<PathBuf>,
    snapshot_dir: Option<PathBuf>,
}

impl TestHook {
    pub fn from_env() -> Option<TestHook> {
        let list = std::env::var_os("FFUI_TEST_ADD")?;
        Some(TestHook {
            files: std::env::split_paths(&list).flat_map(|p| queue::expand(&p)).collect(),
            snapshot_dir: std::env::var_os("FFUI_TEST_SNAPSHOT").map(PathBuf::from),
        })
    }

    pub fn start(self, ui: &MainWindow) -> slint::Timer {
        let expected = self.files.len();
        with_app(|a| a.add(self.files));
        let weak = ui.as_weak();
        let dir = self.snapshot_dir;
        let mut step = 0usize;
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(400), move || {
            let Some(ui) = weak.upgrade() else { return };
            let b = ui.global::<Bridge>();
            if step == 0 {
                let rows = b.get_files();
                let finished = |s: &str| matches!(s, "done" | "kept" | "skipped" | "cancelled" | "failed");
                if rows.row_count() < expected || !rows.iter().all(|r| finished(&r.state)) || b.get_detecting() {
                    return;
                }
                for r in rows.iter() {
                    eprintln!("[{}] {} ({})\n  {}\n  {}\n  -> {}", r.state, r.name, r.profile, r.info, r.status.replace('\n', "\n  "), r.output);
                    for c in r.chips.iter() {
                        eprintln!("  chip[{}] {}", c.kind, c.text);
                    }
                }
                if let Some(first) = rows.iter().find(|r| r.state == "done") {
                    with_app(|a| a.select(Some(first.id as ItemId)));
                    eprintln!("command: {}", b.get_detail().command);
                }
            }
            // Snapshot sequence: each screen is shown on one tick and captured on the next.
            let shots: &[(&str, i32, i32)] =
                &[("queue", 0, 0), ("profiles", 1, 0), ("capabilities", 2, 0), ("settings", 3, 0), ("queue-light", 0, 1)];
            let Some(dir) = dir.as_ref() else {
                let _ = slint::quit_event_loop();
                return;
            };
            let i = step / 2;
            if i == shots.len() {
                // File detail with preview + picker: start both, then wait for them.
                if step.is_multiple_of(2) {
                    ui.set_screen(0);
                    ui.set_theme(0);
                    if let Some(first) = b.get_files().row_data(0) {
                        let id = first.id as ItemId;
                        with_app(|a| {
                            a.select(Some(id));
                            a.make_preview(id);
                        });
                    }
                    step += 1;
                    return;
                }
                if b.get_preview_state() == "working" {
                    return;
                }
                if !b.get_picker_open() {
                    if let Some(first) = b.get_files().row_data(0) {
                        with_app(|a| a.open_picker(first.id as ItemId));
                    }
                    return;
                }
                if b.get_picker_loading() {
                    return;
                }
                eprintln!("preview: {} | {}", b.get_preview_state(), b.get_preview_info().replace('\n', " | "));
                if let Ok(buf) = ui.window().take_snapshot() {
                    let _ = std::fs::write(dir.join(format!("detail-{}x{}.rgba", buf.width(), buf.height())), buf.as_bytes());
                }
                let _ = slint::quit_event_loop();
                return;
            }
            let (name, screen, theme) = shots[i];
            if step.is_multiple_of(2) {
                ui.set_screen(screen);
                ui.set_theme(theme);
            } else {
                match ui.window().take_snapshot() {
                    Ok(buf) => {
                        let path = dir.join(format!("{name}-{}x{}.rgba", buf.width(), buf.height()));
                        let _ = std::fs::create_dir_all(dir);
                        if let Err(e) = std::fs::write(&path, buf.as_bytes()) {
                            eprintln!("snapshot {name}: {e}");
                        }
                    }
                    Err(e) => eprintln!("snapshot {name}: {e}"),
                }
            }
            step += 1;
        });
        timer
    }
}
