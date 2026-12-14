// Release builds on Windows are GUI apps: no console window behind the app. Output to
// stderr (test hook) still works when the app is started with redirected handles.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! ffui desktop app: a Slint window over `ffui_core`.
//!
//! The queue owns all job state and runs on the tokio runtime. This file keeps the UI
//! state (`App`, on the UI thread only), turns queue updates into what the screens show
//! (`view`), and turns UI actions into queue commands.
//! - OS file drops arrive through the winit `DroppedFile` hook (Slint's `DropArea`
//!   doesn't receive OS drops with the winit backend).
//! - The widget style is chosen in build.rs per target OS.

mod platform;
mod testhook;
mod view;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ffui_core::analysis;
use ffui_core::aspect;
use ffui_core::capabilities::Capabilities;
use ffui_core::jobfile;
use ffui_core::preview::{self, Preview};
use ffui_core::thumbnail;
use ffui_core::diagnostics;
use ffui_core::locator::{self, Binaries};
use ffui_core::profiles::Library;
use ffui_core::queue::{self, Detection, Item, ItemId, Limits, QueueHandle, State, Update};
use ffui_core::runner;
use ffui_core::settings::{self, Settings, Theme};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use slint::{ComponentHandle, Image, Model, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel, Weak};

slint::include_modules!();

/// Longest wait for running jobs to stop when the window closes.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(15);

/// UI-side state. Lives on the UI thread only (see `APP`).
struct App {
    ui: Weak<MainWindow>,
    rt: tokio::runtime::Handle,
    queue: Option<QueueHandle>,
    rows: Rc<VecModel<FileRow>>,
    /// Latest copy of every item, for File detail and keyboard actions.
    items: HashMap<ItemId, Item>,
    /// Thumbnail images by item, keyed by the thumbnail's address so they're built once.
    thumbs: HashMap<ItemId, (usize, Image)>,
    library: Library,
    bins: Option<Binaries>,
    caps: Option<Arc<Capabilities>>,
    settings: Settings,
    /// `None` in test runs: settings are neither read nor written.
    settings_path: Option<PathBuf>,
    selected: Option<ItemId>,
    /// Test runs keep the queue in memory.
    persist_queue: bool,
    /// Preview + compare being shown, if any.
    player: Option<Player>,
    /// Bumped for every preview or picker request, so a late result is dropped.
    preview_gen: u64,
}

/// A finished preview playing in File detail.
struct Player {
    id: ItemId,
    before: Vec<Image>,
    after: Vec<Image>,
    frame: usize,
    _timer: slint::Timer,
    preview: Preview,
}

fn rgba_image(rgba: &[u8], w: u32, h: u32) -> Image {
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, w, h))
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Run `f` on the app state. Returns `None` if there is none yet or it's already in use
/// (a callback re-entered while a native dialog was open): the action is dropped.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Runtime::new()?;
    let test = testhook::TestHook::from_env();

    let mut notices = Vec::new();
    let settings_path = if test.is_some() { None } else { settings::default_path() };
    let mut settings = match settings_path.as_deref().map(settings::load) {
        Some((s, problem)) => {
            notices.extend(problem);
            s
        }
        None => Settings::default(),
    };
    let library = Library::load_default();
    for (path, why) in &library.problems {
        notices.push(format!("Profile {} skipped: {why}", path.display()));
    }
    if library.entry(&settings.default_profile).is_none() {
        settings.default_profile = Settings::default().default_profile;
    }
    let bins = match rt.block_on(locator::locate(settings.ffmpeg_path.as_deref())) {
        Ok(b) => Some(b),
        Err(e) => {
            if settings.ffmpeg_path.is_some() {
                notices.push(format!("The chosen FFmpeg can't be used ({e}); using the one found automatically."));
            }
            match rt.block_on(locator::locate(None)) {
                Ok(b) => Some(b),
                Err(e) => {
                    notices.push(format!("{e}. Install it ({}) or choose it on the Capabilities screen.", locator::install_hint()));
                    None
                }
            }
        }
    };
    if let Some(dir) = runner::log_dir() {
        runner::prune_logs(&dir, Duration::from_secs(30 * 24 * 3600));
    }

    let ui = MainWindow::new()?;
    let rows = Rc::new(VecModel::<FileRow>::default());
    {
        let b = ui.global::<Bridge>();
        b.set_files(rows.clone().into());
        b.set_quality_choices(view::choice_labels(view::QUALITY_CHOICES));
        b.set_resolution_choices(view::choice_labels(view::RESOLUTION_CHOICES));
        b.set_step_choices(view::step_choice_labels());
        b.set_backends(view::backend_labels());
        b.set_app_version(env!("CARGO_PKG_VERSION").into());
        b.set_data_dir(data_dir().map(|d| d.display().to_string()).unwrap_or_default().into());
        b.set_profiles_dir(library.dir.display().to_string().into());
        b.set_notice(notices.join("\n").into());
    }

    APP.with(|a| {
        *a.borrow_mut() = Some(App {
            ui: ui.as_weak(),
            rt: rt.handle().clone(),
            queue: None,
            rows,
            items: HashMap::new(),
            thumbs: HashMap::new(),
            library,
            bins: None,
            caps: None,
            settings,
            settings_path,
            selected: None,
            persist_queue: test.is_none(),
            player: None,
            preview_gen: 0,
        })
    });
    with_app(|a| {
        a.refresh_profiles();
        a.settings_to_ui();
        match bins {
            Some(b) => a.start_queue(b),
            None => a.ui(|ui| ui.global::<Bridge>().set_ffmpeg_line("FFmpeg not found".into())),
        }
    });

    wire_callbacks(&ui);

    // File drops from the OS file manager.
    ui.window().on_winit_window_event(|_, ev| {
        match ev {
            WindowEvent::HoveredFile(_) => {
                with_app(|a| a.ui(|ui| ui.global::<Bridge>().set_hovering(true)));
            }
            WindowEvent::HoveredFileCancelled => {
                with_app(|a| a.ui(|ui| ui.global::<Bridge>().set_hovering(false)));
            }
            WindowEvent::DroppedFile(p) => {
                with_app(|a| {
                    a.ui(|ui| ui.global::<Bridge>().set_hovering(false));
                    if p.to_string_lossy().to_ascii_lowercase().ends_with(jobfile::SUFFIX) {
                        a.import_queue(p);
                    } else {
                        a.add(queue::expand(p));
                    }
                });
            }
            _ => {}
        }
        EventResult::Propagate
    });

    let _test_timer = test.map(|t| t.start(&ui));
    ui.invoke_focus_keys();
    ui.run()?;

    // Stop running jobs (they restart on the next launch) and save the queue.
    if let Some(q) = with_app(|a| a.queue.clone()).flatten() {
        let _ = rt.block_on(async { tokio::time::timeout(SHUTDOWN_WAIT, q.shutdown()).await });
    }
    APP.with(|a| a.borrow_mut().take());
    rt.shutdown_timeout(Duration::from_secs(2));
    Ok(())
}

/// `<OS app-data dir>/ffui`.
fn data_dir() -> Option<PathBuf> {
    settings::default_path().and_then(|p| p.parent().map(Path::to_path_buf))
}

fn wire_callbacks(ui: &MainWindow) {
    let b = ui.global::<Bridge>();
    let id = |i: i32| i as ItemId;
    let q = |f: &dyn Fn(&QueueHandle)| {
        with_app(|a| {
            if let Some(q) = &a.queue {
                f(q)
            }
        });
    };

    b.on_dismiss_notice(|| {
        with_app(|a| a.ui(|ui| ui.global::<Bridge>().set_notice("".into())));
    });

    // --- queue --------------------------------------------------------------------
    b.on_add_files(|| {
        let picked = rfd::FileDialog::new()
            .add_filter("Video", queue::MEDIA_EXTS)
            .add_filter("All files", &["*"])
            .pick_files()
            .unwrap_or_default();
        with_app(|a| a.add(picked));
    });
    b.on_add_folder(|| {
        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
            with_app(|a| a.add(queue::expand(&dir)));
        }
    });
    b.on_import_queue(|| {
        let picked = rfd::FileDialog::new().set_title("Import queue").add_filter("Queue file", &["json"]).pick_file();
        if let Some(p) = picked {
            with_app(|a| a.import_queue(&p));
        }
    });
    b.on_export_queue(|| {
        let picked = rfd::FileDialog::new()
            .set_title("Export queue")
            .set_file_name(format!("queue{}", jobfile::SUFFIX))
            .add_filter("Queue file", &["json"])
            .save_file();
        if let Some(p) = picked {
            with_app(|a| a.export_queue(&p));
        }
    });
    b.on_clear_finished(move || q(&|q| q.clear_finished()));
    b.on_set_default_profile(|i| {
        with_app(|a| {
            if let Some(p) = a.profile_id(i) {
                a.set_default_profile(&p);
            }
        });
    });
    b.on_apply_profile_to_all(|i| {
        with_app(|a| {
            if let (Some(p), Some(q)) = (a.profile_id(i), &a.queue) {
                q.set_profile(a.items.keys().copied().collect(), &p);
            }
        });
    });
    b.on_set_profile(move |i, p| {
        with_app(|a| {
            if let (Some(p), Some(q)) = (a.profile_id(p), &a.queue) {
                q.set_profile(vec![id(i)], &p);
            }
        });
    });
    b.on_pause_or_resume(|i| {
        with_app(|a| a.pause_or_resume(i as ItemId));
    });
    b.on_cancel(move |i| q(&|q| q.cancel(id(i))));
    b.on_retry(move |i| q(&|q| q.retry(vec![id(i)])));
    b.on_remove(move |i| q(&|q| q.remove(vec![id(i)])));
    b.on_move_item(|i, delta| {
        with_app(|a| {
            let Some(pos) = a.row_index(i as ItemId) else { return };
            let to = (pos as i32 + delta).clamp(0, a.rows.row_count() as i32 - 1) as usize;
            if let Some(q) = &a.queue {
                q.move_to(i as ItemId, to);
            }
        });
    });
    b.on_show_output(|i| {
        let out = with_app(|a| a.items.get(&(i as ItemId)).and_then(|it| it.output.clone())).flatten();
        if let Some(o) = out {
            platform::reveal(&o);
        }
    });
    b.on_open_log(|i| {
        let log = with_app(|a| a.items.get(&(i as ItemId)).and_then(|it| it.log.clone())).flatten();
        if let Some(l) = log {
            platform::open(&l);
        }
    });
    b.on_select(|i| {
        with_app(|a| a.select((i >= 0).then_some(i as ItemId)));
    });
    ui.on_key_pause(|| {
        with_app(|a| {
            if let Some(s) = a.selected {
                a.pause_or_resume(s);
            }
        });
    });
    ui.on_key_remove(|| {
        with_app(|a| a.remove_selected());
    });
    ui.on_key_select(|delta| {
        with_app(|a| a.move_selection(delta));
    });

    // --- file detail ----------------------------------------------------------------
    b.on_set_overrides(move |i, quality, resolution| {
        with_app(|a| {
            let base = a.items.get(&id(i)).map(|it| it.overrides.clone()).unwrap_or_default();
            a.set_overrides(id(i), view::overrides_from(quality, resolution, &base));
        });
    });
    b.on_set_step(move |i, step, choice| {
        with_app(|a| {
            let base = a.items.get(&id(i)).map(|it| it.overrides.clone()).unwrap_or_default();
            a.set_overrides(id(i), view::with_step(&base, &step, choice));
        });
    });
    b.on_open_picker(move |i| {
        with_app(|a| a.open_picker(id(i)));
    });
    b.on_close_picker(|| {
        with_app(|a| a.ui(|ui| ui.global::<Bridge>().set_picker_open(false)));
    });
    b.on_pick_aspect(move |i, dar| {
        with_app(|a| {
            let base = a.items.get(&id(i)).map(|it| it.overrides.clone()).unwrap_or_default();
            let dar = (!dar.is_empty()).then_some(dar.as_str());
            a.set_overrides(id(i), view::with_aspect(&base, dar));
            a.ui(|ui| ui.global::<Bridge>().set_picker_open(false));
        });
    });
    b.on_make_preview(move |i| {
        with_app(|a| a.make_preview(id(i)));
    });
    b.on_close_preview(|| {
        with_app(|a| a.close_preview());
    });

    // --- capabilities -----------------------------------------------------------------
    b.on_redetect(|| {
        with_app(|a| match &a.queue {
            Some(q) => q.redetect(None),
            None => a.use_ffmpeg(a.settings.ffmpeg_path.clone()),
        });
    });
    b.on_choose_ffmpeg(|| {
        let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        let picked = rfd::FileDialog::new().set_title(format!("Choose {exe}")).set_file_name(exe).pick_file();
        if let Some(p) = picked {
            with_app(|a| a.use_ffmpeg(Some(p)));
        }
    });
    b.on_use_auto_ffmpeg(|| {
        with_app(|a| a.use_ffmpeg(None));
    });

    // --- profiles ---------------------------------------------------------------------
    b.on_set_default_profile_id(|p| {
        with_app(|a| a.set_default_profile(p.as_str()));
    });
    b.on_open_profiles_folder(|| {
        let dir = with_app(|a| a.library.dir.clone());
        if let Some(d) = dir {
            let _ = std::fs::create_dir_all(&d);
            platform::open(&d);
        }
    });
    b.on_reload_profiles(|| {
        with_app(|a| a.reload_profiles());
    });

    // --- settings ---------------------------------------------------------------------
    b.on_choose_output_dir(|| {
        if let Some(d) = rfd::FileDialog::new().pick_folder() {
            with_app(|a| a.ui(|ui| ui.global::<Bridge>().set_output_dir(d.display().to_string().into())));
        }
    });
    b.on_clear_output_dir(|| {
        with_app(|a| a.ui(|ui| ui.global::<Bridge>().set_output_dir("".into())));
    });
    b.on_apply_settings(|| {
        with_app(|a| a.apply_settings_from_ui());
    });
    b.on_reset_settings(|| {
        with_app(|a| {
            let ffmpeg_path = a.settings.ffmpeg_path.clone();
            a.settings = Settings { ffmpeg_path, ..Settings::default() };
            a.settings_to_ui();
            a.apply_settings_from_ui();
        });
    });
    b.on_open_data_dir(|| {
        if let Some(d) = data_dir() {
            let _ = std::fs::create_dir_all(&d);
            platform::open(&d);
        }
    });
}

impl App {
    fn ui(&self, f: impl FnOnce(&MainWindow)) {
        if let Some(ui) = self.ui.upgrade() {
            f(&ui);
        }
    }

    fn notice(&self, text: impl Into<SharedString>) {
        let text = text.into();
        self.ui(|ui| ui.global::<Bridge>().set_notice(text));
    }

    fn start_queue(&mut self, bins: Binaries) {
        let config = queue::Config {
            limits: self.settings.concurrency,
            store: if self.persist_queue { queue::store::default_path() } else { None },
            out_dir: self.settings.output_dir.clone(),
            naming_template: self.settings.naming_template.clone(),
            log_dir: runner::log_dir(),
            default_profile: self.settings.default_profile.clone(),
            analysis_cache: analysis::default_cache_dir(),
        };
        let (q, mut updates) = {
            let _rt = self.rt.enter();
            queue::start(bins.clone(), self.library.clone(), config)
        };
        // Queue updates → UI thread. The queue already throttles progress.
        self.rt.spawn(async move {
            while let Some(u) = updates.recv().await {
                if slint::invoke_from_event_loop(move || {
                    with_app(|a| a.apply(u));
                })
                .is_err()
                {
                    break;
                }
            }
        });
        self.queue = Some(q);
        self.set_bins(bins);
    }

    fn set_bins(&mut self, bins: Binaries) {
        let line = format!("FFmpeg {}\nstyle: {}", bins.version, env!("FFUI_SLINT_STYLE"));
        self.bins = Some(bins);
        self.ui(|ui| ui.global::<Bridge>().set_ffmpeg_line(line.into()));
        self.refresh_capabilities();
    }

    /// Use the ffmpeg at `path` (or find one when `None`), remember the choice, and
    /// detect its capabilities.
    fn use_ffmpeg(&mut self, path: Option<PathBuf>) {
        let found = self.rt.block_on(locator::locate(path.as_deref()));
        match found {
            Err(e) => self.notice(format!("Can't use that FFmpeg: {e}")),
            Ok(bins) => {
                self.settings.ffmpeg_path = path;
                self.save_settings();
                self.notice("");
                match &self.queue {
                    Some(q) => {
                        q.redetect(Some(bins.clone()));
                        self.set_bins(bins);
                    }
                    None => self.start_queue(bins),
                }
            }
        }
    }

    fn add(&self, files: Vec<PathBuf>) {
        if files.is_empty() {
            return;
        }
        match &self.queue {
            Some(q) => q.add(files),
            None => self.notice("FFmpeg wasn't found, so files can't be added. Choose it on the Capabilities screen."),
        }
    }

    /// Profile id at combo-box index `i`.
    fn profile_id(&self, i: i32) -> Option<String> {
        self.library.entries().get(usize::try_from(i).ok()?).map(|e| e.profile.id.clone())
    }

    fn profile_index(&self, id: &str) -> i32 {
        self.library.entries().iter().position(|e| e.profile.id == id).map_or(-1, |i| i as i32)
    }

    fn profile_name(&self, id: &str) -> String {
        self.library.entry(id).map_or_else(|| format!("{id} (missing)"), |e| e.profile.name.clone())
    }

    fn row_index(&self, id: ItemId) -> Option<usize> {
        self.rows.iter().position(|r| r.id as ItemId == id)
    }

    fn thumb(&mut self, it: &Item) -> Option<Image> {
        let t = it.thumbnail.as_ref()?;
        let key = Arc::as_ptr(t) as usize;
        if let Some((k, img)) = self.thumbs.get(&it.id)
            && *k == key
        {
            return Some(img.clone());
        }
        let img = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&t.rgba, t.width, t.height));
        self.thumbs.insert(it.id, (key, img.clone()));
        Some(img)
    }

    fn row(&mut self, it: &Item) -> FileRow {
        let thumb = self.thumb(it);
        view::file_row(it, &self.profile_name(&it.profile_id), thumb)
    }

    fn apply(&mut self, u: Update) {
        match u {
            Update::Added(it) => {
                let row = self.row(&it);
                self.rows.push(row);
                self.items.insert(it.id, it);
            }
            Update::Changed(it) => {
                let row = self.row(&it);
                if let Some(i) = self.row_index(it.id) {
                    self.rows.set_row_data(i, row);
                }
                let id = it.id;
                self.items.insert(id, it);
                if self.selected == Some(id) {
                    self.refresh_detail();
                }
            }
            Update::Removed(id) => {
                if let Some(i) = self.row_index(id) {
                    self.rows.remove(i);
                }
                self.items.remove(&id);
                self.thumbs.remove(&id);
                if self.selected == Some(id) {
                    self.select(None);
                }
            }
            Update::Order(order) => {
                let mut all: Vec<FileRow> = self.rows.iter().collect();
                all.sort_by_key(|r| order.iter().position(|&id| id == r.id as ItemId));
                self.rows.set_vec(all);
            }
            Update::Notice(n) => self.notice(n),
            Update::Detection(d) => match d {
                Detection::Running => self.ui(|ui| ui.global::<Bridge>().set_detecting(true)),
                Detection::Ready { bins, caps } => {
                    self.caps = Some(caps);
                    self.set_bins(bins);
                    self.refresh_profiles();
                }
                Detection::Failed { bins, error } => {
                    self.caps = None;
                    self.set_bins(bins);
                    self.notice(error);
                }
            },
        }
    }

    // --- selection and File detail ---------------------------------------------------

    fn select(&mut self, id: Option<ItemId>) {
        let id = id.filter(|i| self.items.contains_key(i));
        if id != self.selected {
            self.close_preview();
            self.ui(|ui| ui.global::<Bridge>().set_picker_open(false));
        }
        self.selected = id;
        self.ui(|ui| ui.global::<Bridge>().set_selected_id(self.selected.map_or(-1, |i| i as i32)));
        self.refresh_detail();
        self.ui(|ui| ui.invoke_focus_keys());
    }

    fn refresh_detail(&self) {
        let Some(it) = self.selected.and_then(|i| self.items.get(&i)) else {
            self.ui(|ui| ui.global::<Bridge>().set_has_detail(false));
            return;
        };
        let profile = self.library.get(&it.profile_id).ok();
        let detail = view::detail(it, self.bins.as_ref().map(|b| b.ffmpeg.as_path()), profile.as_ref());
        let (qi, ri) = view::override_indices(&it.overrides);
        let pi = self.profile_index(&it.profile_id);
        self.ui(|ui| {
            let b = ui.global::<Bridge>();
            b.set_detail(detail);
            b.set_detail_profile_index(pi);
            b.set_detail_quality_index(qi);
            b.set_detail_resolution_index(ri);
            b.set_has_detail(true);
        });
    }

    fn set_overrides(&self, id: ItemId, o: queue::Overrides) {
        if let Some(q) = &self.queue {
            q.set_overrides(id, o);
        }
    }

    // --- queue files -------------------------------------------------------------------

    fn import_queue(&self, path: &Path) {
        let Some(q) = &self.queue else {
            return self.notice("FFmpeg wasn't found, so files can't be added. Choose it on the Capabilities screen.");
        };
        match jobfile::check(path, &self.library, &self.settings.default_profile) {
            Err(e) => self.notice(format!("Couldn't import {}: {e}", path.display())),
            Ok(report) => {
                let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                self.notice(if report.rejected.is_empty() { String::new() } else { format!("{name}: {}", report.summary()) });
                q.add_jobs(report.jobs);
            }
        }
    }

    fn export_queue(&self, path: &Path) {
        let base = path.parent().unwrap_or(Path::new(""));
        let items: Vec<&Item> = self
            .rows
            .iter()
            .filter_map(|r| self.items.get(&(r.id as ItemId)))
            .filter(|it| !it.state.is_finished())
            .collect();
        let file = jobfile::export(
            items.iter().map(|it| jobfile::ExportItem {
                input: &it.input,
                profile: &it.profile_id,
                target: it.target.as_ref(),
                overrides: &it.overrides,
            }),
            base,
        );
        let n = file.jobs.len();
        match std::fs::write(path, jobfile::to_json(&file)) {
            Ok(()) => self.notice(format!("Exported {n} unfinished file(s) to {}", path.display())),
            Err(e) => self.notice(format!("Couldn't write {}: {e}", path.display())),
        }
    }

    // --- "Looks stretched?" and preview ---------------------------------------------------

    fn open_picker(&mut self, id: ItemId) {
        let (Some(it), Some(bins)) = (self.items.get(&id), &self.bins) else { return };
        let Some(v) = it.media.as_ref().and_then(|m| m.video.as_ref()) else { return };
        let shown = aspect::check(v).shown as f32;
        let at = thumbnail::pick_time(it.media.as_ref().map_or(0.0, |m| m.duration_sec));
        let (ffmpeg, input) = (bins.ffmpeg.clone(), it.input.clone());
        self.preview_gen += 1;
        let generation = self.preview_gen;
        self.ui(|ui| {
            let b = ui.global::<Bridge>();
            b.set_picker_shown_ratio(shown);
            b.set_picker_loading(true);
            b.set_picker_open(true);
        });
        self.rt.spawn(async move {
            let still = preview::still(&ffmpeg, &input, at).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|a| {
                    if a.preview_gen != generation {
                        return;
                    }
                    match still {
                        Some(f) => {
                            let img = rgba_image(&f.frames[0], f.width, f.height);
                            a.ui(|ui| {
                                let b = ui.global::<Bridge>();
                                b.set_picker_still(img);
                                b.set_picker_loading(false);
                            });
                        }
                        None => {
                            a.ui(|ui| ui.global::<Bridge>().set_picker_open(false));
                            a.notice("Couldn't read a frame from this file.");
                        }
                    }
                });
            });
        });
    }

    fn make_preview(&mut self, id: ItemId) {
        let (Some(it), Some(bins), Some(caps)) = (self.items.get(&id), &self.bins, &self.caps) else { return };
        let Some(media) = it.media.clone() else { return };
        let profile = match self.library.get(&it.profile_id) {
            Ok(p) => it.overrides.apply(&p),
            Err(e) => return self.notice(e.to_string()),
        };
        let analysis = it.analysis.clone().unwrap_or_default();
        let (ffmpeg, caps, input) = (bins.ffmpeg.clone(), caps.clone(), it.input.clone());
        self.close_preview();
        self.preview_gen += 1;
        let generation = self.preview_gen;
        self.ui(|ui| ui.global::<Bridge>().set_preview_state("working".into()));
        self.rt.spawn(async move {
            let r = preview::render(&ffmpeg, &profile, &caps, &media, &analysis, &input).await;
            let _ = slint::invoke_from_event_loop(move || {
                let late = with_app(|a| a.preview_ready(id, generation, r));
                if let Some(Some(p)) = late {
                    p.discard();
                }
            });
        });
    }

    /// Show a finished preview. Returns it back when it's no longer wanted (to discard).
    fn preview_ready(&mut self, id: ItemId, generation: u64, r: Result<Preview, String>) -> Option<Preview> {
        if generation != self.preview_gen || self.selected != Some(id) {
            return r.ok();
        }
        let p = match r {
            Ok(p) => p,
            Err(e) => {
                self.ui(|ui| ui.global::<Bridge>().set_preview_state(format!("Preview failed: {e}").into()));
                return None;
            }
        };
        let imgs = |f: &preview::Frames| f.frames.iter().map(|x| rgba_image(x, f.width, f.height)).collect::<Vec<_>>();
        let (before, after) = (imgs(&p.source), imgs(&p.result));
        let full = self.items.get(&id).and_then(|it| it.plan.as_ref()).map_or(0.0, |pl| pl.out_duration_sec);
        let info = view::preview_info(&p, full);
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(1000 / preview::FPS as u64), || {
            with_app(|a| a.preview_tick());
        });
        self.ui(|ui| {
            let b = ui.global::<Bridge>();
            b.set_preview_before(before[0].clone());
            b.set_preview_after(after[0].clone());
            b.set_preview_info(info.into());
            b.set_preview_playing(true);
            b.set_preview_state("ready".into());
        });
        self.player = Some(Player { id, before, after, frame: 0, _timer: timer, preview: p });
        None
    }

    fn preview_tick(&mut self) {
        let playing = self.ui.upgrade().is_some_and(|ui| ui.global::<Bridge>().get_preview_playing());
        let Some(pl) = self.player.as_mut().filter(|_| playing) else { return };
        let n = pl.before.len().min(pl.after.len()).max(1);
        pl.frame = (pl.frame + 1) % n;
        let (b, a) = (pl.before[pl.frame.min(pl.before.len() - 1)].clone(), pl.after[pl.frame.min(pl.after.len() - 1)].clone());
        self.ui(|ui| {
            let g = ui.global::<Bridge>();
            g.set_preview_before(b);
            g.set_preview_after(a);
        });
    }

    fn close_preview(&mut self) {
        self.preview_gen += 1;
        if let Some(p) = self.player.take() {
            p.preview.discard();
            let _ = p.id;
        }
        self.ui(|ui| ui.global::<Bridge>().set_preview_state("".into()));
    }

    fn move_selection(&mut self, delta: i32) {
        let n = self.rows.row_count() as i32;
        if n == 0 {
            return;
        }
        let cur = self.selected.and_then(|s| self.row_index(s)).map_or(-1, |i| i as i32);
        let next = if cur < 0 { if delta > 0 { 0 } else { n - 1 } } else { (cur + delta).clamp(0, n - 1) };
        let id = self.rows.row_data(next as usize).map(|r| r.id as ItemId);
        self.select(id);
    }

    fn pause_or_resume(&self, id: ItemId) {
        let (Some(it), Some(q)) = (self.items.get(&id), &self.queue) else { return };
        match it.state {
            State::Paused => q.resume(id),
            State::Running => q.pause(id),
            _ => {}
        }
    }

    fn remove_selected(&mut self) {
        let Some(id) = self.selected else { return };
        if self.items.get(&id).is_some_and(|it| it.state.is_active()) {
            return;
        }
        let pos = self.row_index(id);
        if let Some(q) = &self.queue {
            q.remove(vec![id]);
        }
        // Select the row that takes its place (the update removing it arrives later).
        let next = pos.and_then(|p| self.rows.row_data(p + 1).or_else(|| p.checked_sub(1).and_then(|p| self.rows.row_data(p))));
        self.select(next.map(|r| r.id as ItemId));
    }

    // --- profiles ---------------------------------------------------------------------

    fn set_default_profile(&mut self, id: &str) {
        if self.library.entry(id).is_none() {
            return;
        }
        self.settings.default_profile = id.to_string();
        self.save_settings();
        if let Some(q) = &self.queue {
            q.set_default_profile(id);
        }
        self.refresh_profiles();
    }

    fn reload_profiles(&mut self) {
        self.library = Library::load(&self.library.dir.clone());
        if self.library.entry(&self.settings.default_profile).is_none() {
            self.settings.default_profile = Settings::default().default_profile;
        }
        if let Some(q) = &self.queue {
            q.reload_profiles();
        }
        self.refresh_profiles();
        let items: Vec<Item> = self.rows.iter().filter_map(|r| self.items.get(&(r.id as ItemId)).cloned()).collect();
        for it in items {
            let row = self.row(&it);
            if let Some(i) = self.row_index(it.id) {
                self.rows.set_row_data(i, row);
            }
        }
    }

    fn refresh_profiles(&self) {
        let names: Vec<SharedString> = self.library.entries().iter().map(|e| e.profile.name.as_str().into()).collect();
        let rows = view::profile_rows(&self.library, self.caps.as_deref(), &self.settings.default_profile);
        let problems: Vec<SharedString> =
            self.library.problems.iter().map(|(p, why)| format!("{}: {why}", p.display()).into()).collect();
        let default_index = self.profile_index(&self.settings.default_profile);
        self.ui(|ui| {
            let b = ui.global::<Bridge>();
            b.set_profile_names(view::model(names));
            b.set_default_profile_index(default_index);
            let (compress, improve): (Vec<ProfileRow>, Vec<ProfileRow>) = rows.into_iter().partition(|r| r.category == "compress");
            b.set_compress_profiles(view::model(compress));
            b.set_improve_profiles(view::model(improve));
            b.set_profile_problems(view::model(problems));
        });
        self.refresh_detail();
    }

    fn refresh_capabilities(&self) {
        let Some(bins) = &self.bins else { return };
        let caps = self.caps.as_deref();
        let info = view::ffmpeg_info(bins, caps);
        let (matrix, steps, flags, report) = match caps {
            Some(c) => (view::matrix(c), view::steps(c), c.configure_flags.join(" "), diagnostics::report(bins, c)),
            None => (Vec::new(), Vec::new(), String::new(), String::new()),
        };
        let detecting = caps.is_none();
        self.ui(|ui| {
            let b = ui.global::<Bridge>();
            b.set_ffmpeg_info(view::model(info));
            b.set_matrix(view::model(matrix));
            b.set_steps(view::model(steps));
            b.set_configure_flags(flags.into());
            b.set_report(report.into());
            b.set_detecting(detecting);
        });
    }

    // --- settings ---------------------------------------------------------------------

    fn settings_to_ui(&self) {
        let s = &self.settings;
        let theme = match s.theme {
            Theme::System => 0,
            Theme::Light => 1,
            Theme::Dark => 2,
        };
        self.ui(|ui| {
            let b = ui.global::<Bridge>();
            b.set_output_dir(s.output_dir.as_ref().map(|d| d.display().to_string()).unwrap_or_default().into());
            b.set_naming_template(s.naming_template.as_str().into());
            b.set_sw_limit(s.concurrency.software as i32);
            b.set_hw_limit(s.concurrency.hardware as i32);
            b.set_theme_index(theme);
            b.set_settings_problems("".into());
            b.set_settings_saved(false);
            ui.set_theme(theme);
        });
    }

    fn apply_settings_from_ui(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let b = ui.global::<Bridge>();
        let dir = b.get_output_dir();
        let new = Settings {
            output_dir: (!dir.is_empty()).then(|| PathBuf::from(dir.as_str())),
            naming_template: b.get_naming_template().trim().to_string(),
            concurrency: Limits { software: b.get_sw_limit().max(0) as usize, hardware: b.get_hw_limit().max(0) as usize },
            theme: match b.get_theme_index() {
                1 => Theme::Light,
                2 => Theme::Dark,
                _ => Theme::System,
            },
            ..self.settings.clone()
        };
        let problems = new.problems();
        if !problems.is_empty() {
            b.set_settings_saved(false);
            b.set_settings_problems(problems.join("; ").into());
            return;
        }
        b.set_settings_problems("".into());
        b.set_settings_saved(true);
        ui.set_theme(b.get_theme_index());
        if let Some(q) = &self.queue {
            q.set_output(new.output_dir.clone(), &new.naming_template);
            q.set_limits(new.concurrency);
        }
        self.settings = new;
        self.save_settings();
    }

    fn save_settings(&self) {
        let Some(path) = &self.settings_path else { return };
        if let Err(e) = settings::save(path, &self.settings) {
            self.notice(format!("Couldn't save settings to {}: {e}", path.display()));
        }
    }
}
