//! Retries a file, and tells an unplugged volume from a file that cannot be copied.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::core::pipeline::{PipelineError, DEFAULT_CHANNEL_DEPTH};
use crate::core::placement::{place_file, Placed, Wanted};
use crate::core::progress::{Phase, TargetProgress};
use crate::core::stream_engine::{FileHash, DEFAULT_BLOCK_SIZE};
use crate::core::volumes::Mount;

pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;
/// How long macOS may take to unmount a drive after its first failed request.
const UNMOUNT_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileCopyStatus {
    Succeeded,
    FailedAndSkipped,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCopyOutcome {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub placed: Placed,
    pub status: FileCopyStatus,
    pub attempts: u32,
    pub last_error: Option<String>,
    /// Set when the copy is there and matches.
    pub hash: Option<FileHash>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryConfig {
    pub max_attempts: u32,
    pub block_size: usize,
    pub channel_depth: usize,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            block_size: DEFAULT_BLOCK_SIZE,
            channel_depth: DEFAULT_CHANNEL_DEPTH,
        }
    }
}

#[derive(Clone)]
pub struct Target<'a> {
    pub root: &'a Path,
    pub destination: PathBuf,
    pub progress: &'a TargetProgress,
    pub mount: Option<&'a Mount>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Attempt {
    Settled(FileCopyOutcome),
    /// The volume is gone. The file is not finished and has to be copied again later.
    TargetLost,
    SourceLost,
}

/// Copies one file to all `targets`. A retry reads the source once for all targets that need it.
pub fn copy_with_retry(
    source: &Path,
    source_mount: Option<&Mount>,
    bytes: u64,
    targets: &[Target],
    config: &RetryConfig,
    cancel: &AtomicBool,
) -> Vec<Attempt> {
    let mut results: Vec<Option<Attempt>> = targets.iter().map(|_| None).collect();
    let max_attempts = config.max_attempts.max(1);
    let settle = |target: &Target, attempts, result: Result<(Placed, FileHash), PipelineError>| {
        let (status, phase) = match &result {
            Ok(_) => (FileCopyStatus::Succeeded, Phase::Done),
            Err(PipelineError::Cancelled) => (FileCopyStatus::Cancelled, Phase::Cancelled),
            Err(_) => (FileCopyStatus::FailedAndSkipped, Phase::Failed),
        };
        target.progress.settle(phase, bytes);
        let last_error = result.as_ref().err().map(ToString::to_string);
        let (placed, hash) = result.map_or((Placed::Copied, None), |(placed, hash)| (placed, Some(hash)));
        let destination = match &placed {
            Placed::Copied => target.destination.clone(),
            Placed::Renamed(path) | Placed::AlreadyThere(path) => path.clone(),
        };
        Attempt::Settled(FileCopyOutcome {
            source: source.to_path_buf(),
            destination,
            placed,
            status,
            attempts,
            last_error,
            hash,
        })
    };

    for attempt in 1..=max_attempts {
        let open: Vec<usize> = (0..targets.len()).filter(|i| results[*i].is_none()).collect();
        if open.is_empty() {
            break;
        }
        if cancel.load(Ordering::Relaxed) {
            for i in open {
                results[i] = Some(settle(&targets[i], attempt - 1, Err(PipelineError::Cancelled)));
            }
            break;
        }
        let wanted: Vec<Wanted> = open
            .iter()
            .map(|i| Wanted { root: targets[*i].root, path: &targets[*i].destination, progress: targets[*i].progress })
            .collect();
        let placed = place_file(source, &wanted, config.block_size, config.channel_depth, cancel);
        for (i, result) in open.into_iter().zip(placed) {
            let target = &targets[i];
            results[i] = match result {
                Err(err @ (PipelineError::Io(_) | PipelineError::Source(_))) => {
                    let wait = err.is_device_error() || (attempt == max_attempts && err.is_missing());
                    if went_offline(target.mount, wait && matches!(err, PipelineError::Io(_))) {
                        target.progress.rewind(Phase::Offline);
                        Some(Attempt::TargetLost)
                    } else if went_offline(source_mount, wait && matches!(err, PipelineError::Source(_))) {
                        target.progress.rewind(Phase::Pending);
                        Some(Attempt::SourceLost)
                    } else {
                        let full = matches!(&err, PipelineError::Io(e) if e.kind() == ErrorKind::StorageFull);
                        (full || attempt == max_attempts).then(|| settle(target, attempt, Err(err)))
                    }
                }
                Err(err) if attempt < max_attempts && !matches!(err, PipelineError::Cancelled) => None,
                other => Some(settle(target, attempt, other)),
            };
        }
    }
    results.into_iter().map(|r| r.expect("the last attempt settles every target")).collect()
}

/// `wait` gives macOS a moment to notice that the drive is gone.
fn went_offline(mount: Option<&Mount>, wait: bool) -> bool {
    let Some(mount) = mount else { return false };
    let started = Instant::now();
    loop {
        if !mount.is_online() {
            return true;
        }
        if !wait || started.elapsed() > UNMOUNT_DELAY {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_failing_target_is_retried_and_the_others_succeed() {
        let dir = std::env::temp_dir().join(format!("guardiancopy_retry_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (source, blocker) = (dir.join("source"), dir.join("blocker"));
        let payload = vec![6_u8; DEFAULT_BLOCK_SIZE + 17];
        fs::write(&source, &payload).unwrap();
        // A file where a folder is needed.
        fs::write(&blocker, b"x").unwrap();

        let progress = [TargetProgress::default(), TargetProgress::default(), TargetProgress::default()];
        let mount = Mount::of(&dir);
        let run = |source: &Path| {
            let targets: Vec<Target> = [dir.join("a/1"), blocker.join("1"), dir.join("c/1")]
                .into_iter()
                .zip(&progress)
                .map(|(destination, progress)| Target { root: &dir, destination, progress, mount: mount.as_ref() })
                .collect();
            copy_with_retry(source, mount.as_ref(), payload.len() as u64, &targets, &RetryConfig::default(), &AtomicBool::new(false))
                .into_iter()
                .map(|attempt| match attempt {
                    Attempt::Settled(outcome) => (outcome.status, outcome.attempts),
                    lost => panic!("{lost:?}"),
                })
                .collect::<Vec<_>>()
        };
        let (ok, failed) = ((FileCopyStatus::Succeeded, 1), (FileCopyStatus::FailedAndSkipped, 3));
        assert_eq!(run(&source), [ok.clone(), failed.clone(), ok]);
        assert_eq!(fs::read(dir.join("a/1")).unwrap(), payload);
        assert_eq!(fs::read(dir.join("c/1")).unwrap(), payload);
        assert_eq!(run(&dir.join("missing")), [failed.clone(), failed.clone(), failed]);
    }
}
