use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use crate::core::placement::{place_file, Placed};
use crate::core::pipeline::{PipelineError, DEFAULT_CHANNEL_DEPTH};
use crate::core::progress::{Phase, TargetProgress};
use crate::core::stream_engine::DEFAULT_BLOCK_SIZE;

pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCopyJob {
    pub source: PathBuf,
    pub destination: PathBuf,
    /// Size found by the scan, used to account for the file in the progress totals.
    pub bytes: u64,
}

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
    pub verification_passed: bool,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchCopyOutcome {
    pub files: Vec<FileCopyOutcome>,
    pub total_files: usize,
    pub succeeded_files: usize,
    pub skipped_files: usize,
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

#[cfg(test)]
pub fn execute_jobs_with_retry(jobs: &[FileCopyJob], config: &RetryConfig) -> BatchCopyOutcome {
    let mut files = Vec::with_capacity(jobs.len());
    for job in jobs {
        files.push(execute_single_job_with_retry(job, config, None, Arc::default()));
    }

    summarize_outcomes(files)
}

pub fn execute_multi_target_copy_with_retry_cancelable(
    source: &std::path::Path,
    source_bytes: u64,
    destinations: &[PathBuf],
    config: &RetryConfig,
    cancel_flag: Option<Arc<AtomicBool>>,
    progress: &[Arc<TargetProgress>],
) -> BatchCopyOutcome {
    let mut handles = Vec::with_capacity(destinations.len());
    for (index, destination) in destinations.iter().enumerate() {
        let job = FileCopyJob {
            source: source.to_path_buf(),
            destination: destination.clone(),
            bytes: source_bytes,
        };
        let cfg = config.clone();
        let flag = cancel_flag.clone();
        let live = progress.get(index).cloned().unwrap_or_default();

        handles.push(thread::spawn(move || execute_single_job_with_retry(&job, &cfg, flag, live)));
    }

    let mut files = Vec::with_capacity(destinations.len());
    for (handle, destination) in handles.into_iter().zip(destinations) {
        match handle.join() {
            Ok(outcome) => files.push(outcome),
            Err(_) => files.push(FileCopyOutcome {
                source: source.to_path_buf(),
                destination: destination.clone(),
                placed: Placed::Copied,
                status: FileCopyStatus::FailedAndSkipped,
                attempts: 1,
                verification_passed: false,
                last_error: Some("worker thread panicked".to_string()),
            }),
        }
    }

    summarize_outcomes(files)
}

fn execute_single_job_with_retry(
    job: &FileCopyJob,
    config: &RetryConfig,
    cancel_flag: Option<Arc<AtomicBool>>,
    progress: Arc<TargetProgress>,
) -> FileCopyOutcome {
    let max_attempts = config.max_attempts.max(1);
    let mut attempts = 0_u32;
    let mut last_error = None;
    let mut succeeded = false;
    let mut cancelled = false;
    let mut placed = Placed::Copied;

    while attempts < max_attempts {
        if let Some(flag) = &cancel_flag {
            if flag.load(Ordering::Relaxed) {
                cancelled = true;
                last_error = Some("operation cancelled".to_string());
                break;
            }
        }

        attempts += 1;

        let flag = cancel_flag
            .as_ref()
            .map(Arc::clone)
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let result = place_file(
            &job.source,
            &job.destination,
            config.block_size,
            config.channel_depth,
            &flag,
            &progress,
        );

        match result {
            Ok(result) => {
                succeeded = true;
                // An error of an earlier attempt no longer matters.
                last_error = None;
                placed = result;
                break;
            }
            Err(PipelineError::Cancelled) => {
                cancelled = true;
                last_error = Some("operation cancelled".to_string());
                break;
            }
            Err(err) => {
                last_error = Some(err.to_string());
            }
        }
    }

    let status = if succeeded {
        FileCopyStatus::Succeeded
    } else if cancelled {
        FileCopyStatus::Cancelled
    } else {
        FileCopyStatus::FailedAndSkipped
    };

    progress.settle(
        match status {
            FileCopyStatus::Succeeded => Phase::Done,
            FileCopyStatus::FailedAndSkipped => Phase::Failed,
            FileCopyStatus::Cancelled => Phase::Cancelled,
        },
        job.bytes,
    );

    FileCopyOutcome {
        source: job.source.clone(),
        destination: match &placed {
            Placed::Copied => job.destination.clone(),
            Placed::Renamed(path) | Placed::AlreadyThere(path) => path.clone(),
        },
        placed,
        status,
        attempts,
        verification_passed: succeeded,
        last_error,
    }
}

fn summarize_outcomes(files: Vec<FileCopyOutcome>) -> BatchCopyOutcome {
    let succeeded_files = files
        .iter()
        .filter(|file| file.status == FileCopyStatus::Succeeded)
        .count();
    let total_files = files.len();
    let skipped_files = total_files.saturating_sub(succeeded_files);

    BatchCopyOutcome {
        files,
        total_files,
        succeeded_files,
        skipped_files,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn retries_failed_job_and_then_skips_without_interrupting_batch() {
        let valid_payload = vec![2_u8; DEFAULT_BLOCK_SIZE + 32];
        let valid_source = create_temp_file_with_bytes("resilient_ok_src", &valid_payload).unwrap();
        let valid_destination = temp_file_path("resilient_ok_dest");

        let missing_source = temp_file_path("resilient_missing_src");
        let missing_destination = temp_file_path("resilient_missing_dest");

        let jobs = vec![
            FileCopyJob {
                source: valid_source.clone(),
                destination: valid_destination.clone(),
                bytes: valid_payload.len() as u64,
            },
            FileCopyJob {
                source: missing_source.clone(),
                destination: missing_destination.clone(),
                bytes: 0,
            },
        ];
        let config = RetryConfig {
            max_attempts: 3,
            block_size: DEFAULT_BLOCK_SIZE,
            channel_depth: 2,
        };

        let batch = execute_jobs_with_retry(&jobs, &config);

        assert_eq!(batch.total_files, 2);
        assert_eq!(batch.succeeded_files, 1);
        assert_eq!(batch.skipped_files, 1);
        assert_eq!(batch.files[0].status, FileCopyStatus::Succeeded);
        assert_eq!(batch.files[1].status, FileCopyStatus::FailedAndSkipped);
        assert_eq!(batch.files[1].attempts, 3);

        let copied = fs::read(valid_destination).unwrap();
        assert_eq!(copied, valid_payload);
    }

    #[test]
    fn max_attempts_of_zero_is_treated_as_one() {
        let missing_source = temp_file_path("resilient_missing_zero_attempt");
        let destination = temp_file_path("resilient_missing_zero_attempt_dest");
        let jobs = vec![FileCopyJob {
            source: missing_source,
            destination,
            bytes: 0,
        }];

        let config = RetryConfig {
            max_attempts: 0,
            ..RetryConfig::default()
        };
        let batch = execute_jobs_with_retry(&jobs, &config);

        assert_eq!(batch.total_files, 1);
        assert_eq!(batch.succeeded_files, 0);
        assert_eq!(batch.skipped_files, 1);
        assert_eq!(batch.files[0].attempts, 1);
        assert_eq!(batch.files[0].status, FileCopyStatus::FailedAndSkipped);
    }

    #[test]
    fn multi_target_runs_independently_and_keeps_successful_targets() {
        let payload = vec![6_u8; DEFAULT_BLOCK_SIZE + 17];
        let source = create_temp_file_with_bytes("multi_target_src", &payload).unwrap();

        let ok_destination_1 = temp_file_path("multi_target_ok_dest_1");
        let ok_destination_2 = temp_file_path("multi_target_ok_dest_2");
        let bad_destination = std::env::temp_dir()
            .join(format!("missing_parent_{}", unique_stamp()))
            .join("bad.bin");

        let destinations = vec![
            ok_destination_1.clone(),
            bad_destination.clone(),
            ok_destination_2.clone(),
        ];
        let config = RetryConfig {
            max_attempts: 2,
            block_size: DEFAULT_BLOCK_SIZE,
            channel_depth: 2,
        };

        let batch =
            execute_multi_target_copy_with_retry_cancelable(&source, payload.len() as u64, &destinations, &config, None, &[]);

        assert_eq!(batch.total_files, 3);
        assert_eq!(batch.succeeded_files, 2);
        assert_eq!(batch.skipped_files, 1);

        let copied_1 = fs::read(ok_destination_1).unwrap();
        let copied_2 = fs::read(ok_destination_2).unwrap();
        assert_eq!(copied_1, payload);
        assert_eq!(copied_2, payload);

        let failed = batch
            .files
            .iter()
            .find(|o| o.destination == bad_destination)
            .expect("missing failed target outcome");
        assert_eq!(failed.status, FileCopyStatus::FailedAndSkipped);
        assert_eq!(failed.attempts, 2);
    }

    fn create_temp_file_with_bytes(prefix: &str, bytes: &[u8]) -> Result<PathBuf, std::io::Error> {
        let path = temp_file_path(prefix);
        let mut file = std::fs::File::create(&path)?;
        file.write_all(bytes)?;
        Ok(path)
    }

    fn temp_file_path(prefix: &str) -> PathBuf {
        let stamp = unique_stamp();
        std::env::temp_dir().join(format!("{prefix}_{stamp}.bin"))
    }

    fn unique_stamp() -> u128 {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        stamp
    }
}
