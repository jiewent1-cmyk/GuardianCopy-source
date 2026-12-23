//! Reads a file once and hands every block to all targets. Each target writes, flushes and
//! reads its own copy back.

use std::fmt::{Display, Formatter};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::thread;

use crate::core::progress::{Phase, TargetProgress};
use crate::core::stream_engine::{hash_file_buffered_while, FileHash, FileHasher, StreamEngineError};
use crate::core::uncached;

pub const DEFAULT_CHANNEL_DEPTH: usize = 4;

#[derive(Debug)]
pub enum PipelineError {
    InvalidBlockSize { provided: usize },
    /// Reading the source failed. This hits every target at once.
    Source(Arc<std::io::Error>),
    /// Something failed on the target.
    Io(std::io::Error),
    ThreadPanic,
    HashMismatch,
    Cancelled,
}

impl Display for PipelineError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBlockSize { provided } => write!(f, "数据块大小无效：{provided}"),
            Self::Source(err) => write!(f, "读取源文件失败：{err}"),
            Self::Io(err) if err.kind() == ErrorKind::StorageFull => write!(f, "目标硬盘空间不足"),
            Self::Io(err) => write!(f, "目标硬盘读写失败：{err}"),
            Self::ThreadPanic => write!(f, "拷贝线程意外退出"),
            Self::HashMismatch => write!(f, "校验不一致"),
            Self::Cancelled => write!(f, "已中断"),
        }
    }
}

impl std::error::Error for PipelineError {}

impl PipelineError {
    /// The device itself did not answer. macOS reports this a moment before the volume disappears.
    pub fn is_device_error(&self) -> bool {
        matches!(self.os_error(), Some(libc::EIO | libc::ENXIO | libc::ENODEV))
    }

    /// The file or folder is gone, which also happens while a volume is being unmounted.
    pub fn is_missing(&self) -> bool {
        matches!(self.os_error(), Some(libc::ENOENT | libc::EBADF | libc::ESTALE | libc::ENOTCONN))
    }

    fn os_error(&self) -> Option<i32> {
        match self {
            Self::Source(err) => err.raw_os_error(),
            Self::Io(err) => err.raw_os_error(),
            _ => None,
        }
    }
}

impl From<std::io::Error> for PipelineError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

/// One copy to make: a file that does not exist yet, and where to report progress.
pub struct CopyJob<'a> {
    pub destination: &'a Path,
    pub progress: &'a TargetProgress,
}

enum Message {
    Block(Arc<Vec<u8>>),
    /// The whole source was read; this is its hash. A channel that closes without it means
    /// the source could not be read to the end.
    End(Arc<FileHash>),
}

/// Copies `source` to all jobs and reads each copy back. The hashes are in the order of `jobs`.
pub fn copy_and_verify(
    source: &Path,
    source_len: u64,
    jobs: &[CopyJob],
    block_size: usize,
    channel_depth: usize,
    cancel: &AtomicBool,
) -> Vec<Result<FileHash, PipelineError>> {
    thread::scope(|scope| {
        let mut channels = Vec::with_capacity(jobs.len());
        let mut writers = Vec::with_capacity(jobs.len());
        for job in jobs {
            let (sender, receiver) = sync_channel(channel_depth.max(1));
            channels.push(Some(sender));
            writers.push(scope.spawn(move || write_and_verify(job, receiver, block_size, cancel)));
        }
        let read = read_source(source, source_len, channels, block_size, cancel);
        writers
            .into_iter()
            .map(|writer| match (writer.join(), &read) {
                (Err(_), _) => Err(PipelineError::ThreadPanic),
                (Ok(Ok(Some(hash))), _) => Ok(hash),
                (Ok(Err(err)), _) => Err(err),
                (Ok(Ok(None)), Err(PipelineError::Source(err))) => Err(PipelineError::Source(Arc::clone(err))),
                (Ok(Ok(None)), _) => Err(PipelineError::Cancelled),
            })
            .collect()
    })
}

/// Takes the channels by value, so that they close when it returns.
fn read_source(
    source: &Path,
    source_len: u64,
    mut channels: Vec<Option<SyncSender<Message>>>,
    block_size: usize,
    cancel: &AtomicBool,
) -> Result<(), PipelineError> {
    let source_error = |err: std::io::Error| PipelineError::Source(Arc::new(err));
    // A target that failed has hung up; the others go on.
    let mut send_all = |message: &dyn Fn() -> Message| {
        for channel in &mut channels {
            if channel.as_ref().is_some_and(|c| c.send(message()).is_err()) {
                *channel = None;
            }
        }
        channels.iter().any(Option::is_some)
    };

    let mut file = uncached::open(source).map_err(source_error)?;
    let mut hasher = FileHasher::default();
    let mut total = 0_u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(PipelineError::Cancelled);
        }
        let mut block = vec![0_u8; block_size];
        let length = match file.read(&mut block) {
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            other => other.map_err(source_error)?,
        };
        if length == 0 {
            break;
        }
        block.truncate(length);
        hasher.update(&block);
        total += length as u64;
        let block = Arc::new(block);
        if !send_all(&|| Message::Block(Arc::clone(&block))) {
            return Ok(());
        }
    }
    if total != source_len {
        let message = format!("应有 {source_len} 字节，只读到 {total} 字节");
        return Err(source_error(std::io::Error::other(message)));
    }
    let hash = Arc::new(hasher.finish());
    send_all(&|| Message::End(Arc::clone(&hash)));
    Ok(())
}

/// `Ok(None)` when the source ended early.
fn write_and_verify(
    job: &CopyJob,
    receiver: Receiver<Message>,
    block_size: usize,
    cancel: &AtomicBool,
) -> Result<Option<FileHash>, PipelineError> {
    job.progress.begin_attempt();
    let mut file: File = uncached::create_new(job.destination)?;
    let source_hash = loop {
        match receiver.recv() {
            Ok(Message::Block(block)) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(PipelineError::Cancelled);
                }
                file.write_all(&block)?;
                job.progress.add_written(block.len() as u64);
            }
            Ok(Message::End(hash)) => break hash,
            Err(_) => return Ok(None),
        }
    };
    uncached::flush_to_disk(&file)?;
    drop(file);

    job.progress.set_phase(Phase::Verifying);
    let copy_hash = hash_file(job.destination, block_size, cancel, |bytes| job.progress.add_verified(bytes))?;
    if *source_hash != copy_hash {
        return Err(PipelineError::HashMismatch);
    }
    Ok(Some(copy_hash))
}

pub fn hash_file(
    path: &Path,
    block_size: usize,
    cancel: &AtomicBool,
    on_bytes: impl Fn(u64),
) -> Result<FileHash, PipelineError> {
    hash_file_buffered_while(path, block_size, |bytes| {
        on_bytes(bytes);
        !cancel.load(Ordering::Relaxed)
    })
    .map(|result| result.hash)
    .map_err(|err| match err {
        StreamEngineError::InvalidBlockSize { provided } => PipelineError::InvalidBlockSize { provided },
        StreamEngineError::Io(err) => PipelineError::Io(err),
        StreamEngineError::Stopped => PipelineError::Cancelled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::stream_engine::MIN_BLOCK_SIZE;
    use std::fs;
    use std::path::PathBuf;

    fn setup(name: &str, payload: &[u8]) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("guardiancopy_pipe_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("source"), payload).unwrap();
        (dir.join("source"), dir)
    }

    fn copy(source: &Path, length: u64, destinations: &[PathBuf], cancel: bool) -> Vec<Result<FileHash, PipelineError>> {
        let progress = TargetProgress::default();
        let jobs: Vec<CopyJob> =
            destinations.iter().map(|d| CopyJob { destination: d, progress: &progress }).collect();
        copy_and_verify(source, length, &jobs, MIN_BLOCK_SIZE, 2, &AtomicBool::new(cancel))
    }

    #[test]
    fn a_broken_target_does_not_stop_the_others() {
        // More blocks than the channels hold, so a hung-up target would block the reader.
        let payload: Vec<u8> = (0..MIN_BLOCK_SIZE * 6 + 333).map(|i| (i % 251) as u8).collect();
        let (source, dir) = setup("fanout", &payload);
        let destinations = [dir.join("a"), dir.join("missing/b"), dir.join("c")];
        let results = copy(&source, payload.len() as u64, &destinations, false);
        assert!(results[0].is_ok() && results[2].is_ok());
        assert!(matches!(results[1], Err(PipelineError::Io(_))));
        assert_eq!(fs::read(&destinations[0]).unwrap(), payload);
        assert_eq!(fs::read(&destinations[2]).unwrap(), payload);
    }

    #[test]
    fn a_source_that_ends_early_is_an_error() {
        let (source, dir) = setup("short", b"half");
        let results = copy(&source, 8, &[dir.join("a"), dir.join("b")], false);
        assert!(results.iter().all(|r| matches!(r, Err(PipelineError::Source(_)))));
    }

    #[test]
    fn empty_files_are_copied_and_cancel_is_reported() {
        let (source, dir) = setup("empty", b"");
        assert!(copy(&source, 0, &[dir.join("a")], false)[0].is_ok());
        assert_eq!(fs::read(dir.join("a")).unwrap(), b"");
        assert!(matches!(copy(&source, 0, &[dir.join("b")], true)[0], Err(PipelineError::Cancelled)));
    }
}
