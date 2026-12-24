use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

mod core;
mod session;

use crate::core::history::{self, Record};
use crate::core::layout::{self, Values};
use crate::core::manifest::{self, Expected};
use crate::core::progress::Phase;
use crate::core::report::bytes_text;
use crate::core::settings::{self, Preset, Settings};
use crate::core::source::{is_photo, looks_unchanged, scan, Scan, SourceFile, PHOTOS, RAW_PHOTOS};
use crate::core::verdict::Safety;
use crate::core::volumes::{disk_space, list_volumes, mounted_names, shortfalls, space_need, Mount, Volume};
use session::{target_inside_source, Arrangement, Event, Finish, Level, Session};

slint::include_modules!();

const MAX_CELLS: usize = 600;
const CHART_SAMPLES: usize = 80;
const POLL: Duration = Duration::from_millis(100);
const SAMPLE_EVERY: Duration = Duration::from_millis(500);
/// Slow disks pause for some seconds while they flush, so this must not be short.
const STALL_AFTER: Duration = Duration::from_secs(30);
/// Speeds are averaged over this many samples (3 s).
const SPEED_WINDOW: usize = 6;

/// Everything the UI thread owns besides the window itself.
struct App {
    ui: slint::Weak<MainWindow>,
    source: Option<PathBuf>,
    /// The volume the file list was read from.
    source_mount: Option<Mount>,
    /// That volume has been unplugged or ejected since.
    source_gone: bool,
    /// `None` while scanning or when the scan failed.
    files: Option<Arc<Vec<SourceFile>>>,
    /// Places in the source that the scan could not read.
    unreadable: Vec<String>,
    target_roots: Vec<PathBuf>,
    /// Bytes each target is short of, or why it cannot be used. `None` while that is checked.
    space: Option<Vec<Result<u64, String>>>,
    space_id: u64,
    volumes: Vec<Volume>,
    mounts: Vec<OsString>,
    scan_id: Arc<AtomicU64>,
    run: Option<Run>,

    settings: Settings,
    values: Values,
    /// The card number was not typed in, so it follows the project.
    card_auto: bool,
    /// Where each file goes, or why the rules do not work.
    destinations: Result<Arc<Vec<PathBuf>>, String>,
    /// Cards to copy after this one.
    queue: Vec<PathBuf>,
    /// The next card from the queue starts as soon as it is ready.
    auto_start: bool,
    /// What happened to the earlier cards of the queue; stays in the log.
    earlier: Vec<(i32, String)>,
    /// The backup shown instead of the targets while and after it is checked.
    backup: Option<PathBuf>,

    volume_model: Rc<VecModel<VolumeItem>>,
    target_model: Rc<VecModel<TargetItem>>,
    file_model: Rc<VecModel<FileRow>>,
    cell_model: Rc<VecModel<Cell>>,
    log_model: Rc<VecModel<LogRow>>,
    sample_model: Rc<VecModel<Sample>>,
}

struct Run {
    session: Arc<Session>,
    /// (time, total written, total verified)
    history: Vec<(Instant, u64, u64)>,
    speeds: Vec<(f64, f64)>,
    /// The last change of the counters, to notice a drive that stopped answering.
    progress: (Instant, u64),
    stalled: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` on the app state. UI thread only.
fn with_app(f: impl FnOnce(&mut App, &MainWindow)) {
    APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else { return };
        let Some(ui) = app.ui.upgrade() else { return };
        f(app, &ui);
    });
}

fn main() -> Result<(), slint::PlatformError> {
    // Held until the end. Two copies of the app would overwrite each other's settings and lists.
    let _lock = match lock_app() {
        Ok(lock) => lock,
        Err(AlreadyRunning) => {
            let text = "GuardianCopy 已经在运行，请使用打开的窗口。多张卡可以排队拷贝。";
            rfd::MessageDialog::new().set_title("GuardianCopy").set_description(text).show();
            return Ok(());
        }
    };
    let ui = MainWindow::new()?;
    ui.set_version_text(format!("v{}", env!("CARGO_PKG_VERSION")).into());

    let app = App {
        ui: ui.as_weak(),
        source: None,
        source_mount: None,
        source_gone: false,
        files: None,
        unreadable: Vec::new(),
        target_roots: Vec::new(),
        space: None,
        space_id: 0,
        volumes: Vec::new(),
        mounts: mounted_names(),
        scan_id: Arc::default(),
        run: None,
        settings: Settings::default(),
        values: Values::default(),
        card_auto: true,
        destinations: Ok(Arc::default()),
        queue: Vec::new(),
        auto_start: false,
        earlier: Vec::new(),
        backup: None,
        volume_model: Rc::default(),
        target_model: Rc::default(),
        file_model: Rc::default(),
        cell_model: Rc::default(),
        log_model: Rc::default(),
        sample_model: Rc::default(),
    };
    ui.set_volumes(ModelRc::from(app.volume_model.clone()));
    ui.set_targets(ModelRc::from(app.target_model.clone()));
    ui.set_files(ModelRc::from(app.file_model.clone()));
    ui.set_cells(ModelRc::from(app.cell_model.clone()));
    ui.set_logs(ModelRc::from(app.log_model.clone()));
    ui.set_samples(ModelRc::from(app.sample_model.clone()));
    APP.set(Some(app));
    with_app(|app, ui| {
        app.reset_samples();
        app.load_settings(ui);
        app.refresh_hint(ui);
    });

    ui.on_pick_volume(|path| {
        with_app(|app, ui| {
            let path = PathBuf::from(path.as_str());
            if app.running() {
                app.toggle_queued(path);
            } else {
                app.choose_source(ui, path);
            }
        })
    });
    // The dialogs run a nested event loop, so the app state must not be borrowed while they are open.
    ui.on_choose_source(|| {
        if let Some(path) = rfd::FileDialog::new().pick_folder() {
            with_app(|app, ui| app.choose_source(ui, path));
        }
    });
    ui.on_choose_backup(|| {
        if let Some(path) = rfd::FileDialog::new().pick_folder() {
            with_app(|app, ui| app.load_backup(ui, path));
        }
    });
    ui.on_rules_edited(|| with_app(App::rules_edited));
    ui.on_rules_closed(|| {
        with_app(|app, ui| {
            app.save_settings();
            if !app.running() {
                app.arrange(ui);
                app.check_space(ui);
            }
        })
    });
    ui.on_save_preset(|| with_app(App::save_preset));
    ui.on_apply_preset(|index| with_app(|app, ui| app.apply_preset(ui, index as usize)));
    ui.on_delete_preset(|index| {
        with_app(|app, ui| {
            if (index as usize) < app.settings.presets.len() {
                app.settings.presets.remove(index as usize);
                app.save_settings();
                app.show_presets(ui);
            }
        })
    });
    ui.on_eject(|| {
        with_app(|app, _| {
            if let Some(path) = app.source.clone() {
                eject(path);
            }
        })
    });
    ui.on_add_target(|| {
        if let Some(path) = rfd::FileDialog::new().pick_folder() {
            with_app(|app, ui| app.add_target(ui, path));
        }
    });
    ui.on_remove_target(|index| {
        with_app(|app, ui| {
            let index = index as usize;
            if !app.running() && index < app.target_roots.len() {
                // The list shows the checked backup, not the targets.
                if app.backup.take().is_none() {
                    app.target_roots.remove(index);
                }
                app.check_space(ui);
            }
        });
    });
    ui.on_refresh_volumes(load_volumes);
    ui.on_start_copy(|| with_app(App::start));
    ui.on_cancel_copy(|| {
        with_app(|app, ui| {
            if let Some(run) = &app.run {
                run.session.cancel();
                app.queue.clear();
                app.show_volumes();
                ui.set_stage(2);
                ui.set_stage_text("正在停止".into());
            }
        });
    });
    ui.on_open_report(|| {
        with_app(|app, ui| {
            app.open_report(Path::new(ui.get_report_path().as_str()));
        });
    });

    ui.on_open_history(show_history);
    ui.on_open_path(|path| with_app(|app, _| app.open_report(Path::new(path.as_str()))));

    load_volumes();
    let volume_timer = Timer::default();
    volume_timer.start(TimerMode::Repeated, Duration::from_secs(3), watch_mounts);
    let poll_timer = Timer::default();
    poll_timer.start(TimerMode::Repeated, POLL, || with_app(App::poll));

    #[cfg(feature = "devtools")]
    let _dev = dev_autorun();
    ui.run()
}

/// `devtools` builds only: `--source DIR --target DIR... [--start] [--queue DIR] [--cancel-after MS]`,
/// `--recheck DIR [--cancel-after MS]`, `--preset INDEX`, `--eject-after MS`, `--rules` and `--history`
/// drive the UI for tests and screenshots.
#[cfg(feature = "devtools")]
fn dev_autorun() -> Timer {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let values = |flag: &str| -> Vec<String> {
        args.windows(2).filter(|w| w[0] == flag).map(|w| w[1].clone()).collect()
    };
    with_app(|app, ui| {
        for source in values("--source") {
            app.choose_source(ui, source.into());
        }
        for target in values("--target") {
            app.add_target(ui, target.into());
        }
    });
    if args.iter().any(|a| a == "--rules") {
        with_app(|_, ui| ui.set_rules_shown(true));
    }
    if let Some(backup) = values("--recheck").first() {
        with_app(|app, ui| app.load_backup(ui, backup.into()));
    }
    let queued = values("--queue");
    let mut start = args.iter().any(|a| a == "--start");
    if args.iter().any(|a| a == "--history") {
        show_history();
    }
    let cancel: Option<u64> = values("--cancel-after").first().and_then(|v| v.parse().ok());
    with_app(|app, ui| {
        if let Some(index) = values("--preset").first().and_then(|v| v.parse().ok()) {
            app.apply_preset(ui, index);
        }
        if let Some(ms) = values("--eject-after").first().and_then(|v| v.parse().ok()) {
            let ui = ui.as_weak();
            Timer::single_shot(Duration::from_millis(ms), move || ui.unwrap().invoke_eject());
        }
        if let (Some(ms), false) = (cancel, start) {
            let ui = ui.as_weak();
            Timer::single_shot(Duration::from_millis(ms), move || ui.unwrap().invoke_cancel_copy());
        }
    });
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(200), move || {
        with_app(|app, ui| {
            // Wait for the scan before starting.
            if !start || !ui.get_can_start() {
                return;
            }
            start = false;
            app.start(ui);
            for path in &queued {
                app.toggle_queued(path.into());
            }
            if let Some(ms) = cancel {
                let ui = ui.as_weak();
                Timer::single_shot(Duration::from_millis(ms), move || ui.unwrap().invoke_cancel_copy());
            }
        });
    });
    timer
}

fn history_path() -> Option<PathBuf> {
    // Screenshots must not end up in the real history.
    #[cfg(feature = "devtools")]
    if let Some(path) = std::env::var_os("GUARDIANCOPY_HISTORY") {
        return Some(path.into());
    }
    history::default_path()
}

fn settings_path() -> Option<PathBuf> {
    history_path().map(|path| path.with_file_name("settings.json"))
}

struct AlreadyRunning;

/// Only another running copy is a reason to stop; without a lock file the app works as well.
fn lock_app() -> Result<Option<std::fs::File>, AlreadyRunning> {
    history_path().map_or(Ok(None), |path| lock_file(&path.with_file_name("lock")))
}

fn lock_file(path: &Path) -> Result<Option<std::fs::File>, AlreadyRunning> {
    use rustix::fs::{flock, FlockOperation};
    let _ = path.parent().map(std::fs::create_dir_all);
    let Ok(file) = std::fs::File::options().create(true).append(true).open(path) else { return Ok(None) };
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Err(rustix::io::Errno::WOULDBLOCK) => Err(AlreadyRunning),
        _ => Ok(Some(file)),
    }
}

/// The drive may be a different one by now, so whatever has the report's name is not just opened:
/// a link could start a program.
fn is_report(path: &Path) -> bool {
    let known = path.extension().is_some_and(|e| ["pdf", "txt", "md"].iter().any(|k| e == *k));
    known && path.is_absolute() && path.symlink_metadata().is_ok_and(|m| m.is_file())
}

/// Ejects the whole card, off the UI thread because macOS may take a while.
fn eject(volume: PathBuf) {
    std::thread::spawn(move || {
        let result = std::process::Command::new("/usr/sbin/diskutil").arg("eject").arg(&volume).output();
        let name = folder_name(&volume);
        let (level, text) = match result {
            Ok(output) if output.status.success() => (1, format!("{name} 已推出，可以拔卡")),
            Ok(output) => {
                let reason = String::from_utf8_lossy(&output.stderr);
                (2, format!("{name} 没能推出，请先不要拔卡：{}", reason.trim()))
            }
            Err(err) => (2, format!("{name} 没能推出，请先不要拔卡：{err}")),
        };
        let _ = slint::invoke_from_event_loop(move || with_app(|app, _| app.push_log(Duration::ZERO, level, text)));
    });
}

/// Shows a system notification. Best effort: the window says the same.
fn notify(title: &str, text: &str) {
    const SCRIPT: &str =
        "on run argv\ndisplay notification (item 3 of argv) with title (item 2 of argv) sound name \"Glass\"\nend run";
    let mut command = script_command(SCRIPT, title, text);
    std::thread::spawn(move || command.output());
}

/// The texts are items 2 and 3 of `argv`. They contain names from the card, and one that starts
/// with "-e" would be run as a script if it could be taken for an option. Options end at the
/// first word that is none, which is always item 1.
fn script_command(script: &str, title: &str, text: &str) -> std::process::Command {
    let mut command = std::process::Command::new("/usr/bin/osascript");
    command.args(["-e", script, "GuardianCopy", title, text]);
    command
}

fn show_history() {
    std::thread::spawn(|| {
        let loaded = history_path().map_or(Ok(Vec::new()), |path| history::load(&path));
        let (records, note) = match loaded {
            Ok(records) if records.is_empty() => (records, "还没有记录。每次拷贝结束后会自动记下。".to_string()),
            Ok(records) => {
                let note = format!("共 {} 次", records.len());
                (records, note)
            }
            Err(err) => (Vec::new(), format!("记录读取失败：{err}")),
        };
        // Reports on drives that are not connected cannot be opened.
        let rows: Vec<HistoryRow> = records.iter().map(history_row).collect();
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|_, ui| {
                ui.set_history(ModelRc::new(VecModel::from(rows)));
                ui.set_history_note(note.into());
                ui.set_history_shown(true);
            })
        });
    });
}

fn history_row(record: &Record) -> HistoryRow {
    let targets: Vec<String> = record.targets.iter().map(|t| folder_name(t)).collect();
    let result = match record.safety {
        Safety::Safe if record.recheck => "复查完好".to_string(),
        Safety::FolderOnly if record.recheck => format!("复查：{}", record.detail),
        _ if record.recheck => format!("复查有问题：{}", record.detail),
        Safety::Safe => "两块盘以上，已校验".to_string(),
        Safety::OneDisk => "已校验，只有一份备份".to_string(),
        Safety::FolderOnly => "已校验，只拷了文件夹".to_string(),
        Safety::Unsafe => format!("不完整：{}", record.detail),
    };
    let report = record.report.as_ref().filter(|path| is_report(path));
    HistoryRow {
        time: history::local_time(record.ended).into(),
        name: record.source.as_str().into(),
        detail: format!("{} 个文件，{}", record.files, bytes_text(record.bytes)).into(),
        targets: targets.join("、").into(),
        result: result.into(),
        level: safety_level(record.safety),
        report: report.map(|path| path.display().to_string()).unwrap_or_default().into(),
    }
}

/// Matches `level-color` in the window.
fn safety_level(safety: Safety) -> i32 {
    match safety {
        Safety::Safe => 1,
        Safety::OneDisk | Safety::FolderOnly => 2,
        Safety::Unsafe => 3,
    }
}

/// Looks at the mounted volumes off the UI thread: a sleeping disk can take seconds to answer.
fn load_volumes() {
    std::thread::spawn(|| {
        let volumes = list_volumes();
        let _ = slint::invoke_from_event_loop(move || with_app(|app, _| app.set_volumes(volumes)));
    });
}

/// Reloads the list when something was mounted or ejected. Only reads the names in /Volumes,
/// so idle external disks are left alone.
fn watch_mounts() {
    let mut source = None;
    with_app(|app, _| {
        if !app.running() {
            let files = app.files.clone().unwrap_or_default();
            source = app.source.clone().map(|path| (app.scan_id.load(Ordering::Relaxed), path, files));
        }
    });
    std::thread::spawn(move || {
        let names = mounted_names();
        let source = source.map(|(id, path, files)| (id, Mount::of(&path), looks_unchanged(&path, &files)));
        let _ = slint::invoke_from_event_loop(move || {
            let mut changed = false;
            with_app(|app, ui| {
                changed = app.mounts != names;
                app.mounts = names;
                if let Some((id, mount, same)) = source {
                    if !app.running() && app.scan_id.load(Ordering::Relaxed) == id {
                        app.source_seen(ui, mount, same);
                    }
                }
                // Space may have been freed, or a missing drive connected.
                let blocked = |s: &Vec<Result<u64, String>>| s.iter().any(|t| *t != Ok(0));
                if !app.running() && app.space.as_ref().is_some_and(blocked) {
                    app.check_space(ui);
                }
            });
            if changed {
                load_volumes();
            }
        });
    });
}

impl App {
    fn running(&self) -> bool {
        self.run.is_some()
    }

    fn set_volumes(&mut self, volumes: Vec<Volume>) {
        if volumes == self.volumes {
            return;
        }
        self.volumes = volumes;
        self.show_volumes();
    }

    fn show_volumes(&self) {
        let items: Vec<VolumeItem> = self
            .volumes
            .iter()
            .map(|v| VolumeItem {
                name: v.name.as_str().into(),
                path: v.path.display().to_string().into(),
                detail: format!("可用 {} / 共 {}", bytes_text(v.available), bytes_text(v.total)).into(),
                used: ratio(v.total.saturating_sub(v.available), v.total),
                is_card: v.is_card,
                queue: self.queue.iter().position(|path| *path == v.path).map_or(0, |i| i as i32 + 1),
            })
            .collect();
        self.volume_model.set_vec(items);
    }

    /// A choice by the user, as opposed to the next card of the queue.
    fn choose_source(&mut self, ui: &MainWindow, path: PathBuf) {
        if !self.running() {
            self.queue.clear();
            self.auto_start = false;
            self.earlier.clear();
            self.show_volumes();
            self.select_source(ui, path);
        }
    }

    fn toggle_queued(&mut self, path: PathBuf) {
        if self.source.as_ref() == Some(&path) || self.backup.is_some() {
            return;
        }
        match self.queue.iter().position(|queued| *queued == path) {
            Some(index) => drop(self.queue.remove(index)),
            None => self.queue.push(path),
        }
        self.show_volumes();
    }

    /// Goes on with the next card that is still there.
    fn next_in_queue(&mut self, ui: &MainWindow) {
        self.auto_start = false;
        while !self.queue.is_empty() {
            let path = self.queue.remove(0);
            if Mount::of(&path).is_some() {
                self.auto_start = true;
                self.select_source(ui, path);
                break;
            }
            let text = format!("{} 已断开，跳过", folder_name(&path));
            self.push_log(Duration::ZERO, 2, text.clone());
            self.earlier.push((2, text));
        }
        self.show_volumes();
    }

    /// Starts a queued card once it is scanned, or skips it when it cannot be copied.
    fn drive_queue(&mut self, ui: &MainWindow) {
        // While the rules are being changed, the file names and the space check are those of the old ones.
        if !self.auto_start || ui.get_rules_shown() {
            return;
        }
        if ui.get_can_start() {
            self.auto_start = false;
            self.start(ui);
            return;
        }
        let checked = self.files.as_ref().is_none_or(|files| files.is_empty())
            || self.space.is_some()
            || self.destinations.is_err()
            || self.target_roots.is_empty();
        if !ui.get_scanning() && checked {
            let text = format!("{} 没有开始：{}", ui.get_source_name(), ui.get_hint());
            self.push_log(Duration::ZERO, 2, text.clone());
            notify("GuardianCopy", &text);
            self.earlier.push((2, text));
            self.next_in_queue(ui);
        }
    }

    fn load_settings(&mut self, ui: &MainWindow) {
        let Some(path) = settings_path() else { return };
        match settings::load(&path) {
            Ok(settings) => self.settings = settings,
            Err(err) => {
                // Kept, so that saving does not wipe presets that could be repaired.
                let _ = std::fs::rename(&path, path.with_extension("broken.json"));
                self.push_log(Duration::ZERO, 2, format!("设置读不了，已恢复默认：{err}"));
            }
        }
        self.show_rules(ui);
        self.show_presets(ui);
        self.arrange(ui);
    }

    fn save_settings(&self) {
        let Some(path) = settings_path() else { return };
        if let Err(err) = settings::save(&path, &self.settings) {
            self.push_log(Duration::ZERO, 2, format!("设置没有存上：{err}"));
        }
    }

    fn show_rules(&self, ui: &MainWindow) {
        let current = &self.settings.current;
        ui.set_rule_folder(current.rules.folder.as_str().into());
        ui.set_rule_rename(current.rules.rename.as_str().into());
        ui.set_rule_project(current.project.as_str().into());
        ui.set_rule_mhl(current.mhl);
        ui.set_rule_camera(self.values.camera.as_str().into());
        ui.set_rule_card(self.values.card.as_str().into());
    }

    fn show_presets(&self, ui: &MainWindow) {
        let names: Vec<SharedString> = self.settings.presets.iter().map(|p| p.name.as_str().into()).collect();
        ui.set_presets(ModelRc::new(VecModel::from(names)));
    }

    fn rules_edited(&mut self, ui: &MainWindow) {
        let current = &mut self.settings.current;
        current.rules.folder = ui.get_rule_folder().into();
        current.rules.rename = ui.get_rule_rename().into();
        current.mhl = ui.get_rule_mhl();
        let project = String::from(ui.get_rule_project());
        let project_changed = current.project != project;
        current.project = project;
        self.values.camera = ui.get_rule_camera().into();
        if ui.get_rule_card() != self.values.card.as_str() {
            self.values.card = ui.get_rule_card().into();
            self.card_auto = false;
        } else if project_changed && self.card_auto {
            self.values.card = history::next_card(&load_records(), &self.values.date, &self.settings.current.project);
            ui.set_rule_card(self.values.card.as_str().into());
        }
        self.preview_rules(ui);
    }

    fn save_preset(&mut self, ui: &MainWindow) {
        let name = ui.get_preset_name().trim().to_string();
        if name.is_empty() {
            return;
        }
        let preset = Preset { name, targets: self.target_roots.clone(), ..self.settings.current.clone() };
        // The same name replaces the older one.
        match self.settings.presets.iter_mut().find(|p| p.name == preset.name) {
            Some(old) => *old = preset,
            None => self.settings.presets.push(preset),
        }
        self.save_settings();
        self.show_presets(ui);
        ui.set_preset_name("".into());
    }

    fn apply_preset(&mut self, ui: &MainWindow, index: usize) {
        let Some(preset) = self.settings.presets.get(index).cloned().filter(|_| !self.running()) else { return };
        if !preset.targets.is_empty() {
            self.target_roots.clone_from(&preset.targets);
            self.backup = None;
        }
        self.settings.current = Preset { name: String::new(), targets: Vec::new(), ..preset };
        if self.card_auto {
            self.values.card = history::next_card(&load_records(), &self.values.date, &self.settings.current.project);
        }
        self.show_rules(ui);
        self.preview_rules(ui);
    }

    /// Works out where every file goes.
    fn arrange(&mut self, ui: &MainWindow) {
        self.preview_rules(ui);
        let files = self.files.clone().unwrap_or_default();
        self.destinations = layout::destinations(&files, &self.settings.current.rules, &self.values).map(Arc::new);
        if let Err(err) = &self.destinations {
            ui.set_rules_error(err.as_str().into());
            ui.set_rules_summary(err.as_str().into());
        }
    }

    /// Shows the result for one file. Without a card there is an example.
    fn preview_rules(&mut self, ui: &MainWindow) {
        let current = &self.settings.current;
        self.values.project.clone_from(&current.project);
        let mut values = self.values.clone();
        let example = SourceFile { relative: "DCIM/100CANON/IMG_0001.CR3".into(), bytes: 0, modified: None };
        let files = self.files.as_deref();
        let file = files.and_then(|f| f.iter().find(|f| is_photo(&f.relative)).or(f.first())).unwrap_or(&example);
        if self.source.is_none() {
            values.date = layout::day(&history::local_time(history::now()));
            for (value, sample) in [(&mut values.camera, "EOS R5"), (&mut values.card, "001"), (&mut values.volume, "EOS_DIGITAL")] {
                if value.is_empty() {
                    *value = sample.to_string();
                }
            }
        }
        let (text, error) = match layout::destinations(std::slice::from_ref(file), &current.rules, &values) {
            Ok(paths) => (paths[0].display().to_string(), String::new()),
            Err(err) => (String::new(), err),
        };
        let summary = match layout::common_folder(&current.rules, &values) {
            _ if !error.is_empty() => error.clone(),
            Ok(folder) if folder != Path::new("") => format!("放进 {}", folder.display()),
            _ => "直接拷进目标，不建文件夹".to_string(),
        };
        ui.set_rules_preview(text.into());
        ui.set_rules_error(error.into());
        ui.set_rules_summary(summary.into());
    }

    /// Reads the lists of an old backup in the background, then checks it.
    fn load_backup(&mut self, ui: &MainWindow, folder: PathBuf) {
        if self.running() {
            return;
        }
        self.queue.clear();
        self.auto_start = false;
        self.earlier.clear();
        self.show_volumes();
        self.source = None;
        self.files = None;
        self.space_id += 1;
        ui.set_source_path("".into());
        ui.set_source_name(folder_name(&folder).into());
        ui.set_source_summary("正在读取清单…".into());
        ui.set_scanning(true);
        ui.set_can_start(false);
        ui.set_hint("正在读取清单".into());
        ui.set_kinds(ModelRc::default());
        self.file_model.set_vec(Vec::new());
        self.cell_model.set_vec(Vec::new());
        self.backup = Some(folder.clone());
        self.reset_progress(ui);
        self.rebuild_targets();
        let id = self.scan_id.fetch_add(1, Ordering::Relaxed) + 1;
        let current = Arc::clone(&self.scan_id);
        std::thread::spawn(move || {
            let expected = manifest::expected(&folder, || current.load(Ordering::Relaxed) == id);
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app, ui| {
                    if app.scan_id.load(Ordering::Relaxed) == id {
                        app.backup_loaded(ui, folder, expected);
                    }
                })
            });
        });
    }

    fn backup_loaded(&mut self, ui: &MainWindow, folder: PathBuf, expected: std::io::Result<Option<Expected>>) {
        ui.set_scanning(false);
        let problem = match expected {
            Ok(None) => return,
            Ok(Some(expected)) if !expected.files.is_empty() => {
                let session = Session::recheck(folder, expected);
                let bytes = bytes_text(session.total_bytes);
                ui.set_source_summary(format!("复查 {} 个文件，{bytes}", session.files.len()).into());
                ui.set_kinds(ModelRc::new(VecModel::from(kind_items(&session.files, session.total_bytes))));
                self.files = Some(Arc::clone(&session.files));
                self.launch(ui, session, "复查中");
                return;
            }
            Ok(Some(expected)) if !expected.broken.is_empty() => format!("清单读不了：{}", expected.broken.join("；")),
            Ok(Some(_)) => "清单里没有这个文件夹里的文件".to_string(),
            Err(err) => err.to_string(),
        };
        ui.set_source_summary("没有开始复查".into());
        ui.set_hint(problem.as_str().into());
        self.push_log(Duration::ZERO, 2, problem);
    }

    /// Cameras give all their cards the same name, and a card may come back with new photos on it.
    /// Both need a new file list.
    fn source_seen(&mut self, ui: &MainWindow, mount: Option<Mount>, same_files: bool) {
        if mount.is_none() {
            if !self.source_gone {
                self.source_gone = true;
                self.refresh_hint(ui);
            }
        } else if self.source_gone || mount != self.source_mount || !same_files {
            if let Some(path) = self.source.clone() {
                self.select_source(ui, path);
                // The name in the list may be the same, but its free space is not.
                load_volumes();
            }
        }
    }

    fn select_source(&mut self, ui: &MainWindow, path: PathBuf) {
        if self.running() {
            return;
        }
        self.backup = None;
        ui.set_source_path(path.display().to_string().into());
        ui.set_source_name(folder_name(&path).into());
        ui.set_source_summary("正在扫描…".into());
        ui.set_scanning(true);
        self.source_mount = Mount::of(&path);
        self.source_gone = false;
        self.source = Some(path.clone());
        self.files = None;
        self.file_model.set_vec(Vec::new());
        self.cell_model.set_vec(Vec::new());
        ui.set_kinds(ModelRc::default());
        ui.set_matrix_note("".into());
        self.reset_progress(ui);
        self.check_space(ui);

        // A newer selection makes the older scan stop.
        let id = self.scan_id.fetch_add(1, Ordering::Relaxed) + 1;
        let current = Arc::clone(&self.scan_id);
        std::thread::spawn(move || {
            let mut last = Instant::now();
            let result = scan(&path, |count, bytes| {
                if last.elapsed() > Duration::from_millis(150) {
                    last = Instant::now();
                    let text = format!("正在扫描… {count} 个文件，{}", bytes_text(bytes));
                    let current = Arc::clone(&current);
                    let _ = slint::invoke_from_event_loop(move || {
                        with_app(|_, ui| {
                            if current.load(Ordering::Relaxed) == id {
                                ui.set_source_summary(text.into());
                            }
                        })
                    });
                }
                current.load(Ordering::Relaxed) == id
            });
            let photo = result.as_ref().ok().and_then(|s| s.as_ref()?.files.iter().find(|f| is_photo(&f.relative)));
            let camera = photo.and_then(|f| crate::core::camera::camera_model(&path.join(&f.relative)));
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app, ui| {
                    if app.scan_id.load(Ordering::Relaxed) == id {
                        app.scan_finished(ui, result, camera);
                    }
                })
            });
        });
    }

    fn scan_finished(&mut self, ui: &MainWindow, result: std::io::Result<Option<Scan>>, camera: Option<String>) {
        ui.set_scanning(false);
        let Scan { files, unreadable, companions } = match result {
            Ok(Some(scan)) => scan,
            Ok(None) => return,
            Err(err) => {
                ui.set_source_summary(format!("扫描失败：{err}").into());
                self.refresh_hint(ui);
                return;
            }
        };
        let total: u64 = files.iter().map(|f| f.bytes).sum();
        let mut summary = format!("{} 个文件，{}", files.len(), bytes_text(total));
        if !unreadable.is_empty() {
            summary += &format!("；{} 处读不了", unreadable.len());
        }
        let records = load_records();
        let (known, fresh) = self.recognise(&files, &records);
        if known.is_some() && !fresh.is_empty() {
            summary += &format!("；{} 个是新的", fresh.len());
        }
        ui.set_source_summary(summary.into());
        let known_text = known.map(|last| {
            let time = history::local_time(last.ended);
            format!("这张卡 {time} 拷过，当时 {} 个文件，现在 {} 个", last.files, files.len())
        });
        // A card that was copied before goes into the same folder again, so nothing is stored twice.
        let known = known.filter(|record| !record.date.is_empty());
        self.values = Values {
            date: known.map_or_else(|| layout::day(&history::local_time(history::now())), |r| r.date.clone()),
            project: self.settings.current.project.clone(),
            camera: camera.unwrap_or_else(|| "未知相机".to_string()),
            card: String::new(),
            volume: self.source.as_deref().map(folder_name).unwrap_or_default(),
        };
        let same_project = known.filter(|r| r.project == self.values.project && !r.card.is_empty());
        self.values.card = same_project.map_or_else(
            || history::next_card(&records, &self.values.date, &self.values.project),
            |r| r.card.clone(),
        );
        self.card_auto = same_project.is_none();
        self.show_rules(ui);
        ui.set_kinds(ModelRc::new(VecModel::from(kind_items(&files, total))));
        self.files = Some(Arc::new(files));
        self.unreadable = unreadable;
        self.arrange(ui);
        self.reset_progress(ui);
        for index in fresh {
            if let Some(mut row) = self.file_model.row_data(index) {
                row.fresh = true;
                self.file_model.set_row_data(index, row);
            }
        }
        if companions > 0 {
            self.push_log(Duration::ZERO, 0, format!("跳过 {companions} 个 macOS 自动生成的 ._ 附属文件"));
        }
        for place in &self.unreadable {
            self.push_log(Duration::ZERO, 2, format!("读不了，不会拷贝：{place}"));
        }
        if let Some(record) = known_text {
            self.push_log(Duration::ZERO, 3, record);
        }
        self.check_space(ui);
    }

    /// Finds the last copy of this very card, and the files that are new since.
    fn recognise<'a>(&self, files: &[SourceFile], records: &'a [Record]) -> (Option<&'a Record>, Vec<usize>) {
        let whole = self.source_mount.as_ref().is_some_and(|mount| Some(mount.point()) == self.source.as_deref());
        let Some(first) = files.first().filter(|_| whole).map(SourceFile::fingerprint) else { return (None, Vec::new()) };
        let known = records.iter().find(|r| r.first_file.as_ref() == Some(&first));
        let copied: HashSet<String> =
            history_path().and_then(|path| history::copied_files(&path, &first).ok()).unwrap_or_default();
        if known.is_none() || copied.is_empty() {
            return (known, Vec::new());
        }
        (known, (0..files.len()).filter(|i| !copied.contains(&files[*i].fingerprint())).collect())
    }

    fn add_target(&mut self, ui: &MainWindow, path: PathBuf) {
        if !self.running() && !self.target_roots.contains(&path) {
            self.backup = None;
            self.target_roots.push(path);
            self.check_space(ui);
        }
    }

    /// Finds out in the background whether everything fits. It looks at every file on every
    /// target, because a card that was copied halfway needs less space than its full size.
    fn check_space(&mut self, ui: &MainWindow) {
        self.space_id += 1;
        // A repeated check keeps the old answer on screen until the new one is there.
        if self.space.as_ref().is_some_and(|s| s.len() != self.target_roots.len()) || self.files.is_none() || self.destinations.is_err() {
            self.space = None;
        }
        self.rebuild_targets();
        self.refresh_hint(ui);
        let ready = self.source.is_some() && !self.target_roots.is_empty();
        let (Some(files), Ok(destinations)) = (self.files.clone().filter(|_| ready), self.destinations.clone()) else {
            return;
        };
        let (id, roots) = (self.space_id, self.target_roots.clone());
        std::thread::spawn(move || {
            let needs: Vec<_> = roots
                .iter()
                .map(|root| space_need(root, destinations.iter().zip(files.iter()).map(|(d, f)| (root.join(d), f.bytes))))
                .collect();
            let known: Vec<_> = needs.iter().flatten().copied().collect();
            let mut short = shortfalls(&known).into_iter();
            let space = needs
                .into_iter()
                .map(|need| need.map(|_| short.next().unwrap_or(0)).map_err(|err| err.to_string()))
                .collect();
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app, ui| {
                    if app.space_id == id && !app.running() {
                        app.space = Some(space);
                        app.rebuild_targets();
                        app.refresh_hint(ui);
                    }
                })
            });
        });
    }

    fn rebuild_targets(&mut self) {
        let shown = self.backup.as_ref().map_or(self.target_roots.as_slice(), std::slice::from_ref);
        let items: Vec<TargetItem> = shown
            .iter()
            .enumerate()
            .map(|(index, root)| {
                let space = disk_space(root);
                let mut item = TargetItem {
                    name: folder_name(root).into(),
                    path: root.display().to_string().into(),
                    ..Default::default()
                };
                match space {
                    Some((_, available)) => {
                        item.space = format!("可用 {}", bytes_text(available)).into();
                        match self.space.as_ref().and_then(|s| s.get(index)) {
                            Some(Ok(missing)) if *missing > 0 => {
                                item.warning = format!("空间不足，还差 {}", bytes_text(*missing)).into();
                            }
                            Some(Err(err)) => item.warning = format!("目标无法使用：{err}").into(),
                            _ => {}
                        }
                    }
                    None => item.warning = "目标无法访问，请检查硬盘是否已连接".into(),
                }
                if self.source.as_ref().is_some_and(|s| target_inside_source(s, root)) {
                    item.warning = "目标在数据源里面，不能使用".into();
                }
                item
            })
            .collect();
        self.target_model.set_vec(items);
    }

    /// Shows what is still missing before a task can start.
    fn refresh_hint(&self, ui: &MainWindow) {
        if self.backup.is_some() {
            return;
        }
        let inside = |s: &PathBuf| self.target_roots.iter().any(|t| target_inside_source(s, t));
        let (ready, hint) = match (&self.source, &self.files) {
            (None, _) => (false, "先选择数据源".to_string()),
            _ if self.source_gone => (false, "数据源已断开，重新接上后会自动扫描".to_string()),
            (Some(_), None) if ui.get_scanning() => (false, "正在扫描数据源".to_string()),
            (Some(_), None) => (false, "数据源扫描失败，请重新选择".to_string()),
            (Some(_), Some(files)) if files.is_empty() => (false, "数据源里没有文件".to_string()),
            _ if self.target_roots.is_empty() => (false, "再添加至少一个拷贝目标".to_string()),
            (Some(source), _) if inside(source) => (false, "目标不能在数据源里面".to_string()),
            _ if self.destinations.is_err() => (false, "请先修改整理方式".to_string()),
            _ if self.space.is_none() => (false, "正在检查目标空间".to_string()),
            _ if self.space.iter().flatten().any(Result::is_err) => (false, "有目标无法使用，请检查硬盘".to_string()),
            _ if self.space.iter().flatten().any(|s| *s != Ok(0)) => {
                (false, "目标空间不足，请清理空间或换一块盘".to_string())
            }
            (_, Some(files)) => {
                (true, format!("{} 个文件，写入 {} 个目标", files.len(), self.target_roots.len()))
            }
        };
        ui.set_can_start(ready);
        ui.set_hint(hint.into());
    }

    fn reset_samples(&self) {
        self.sample_model.set_vec(vec![Sample::default(); CHART_SAMPLES]);
    }

    /// Puts the dashboard back to "nothing copied yet" for the current file list.
    fn reset_progress(&self, ui: &MainWindow) {
        ui.set_stage(0);
        ui.set_stage_text("待命".into());
        ui.set_written(0.0);
        ui.set_verified(0.0);
        ui.set_failed_ratio(0.0);
        ui.set_percent("0.0%".into());
        ui.set_write_speed("--".into());
        ui.set_verify_speed("--".into());
        ui.set_peak_text("".into());
        ui.set_eta("--".into());
        ui.set_elapsed(clock_text(Duration::ZERO).into());
        ui.set_data_text("--".into());
        ui.set_files_text("--".into());
        ui.set_failed_count(0);
        ui.set_report_path("".into());
        ui.set_verdict_level(0);
        ui.set_can_eject(false);
        ui.set_recheck(self.backup.is_some());
        ui.set_files_y(0.0);
        self.log_model.set_vec(Vec::new());
        for (level, text) in &self.earlier {
            self.push_log(Duration::ZERO, *level, text.clone());
        }
        self.reset_samples();

        let Some(files) = &self.files else { return };
        let rows: Vec<FileRow> = files
            .iter()
            .map(|f| FileRow {
                name: folder_name(&f.relative).into(),
                folder: f.relative.parent().map(|p| p.display().to_string()).unwrap_or_default().into(),
                size: bytes_text(f.bytes).into(),
                kind: extension(&f.relative).into(),
                ..Default::default()
            })
            .collect();
        self.file_model.set_vec(rows);
        let cells = files.len().min(MAX_CELLS);
        self.cell_model.set_vec(vec![Cell::default(); cells]);
        ui.set_matrix_note(match files.len() {
            0 => "".into(),
            n if n > cells => format!("每格约 {} 个文件", n.div_ceil(cells)).into(),
            _ => "每格 1 个文件".into(),
        });
    }

    fn start(&mut self, ui: &MainWindow) {
        self.refresh_hint(ui);
        let (Some(source), Some(files)) = (self.source.clone(), self.files.clone()) else { return };
        if self.running() || !ui.get_can_start() {
            return;
        }
        // The card may have been swapped a moment ago.
        let mount = Mount::of(&source);
        let same = looks_unchanged(&source, &files);
        if mount.is_none() || mount != self.source_mount || !same {
            self.source_seen(ui, mount, same);
            return;
        }
        let mut session = Session::new(source, self.target_roots.clone(), Arc::clone(&files), self.unreadable.clone());
        let (Ok(destinations), Ok(folder)) =
            (self.destinations.clone(), layout::common_folder(&self.settings.current.rules, &self.values))
        else {
            return;
        };
        let mhl = self.settings.current.mhl;
        session.arrangement = Arrangement { destinations, folder, mhl, values: self.values.clone() };
        self.launch(ui, session, "拷贝中");
    }

    fn launch(&mut self, ui: &MainWindow, mut session: Session, stage_text: &str) {
        session.history = history_path();
        let session = Arc::new(session);
        let files = &session.files;
        self.reset_progress(ui);
        self.rebuild_targets();
        ui.set_can_start(false);
        ui.set_stage(1);
        ui.set_stage_text(stage_text.into());
        self.push_log(Duration::ZERO, 0, format!("开始：{} 个文件，{}", files.len(), bytes_text(session.total_bytes)));
        self.run = Some(Run {
            session: Arc::clone(&session),
            history: vec![(Instant::now(), 0, 0)],
            speeds: Vec::new(),
            progress: (Instant::now(), 0),
            stalled: false,
        });
        std::thread::spawn(move || session.run());
    }

    fn open_report(&self, path: &Path) {
        let opened = is_report(path) && std::process::Command::new("/usr/bin/open").arg(path).spawn().is_ok();
        if !opened {
            self.push_log(Duration::ZERO, 2, format!("报告打不开，可能已被移动或替换：{}", path.display()));
        }
    }

    fn push_log(&self, at: Duration, level: i32, text: String) {
        self.log_model.insert(0, LogRow { time: clock_text(at).into(), text: text.into(), level });
    }

    /// Copies the live counters to the screen.
    fn poll(&mut self, ui: &MainWindow) {
        let Some(mut run) = self.run.take() else { return self.drive_queue(ui) };
        let session = Arc::clone(&run.session);
        // Read this first: once it is set, the counters below are final.
        let finish = session.finish();

        for Event { level, text, at } in session.take_events() {
            let level = match level {
                Level::Good => 1,
                Level::Bad => 2,
                Level::Note => 3,
            };
            self.push_log(at, level, text);
        }
        self.show_files(ui, &mut run, finish.is_some());
        self.show_targets(&session);
        self.show_totals(ui, &session);
        self.show_speed(ui, &mut run);
        self.show_waiting(ui, &session);
        self.show_stall(ui, &mut run);

        match finish {
            Some(finish) => {
                // The same card may be copied again, for example to one more disk.
                self.refresh_hint(ui);
                self.show_finish(ui, &session, &finish);
                if finish.interrupted {
                    self.queue.clear();
                    self.show_volumes();
                } else if !self.queue.is_empty() {
                    let verdict = &finish.verdict;
                    let level = match verdict.safety {
                        Safety::Safe => 1,
                        Safety::Unsafe => 2,
                        Safety::OneDisk | Safety::FolderOnly => 3,
                    };
                    self.earlier.push((level, format!("{}（{}）", verdict.title, verdict.detail)));
                    self.next_in_queue(ui);
                }
            }
            None => self.run = Some(run),
        }
    }

    fn show_files(&self, ui: &MainWindow, run: &mut Run, finished: bool) {
        let session = &run.session;
        let count = session.files.len();
        for index in session.take_changed() {
            let phase = session.file_phase(index);
            if let Some(mut row) = self.file_model.row_data(index) {
                row.phase = phase as i32;
                row.verified = if phase == Phase::Done { 1.0 } else { 0.0 };
                row.written = if session.is_recheck() { 0.0 } else { row.verified };
                self.file_model.set_row_data(index, row);
            }
            self.show_cell(session, index);
        }

        let active = session.active_index();
        let idle = finished || session.waiting().is_some();
        if idle || active >= count || session.file_phase(active) != Phase::Pending {
            return;
        }
        // The file being copied: average over the targets, "writing" while any target still writes.
        let size = session.files[active].bytes;
        let connected = || session.targets.iter().filter(|t| t.phase() != Phase::Offline);
        let targets = connected().count().max(1) as f32;
        // A target that already settled this file has reset its counters, so count it as complete.
        let mean = |read: fn(&crate::core::progress::TargetProgress) -> u64| {
            let sum: f32 = connected()
                .map(|t| match t.phase() {
                    Phase::Writing | Phase::Verifying => ratio(read(t), size),
                    Phase::Done | Phase::Failed => 1.0,
                    _ => 0.0,
                })
                .sum();
            sum / targets
        };
        let writing = session.targets.iter().any(|t| t.phase() == Phase::Writing);
        if let Some(mut row) = self.file_model.row_data(active) {
            row.phase = if writing { Phase::Writing } else { Phase::Verifying } as i32;
            row.written = mean(|t| t.file_written());
            row.verified = mean(|t| t.file_verified());
            let fill = if writing { row.written } else { row.verified };
            let phase = row.phase;
            self.file_model.set_row_data(active, row);
            if count <= MAX_CELLS {
                self.cell_model.set_row_data(active, Cell { phase, fill: fill.max(0.12) });
            }
        }
        if ui.get_follow() {
            let row_height = ui.get_row_height();
            let visible = ui.get_files_visible();
            let end = (count as f32 * row_height - visible).max(0.0);
            let top = (active as f32 * row_height - visible / 2.0).clamp(0.0, end);
            ui.set_files_y(-top);
        }
    }

    /// Redraws the matrix cell that file `index` belongs to.
    fn show_cell(&self, session: &Session, index: usize) {
        let count = session.files.len();
        let cells = self.cell_model.row_count();
        let cell = index * cells / count;
        let files = (cell * count).div_ceil(cells)..((cell + 1) * count).div_ceil(cells);
        let size = files.len();
        let phases: Vec<Phase> = files.map(|i| session.file_phase(i)).collect();
        let settled = phases.iter().filter(|p| **p != Phase::Pending).count();
        // One bad file must stay visible even when the cell stands for many.
        let phase = [Phase::Failed, Phase::Cancelled]
            .into_iter()
            .find(|p| phases.contains(p))
            .unwrap_or(match settled {
                0 => Phase::Pending,
                n if n == size => Phase::Done,
                _ => Phase::Writing,
            });
        let fill = if phase == Phase::Writing { settled as f32 / size as f32 } else { 1.0 };
        self.cell_model.set_row_data(cell, Cell { phase: phase as i32, fill });
    }

    /// Says so when the task waits for an unplugged drive.
    fn show_waiting(&self, ui: &MainWindow, session: &Session) {
        match (session.waiting(), ui.get_stage()) {
            (Some(message), 1 | 6) => {
                ui.set_stage(6);
                ui.set_stage_text("等待重新连接".into());
                ui.set_hint(message.into());
                ui.set_eta("--".into());
            }
            (None, 6) => {
                ui.set_stage(1);
                ui.set_stage_text("拷贝中".into());
                ui.set_hint("".into());
            }
            _ => {}
        }
    }

    /// A drive can stop answering without being unplugged. A system call on it then never returns,
    /// so nothing can be reported from the copying thread itself.
    fn show_stall(&self, ui: &MainWindow, run: &mut Run) {
        let targets = &run.session.targets;
        let moved = targets.iter().map(|t| t.total_written() + t.total_verified() + t.failed() as u64).sum();
        if moved != run.progress.1 || run.session.waiting().is_some() {
            run.progress = (Instant::now(), moved);
        }
        let stalled = run.progress.0.elapsed() >= STALL_AFTER;
        if stalled {
            let seconds = run.progress.0.elapsed().as_secs();
            ui.set_hint(if ui.get_stage() == 2 {
                "磁盘没有响应，停不下来。可以直接退出软件，已校验的文件不受影响".into()
            } else {
                format!("已经 {seconds} 秒没有进展，磁盘可能没有响应。请检查连接，或重新插拔").into()
            });
        } else if run.stalled {
            ui.set_hint("".into());
        }
        if stalled && !run.stalled {
            self.push_log(run.session.started.elapsed(), 3, "磁盘很久没有响应".into());
        }
        run.stalled = stalled;
    }

    fn show_targets(&self, session: &Session) {
        for (index, target) in session.targets.iter().enumerate() {
            let Some(old) = self.target_model.row_data(index) else { continue };
            let mut item = old.clone();
            item.written = ratio(target.written_overall(), session.total_bytes);
            item.verified = ratio(target.verified_overall(), session.total_bytes);
            item.failed_ratio = ratio(target.failed_bytes(), session.total_bytes);
            // Between files a target only waits for the slower ones; "done" is for the whole task.
            let settled = target.succeeded() + target.failed() == session.files.len();
            item.phase = match target.phase() {
                Phase::Done | Phase::Failed if !settled => Phase::Pending,
                Phase::Done if target.failed() > 0 => Phase::Failed,
                phase => phase,
            } as i32;
            item.succeeded = target.succeeded() as i32;
            item.failed = target.failed() as i32;
            if item != old {
                self.target_model.set_row_data(index, item);
            }
        }
    }

    fn show_totals(&self, ui: &MainWindow, session: &Session) {
        let targets = session.targets.len() as u64;
        let sum = |read: fn(&crate::core::progress::TargetProgress) -> u64| -> u64 {
            session.targets.iter().map(|t| read(t)).sum()
        };
        let all = session.total_bytes * targets;
        let (written, verified) = (sum(|t| t.written_overall()), sum(|t| t.verified_overall()));
        let failed = sum(|t| t.failed_bytes());
        let recheck = session.is_recheck();
        ui.set_written(if recheck { 0.0 } else { ratio(written, all) });
        ui.set_verified(ratio(verified, all));
        ui.set_failed_ratio(ratio(failed, all));
        // Share of the work that is dealt with, failures included.
        let overall = if recheck { ratio(verified + failed, all) } else { ratio(written + verified + 2 * failed, 2 * all) };
        ui.set_percent(percent_text(overall).into());
        ui.set_data_text(pair_text(if recheck { verified } else { written }, all).into());

        let count = session.files.len();
        let done = (0..count).filter(|i| session.file_phase(*i) == Phase::Done).count();
        ui.set_files_text(format!("{done} / {count}").into());
        ui.set_failed_count(session.targets.iter().map(|t| t.failed() as i32).sum());

        let elapsed = session.started.elapsed();
        ui.set_elapsed(clock_text(elapsed).into());
        if overall > 0.005 && elapsed.as_secs() >= 2 {
            let left = elapsed.as_secs_f64() * f64::from(1.0 - overall) / f64::from(overall);
            ui.set_eta(clock_text(Duration::from_secs_f64(left)).into());
        }
    }

    fn show_speed(&self, ui: &MainWindow, run: &mut Run) {
        let now = Instant::now();
        let &(then, _, _) = run.history.last().expect("history starts with one entry");
        if now - then < SAMPLE_EVERY {
            return;
        }
        let written = run.session.targets.iter().map(|t| t.total_written()).sum::<u64>();
        let verified = run.session.targets.iter().map(|t| t.total_verified()).sum::<u64>();
        let rate = |from: &(Instant, u64, u64)| {
            let secs = (now - from.0).as_secs_f64();
            ((written - from.1) as f64 / secs, (verified - from.2) as f64 / secs)
        };
        run.speeds.push(rate(run.history.last().unwrap()));
        let window = run.history.len().saturating_sub(SPEED_WINDOW);
        let (write_speed, verify_speed) = rate(&run.history[window]);
        run.history.push((now, written, verified));
        ui.set_write_speed(speed_text(write_speed).into());
        ui.set_verify_speed(speed_text(verify_speed).into());

        // Both halves share one scale, so their heights can be compared.
        let shown = &run.speeds[run.speeds.len().saturating_sub(CHART_SAMPLES)..];
        let peak = shown.iter().map(|(w, v)| w.max(*v)).fold(1.0, f64::max);
        ui.set_peak_text(format!("峰值 {}", speed_text(peak)).into());
        let offset = CHART_SAMPLES - shown.len();
        for (i, (w, v)) in shown.iter().enumerate() {
            let sample = Sample { written: (w / peak) as f32, verified: (v / peak) as f32 };
            self.sample_model.set_row_data(offset + i, sample);
        }
    }

    fn show_finish(&self, ui: &MainWindow, session: &Session, finish: &Finish) {
        let failed = ui.get_failed_count();
        let whole = finish.verdict.safety == Safety::Safe;
        let (stage, text) = match (finish.interrupted, failed) {
            (false, _) if session.is_recheck() => match failed {
                0 if whole => (3, "全部完好"),
                0 if finish.verdict.safety == Safety::FolderOnly => (3, "清单里的完好"),
                0 => (4, "没有查完"),
                _ => (4, "有文件损坏"),
            },
            (true, _) => (5, "已中断"),
            (false, 0) if !session.unreadable.is_empty() => (4, "完成，有遗漏"),
            (false, 0) => (3, "全部校验通过"),
            (false, _) => (4, "完成，有失败"),
        };
        ui.set_stage(stage);
        ui.set_stage_text(text.into());
        ui.set_verdict_level(safety_level(finish.verdict.safety));
        ui.set_verdict_title(finish.verdict.title.as_str().into());
        ui.set_verdict_detail(finish.verdict.detail.as_str().into());
        let is_volume = session.source_root.parent() == Some(Path::new("/Volumes"));
        ui.set_can_eject(is_volume && !session.is_recheck());
        notify(&finish.verdict.title, &finish.verdict.detail);
        ui.set_eta("--".into());
        ui.set_elapsed(clock_text(finish.elapsed).into());
        // The live speed means nothing any more; show the average of the whole task.
        let secs = finish.elapsed.as_secs_f64().max(0.001);
        let total = |read: fn(&crate::core::progress::TargetProgress) -> u64| {
            session.targets.iter().map(|t| read(t)).sum::<u64>() as f64 / secs
        };
        ui.set_write_speed(speed_text(total(|t| t.total_written())).into());
        ui.set_verify_speed(speed_text(total(|t| t.total_verified())).into());
        self.push_log(finish.elapsed, if stage == 3 { 1 } else { 2 }, format!("{text}，用时 {}", clock_text(finish.elapsed)));
        match &finish.report {
            Ok(path) => {
                self.push_log(finish.elapsed, 0, format!("报告：{}", path.display()));
                ui.set_report_path(path.display().to_string().into());
            }
            Err(err) => self.push_log(finish.elapsed, 2, format!("报告导出失败：{err}")),
        }
        ui.set_hint(
            match stage {
                5 if session.is_recheck() => "复查已中断，再次复查会从头开始".to_string(),
                _ if session.is_recheck() => format!("检查了 {} 个文件", session.targets[0].succeeded() + session.targets[0].failed()),
                3 => {
                    let mut text = format!("{} 个文件全部校验通过", session.files.len());
                    if finish.already_there > 0 {
                        text += &format!("，{} 份目标里已有", finish.already_there);
                    }
                    if finish.renamed > 0 {
                        text += &format!("，{} 份因重名改名保存", finish.renamed);
                    }
                    text
                }
                4 if failed == 0 => format!("{} 处读不了，没有拷贝，详情见任务日志", session.unreadable.len()),
                4 => format!("{failed} 项失败，详情见任务日志"),
                _ => "任务已中断，再次开始会跳过已拷好的文件".to_string(),
            }
            .into(),
        );
    }
}

fn load_records() -> Vec<Record> {
    history_path().and_then(|path| history::load(&path).ok()).unwrap_or_default()
}

fn ratio(part: u64, whole: u64) -> f32 {
    if whole == 0 {
        return 0.0;
    }
    (part as f64 / whole as f64).min(1.0) as f32
}

fn folder_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

fn extension(path: &Path) -> String {
    path.extension().map_or_else(|| "--".into(), |e| e.to_string_lossy().to_uppercase())
}

fn kind_items(files: &[SourceFile], total: u64) -> Vec<KindItem> {
    const VIDEOS: &[&str] = &["MP4", "MOV", "MXF", "AVI", "MTS", "BRAW", "R3D", "INSV", "360"];
    const KINDS: [(&str, &[&str]); 3] = [("RAW 照片", RAW_PHOTOS), ("照片", PHOTOS), ("视频", VIDEOS)];
    let mut sums = [(0_usize, 0_u64); 4];
    for file in files {
        let ext = extension(&file.relative);
        let kind = KINDS.iter().position(|(_, list)| list.contains(&ext.as_str())).unwrap_or(3);
        sums[kind].0 += 1;
        sums[kind].1 += file.bytes;
    }
    let names = KINDS.iter().map(|k| k.0).chain(["其他"]);
    names
        .zip(sums)
        .filter(|(_, (count, _))| *count > 0)
        .map(|(name, (count, bytes))| KindItem {
            name: SharedString::from(name),
            detail: format!("{count} · {}", bytes_text(bytes)).into(),
            ratio: ratio(bytes, total),
        })
        .collect()
}

/// Never rounds up to 100% while something is still left to do.
fn percent_text(ratio: f32) -> String {
    format!("{:.1}%", (f64::from(ratio) * 1000.0).floor() / 10.0)
}

/// "0.05 / 2.90 GB": both in the unit of the whole, so that it fits its column.
fn pair_text(part: u64, whole: u64) -> String {
    let text = bytes_text(whole);
    let Some((value, _)) = text.split_once(' ') else { return text };
    let digits = value.split_once('.').map_or(0, |(_, decimals)| decimals.len());
    let shown = value.parse::<f64>().unwrap_or(0.0) * part as f64 / whole.max(1) as f64;
    format!("{shown:.digits$} / {text}")
}

fn speed_text(bytes_per_second: f64) -> String {
    format!("{}/s", bytes_text(bytes_per_second as u64))
}

fn clock_text(time: Duration) -> String {
    let secs = time.as_secs();
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_the_card_are_not_taken_for_script_options() {
        let marker = std::env::temp_dir().join(format!("guardiancopy_script_{}", std::process::id()));
        let title = format!("-eproperty p:(do shell script \"touch {}\") -- 完好", marker.display());
        let output = script_command("on run argv\nreturn item 2 of argv\nend run", &title, "-l x").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim_end(), title);
        assert!(!marker.exists());
    }

    #[test]
    fn only_a_real_report_is_opened_and_only_one_copy_runs() {
        let dir = std::env::temp_dir().join(format!("guardiancopy_open_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Evil.app")).unwrap();
        std::os::unix::fs::symlink(dir.join("Evil.app"), dir.join("a.pdf")).unwrap();
        std::fs::write(dir.join("b.pdf"), b"%PDF").unwrap();
        std::fs::write(dir.join("c.command"), b"").unwrap();
        let openable = |name: &str| is_report(&dir.join(name));
        assert!(openable("b.pdf") && !openable("a.pdf") && !openable("c.command") && !openable("Evil.app"));

        let first = lock_file(&dir.join("lock"));
        assert!(matches!(first, Ok(Some(_))) && lock_file(&dir.join("lock")).is_err());
        drop(first);
        assert!(lock_file(&dir.join("lock")).is_ok());
    }

    #[test]
    fn formats_values_for_the_dashboard() {
        assert_eq!(bytes_text(999), "999 B");
        assert_eq!(bytes_text(48_200_000), "48.2 MB");
        assert_eq!(bytes_text(108_840_000_000), "109 GB");
        assert_eq!(pair_text(1_270_000_000, 2_900_000_000), "1.27 / 2.90 GB");
        assert_eq!(pair_text(51_400_000, 2_900_000_000), "0.05 / 2.90 GB");
        assert_eq!(pair_text(0, 0), "0 / 0 B");
        assert_eq!(percent_text(0.9999), "99.9%");
        assert_eq!(percent_text(1.0), "100.0%");
        assert_eq!(clock_text(Duration::from_secs(3725)), "01:02:05");
    }
}
