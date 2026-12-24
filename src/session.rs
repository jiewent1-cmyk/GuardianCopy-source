//! Runs one copy task on worker threads. The UI only polls the shared state here.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::core::awake::StayAwake;
use crate::core::history::{self, Record};
use crate::core::placement::{remove_leftovers, Placed};
use crate::core::progress::{Phase, TargetProgress};
use crate::core::layout::Values;
use crate::core::manifest::{self, Expected, Manifest};
use crate::core::mhl;
use crate::core::pdf::Tone;
use crate::core::pipeline::{hash_file, PipelineError};
use crate::core::report::{self, bytes_text, Line, Report};
use crate::core::safe_path::{check_folder, create_folder, plain_file};
use crate::core::source::{differences, missing_or_changed, scan, SourceFile, REPORT_DIR};
use crate::core::stream_engine::DEFAULT_BLOCK_SIZE;
use crate::core::resilient::{copy_with_retry, Attempt, FileCopyOutcome, FileCopyStatus, RetryConfig, Target};
use crate::core::verdict::{judge, judge_recheck, Facts, Recheck, Verdict};
use crate::core::volumes::{physical_disk, Mount};

/// How often an unplugged volume is looked for.
const RECONNECT_POLL: Duration = Duration::from_millis(500);
/// Targets are looked at more often, so that a short interruption is noticed as well.
const AWAY_POLL: Duration = Duration::from_millis(100);
/// How often files that vanish from a connected target are copied again.
const ROUNDS: u32 = 3;
/// How much of a target is read again after it was unplugged. More than any drive keeps in its cache.
const READ_AGAIN: u64 = 2_000_000_000;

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

/// Where the copies go inside each target, and what else is written there.
#[derive(Debug, Default, Clone)]
pub struct Arrangement {
    /// One per file, relative to the target.
    pub destinations: Arc<Vec<PathBuf>>,
    /// The folder that all of them share.
    pub folder: PathBuf,
    /// Write an ASC MHL into that folder.
    pub mhl: bool,
    pub values: Values,
}

pub struct Session {
    pub arrangement: Arrangement,
    /// Set when an old backup is checked instead of copying. The only target is the source itself.
    recheck: Option<Expected>,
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
    /// Targets that were seen unplugged since they were last checked.
    away: Vec<AtomicBool>,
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
        let destinations = Arc::new(files.iter().map(|f| f.relative.clone()).collect());
        Self {
            arrangement: Arrangement { destinations, ..Default::default() },
            recheck: None,
            unreadable,
            source_mount: Mount::of(&source_root),
            target_mounts: target_roots.iter().map(|root| Mount::of(root)).collect(),
            changed: Mutex::default(),
            waiting: Mutex::default(),
            total_bytes: files.iter().map(|f| f.bytes).sum(),
            targets: target_roots.iter().map(|_| Arc::default()).collect(),
            away: target_roots.iter().map(|_| AtomicBool::default()).collect(),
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

    /// Checks a backup against the lists that were saved with it.
    pub fn recheck(folder: PathBuf, mut expected: Expected) -> Self {
        let files = Arc::new(std::mem::take(&mut expected.files));
        let mut session = Self::new(folder.clone(), vec![folder], files, Vec::new());
        session.recheck = Some(expected);
        session
    }

    pub fn is_recheck(&self) -> bool {
        self.recheck.is_some()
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

    fn destination(&self, target: usize, file: usize) -> PathBuf {
        self.target_roots[target].join(&self.arrangement.destinations[file])
    }

    fn target_name(&self, target: usize) -> String {
        name_of(&self.target_roots[target])
    }

    pub fn run(&self) {
        let awake = StayAwake::new();
        if !awake.is_active() {
            self.log(Level::Note, "没能阻止 Mac 自动睡眠，任务期间请保持唤醒".to_string());
        }
        if let Some(expected) = &self.recheck {
            return self.run_recheck(expected);
        }
        for place in &self.unreadable {
            self.log(Level::Bad, format!("读不了，没有拷贝：{place}"));
        }
        let work = std::thread::scope(|scope| {
            let done = Arc::new(AtomicBool::new(false));
            // Also after a panic, or the scope would wait for the watcher forever.
            let _stop = SetWhenDropped(Arc::clone(&done));
            scope.spawn(move || self.watch_targets(&done));
            self.copy_everything()
        });
        drop(awake);
        self.conclude(work);
    }

    /// An idle target can be unplugged and come back while the others are written to.
    fn watch_targets(&self, done: &AtomicBool) {
        while !done.load(Ordering::Relaxed) {
            for (mount, away) in self.target_mounts.iter().zip(&self.away) {
                if !online(mount) {
                    away.store(true, Ordering::Relaxed);
                }
            }
            std::thread::sleep(AWAY_POLL);
        }
    }

    fn copy_everything(&self) -> Work {
        let mut work = Work {
            results: vec![Vec::new(); self.files.len()],
            finished: vec![Vec::new(); self.target_roots.len()],
            rounds: vec![0; self.target_roots.len()],
            offline: vec![false; self.target_roots.len()],
            unflushed: false,
        };
        let mut todo: Vec<(usize, Vec<usize>)> =
            (0..self.files.len()).map(|file| (file, (0..self.target_roots.len()).collect())).collect();
        loop {
            todo = self.copy_files(todo, &mut work);
            // An unplugged target may have lost the names of its last files, so a target only
            // counts as finished when it is still there after this.
            work.unflushed = !self.flush_directories(&work);
            todo.extend(self.check_targets(&mut work, true));
            // Not earlier: a task that is cancelled after its last file still says how it ended.
            if self.cancelled() {
                break;
            }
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
            todo.extend(self.check_targets(&mut work, false));
        }
        work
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
                missed.extend(self.check_targets(work, false));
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
                        root: &self.target_roots[*t],
                        destination: self.destination(*t, index),
                        progress: &self.targets[*t],
                        mount: self.target_mounts[*t].as_ref(),
                    })
                    .collect();
                let attempts =
                    copy_with_retry(&source, self.source_mount.as_ref(), file.bytes, &targets, &config, &self.cancel);
                open.clear();
                for (target, attempt) in ready.into_iter().zip(attempts) {
                    match attempt {
                        Attempt::Settled(outcome) => {
                            if outcome.status == FileCopyStatus::Succeeded {
                                work.finished[target].push(index);
                            }
                            work.results[index].push((target, outcome));
                        }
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
    /// forgotten the last files, so those are returned to be copied again. With `every` the other
    /// targets are looked through as well, in case one was away unnoticed.
    fn check_targets(&self, work: &mut Work, every: bool) -> Vec<(usize, Vec<usize>)> {
        let mut again = Vec::new();
        for target in 0..self.target_roots.len() {
            if !online(&self.target_mounts[target]) {
                if !work.offline[target] {
                    self.mark_offline(target, work);
                }
                continue;
            }
            let was_away = self.away[target].swap(false, Ordering::Relaxed) | work.offline[target];
            work.offline[target] = false;
            if !was_away && !every {
                continue;
            }
            let name = self.target_name(target);
            let root = &self.target_roots[target];
            let mut damaged = HashMap::new();
            if was_away {
                self.log(Level::Note, format!("{name} 已重新接上，核对最后拷的文件后继续"));
                self.targets[target].rewind(Phase::Verifying);
                damaged = self.damaged_while_away(target, work);
                self.targets[target].rewind(Phase::Pending);
            }
            let mut lost = 0;
            for (index, results) in work.results.iter_mut().enumerate() {
                let bytes = self.files[index].bytes;
                if was_away {
                    // Best effort: these are never taken for finished files.
                    let wanted = self.destination(target, index);
                    if check_folder(root, wanted.parent().unwrap_or(root)).is_ok() {
                        let _ = remove_leftovers(&wanted);
                    }
                }
                let copied = |(t, o): &(usize, FileCopyOutcome)| *t == target && o.status == FileCopyStatus::Succeeded;
                let Some(at) = results.iter().position(copied) else { continue };
                let outcome = &mut results[at].1;
                // Not the size from the scan: the file on the card may have changed since.
                let size = outcome.hash.as_ref().map(|h| h.bytes);
                let found = plain_file(root, &outcome.destination).ok();
                let whole = found.as_ref().is_some_and(|m| Some(m.len()) == size);
                if whole && !damaged.contains_key(&index) {
                    continue;
                }
                // Without this the damaged copy would keep the name, and look like the photo.
                let differs = !whole || damaged.get(&index) == Some(&Damage::Differs);
                let own = !matches!(outcome.placed, Placed::AlreadyThere(_));
                if was_away && differs && own && found.is_some_and(|m| untouched(&m, &self.files[index])) {
                    let _ = fs::remove_file(&outcome.destination);
                }
                lost += 1;
                self.targets[target].reopen(bytes);
                if work.rounds[target] < ROUNDS {
                    results.remove(at);
                    self.set_file_phase(index, Phase::Pending);
                    again.push((index, vec![target]));
                } else {
                    outcome.status = FileCopyStatus::FailedAndSkipped;
                    outcome.last_error = Some("拷好后又从目标盘上消失".to_string());
                    self.targets[target].settle(Phase::Failed, bytes);
                    self.set_file_phase(index, Phase::Failed);
                }
            }
            if lost > 0 && work.rounds[target] < ROUNDS {
                self.log(Level::Note, format!("{name}：有 {lost} 个文件丢了或不完整，会重新拷贝"));
            } else if lost > 0 {
                self.log(Level::Bad, format!("{name}：有 {lost} 个文件拷好后总是消失，不再重试"));
            }
            // A drive that was unplugged may start over; one that forgets files by itself may not.
            if was_away {
                work.rounds[target] = 0;
            } else if lost > 0 {
                work.rounds[target] += 1;
            }
        }
        again
    }

    /// Reads the newest copies on a target once more. They were checked before, but a drive can
    /// answer from its own cache and lose that together with its power.
    fn damaged_while_away(&self, target: usize, work: &Work) -> HashMap<usize, Damage> {
        let mut damaged = HashMap::new();
        let mut seen = HashSet::new();
        let mut read = 0;
        for &index in work.finished[target].iter().rev() {
            if read >= READ_AGAIN {
                break;
            }
            if !seen.insert(index) {
                continue;
            }
            let Some((_, outcome)) = work.results[index].iter().find(|(t, _)| *t == target) else { continue };
            let hash = plain_file(&self.target_roots[target], &outcome.destination)
                .map_err(PipelineError::Io)
                .and_then(|_| hash_file(&outcome.destination, DEFAULT_BLOCK_SIZE, &self.cancel, |_| ()));
            match hash {
                Ok(hash) if Some(&hash) == outcome.hash.as_ref() => {}
                Ok(_) => drop(damaged.insert(index, Damage::Differs)),
                // Also when the task was cancelled: nobody knows whether this one is good.
                Err(_) => drop(damaged.insert(index, Damage::Unknown)),
            }
            read += self.files[index].bytes;
        }
        damaged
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
        let elapsed = self.started.elapsed();
        let unfinished_files =
            (0..self.files.len()).filter(|i| !matches!(self.file_phase(*i), Phase::Done | Phase::Failed)).count();
        let outcomes: Vec<&FileCopyOutcome> = work.results.iter().flatten().map(|(_, o)| o).collect();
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
            unflushed: work.unflushed,
            changed: if interrupted { None } else { self.changes_since_scan() },
            disks: self.backup_disks(),
        });
        let ended = history::now();
        let reachable: Vec<usize> = (0..self.target_roots.len()).filter(|t| online(&self.target_mounts[*t])).collect();
        for target in (0..self.target_roots.len()).filter(|t| !reachable.contains(t)) {
            self.log(Level::Bad, format!("{} 已断开，报告和清单没有存到这块盘", self.target_name(target)));
        }
        let stem = self.report_stem(ended, &reachable);
        let mut notes = self.unreadable.iter().map(|place| format!("读不了，没有拷贝：{place}")).collect::<Vec<_>>();
        for target in &reachable {
            for problem in self.write_lists(*target, &stem, ended, &work) {
                self.log(Level::Bad, problem.clone());
                notes.push(problem);
            }
        }
        let report = self.write_reports(&reachable, &stem, &self.copy_report(ended, elapsed, &verdict, notes, &work));
        self.remember(ended, &verdict, report.as_ref().ok());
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

    /// "2026-12-23 09-05 EOS_DIGITAL"
    fn report_stem(&self, ended: u64, targets: &[usize]) -> String {
        let folders: Vec<PathBuf> = targets.iter().map(|t| self.target_roots[*t].join(REPORT_DIR)).collect();
        let kind = if self.is_recheck() { " 复查" } else { "" };
        let wanted = format!("{} {}{kind}", history::local_time(ended).replace(':', "-"), name_of(&self.source_root));
        report::free_stem(&folders, &wanted)
    }

    /// Saves the list for later checks, and the ASC MHL if wanted. Returns what went wrong.
    fn write_lists(&self, target: usize, stem: &str, ended: u64, work: &Work) -> Vec<String> {
        let root = &self.target_roots[target];
        let name = self.target_name(target);
        let mut files = Vec::new();
        for (index, results) in work.results.iter().enumerate() {
            let Some((_, outcome)) = results.iter().find(|(t, _)| *t == target) else { continue };
            let (Some(hash), Ok(path)) = (&outcome.hash, outcome.destination.strip_prefix(root)) else { continue };
            // An ASC MHL that came with the source gets longer below.
            if path.components().any(|c| c.as_os_str() == "ascmhl") {
                continue;
            }
            let file = &self.files[index];
            files.push(manifest::Entry {
                path: path.to_path_buf(),
                bytes: hash.bytes,
                modified: file.modified.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs()),
                blake3: hash.blake3.clone(),
                xxh128: hash.xxh128.clone(),
            });
        }
        // Two files of the card can share one copy when their content is the same.
        files.sort_by(|a: &manifest::Entry, b| a.path.cmp(&b.path));
        files.dedup_by(|a, b| a.path == b.path);
        if files.is_empty() {
            return Vec::new();
        }
        if let Err(err) = create_folder(root, &root.join(REPORT_DIR)) {
            return vec![format!("{name}：清单没有存上，以后不能复查：{err}")];
        }
        let mut problems = Vec::new();
        if self.arrangement.mhl {
            let folder = &self.arrangement.folder;
            let entries: Vec<mhl::Entry> = files
                .iter()
                .filter_map(|f| {
                    let modified = f.modified.map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s));
                    let relative = f.path.strip_prefix(folder).ok()?.to_path_buf();
                    Some(mhl::Entry { relative, bytes: f.bytes, modified, xxh128: f.xxh128.clone() })
                })
                .collect();
            let version = env!("CARGO_PKG_VERSION");
            if let Err(err) = mhl::write_generation(&root.join(folder), &entries, version, SystemTime::now()) {
                problems.push(format!("{name}：ASC MHL 没有存上：{err}"));
            }
        }
        let list = Manifest { created: ended, source: name_of(&self.source_root), files };
        if let Err(err) = manifest::save(&root.join(REPORT_DIR).join(format!("{stem}.json")), &list) {
            problems.push(format!("{name}：清单没有存上，以后不能复查：{err}"));
        }
        problems
    }

    /// Every target gets the report. The source card is never written to.
    fn write_reports(&self, targets: &[usize], stem: &str, content: &Report) -> Result<PathBuf, String> {
        let mut first = Err("没有可用的目标".to_string());
        for target in targets {
            let name = self.target_name(*target);
            let root = &self.target_roots[*target];
            let folder = root.join(REPORT_DIR);
            match create_folder(root, &folder).and_then(|()| report::write(&folder, stem, content)) {
                Ok((path, problem)) => {
                    if let Some(err) = problem {
                        self.log(Level::Bad, format!("{name}：PDF 报告没有存上，只有文本版：{err}"));
                    }
                    if first.is_err() {
                        first = Ok(path);
                    }
                }
                Err(err) => {
                    self.log(Level::Bad, format!("{name}：报告导出失败：{err}"));
                    if first.is_err() {
                        first = Err(err.to_string());
                    }
                }
            }
        }
        first
    }

    fn copy_report(&self, ended: u64, elapsed: Duration, verdict: &Verdict, notes: Vec<String>, work: &Work) -> Report {
        let lines = (0..self.files.len()).map(|index| {
            let results = &work.results[index];
            let remarks: Vec<String> = results
                .iter()
                .filter_map(|(target, outcome)| {
                    let name = self.target_name(*target);
                    let file = outcome.destination.file_name().unwrap_or_default().to_string_lossy();
                    match (&outcome.last_error, &outcome.placed) {
                        (Some(err), _) => Some(format!("{name}：{err}")),
                        (None, Placed::Renamed(_)) => Some(format!("{name}：有同名的不同文件，另存为 {file}")),
                        (None, Placed::AlreadyThere(_)) => Some(format!("{name}：已有相同内容")),
                        (None, Placed::Copied) => None,
                    }
                })
                .collect();
            let hash = results.iter().find_map(|(_, o)| o.hash.as_ref());
            let remark = remarks.join("；");
            self.line(index, &self.arrangement.destinations[index], hash.map(|h| h.blake3.clone()), remark)
        });
        let lines = lines.collect();
        let targets: Vec<String> = self.target_roots.iter().map(|t| public_name(t)).collect();
        let mut facts = vec![
            ("数据源".to_string(), public_name(&self.source_root)),
            ("目标".to_string(), targets.join("、")),
        ];
        if self.arrangement.folder != Path::new("") {
            facts.push(("文件夹".to_string(), self.arrangement.folder.display().to_string()));
        }
        facts.extend(self.common_facts(ended, elapsed));
        Report { title: "GuardianCopy 拷卡报告".to_string(), verdict: verdict.clone(), facts, notes, lines }
    }

    fn common_facts(&self, ended: u64, elapsed: Duration) -> Vec<(String, String)> {
        let count = |phase| (0..self.files.len()).filter(|i| self.file_phase(*i) == phase).count();
        let (done, failed) = (count(Phase::Done), count(Phase::Failed));
        let left = self.files.len() - done - failed;
        let secs = elapsed.as_secs();
        vec![
            ("文件".to_string(), format!("{} 个，{}", self.files.len(), bytes_text(self.total_bytes))),
            ("结果".to_string(), format!("通过 {done}，失败 {failed}，未完成 {left}")),
            ("完成时间".to_string(), history::local_time(ended)),
            ("用时".to_string(), format!("{} 分 {} 秒", secs / 60, secs % 60)),
            ("校验方式".to_string(), "从硬盘回读，比对 BLAKE3".to_string()),
        ]
    }

    fn line(&self, index: usize, path: &Path, blake3: Option<String>, remark: String) -> Line {
        let (status, tone) = match self.file_phase(index) {
            Phase::Done => ("已校验", None),
            Phase::Failed => ("失败", Some(Tone::Bad)),
            _ => ("未完成", Some(Tone::Warn)),
        };
        let blake3 = blake3.unwrap_or_default();
        Line { status, tone, path: path.display().to_string(), bytes: self.files[index].bytes, blake3, remark }
    }

    /// Reads every listed file from the disk again and compares it with its saved hash.
    fn run_recheck(&self, expected: &Expected) {
        for problem in &expected.broken {
            self.log(Level::Bad, format!("清单有问题：{problem}"));
        }
        let progress = &self.targets[0];
        let mut problems = vec![String::new(); self.files.len()];
        for (index, file) in self.files.iter().enumerate() {
            self.active.store(index, Ordering::Relaxed);
            progress.rewind(Phase::Verifying);
            let path = self.source_root.join(&file.relative);
            let count = |bytes| progress.add_verified(bytes);
            let hash = plain_file(&self.source_root, &path)
                .map_err(PipelineError::Io)
                .and_then(|_| hash_file(&path, DEFAULT_BLOCK_SIZE, &self.cancel, count));
            let problem = match hash {
                Ok(hash) if hash.blake3 == expected.hashes[index] => None,
                Ok(_) => Some("内容和拷贝时不一样".to_string()),
                Err(PipelineError::Cancelled) => {
                    progress.rewind(Phase::Cancelled);
                    break;
                }
                Err(_) if !online(&self.source_mount) => {
                    self.log(Level::Bad, format!("{} 已断开，复查停止", name_of(&self.source_root)));
                    progress.rewind(Phase::Offline);
                    break;
                }
                Err(err) if err.is_missing() => Some("文件不见了".to_string()),
                Err(err) => Some(err.to_string()),
            };
            let phase = if problem.is_none() { Phase::Done } else { Phase::Failed };
            progress.settle(phase, file.bytes);
            self.set_file_phase(index, phase);
            match problem {
                None => self.log(Level::Good, file.relative.display().to_string()),
                Some(problem) => {
                    self.log(Level::Bad, format!("{}：{problem}", file.relative.display()));
                    problems[index] = problem;
                }
            }
        }

        let elapsed = self.started.elapsed();
        let unfinished = self.files.len() - progress.succeeded() - progress.failed();
        let verdict = judge_recheck(&Recheck {
            name: name_of(&self.source_root),
            files: self.files.len(),
            damaged: progress.failed(),
            unfinished,
            unlisted: expected.unlisted,
            broken_lists: expected.broken.len(),
        });
        let ended = history::now();
        let lines = problems.into_iter().enumerate().map(|(index, problem)| {
            let hash = Some(expected.hashes[index].clone());
            self.line(index, &self.files[index].relative, hash, problem)
        });
        let mut facts = vec![("备份".to_string(), public_name(&self.source_root))];
        facts.extend(self.common_facts(ended, elapsed));
        let content = Report {
            title: "GuardianCopy 复查报告".to_string(),
            verdict: verdict.clone(),
            facts,
            notes: expected.broken.clone(),
            lines: lines.collect(),
        };
        let reachable: &[usize] = if online(&self.source_mount) { &[0] } else { &[] };
        let report = self.write_reports(reachable, &self.report_stem(ended, reachable), &content);
        self.remember(ended, &verdict, report.as_ref().ok());
        let interrupted = unfinished > 0;
        *self.finish.lock().unwrap() =
            Some(Finish { interrupted, elapsed, already_there: 0, renamed: 0, report, verdict });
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
        // When the source's disk is unknown, one of them may be that disk.
        disks.len().saturating_sub(usize::from(source.is_none()))
    }

    fn remember(&self, ended: u64, verdict: &Verdict, report: Option<&PathBuf>) {
        let Some(path) = &self.history else { return };
        let first_file =
            self.files.first().filter(|_| !self.is_recheck() && self.copies_whole_volume()).map(SourceFile::fingerprint);
        if let Some(first) = &first_file {
            let done = (0..self.files.len()).filter(|i| self.file_phase(*i) == Phase::Done);
            let done = done.map(|i| self.files[i].fingerprint()).collect();
            if let Err(err) = history::add_copied_files(path, first, done) {
                self.log(Level::Note, format!("没能记下哪些文件拷过：{err}"));
            }
        }
        let values = &self.arrangement.values;
        let record = Record {
            ended,
            source: name_of(&self.source_root),
            first_file,
            files: self.files.len(),
            bytes: self.total_bytes,
            targets: self.target_roots.clone(),
            seconds: self.started.elapsed().as_secs(),
            safety: verdict.safety,
            detail: verdict.detail.clone(),
            report: report.cloned(),
            date: values.date.clone(),
            project: values.project.clone(),
            card: values.card.clone(),
            recheck: self.is_recheck(),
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

struct SetWhenDropped(Arc<AtomicBool>);

impl Drop for SetWhenDropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Damage {
    /// Read to the end, and it is not what was copied.
    Differs,
    Unknown,
}

/// Whether a copy still has the date it was given, so nobody edited it. Some drives only keep
/// dates to two seconds.
fn untouched(copy: &fs::Metadata, original: &SourceFile) -> bool {
    let apart = |a: SystemTime, b: SystemTime| a.duration_since(b).unwrap_or_else(|err| err.duration());
    copy.modified().ok().zip(original.modified).is_some_and(|(a, b)| apart(a, b) <= Duration::from_secs(2))
}

/// Results so far, by file: `(target, outcome)`.
struct Work {
    results: Vec<Vec<(usize, FileCopyOutcome)>>,
    /// By target: its verified files, in the order in which they were finished.
    finished: Vec<Vec<usize>>,
    /// By target: how often in a row files were gone although it stayed connected.
    rounds: Vec<u32>,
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

/// For reports, which are handed on together with the drive: the volume and what is inside it, but
/// not where somebody keeps files on this Mac.
fn public_name(path: &Path) -> String {
    path.strip_prefix("/Volumes").map_or_else(|_| name_of(path), |inside| inside.display().to_string())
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
    use crate::core::source::looks_unchanged;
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
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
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
        let report = fs::read_to_string(finish.report.unwrap().with_extension("txt")).unwrap();
        assert!(report.contains(&finish.verdict.title));

        let records = history::load(&history).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!((records[0].files, records[0].safety), (1, Safety::Unsafe));
        assert_eq!(records[0].first_file, None);
    }

    #[test]
    fn an_arranged_copy_can_be_checked_again_later() {
        let (source, target) = (temp_dir("again_src"), temp_dir("again_dst"));
        for i in 1..=4 {
            fs::write(source.join(format!("{i}.NEF")), format!("photo {i}")).unwrap();
        }
        let files = scan_all(&source);
        let mut session = Session::new(source.clone(), vec![target.clone()], Arc::clone(&files), Vec::new());
        let folder = PathBuf::from("2026/婚礼");
        session.arrangement = Arrangement {
            destinations: Arc::new(files.iter().map(|f| folder.join(&f.relative)).collect()),
            folder: folder.clone(),
            mhl: true,
            ..Default::default()
        };
        session.run();
        assert!(target.join("2026/婚礼/1.NEF").exists() && target.join("2026/婚礼/ascmhl/ascmhl_chain.xml").exists());

        let check = || {
            let session = Session::recheck(target.clone(), manifest::expected(&target, || true).unwrap().unwrap());
            session.run();
            let finish = session.finish().unwrap();
            assert!(!finish.interrupted && finish.report.is_ok(), "{finish:?}");
            (session.targets[0].succeeded(), session.targets[0].failed(), finish.verdict)
        };
        let (good, bad, verdict) = check();
        assert_eq!((good, bad, verdict.safety), (4, 0, Safety::Safe));
        assert!(!verdict.detail.contains("不在清单"), "{}", verdict.detail);

        // One damaged without a change of size, one lost.
        fs::write(target.join("2026/婚礼/2.NEF"), b"photo X").unwrap();
        fs::remove_file(target.join("2026/婚礼/3.NEF")).unwrap();
        let (good, bad, verdict) = check();
        assert_eq!((good, bad, verdict.safety), (2, 2, Safety::Unsafe));
    }

    #[test]
    fn an_unplugged_target_is_owed_each_file_once() {
        let (source, a, b) = (temp_dir("owed_src"), temp_dir("owed_a"), temp_dir("owed_b"));
        fs::write(source.join("1.NEF"), b"data").unwrap();
        // An old photo, so that a copy written to during this test has a clearly different date.
        let old = SystemTime::now() - Duration::from_secs(3600);
        fs::File::options().write(true).open(source.join("1.NEF")).unwrap().set_modified(old).unwrap();
        let mut session = Session::new(source.clone(), vec![a.clone(), b.clone()], scan_all(&source), Vec::new());
        session.target_mounts[0] = Some(Mount::unplugged());
        let mut work = Work {
            results: vec![Vec::new()],
            finished: vec![Vec::new(); 2],
            rounds: vec![0; 2],
            offline: vec![false; 2],
            unflushed: false,
        };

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
        assert_eq!(session.check_targets(&mut work, false), [(0, vec![0])]);
        assert_eq!((session.targets[0].succeeded(), session.file_phase(0)), (0, Phase::Pending));

        // So is one that is still there but lost its content, even if the drive was away unnoticed.
        assert!(session.copy_files(vec![(0, vec![0])], &mut work).is_empty());
        fs::write(a.join("1.NEF"), [0; 4]).unwrap();
        assert!(session.check_targets(&mut work, true).is_empty());
        session.away[0].store(true, Ordering::Relaxed);
        assert_eq!(session.check_targets(&mut work, false), [(0, vec![0])]);

        // Without any sign of that, a missing file is still noticed at the end.
        assert!(session.copy_files(vec![(0, vec![0])], &mut work).is_empty());
        // Cancelling does not make the copies count as checked.
        session.away[0].store(true, Ordering::Relaxed);
        session.cancel();
        assert_eq!(session.check_targets(&mut work, true), [(0, vec![0])]);
        assert!(a.join("1_2.NEF").exists());
        session.cancel.store(false, Ordering::Relaxed);
        assert!(session.copy_files(vec![(0, vec![0])], &mut work).is_empty());
        fs::remove_file(a.join("1_2.NEF")).unwrap();
        assert!(session.check_targets(&mut work, false).is_empty());
        assert_eq!(session.check_targets(&mut work, true), [(0, vec![0])]);

        // A drive that keeps losing it is given up on instead of being written to forever.
        work.rounds[0] = ROUNDS;
        assert!(session.copy_files(vec![(0, vec![0])], &mut work).is_empty());
        fs::remove_file(a.join("1_2.NEF")).unwrap();
        assert!(session.check_targets(&mut work, true).is_empty());
        assert_eq!((session.targets[0].failed(), session.file_phase(0)), (1, Phase::Failed));
    }

    #[test]
    fn a_target_that_links_back_to_the_card_is_no_backup() {
        let (card, target) = (temp_dir("linked_src"), temp_dir("linked_dst"));
        fs::create_dir_all(card.join("DCIM")).unwrap();
        fs::write(card.join("DCIM/1.NEF"), b"photo").unwrap();
        std::os::unix::fs::symlink(card.join("DCIM"), target.join("DCIM")).unwrap();
        std::os::unix::fs::symlink(&card, target.join(REPORT_DIR)).unwrap();
        let session = Session::new(card.clone(), vec![target], scan_all(&card), Vec::new());
        session.run();
        let finish = session.finish().unwrap();
        assert_eq!((finish.verdict.safety, session.targets[0].failed()), (Safety::Unsafe, 1));
        assert!(finish.report.is_err());
        assert_eq!(scan_all(&card).len(), 1, "nothing is written to the card");
    }

    #[test]
    fn a_recheck_does_not_follow_links_or_skip_files_silently() {
        let target = temp_dir("recheck_links");
        fs::create_dir_all(target.join("DCIM")).unwrap();
        fs::write(target.join("good"), b"photo").unwrap();
        std::os::unix::fs::symlink(target.join("good"), target.join("DCIM/link")).unwrap();
        fs::write(target.join("DCIM/new"), b"x").unwrap();
        let entry = |path: &str| manifest::Entry {
            path: path.into(),
            bytes: 5,
            modified: None,
            blake3: blake3::hash(b"photo").to_hex().to_string(),
            xxh128: String::new(),
        };
        let check = |paths: &[&str]| {
            let files = paths.iter().map(|p| entry(p)).collect();
            let list = Manifest { created: 1, source: "c".into(), files };
            manifest::save(&target.join(REPORT_DIR).join("a.json"), &list).unwrap();
            let session = Session::recheck(target.clone(), manifest::expected(&target, || true).unwrap().unwrap());
            session.run();
            session.finish().unwrap().verdict.safety
        };
        assert_eq!(check(&["good"]), Safety::FolderOnly);
        assert_eq!(check(&["good", "DCIM/link"]), Safety::Unsafe);
    }

    #[test]
    fn reports_do_not_name_folders_of_this_mac() {
        assert_eq!(public_name(Path::new("/Users/me/Pictures/婚礼")), "婚礼");
        assert_eq!(public_name(Path::new("/Volumes/T7/2026")), "T7/2026");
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
        let file_system = std::env::var("GUARDIANCOPY_TEST_FS").unwrap_or("ExFAT".into());
        let volume = |name: &str| PathBuf::from("/Volumes").join(format!("GC{name}{}", std::process::id()));
        let image = |name: &str| work.join(format!("{name}.dmg")).display().to_string();
        let attach = |name: &str| hdiutil(&["attach", "-nobrowse", &image(name)]);
        let detach = |name: &str| hdiutil(&["detach", "-force", volume(name).to_str().unwrap()]);
        for name in ["CARD", "DISK"] {
            let label = volume(name).file_name().unwrap().to_string_lossy().into_owned();
            hdiutil(&["create", "-size", "400m", "-fs", &file_system, "-volname", &label, &image(name)]);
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
        // Both images and the folder are on one disk, and nothing else is wrong.
        assert_eq!(physical_disk(&disk), physical_disk(&work));
        let finish = session.finish().unwrap();
        assert!(!finish.interrupted);
        assert_eq!(finish.verdict.detail, "没有备份能确认在另一块盘上");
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

    /// The target goes away and comes back while the task only waits for the card.
    #[test]
    #[ignore]
    fn a_target_that_was_away_while_the_card_was_missing_is_checked() {
        let work = temp_dir("both_away");
        let volume = |name: &str| PathBuf::from("/Volumes").join(format!("GB{name}{}", std::process::id()));
        let image = |name: &str| work.join(format!("{name}.dmg")).display().to_string();
        let attach = |name: &str| hdiutil(&["attach", "-nobrowse", &image(name)]);
        let detach = |name: &str| hdiutil(&["detach", "-force", volume(name).to_str().unwrap()]);
        for name in ["CARD", "DISK"] {
            let label = volume(name).file_name().unwrap().to_string_lossy().into_owned();
            hdiutil(&["create", "-size", "300m", "-fs", "HFS+", "-volname", &label, &image(name)]);
            attach(name);
        }
        let (card, disk) = (volume("CARD"), volume("DISK"));
        for i in 0..50_u8 {
            fs::write(card.join(format!("{i:02}.NEF")), vec![i; 4_000_000]).unwrap();
        }
        let session = Session::new(card.clone(), vec![disk.clone()], scan_all(&card), Vec::new());
        let until = |done: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !done() {
                if started.elapsed() > Duration::from_secs(20) {
                    session.cancel();
                    panic!("timed out: {:?}", session.take_events());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        std::thread::scope(|scope| {
            scope.spawn(|| session.run());
            until(&|| session.targets[0].succeeded() >= 8);
            detach("CARD");
            until(&|| session.waiting().is_some());
            detach("DISK");
            attach("DISK");
            // One lost its name and one its content, which is what a pulled cable can do.
            fs::remove_file(disk.join("03.NEF")).unwrap();
            let date = fs::metadata(disk.join("04.NEF")).unwrap().modified().unwrap();
            fs::write(disk.join("04.NEF"), vec![0; 4_000_000]).unwrap();
            fs::File::options().write(true).open(disk.join("04.NEF")).unwrap().set_modified(date).unwrap();
            // This one was edited, which must not be lost.
            fs::write(disk.join("05.NEF"), vec![0; 4_000_000]).unwrap();
            let later = SystemTime::now() + Duration::from_secs(60);
            fs::File::options().write(true).open(disk.join("05.NEF")).unwrap().set_modified(later).unwrap();
            attach("CARD");
        });
        assert!(!session.finish().unwrap().interrupted);
        assert_eq!(session.targets[0].succeeded(), 50);
        for (name, content) in [("03.NEF", 3_u8), ("04.NEF", 4), ("05.NEF", 0), ("05_2.NEF", 5)] {
            assert!(fs::read(disk.join(name)).unwrap() == vec![content; 4_000_000], "{name}");
        }
        detach("CARD");
        detach("DISK");
        fs::remove_dir_all(work).unwrap();
    }
}
