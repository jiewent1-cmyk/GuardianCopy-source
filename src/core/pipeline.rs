use std::fmt::{Display, Formatter};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Arc;
use std::thread;

use crate::core::uncached;
use crate::core::progress::{Phase, TargetProgress};
use crate::core::stream_engine::{
    hash_file_buffered_while, StreamEngineError, MAX_BLOCK_SIZE, MIN_BLOCK_SIZE,
};

pub const DEFAULT_CHANNEL_DEPTH: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineCopyResult {
    pub bytes_copied: u64,
    pub blocks_read: u64,
    pub blocks_written: u64,
    pub source_hash_hex: String,
    pub written_stream_hash_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationResult {
    pub source_hash_hex: String,
    pub destination_hash_hex: String,
    pub hash_matched: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteVerifyResult {
    pub copy: PipelineCopyResult,
    pub verification: VerificationResult,
}

#[derive(Debug)]
pub enum PipelineError {
    InvalidBlockSize { provided: usize },
    InvalidChannelDepth { provided: usize },
    ChannelClosed,
    Io(std::io::Error),
    ReaderThreadPanic,
    WriterThreadPanic,
    HashMismatch,
    Cancelled,
}

impl Display for PipelineError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBlockSize { provided } => write!(
                f,
                "invalid block size {provided}, expected between {MIN_BLOCK_SIZE} and {MAX_BLOCK_SIZE}"
            ),
            Self::InvalidChannelDepth { provided } => {
                write!(f, "invalid channel depth {provided}, expected >= 1")
            }
            Self::ChannelClosed => write!(f, "pipeline channel closed unexpectedly"),
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::ReaderThreadPanic => write!(f, "reader thread panicked"),
            Self::WriterThreadPanic => write!(f, "writer thread panicked"),
            Self::HashMismatch => write!(f, "hash verification mismatch"),
            Self::Cancelled => write!(f, "operation cancelled"),
        }
    }
}

impl std::error::Error for PipelineError {}

impl From<std::io::Error> for PipelineError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

pub fn copy_file_with_pipeline_cancelable(
    source: &Path,
    destination: &Path,
    block_size: usize,
    channel_depth: usize,
    cancel_flag: Arc<AtomicBool>,
    progress: Arc<TargetProgress>,
) -> Result<PipelineCopyResult, PipelineError> {
    validate_inputs(block_size, channel_depth)?;

    progress.begin_attempt();
    let source_path = source.to_path_buf();
    let destination_path = destination.to_path_buf();
    let (tx, rx) = sync_channel::<Vec<u8>>(channel_depth);

    let reader_cancel = Arc::clone(&cancel_flag);
    let writer_cancel = Arc::clone(&cancel_flag);
    let reader = thread::spawn(move || reader_worker(source_path, block_size, tx, reader_cancel));
    let writer = thread::spawn(move || writer_worker(destination_path, block_size, rx, writer_cancel, progress));

    let reader_result = reader.join().map_err(|_| PipelineError::ReaderThreadPanic)?;
    let writer_result = writer.join().map_err(|_| PipelineError::WriterThreadPanic)?;

    // When the writer fails (disk full, drive unplugged) the reader only sees a closed
    // channel, so the writer's error is the one worth showing.
    let (reader_outcome, writer_outcome) = match (reader_result, writer_result) {
        (Err(PipelineError::ChannelClosed), Err(writer_err)) => return Err(writer_err),
        (reader, writer) => (reader?, writer?),
    };

    Ok(PipelineCopyResult {
        bytes_copied: writer_outcome.bytes_written,
        blocks_read: reader_outcome.blocks_read,
        blocks_written: writer_outcome.blocks_written,
        source_hash_hex: reader_outcome.source_hash_hex,
        written_stream_hash_hex: writer_outcome.written_stream_hash_hex,
    })
}

pub fn copy_and_verify_file_cancelable(
    source: &Path,
    destination: &Path,
    block_size: usize,
    channel_depth: usize,
    cancel_flag: Arc<AtomicBool>,
    progress: Arc<TargetProgress>,
) -> Result<WriteVerifyResult, PipelineError> {
    let copy = copy_file_with_pipeline_cancelable(
        source,
        destination,
        block_size,
        channel_depth,
        Arc::clone(&cancel_flag),
        Arc::clone(&progress),
    )?;
    if cancel_flag.load(Ordering::Relaxed) {
        return Err(PipelineError::Cancelled);
    }
    progress.set_phase(Phase::Verifying);
    let verification = verify_destination_against_source_hash(
        destination,
        &copy.source_hash_hex,
        block_size,
        &cancel_flag,
        &progress,
    )?;

    Ok(WriteVerifyResult { copy, verification })
}

pub fn verify_destination_against_source_hash(
    destination: &Path,
    source_hash_hex: &str,
    block_size: usize,
    cancel_flag: &AtomicBool,
    progress: &TargetProgress,
) -> Result<VerificationResult, PipelineError> {
    let destination_hash = hash_file_buffered_while(destination, block_size, |bytes| {
        progress.add_verified(bytes);
        !cancel_flag.load(Ordering::Relaxed)
    })
    .map_err(|err| match err {
        StreamEngineError::InvalidBlockSize { provided } => {
            PipelineError::InvalidBlockSize { provided }
        }
        StreamEngineError::Io(io_err) => PipelineError::Io(io_err),
        StreamEngineError::Stopped => PipelineError::Cancelled,
    })?
        .blake3_hex;

    Ok(VerificationResult {
        source_hash_hex: source_hash_hex.to_string(),
        destination_hash_hex: destination_hash.clone(),
        hash_matched: source_hash_hex == destination_hash,
    })
}

fn validate_inputs(block_size: usize, channel_depth: usize) -> Result<(), PipelineError> {
    if !(MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&block_size) {
        return Err(PipelineError::InvalidBlockSize {
            provided: block_size,
        });
    }

    if channel_depth == 0 {
        return Err(PipelineError::InvalidChannelDepth {
            provided: channel_depth,
        });
    }

    Ok(())
}

#[derive(Debug)]
struct ReaderOutcome {
    blocks_read: u64,
    source_hash_hex: String,
}

fn reader_worker(
    source: PathBuf,
    block_size: usize,
    tx: SyncSender<Vec<u8>>,
    cancel_flag: Arc<AtomicBool>,
) -> Result<ReaderOutcome, PipelineError> {
    let file = uncached::open(&source)?;
    let mut reader = BufReader::with_capacity(block_size, file);
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0_u8; block_size];
    let mut blocks = 0_u64;

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(PipelineError::Cancelled);
        }
        let read_bytes = reader.read(&mut buffer)?;
        if read_bytes == 0 {
            break;
        }

        let block = buffer[..read_bytes].to_vec();
        hasher.update(&block);
        tx.send(block).map_err(|_| PipelineError::ChannelClosed)?;
        blocks += 1;
    }

    Ok(ReaderOutcome {
        blocks_read: blocks,
        source_hash_hex: hasher.finalize().to_hex().to_string(),
    })
}

#[derive(Debug)]
struct WriterOutcome {
    bytes_written: u64,
    blocks_written: u64,
    written_stream_hash_hex: String,
}

fn writer_worker(
    destination: PathBuf,
    block_size: usize,
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    cancel_flag: Arc<AtomicBool>,
    progress: Arc<TargetProgress>,
) -> Result<WriterOutcome, PipelineError> {
    let file = uncached::create_new(&destination)?;
    let mut writer = BufWriter::with_capacity(block_size, file);
    let mut bytes_written = 0_u64;
    let mut blocks_written = 0_u64;
    let mut hasher = blake3::Hasher::new();

    while let Ok(block) = rx.recv() {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(PipelineError::Cancelled);
        }
        writer.write_all(&block)?;
        hasher.update(&block);
        bytes_written += block.len() as u64;
        blocks_written += 1;
        progress.add_written(block.len() as u64);
    }

    if cancel_flag.load(Ordering::Relaxed) {
        return Err(PipelineError::Cancelled);
    }

    writer.flush()?;
    uncached::flush_to_disk(writer.get_ref())?;

    Ok(WriterOutcome {
        bytes_written,
        blocks_written,
        written_stream_hash_hex: hasher.finalize().to_hex().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Write;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn pipeline_copies_data_and_hash_matches() {
        let payload = vec![7_u8; MIN_BLOCK_SIZE + (MIN_BLOCK_SIZE / 2)];
        let source = create_temp_file_with_bytes(&payload).unwrap();
        let destination = temp_file_path("guardiancopy_pipeline_dest");

        let result = copy_file_with_pipeline_cancelable(
            &source,
            &destination,
            MIN_BLOCK_SIZE,
            4,
            Arc::new(AtomicBool::new(false)),
            Arc::default(),
        )
        .unwrap();
        let copied = fs::read(&destination).unwrap();
        let expected_hash = blake3::hash(&payload).to_hex().to_string();

        assert_eq!(copied, payload);
        assert_eq!(result.bytes_copied as usize, payload.len());
        assert_eq!(result.blocks_read, 2);
        assert_eq!(result.blocks_written, 2);
        assert_eq!(result.source_hash_hex, expected_hash);
        assert_eq!(result.written_stream_hash_hex, expected_hash);
    }

    #[test]
    fn rejects_zero_channel_depth() {
        let source = create_temp_file_with_bytes(b"test").unwrap();
        let destination = temp_file_path("guardiancopy_pipeline_invalid_depth");

        let err = copy_file_with_pipeline_cancelable(
            &source,
            &destination,
            MIN_BLOCK_SIZE,
            0,
            Arc::new(AtomicBool::new(false)),
            Arc::default(),
        )
        .unwrap_err();
        assert!(matches!(err, PipelineError::InvalidChannelDepth { .. }));
    }

    #[test]
    fn copy_and_verify_reports_hash_match() {
        let payload = vec![5_u8; MIN_BLOCK_SIZE + 333];
        let source = create_temp_file_with_bytes(&payload).unwrap();
        let destination = temp_file_path("guardiancopy_verify_dest");

        let result = copy_and_verify_file_cancelable(
            &source,
            &destination,
            MIN_BLOCK_SIZE,
            2,
            Arc::new(AtomicBool::new(false)),
            Arc::default(),
        )
        .unwrap();

        assert!(result.verification.hash_matched);
        assert_eq!(
            result.copy.source_hash_hex,
            result.verification.destination_hash_hex
        );
    }

    #[test]
    fn verify_detects_mismatch_after_destination_tamper() {
        let payload = vec![9_u8; MIN_BLOCK_SIZE + 11];
        let source = create_temp_file_with_bytes(&payload).unwrap();
        let destination = temp_file_path("guardiancopy_verify_tamper_dest");

        let copy = copy_file_with_pipeline_cancelable(
            &source,
            &destination,
            MIN_BLOCK_SIZE,
            2,
            Arc::new(AtomicBool::new(false)),
            Arc::default(),
        )
        .unwrap();
        fs::write(&destination, b"tampered").unwrap();

        let verification =
            verify_destination_against_source_hash(
                &destination,
                &copy.source_hash_hex,
                MIN_BLOCK_SIZE,
                &AtomicBool::new(false),
                &TargetProgress::default(),
            )
                .unwrap();
        assert!(!verification.hash_matched);
    }

    fn create_temp_file_with_bytes(bytes: &[u8]) -> Result<PathBuf, std::io::Error> {
        let path = temp_file_path("guardiancopy_pipeline_src");
        let mut file = File::create(&path)?;
        file.write_all(bytes)?;
        Ok(path)
    }

    fn temp_file_path(prefix: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("{prefix}_{stamp}.bin"))
    }
}
