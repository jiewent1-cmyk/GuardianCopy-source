//! Runs one copy task on worker threads. The UI only polls the shared state here.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::core::awake::StayAwake;
use crate::core::history::{self, Record};
use crate::core::placement::{remove_leftovers, Placed};
use crate::core::progress::{Phase, TargetProgress};
use crate::core::report::{write_audit_report, AuditReportInput};
use crate::core::resilient::{copy_with_retry, Attempt, FileCopyOutcome, FileCopyStatus, RetryConfig, Target};
use crate::core::verdict::{judge, Facts, Verdict};
use crate::core::volumes::{physical_disk, Mount};

/// Folders the system keeps on every volume. They are not user data and macOS denies access to them.
const SYSTEM_DIRS: [&str; 5] = [
    ".Trashes",
    ".Spotlight-V100",
    ".fseventsd",
    ".TemporaryItems",
    ".DocumentRevisions-V100",
];
/// How often an unplugged volume is looked for.
const RECONNECT_POLL: Duration = Duration::from_millis(500);
const REPORT_DIR: &str = ".guardiancopy-reports";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    pub relative: PathBuf,
    pub bytes: u64,
    pub modified: Option<SystemTime>,
}

impl SourceFile {
    /// Tells this file from others with the same name, in one line of text.
    pub fn fingerprint(&self) -> String {
        let since_1970 = self.modified.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok());
        format!("{}|{}|{}", self.relative.display(), self.bytes, since_1970.map_or(0, |d| d.as_secs()))
    }
}

/// What a scan found.
#[derive(Debug, Default)]
pub struct Scan {
    pub files: Vec<SourceFile>,
    /// Folders or files that could not be read, with the reason.
    pub unreadable: Vec<String>,
    /// How many `._name` companions of macOS were left out.
    pub companions: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Good,
    Note,
    Bad,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub level: Level,
    pub text: String,
    pub at: Duration,
}

#[derive(Debug, Clone)]
pub struct Finish {
    pub interrupted: bool,
    pub elapsed: Duration,
    pub already_there: usize,
    pub renamed: usize,
    pub report: Result<PathBuf, String>,
    pub verdict: Verdict,
}

pub struct Session {
    pub source_root: PathBuf,
    pub target_roots: Vec<PathBuf>,
    pub files: Arc<Vec<SourceFile>>,
    pub unreadable: Vec<String>,
    pub total_bytes: u64,
    pub targets: Vec<Arc<TargetProgress>>,
    pub started: Instant,
    /// Where finished tasks are remembered, if anywhere.
    pub history: Option<PathBuf>,
    source_mount: Option<Mount>,
    target_mounts: Vec<Option<Mount>>,
    file_phases: Vec<AtomicU8>,
    /// Files whose phase changed since the UI last looked.
    changed: Mutex<Vec<usize>>,
    /// What the task is waiting for, while an unplugged volume keeps it from going on.
    waiting: Mutex<Option<String>>,
    active: AtomicUsize,
    cancel: Arc<AtomicBool>,
    events: Mutex<Vec<Event>>,
    finish: Mutex<Option<Finish>>,
}

impl Session {
    pub fn new(
        source_root: PathBuf,
        target_roots: Vec<PathBuf>,
        files: Arc<Vec<SourceFile>>,
        unreadable: Vec<String>,
    ) -> Self {
        Self {
            unreadable,
            source_mount: Mount::of(&source_root),
            target_mounts: target_roots.iter().map(|root| Mount::of(root)).collect(),
            changed: Mutex::default(),
            waiting: Mutex::default(),
            total_bytes: files.iter().map(|f| f.bytes).sum(),
            targets: target_roots.iter().map(|_| Arc::default()).collect(),
            file_phases: files.iter().map(|_| AtomicU8::new(0)).collect(),
            source_root,
            target_roots,
            files,
            started: Instant::now(),
            history: None,
            active: AtomicUsize::new(0),
            cancel: Arc::default(),
            events: Mutex::default(),
            finish: Mutex::default(),
        }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn active_index(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    /// Final state of a file over all targets; `Pending` until it is finished.
    pub fn file_phase(&self, index: usize) -> Phase {
        match self.file_phases[index].load(Ordering::Relaxed) {
            3 => Phase::Done,
            4 => Phase::Failed,
            5 => Phase::Cancelled,
            _ => Phase::Pending,
        }
    }

    pub fn take_events(&self) -> Vec<Event> {
        std::mem::take(&mut self.events.lock().unwrap())
    }

    pub fn finish(&self) -> Option<Finish> {
        self.finish.lock().unwrap().clone()
    }

    fn log(&self, level: Level, text: String) {
        let at = self.started.elapsed();
        self.events.lock().unwrap().push(Event { level, text, at });
    }

    pub fn take_changed(&self) -> Vec<usize> {
        std::mem::take(&mut self.changed.lock().unwrap())
    }

    pub fn waiting(&self) -> Option<String> {
        self.waiting.lock().unwrap().clone()
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn set_file_phase(&self, index: usize, phase: Phase) {
        self.file_phases[index].store(phase as u8, Ordering::Relaxed);
        self.changed.lock().unwrap().push(index);
    }

    fn target_name(&self, target: usize) -> String {
        name_of(&self.target_roots[target])
    }

    pub fn run(&self) {
        let awake = StayAwake::new();
        if !awake.is_active() {
            self.log(Level::Note, "没能阻止 Mac 自动睡眠，拷贝期间请保持唤醒".to_string());
        }
        for place in &self.unreadable {
            self.log(Level::Bad, format!("读不了，没有拷贝：{place}"));
        }

        let mut work = Work {
            results: vec![Vec::new(); self.files.len()],
            offline: vec![false; self.target_roots.len()],
            unflushed: false,
        };
        let mut todo: Vec<(usize, Vec<usize>)> =
            (0..self.files.len()).map(|file| (file, (0..self.target_roots.len()).collect())).collect();
        loop {
            todo = self.copy_files(todo, &mut work);
            if self.cancelled() {
                break;
            }
            // An unplugged target may have lost the names of its last files, so a target only
            // counts as finished when it is still there after this.
            work.unflushed = !self.flush_directories(&work);
            todo.extend(self.check_targets(&mut work));
            let lost: Vec<String> =
                (0..work.offline.len()).filter(|t| work.offline[*t]).map(|t| self.target_name(t)).collect();
            if todo.is_empty() && lost.is_empty() {
                break;
            }
            if lost.is_empty() {
                continue;
            }
            // Everything the other targets need is done. Nothing to do until a drive comes back.
            let message = format!("{} 已断开，重新接上后自动继续", lost.join("、"));
            self.wait_while(message, || {
                !(0..work.offline.len()).any(|t| work.offline[t] && online(&self.target_mounts[t]))
            });
            todo.extend(self.check_targets(&mut work));
        }
        drop(awake);
        self.conclude(work);
    }

    /// Copies the listed files to the listed targets. Returns what an unplugged target still misses.
    fn copy_files(&self, todo: Vec<(usize, Vec<usize>)>, work: &mut Work) -> Vec<(usize, Vec<usize>)> {
        let config = RetryConfig::default();
        let mut missed = Vec::new();
        for (index, mut open) in todo {
            let file = &self.files[index];
            let source = self.source_root.join(&file.relative);
            let mut later = Vec::new();
            while !open.is_empty() && !self.cancelled() {
                if !online(&self.source_mount) {
                    self.wait_for_source();
                    continue;
                }
                missed.extend(self.check_targets(work));
                let (ready, unplugged): (Vec<usize>, Vec<usize>) = open.iter().partition(|t| !work.offline[**t]);
                later.extend(unplugged);
                // From here on each target is in only one of the two lists.
                open.clone_from(&ready);
                if ready.is_empty() {
                    break;
                }
                self.active.store(index, Ordering::Relaxed);
                let targets: Vec<Target> = ready
                    .iter()
                    .map(|t| Target {
                        destination: self.target_roots[*t].join(&file.relative),
                        progress: &self.targets[*t],
                        mount: self.target_mounts[*t].as_ref(),
                    })
                    .collect();
                let attempts =
                    copy_with_retry(&source, self.source_mount.as_ref(), file.bytes, &targets, &config, &self.cancel);
                open.clear();
                for (target, attempt) in ready.into_iter().zip(attempts) {
                    match attempt {
                        Attempt::Settled(outcome) => work.results[index].push((target, outcome)),
                        Attempt::SourceLost => open.push(target),
                        // Marked here, because it may be back before the next check looks.
                        Attempt::TargetLost => {
                            self.mark_offline(target, work);
                            later.push(target);
                        }
                    }
                }
            }
            later.extend(open);
            let results = &work.results[index];
            let any = |status| results.iter().any(|(_, o)| o.status == status);
            if results.len() == self.target_roots.len() && !any(FileCopyStatus::Cancelled) {
                let failed = any(FileCopyStatus::FailedAndSkipped);
                self.finish_file(index, if failed { Phase::Failed } else { Phase::Done }, work);
            } else if self.cancelled() {
                if !results.is_empty() {
                    self.finish_file(index, Phase::Cancelled, work);
                }
                break;
            } else {
                // Shown as waiting again.
                self.set_file_phase(index, Phase::Pending);
            }
            if !later.is_empty() {
                missed.push((index, later));
            }
        }
        missed
    }

    fn finish_file(&self, index: usize, phase: Phase, work: &Work) {
        self.set_file_phase(index, phase);
        self.log_outcomes(&self.files[index], phase, &work.results[index]);
    }

    /// Notices targets that were unplugged or came back. A drive that lost power may have
    /// forgotten the names of the last files, so those are returned to be copied again.
    fn check_targets(&self, work: &mut Work) -> Vec<(usize, Vec<usize>)> {
        let mut again = Vec::new();
        for target in 0..self.target_roots.len() {
            let is_online = online(&self.target_mounts[target]);
            if is_online != work.offline[target] {
                continue;
            }
            if !is_online {
                self.mark_offline(target, work);
                continue;
            }
            work.offline[target] = false;
            let name = self.target_name(target);
            let known = again.len();
            self.targets[target].rewind(Phase::Pending);
            self.log(Level::Note, format!("{name} 已重新接上，继续拷贝"));
            for (index, results) in work.results.iter_mut().enumerate() {
                // Best effort: these are never taken for finished files.
                let _ = remove_leftovers(&self.target_roots[target].join(&self.files[index].relative));
                let bytes = self.files[index].bytes;
                let before = results.len();
                results.retain(|(t, outcome)| {
                    let there = || fs::metadata(&outcome.destination).is_ok_and(|m| m.len() == bytes);
                    *t != target || outcome.status != FileCopyStatus::Succeeded || there()
                });
                if results.len() < before {
                    self.targets[target].reopen(bytes);
                    self.set_file_phase(index, Phase::Pending);
                    again.push((index, vec![target]));
                }
            }
            let lost = again.len() - known;
            if lost > 0 {
                self.log(Level::Note, format!("{name}：断开时丢了 {lost} 个文件，会重新拷贝"));
            }
        }
        again
    }

    fn wait_for_source(&self) {
        let name = name_of(&self.source_root);
        self.log(Level::Bad, format!("{name} 已断开，任务暂停"));
        loop {
            self.wait_while(format!("{name} 已断开，重新接上后自动继续"), || !online(&self.source_mount));
            if self.cancelled() {
                return;
            }
            if self.source_has_all_files() {
                self.log(Level::Note, format!("{name} 已重新接上，继续拷贝"));
                return;
            }
            let message = format!("接上的 {name} 不是原来那张卡，或内容变了，请换回原来的卡");
            self.log(Level::Bad, message.clone());
            // Keeps comparing, because a quick swap back would not be seen as an unplugged card.
            self.wait_while(message, || online(&self.source_mount) && !self.source_has_all_files());
        }
    }

    /// Two cards can look the same to the system, so the files have to match too.
    fn source_has_all_files(&self) -> bool {
        match scan(&self.source_root, |_, _| !self.cancelled()) {
            Ok(Some(now)) => missing_or_changed(&self.files, &now.files) == 0,
            _ => false,
        }
    }

    fn mark_offline(&self, target: usize, work: &mut Work) {
        work.offline[target] = true;
        self.targets[target].rewind(Phase::Offline);
        self.log(Level::Bad, format!("{} 已断开，接回后会补拷剩下的文件", self.target_name(target)));
    }

    fn wait_while(&self, message: String, blocked: impl Fn() -> bool) {
        *self.waiting.lock().unwrap() = Some(message);
        while blocked() && !self.cancelled() {
            std::thread::sleep(RECONNECT_POLL);
        }
        *self.waiting.lock().unwrap() = None;
    }

    fn conclude(&self, work: Work) {
        // Nobody could check the last files of a target that never came back.
        let unconfirmed = work.offline.contains(&true);
        let unflushed = work.unflushed;
        let elapsed = self.started.elapsed();
        let unfinished_files =
            (0..self.files.len()).filter(|i| !matches!(self.file_phase(*i), Phase::Done | Phase::Failed)).count();
        let bytes_processed = (0..self.files.len())
            .filter(|i| matches!(self.file_phase(*i), Phase::Done | Phase::Failed))
            .map(|i| self.files[i].bytes)
            .sum();
        let outcomes: Vec<FileCopyOutcome> = work.results.into_iter().flatten().map(|(_, o)| o).collect();
        let count = |status| outcomes.iter().filter(|o| o.status == status).count();
        let already_there = outcomes.iter().filter(|o| matches!(o.placed, Placed::AlreadyThere(_))).count();
        let renamed = outcomes.iter().filter(|o| matches!(o.placed, Placed::Renamed(_))).count();
        let interrupted = unfinished_files > 0 || unconfirmed;
        let verdict = judge(&Facts {
            name: name_of(&self.source_root),
            whole_volume: self.copies_whole_volume(),
            failed: count(FileCopyStatus::FailedAndSkipped),
            unfinished: unfinished_files,
            unreadable: self.unreadable.len(),
            target_missing: unconfirmed,
            unflushed,
            changed: if interrupted { None } else { self.changes_since_scan() },
            disks: self.backup_disks(),
        });
        let input = AuditReportInput {
            source_root: self.source_root.clone(),
            target_roots: self.target_roots.clone(),
            total_source_files: self.files.len(),
            total_target_jobs: self.files.len() * self.target_roots.len(),
            succeeded_jobs: count(FileCopyStatus::Succeeded),
            failed_jobs: count(FileCopyStatus::FailedAndSkipped),
            bytes_processed,
            elapsed,
            outcomes,
            unfinished_files,
            unreadable: self.unreadable.clone(),
            conclusion: format!("{}（{}）", verdict.title, verdict.detail),
        };
        // Every target gets the report. The source card is never written to.
        let mut report = Err("没有可用的目标".to_string());
        for (root, mount) in self.target_roots.iter().zip(&self.target_mounts) {
            if !online(mount) {
                self.log(Level::Bad, format!("{} 已断开，报告没有存到这块盘", name_of(root)));
                continue;
            }
            match write_audit_report(&root.join(REPORT_DIR), &input) {
                Ok(paths) if report.is_err() => report = Ok(paths.markdown),
                Ok(_) => {}
                Err(err) => {
                    self.log(Level::Bad, format!("{}：报告导出失败：{err}", root.display()));
                    if report.is_err() {
                        report = Err(err.to_string());
                    }
                }
            }
        }
        self.remember(&verdict, report.as_ref().ok());
        *self.finish.lock().unwrap() = Some(Finish {
            // Cancelling after the last file has nothing left to interrupt.
            interrupted,
            elapsed,
            already_there,
            renamed,
            report,
            verdict,
        });
    }

    fn copies_whole_volume(&self) -> bool {
        let real = self.source_root.canonicalize();
        self.source_mount.as_ref().zip(real.ok()).is_some_and(|(mount, real)| mount.point() == real)
    }

    /// Reads the source's file list once more: something else may have written to it, and only
    /// what was in the first list has been copied. `None` when it cannot be read any more.
    fn changes_since_scan(&self) -> Option<usize> {
        if !online(&self.source_mount) {
            return None;
        }
        let now = scan(&self.source_root, |_, _| !self.cancelled()).ok()??;
        Some(differences(&self.files, &now.files) + now.unreadable.len().saturating_sub(self.unreadable.len()))
    }

    /// Physical disks that hold a copy. A copy on the source's own disk protects nothing.
    fn backup_disks(&self) -> usize {
        let source = physical_disk(&self.source_root);
        let disks: std::collections::BTreeSet<String> =
            self.target_roots.iter().filter_map(|root| physical_disk(root)).filter(|d| Some(d) != source.as_ref()).collect();
        disks.len()
    }

    fn remember(&self, verdict: &Verdict, report: Option<&PathBuf>) {
        let Some(path) = &self.history else { return };
        let record = Record {
            ended: history::now(),
            source: name_of(&self.source_root),
            first_file: self.files.first().filter(|_| self.copies_whole_volume()).map(SourceFile::fingerprint),
            files: self.files.len(),
            bytes: self.total_bytes,
            targets: self.target_roots.clone(),
            seconds: self.started.elapsed().as_secs(),
            safety: verdict.safety,
            detail: verdict.detail.clone(),
            report: report.cloned(),
        };
        if let Err(err) = history::append(path, &record) {
            self.log(Level::Bad, format!("拷卡记录没有存上：{err}"));
        }
    }

    /// The files are on the disk already; this does the same for their final names.
    /// Returns whether that worked for all of them.
    fn flush_directories(&self, work: &Work) -> bool {
        let directories: std::collections::BTreeSet<&Path> = work
            .results
            .iter()
            .flatten()
            .filter(|(target, o)| o.status == FileCopyStatus::Succeeded && !work.offline[*target])
            .filter_map(|(_, o)| o.destination.parent())
            .collect();
        let mut flushed = true;
        for directory in directories {
            let result = fs::File::open(directory).and_then(|d| crate::core::uncached::flush_to_disk(&d));
            if let Err(err) = result {
                flushed = false;
                self.log(Level::Bad, format!("{}：目录没能确认写入硬盘：{err}", directory.display()));
            }
        }
        flushed
    }

    fn log_outcomes(&self, file: &SourceFile, phase: Phase, batch: &[(usize, FileCopyOutcome)]) {
        let name = file.relative.display();
        if phase == Phase::Done {
            let retries: u32 = batch.iter().map(|(_, o)| o.attempts - 1).sum();
            let suffix = if retries > 0 { format!("（重试 {retries} 次）") } else { String::new() };
            self.log(Level::Good, format!("{name}{suffix}"));
        }
        for (_, outcome) in batch {
            let file_name = outcome.destination.file_name().unwrap_or_default().to_string_lossy();
            match &outcome.placed {
                Placed::Copied => {}
                Placed::Renamed(_) => self.log(Level::Note, format!("目标有同名的不同文件，已另存为 {file_name}")),
                Placed::AlreadyThere(_) => self.log(Level::Note, format!("{file_name}：目标已有相同内容，未重复写入")),
            }
        }
        for (target, outcome) in batch.iter().filter(|(_, o)| o.status == FileCopyStatus::FailedAndSkipped) {
            let error = outcome.last_error.as_deref().unwrap_or("未知错误");
            self.log(Level::Bad, format!("{} → {}：{error}", name_of(&file.relative), self.target_name(*target)));
        }
        if phase == Phase::Cancelled {
            self.log(Level::Bad, format!("{name}：已中断，未完成的目标里不留残缺文件"));
        }
    }
}

/// Results so far, by file: `(target, outcome)`.
struct Work {
    results: Vec<Vec<(usize, FileCopyOutcome)>>,
    offline: Vec<bool>,
    /// Set when the names of some files may not have reached the disk.
    unflushed: bool,
}

fn online(mount: &Option<Mount>) -> bool {
    mount.as_ref().is_none_or(Mount::is_online)
}

fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// Lists every file under `root`. `keep_going` gets the running file count and size;
/// returning `false` abandons the scan. Only an unreadable `root` is an error: anything else
/// that cannot be read is listed, so that the rest can still be copied.
pub fn scan(root: &Path, mut keep_going: impl FnMut(usize, u64) -> bool) -> std::io::Result<Option<Scan>> {
    let mut found = Scan::default();
    let mut bytes = 0_u64;
    let mut stack = vec![root.to_path_buf()];

    while let Some(current) = stack.pop() {
        if !keep_going(found.files.len(), bytes) {
            return Ok(None);
        }
        let relative = |path: &Path| path.strip_prefix(root).unwrap_or(path).to_path_buf();
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(err) if current == root => return Err(err),
            Err(err) => {
                found.unreadable.push(format!("{}（{err}）", relative(&current).display()));
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    // The listing broke off, so nobody knows what else is in there.
                    found.unreadable.push(format!("{} 的部分内容（{err}）", relative(&current).display()));
                    break;
                }
            };
            let path = entry.path();
            let details = entry.file_type().and_then(|kind| {
                let meta = if kind.is_file() { Some(entry.metadata()?) } else { None };
                Ok((kind, meta))
            });
            match details {
                Err(err) => found.unreadable.push(format!("{}（{err}）", relative(&path).display())),
                Ok((kind, _)) if kind.is_dir() => {
                    let name = entry.file_name();
                    let system = SYSTEM_DIRS.iter().any(|d| name == *d);
                    if !(current == root && (system || name == REPORT_DIR)) {
                        stack.push(path);
                    }
                }
                Ok((_, Some(meta))) => {
                    bytes += meta.len();
                    let modified = meta.modified().ok();
                    found.files.push(SourceFile { relative: relative(&path), bytes: meta.len(), modified });
                }
                Ok(_) => {}
            }
        }
    }

    found.files.sort_by(|a, b| a.relative.cmp(&b.relative));
    let companions: Vec<bool> = found.files.iter().map(|f| is_companion(root, f)).collect();
    let mut left_out = companions.iter();
    found.files.retain(|_| !left_out.next().unwrap_or(&false));
    found.companions = companions.len() - found.files.len();
    Ok(Some(found))
}

/// On drives without extended attributes macOS keeps them in a `._name` file next to `name`.
/// It writes the same files on the target by itself, so copying them only causes clashes.
fn is_companion(root: &Path, file: &SourceFile) -> bool {
    const APPLE_DOUBLE: [u8; 4] = [0, 5, 0x16, 7];
    let Some(owner) = file.relative.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix("._")) else {
        return false;
    };
    // Folders have them too.
    let owner = root.join(&file.relative).with_file_name(owner);
    let mut magic = [0; 4];
    owner.symlink_metadata().is_ok()
        && fs::File::open(root.join(&file.relative)).and_then(|mut f| f.read_exact(&mut magic)).is_ok()
        && magic == APPLE_DOUBLE
}

/// A quick look at the first and last file, to notice that a card was swapped for a similar one.
pub fn looks_unchanged(root: &Path, files: &[SourceFile]) -> bool {
    files.first().into_iter().chain(files.last()).all(|file| {
        fs::symlink_metadata(root.join(&file.relative))
            .is_ok_and(|meta| meta.len() == file.bytes && meta.modified().ok() == file.modified)
    })
}

fn find<'a>(list: &'a [SourceFile], file: &SourceFile) -> Option<&'a SourceFile> {
    list.binary_search_by(|f| f.relative.cmp(&file.relative)).ok().map(|i| &list[i])
}

/// How many files of `before` are not in `after` as they were. Both are sorted by path.
fn missing_or_changed(before: &[SourceFile], after: &[SourceFile]) -> usize {
    before.iter().filter(|f| find(after, f) != Some(*f)).count()
}

/// How many files were added, removed or changed between two scans.
fn differences(before: &[SourceFile], after: &[SourceFile]) -> usize {
    missing_or_changed(before, after) + after.iter().filter(|f| find(before, f).is_none()).count()
}

/// Copying a folder onto itself would truncate the originals, and a target inside the source
/// would end up in the next scan, so both are refused.
pub fn target_inside_source(source: &Path, target: &Path) -> bool {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    real(target).starts_with(real(source))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::verdict::Safety;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("guardiancopy_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn scan_all(root: &Path) -> Arc<Vec<SourceFile>> {
        Arc::new(scan(root, |_, _| true).unwrap().unwrap().files)
    }

    #[test]
    fn copies_a_tree_to_two_targets_and_progress_reaches_the_total() {
        let source = temp_dir("session_src");
        let (a, b) = (temp_dir("session_a"), temp_dir("session_b"));
        fs::create_dir_all(source.join("DCIM/100")).unwrap();
        fs::create_dir_all(source.join(".Trashes")).unwrap();
        fs::write(source.join("DCIM/100/1.NEF"), vec![1_u8; 3_000_000]).unwrap();
        fs::write(source.join("2.JPG"), b"jpg").unwrap();
        fs::write(source.join(".Trashes/old"), b"x").unwrap();

        let session = Session::new(source.clone(), vec![a.clone(), b.clone()], scan_all(&source), Vec::new());
        assert_eq!(session.files.len(), 2);
        session.run();

        for (root, progress) in [&a, &b].into_iter().zip(&session.targets) {
            assert_eq!(fs::read(root.join("DCIM/100/1.NEF")).unwrap(), vec![1_u8; 3_000_000]);
            assert_eq!(progress.written_overall(), session.total_bytes);
            assert_eq!(progress.verified_overall(), session.total_bytes);
            assert_eq!(progress.succeeded(), 2);
            assert!(root.join(REPORT_DIR).is_dir());
        }
        assert!(!session.finish().unwrap().interrupted);
        assert!(!source.join(REPORT_DIR).exists());

        let again = Session::new(source.clone(), vec![a, b], scan_all(&source), Vec::new());
        again.run();
        assert_eq!(again.finish().unwrap().already_there, 4);
    }

    #[test]
    fn cancel_stops_a_single_target_task() {
        let source = temp_dir("cancel_src");
        let target = temp_dir("cancel_dst");
        fs::write(source.join("1.NEF"), b"data").unwrap();
        let session = Session::new(source.clone(), vec![target.clone()], scan_all(&source), Vec::new());
        session.cancel();
        session.run();
        assert!(session.finish().unwrap().interrupted);
        assert!(!target.join("1.NEF").exists());
    }

    #[test]
    fn refuses_a_target_inside_the_source() {
        let root = temp_dir("overlap");
        let inner = root.join("inner");
        fs::create_dir_all(&inner).unwrap();
        assert!(target_inside_source(&root, &root));
        assert!(target_inside_source(&root, &inner));
        assert!(!target_inside_source(&inner, &root));
        assert!(!target_inside_source(&inner, &temp_dir("overlap_other")));
    }

    #[test]
    fn an_unreadable_folder_is_reported_and_the_rest_is_found() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_dir("unreadable");
        fs::create_dir_all(root.join("locked")).unwrap();
        fs::write(root.join("1.NEF"), b"x").unwrap();
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0)).unwrap();
        let found = scan(&root, |_, _| true).unwrap().unwrap();
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(found.files.len(), 1);
        assert_eq!(found.unreadable.len(), 1);
        assert!(found.unreadable[0].starts_with("locked"));
    }

    #[test]
    fn a_file_added_during_the_copy_is_noticed_and_the_task_is_remembered() {
        let (source, target) = (temp_dir("late_src"), temp_dir("late_dst"));
        fs::write(source.join("1.NEF"), b"one").unwrap();
        let files = scan_all(&source);
        let history = temp_dir("late_history").join("history.jsonl");
        let run = || {
            let mut session = Session::new(source.clone(), vec![target.clone()], Arc::clone(&files), Vec::new());
            session.history = Some(history.clone());
            session.run();
            (session.changes_since_scan(), session.finish().unwrap())
        };
        let (changed, finish) = run();
        assert!(looks_unchanged(&source, &files));
        assert_eq!(changed, Some(0));
        assert!(!finish.interrupted);

        fs::write(source.join("2.NEF"), b"two").unwrap();
        fs::write(source.join("1.NEF"), b"changed").unwrap();
        let (changed, finish) = run();
        assert!(!looks_unchanged(&source, &files));
        assert_eq!(changed, Some(2));
        assert_eq!(finish.verdict.safety, Safety::Unsafe);
        let report = fs::read_to_string(finish.report.unwrap()).unwrap();
        assert!(report.contains(&finish.verdict.title));

        let records = history::load(&history).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!((records[0].files, records[0].safety), (1, Safety::Unsafe));
        assert_eq!(records[0].first_file, None);
    }

    #[test]
    fn an_unplugged_target_is_owed_each_file_once() {
        let (source, a, b) = (temp_dir("owed_src"), temp_dir("owed_a"), temp_dir("owed_b"));
        fs::write(source.join("1.NEF"), b"data").unwrap();
        let mut session = Session::new(source.clone(), vec![a.clone(), b.clone()], scan_all(&source), Vec::new());
        session.target_mounts[0] = Some(Mount::unplugged());
        let mut work = Work { results: vec![Vec::new()], offline: vec![false; 2], unflushed: false };

        let owed = session.copy_files(vec![(0, vec![0, 1])], &mut work);
        assert_eq!(owed, [(0, vec![0])]);
        assert!(b.join("1.NEF").exists() && !a.join("1.NEF").exists());
        assert_eq!(session.targets[0].phase(), Phase::Offline);
        assert_eq!(session.copy_files(owed, &mut work), [(0, vec![0])]);

        session.target_mounts[0] = Mount::of(&a);
        assert!(session.copy_files(vec![(0, vec![0])], &mut work).is_empty());
        assert_eq!(session.file_phase(0), Phase::Done);

        // A file the drive forgot while it was unplugged is copied again.
        fs::remove_file(a.join("1.NEF")).unwrap();
        session.mark_offline(0, &mut work);
        assert_eq!(session.check_targets(&mut work), [(0, vec![0])]);
        assert_eq!((session.targets[0].succeeded(), session.file_phase(0)), (0, Phase::Pending));
    }

    #[test]
    fn only_real_companion_files_are_left_out() {
        let root = temp_dir("companions");
        fs::create_dir_all(root.join("DCIM")).unwrap();
        for (name, content) in [
            ("1.NEF", &b"photo"[..]),
            ("._1.NEF", &[0, 5, 0x16, 7, 0, 2]),
            ("._DCIM", &[0, 5, 0x16, 7, 0, 2]),
            ("2.NEF", b"photo"),
            ("._2.NEF", b"not one"),
            ("._3.NEF", &[0, 5, 0x16, 7, 0, 2]),
        ] {
            fs::write(root.join(name), content).unwrap();
        }
        let found = scan(&root, |_, _| true).unwrap().unwrap();
        let names: Vec<_> = found.files.iter().map(|f| f.relative.to_str().unwrap()).collect();
        assert_eq!(names, ["._2.NEF", "._3.NEF", "1.NEF", "2.NEF"]);
        assert_eq!(found.companions, 2);
    }

    fn hdiutil(args: &[&str]) {
        let done = std::process::Command::new("hdiutil").args(args).output().unwrap();
        assert!(done.status.success(), "{args:?}: {}", String::from_utf8_lossy(&done.stderr));
    }

    /// Pulls real (disk image) volumes out during a copy. Needs macOS and about 1 GB of disk space:
    /// `cargo test --release -- --ignored`
    #[test]
    #[ignore]
    fn goes_on_after_the_target_and_then_the_card_were_unplugged() {
        let work = temp_dir("unplug");
        let volume = |name: &str| PathBuf::from("/Volumes").join(format!("GC{name}{}", std::process::id()));
        let image = |name: &str| work.join(format!("{name}.dmg")).display().to_string();
        let attach = |name: &str| hdiutil(&["attach", "-nobrowse", &image(name)]);
        let detach = |name: &str| hdiutil(&["detach", "-force", volume(name).to_str().unwrap()]);
        for name in ["CARD", "DISK"] {
            let label = volume(name).file_name().unwrap().to_string_lossy().into_owned();
            hdiutil(&["create", "-size", "400m", "-fs", "ExFAT", "-volname", &label, &image(name)]);
            if name == "CARD" {
                // Another card that the system cannot tell from this one.
                fs::copy(image("CARD"), image("OTHER")).unwrap();
            }
            attach(name);
        }
        let (card, disk, local) = (volume("CARD"), volume("DISK"), temp_dir("unplug_local"));
        fs::create_dir_all(card.join("DCIM")).unwrap();
        for i in 0..60_u32 {
            let content: Vec<u8> = (0..4_000_000_u32).map(|n| (n.wrapping_mul(i + 7) >> 5) as u8).collect();
            fs::write(card.join(format!("DCIM/{i:03}.NEF")), content).unwrap();
        }
        let files = scan_all(&card);
        let session = Session::new(card.clone(), vec![disk.clone(), local.clone()], files, Vec::new());
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !done() {
                if started.elapsed() > Duration::from_secs(20) {
                    session.cancel();
                    let events: Vec<String> = session.take_events().into_iter().map(|e| e.text).collect();
                    let phases: Vec<_> = session.targets.iter().map(|t| (t.phase(), t.succeeded())).collect();
                    panic!("timed out: {what}; {phases:?}; {:?}; {events:#?}", session.waiting());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        std::thread::scope(|scope| {
            scope.spawn(|| session.run());
            until("first files", &|| session.targets[0].succeeded() >= 5);
            detach("DISK");
            until("the other target goes on", &|| session.targets[1].succeeded() >= 25);
            assert_eq!(session.targets[0].phase(), Phase::Offline);
            detach("CARD");
            until("waiting for the card", &|| session.waiting().is_some());
            attach("OTHER");
            until("refusing the other card", &|| session.waiting().is_some_and(|w| w.contains("不是原来")));
            detach("CARD");
            attach("CARD");
            until("the other target is complete", &|| session.targets[1].succeeded() == 60);
            until("waiting for the target", &|| session.waiting().is_some());
            assert!(session.finish().is_none());
            // Unplugged once more while it catches up.
            let before = session.targets[0].succeeded();
            attach("DISK");
            until("catching up", &|| session.targets[0].succeeded() >= before + 5);
            detach("DISK");
            // On a slow machine the rest may be copied before the drive is gone.
            until("waiting for the target again", &|| session.waiting().is_some() || session.finish().is_some());
            attach("DISK");
        });
        let finish = session.finish().unwrap();
        assert!(!finish.interrupted);
        assert_eq!(finish.verdict.safety, Safety::Safe, "{:?}", finish.verdict);
        for (root, progress) in [&disk, &local].into_iter().zip(&session.targets) {
            assert_eq!((progress.succeeded(), progress.failed()), (60, 0));
            assert_eq!(progress.verified_overall(), session.total_bytes);
            assert_eq!(scan_all(root).len(), 60);
            for file in session.files.iter() {
                assert!(fs::read(card.join(&file.relative)).unwrap() == fs::read(root.join(&file.relative)).unwrap());
            }
        }
        assert!((0..60).all(|i| session.file_phase(i) == Phase::Done));
        detach("CARD");
        detach("DISK");
        fs::remove_dir_all(work).unwrap();
        fs::remove_dir_all(local).unwrap();
    }
}
