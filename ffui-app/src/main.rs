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

use ffui_core::capabilities::Capabilities;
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
                    a.add(queue::expand(p));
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
        let o = view::overrides_from(quality, resolution);
        q(&|q| q.set_overrides(id(i), o));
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
        self.selected = id.filter(|i| self.items.contains_key(i));
        self.ui(|ui| ui.global::<Bridge>().set_selected_id(self.selected.map_or(-1, |i| i as i32)));
        self.refresh_detail();
        self.ui(|ui| ui.invoke_focus_keys());
    }

    fn refresh_detail(&self) {
        let Some(it) = self.selected.and_then(|i| self.items.get(&i)) else {
            self.ui(|ui| ui.global::<Bridge>().set_has_detail(false));
            return;
        };
        let detail = view::detail(it, self.bins.as_ref().map(|b| b.ffmpeg.as_path()));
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
