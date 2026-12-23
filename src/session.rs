//! Runs one copy task on worker threads. The UI only polls the shared state here.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::core::placement::Placed;
use crate::core::progress::{Phase, TargetProgress};
use crate::core::report::{write_audit_report, AuditReportInput};
use crate::core::resilient::{
    execute_multi_target_copy_with_retry_cancelable, FileCopyOutcome, FileCopyStatus, RetryConfig,
};

/// Folders the system keeps on every volume. They are not user data and macOS denies access to them.
const SYSTEM_DIRS: [&str; 5] = [
    ".Trashes",
    ".Spotlight-V100",
    ".fseventsd",
    ".TemporaryItems",
    ".DocumentRevisions-V100",
];
const REPORT_DIR: &str = ".guardiancopy-reports";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    pub relative: PathBuf,
    pub bytes: u64,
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
}

pub struct Session {
    pub source_root: PathBuf,
    pub target_roots: Vec<PathBuf>,
    pub files: Arc<Vec<SourceFile>>,
    pub total_bytes: u64,
    pub targets: Vec<Arc<TargetProgress>>,
    pub started: Instant,
    file_phases: Vec<AtomicU8>,
    active: AtomicUsize,
    cancel: Arc<AtomicBool>,
    events: Mutex<Vec<Event>>,
    finish: Mutex<Option<Finish>>,
}

impl Session {
    pub fn new(source_root: PathBuf, target_roots: Vec<PathBuf>, files: Arc<Vec<SourceFile>>) -> Self {
        Self {
            total_bytes: files.iter().map(|f| f.bytes).sum(),
            targets: target_roots.iter().map(|_| Arc::default()).collect(),
            file_phases: files.iter().map(|_| AtomicU8::new(0)).collect(),
            source_root,
            target_roots,
            files,
            started: Instant::now(),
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

    pub fn run(&self) {
        let config = RetryConfig::default();
        let mut outcomes: Vec<FileCopyOutcome> = Vec::new();
        let mut bytes_processed = 0_u64;

        for (index, file) in self.files.iter().enumerate() {
            if self.cancel.load(Ordering::Relaxed) {
                break;
            }
            self.active.store(index, Ordering::Relaxed);
            let source = self.source_root.join(&file.relative);
            let mut batch = Vec::with_capacity(self.targets.len());
            let mut destinations = Vec::new();
            let mut live = Vec::new();

            for (root, progress) in self.target_roots.iter().zip(&self.targets) {
                let destination = root.join(&file.relative);
                let parent = destination.parent().unwrap_or(root);
                match fs::create_dir_all(parent) {
                    Ok(()) => {
                        destinations.push(destination);
                        live.push(Arc::clone(progress));
                    }
                    Err(err) => {
                        progress.settle(Phase::Failed, file.bytes);
                        batch.push(FileCopyOutcome {
                            source: source.clone(),
                            destination: destination.clone(),
                            placed: Placed::Copied,
                            status: FileCopyStatus::FailedAndSkipped,
                            attempts: 1,
                            verification_passed: false,
                            last_error: Some(format!("创建目标目录失败（{err}）: {}", parent.display())),
                        });
                    }
                }
            }
            batch.extend(
                execute_multi_target_copy_with_retry_cancelable(
                    &source,
                    file.bytes,
                    &destinations,
                    &config,
                    Some(Arc::clone(&self.cancel)),
                    &live,
                )
                .files,
            );

            let any = |status| batch.iter().any(|o| o.status == status);
            let phase = if any(FileCopyStatus::FailedAndSkipped) {
                Phase::Failed
            } else if any(FileCopyStatus::Cancelled) {
                Phase::Cancelled
            } else {
                Phase::Done
            };
            self.file_phases[index].store(phase as u8, Ordering::Relaxed);
            self.log_outcomes(file, phase, &batch);
            if phase != Phase::Cancelled {
                bytes_processed += file.bytes;
            }
            outcomes.extend(batch);
        }

        let elapsed = self.started.elapsed();
        let count = |status| outcomes.iter().filter(|o| o.status == status).count();
        let already_there = outcomes.iter().filter(|o| matches!(o.placed, Placed::AlreadyThere(_))).count();
        let renamed = outcomes.iter().filter(|o| matches!(o.placed, Placed::Renamed(_))).count();
        self.flush_directories(&outcomes);
        let input = AuditReportInput {
                source_root: self.source_root.clone(),
                target_roots: self.target_roots.clone(),
                total_source_files: self.files.len(),
                total_target_jobs: outcomes.len(),
                succeeded_jobs: count(FileCopyStatus::Succeeded),
                failed_jobs: outcomes.len() - count(FileCopyStatus::Succeeded),
                bytes_processed,
                elapsed,
                outcomes,
        };
        // Every target gets the report. The source card is never written to.
        let mut report = Err("没有可用的目标".to_string());
        for root in &self.target_roots {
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
        let settled = |i| matches!(self.file_phase(i), Phase::Done | Phase::Failed);
        *self.finish.lock().unwrap() = Some(Finish {
            // Cancelling after the last file has nothing left to interrupt.
            interrupted: !(0..self.files.len()).all(settled),
            elapsed,
            already_there,
            renamed,
            report,
        });
    }

    /// The files are on the disk already; this does the same for their final names.
    fn flush_directories(&self, outcomes: &[FileCopyOutcome]) {
        let directories: std::collections::BTreeSet<&Path> = outcomes
            .iter()
            .filter(|o| o.status == FileCopyStatus::Succeeded)
            .filter_map(|o| o.destination.parent())
            .collect();
        for directory in directories {
            let result = fs::File::open(directory).and_then(|d| crate::core::uncached::flush_to_disk(&d));
            if let Err(err) = result {
                self.log(Level::Bad, format!("{}：目录没能确认写入硬盘：{err}", directory.display()));
            }
        }
    }

    fn log_outcomes(&self, file: &SourceFile, phase: Phase, batch: &[FileCopyOutcome]) {
        let name = file.relative.display();
        if phase == Phase::Done {
            let retries: u32 = batch.iter().map(|o| o.attempts - 1).sum();
            let suffix = if retries > 0 { format!("（重试 {retries} 次）") } else { String::new() };
            self.log(Level::Good, format!("{name}{suffix}"));
        }
        for outcome in batch {
            let file_name = outcome.destination.file_name().unwrap_or_default().to_string_lossy();
            match &outcome.placed {
                Placed::Copied => {}
                Placed::Renamed(_) => self.log(Level::Note, format!("目标有同名的不同文件，已另存为 {file_name}")),
                Placed::AlreadyThere(_) => self.log(Level::Note, format!("{file_name}：目标已有相同内容，未重复写入")),
            }
        }
        for outcome in batch.iter().filter(|o| o.status == FileCopyStatus::FailedAndSkipped) {
            let error = outcome.last_error.as_deref().unwrap_or("未知错误");
            self.log(Level::Bad, format!("{}：{error}", file.relative.file_name().unwrap_or_default().to_string_lossy()));
        }
        if phase == Phase::Cancelled {
            self.log(Level::Bad, format!("{name}：已中断，未完成的目标里不留残缺文件"));
        }
    }
}

/// Lists every file under `root`. `keep_going` gets the running file count and size;
/// returning `false` abandons the scan.
pub fn scan(
    root: &Path,
    mut keep_going: impl FnMut(usize, u64) -> bool,
) -> std::io::Result<Option<Vec<SourceFile>>> {
    let mut files = Vec::new();
    let mut bytes = 0_u64;
    let mut stack = vec![root.to_path_buf()];

    while let Some(current) = stack.pop() {
        if !keep_going(files.len(), bytes) {
            return Ok(None);
        }
        for entry in fs::read_dir(&current)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_dir() {
                let name = entry.file_name();
                let system = SYSTEM_DIRS.iter().any(|d| name == *d);
                if !(current == root && (system || name == REPORT_DIR)) {
                    stack.push(path);
                }
            } else if file_type.is_file() {
                let size = entry.metadata()?.len();
                bytes += size;
                let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
                files.push(SourceFile { relative, bytes: size });
            }
        }
    }

    files.sort_by(|a, b| a.relative.cmp(&b.relative));
    Ok(Some(files))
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

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("guardiancopy_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn scan_all(root: &Path) -> Arc<Vec<SourceFile>> {
        Arc::new(scan(root, |_, _| true).unwrap().unwrap())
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

        let session = Session::new(source.clone(), vec![a.clone(), b.clone()], scan_all(&source));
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

        let again = Session::new(source.clone(), vec![a, b], scan_all(&source));
        again.run();
        assert_eq!(again.finish().unwrap().already_there, 4);
    }

    #[test]
    fn cancel_stops_a_single_target_task() {
        let source = temp_dir("cancel_src");
        let target = temp_dir("cancel_dst");
        fs::write(source.join("1.NEF"), b"data").unwrap();
        let session = Session::new(source.clone(), vec![target.clone()], scan_all(&source));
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
}
