use std::fmt::{Display, Formatter};
use std::io::{BufReader, Read};
use std::path::Path;

pub const DEFAULT_BLOCK_SIZE: usize = 8 * 1024 * 1024;
pub const MIN_BLOCK_SIZE: usize = 1024 * 1024;
pub const MAX_BLOCK_SIZE: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashResult {
    pub bytes_read: u64,
    pub hash: FileHash,
}

/// BLAKE3 decides whether a copy is good. ASC MHL does not know it, so XXH128 comes along for that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHash {
    /// How much was hashed, which is the size of the file.
    pub bytes: u64,
    pub blake3: String,
    pub xxh128: String,
}

#[derive(Default)]
pub struct FileHasher {
    bytes: u64,
    blake3: blake3::Hasher,
    xxh128: xxhash_rust::xxh3::Xxh3Default,
}

impl FileHasher {
    pub fn update(&mut self, bytes: &[u8]) {
        self.bytes += bytes.len() as u64;
        self.blake3.update(bytes);
        self.xxh128.update(bytes);
    }

    pub fn finish(&self) -> FileHash {
        FileHash {
            bytes: self.bytes,
            blake3: self.blake3.finalize().to_hex().to_string(),
            xxh128: format!("{:032x}", self.xxh128.digest128()),
        }
    }
}

#[derive(Debug)]
pub enum StreamEngineError {
    InvalidBlockSize { provided: usize },
    Io(std::io::Error),
    Stopped,
}

impl Display for StreamEngineError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBlockSize { provided } => {
                write!(
                    f,
                    "invalid block size {provided}, expected between {MIN_BLOCK_SIZE} and {MAX_BLOCK_SIZE}"
                )
            }
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Stopped => write!(f, "hashing stopped"),
        }
    }
}

impl std::error::Error for StreamEngineError {}

impl From<std::io::Error> for StreamEngineError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

#[cfg(test)]
pub fn hash_file_buffered(path: &Path, block_size: usize) -> Result<HashResult, StreamEngineError> {
    hash_file_buffered_while(path, block_size, |_bytes| true)
}

/// Hashes a file, calling `on_block` with the size of each block read.
/// Returning `false` stops the hash.
pub fn hash_file_buffered_while<F>(
    path: &Path,
    block_size: usize,
    mut on_block: F,
) -> Result<HashResult, StreamEngineError>
where
    F: FnMut(u64) -> bool,
{
    validate_block_size(block_size)?;

    let file = crate::core::uncached::open(path)?;
    let mut reader = BufReader::with_capacity(block_size, file);
    let mut hasher = FileHasher::default();
    let mut total_bytes = 0_u64;
    let mut buffer = vec![0_u8; block_size];

    loop {
        let bytes_in_block = reader.read(&mut buffer)?;
        if bytes_in_block == 0 {
            break;
        }

        hasher.update(&buffer[..bytes_in_block]);
        total_bytes += bytes_in_block as u64;
        if !on_block(bytes_in_block as u64) {
            return Err(StreamEngineError::Stopped);
        }
    }

    Ok(HashResult {
        bytes_read: total_bytes,
        hash: hasher.finish(),
    })
}

fn validate_block_size(block_size: usize) -> Result<(), StreamEngineError> {
    if (MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&block_size) {
        Ok(())
    } else {
        Err(StreamEngineError::InvalidBlockSize {
            provided: block_size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn hashes_file_with_expected_blake3() {
        let file_path = create_temp_file_with_bytes(b"guardian-copy-stream-hash").unwrap();
        let result = hash_file_buffered(&file_path, DEFAULT_BLOCK_SIZE).unwrap();

        let expected = blake3::hash(b"guardian-copy-stream-hash").to_hex().to_string();
        assert_eq!(result.bytes_read, 25);
        assert_eq!(result.hash.blake3, expected);
        let expected = xxhash_rust::xxh3::xxh3_128(b"guardian-copy-stream-hash");
        assert_eq!(result.hash.xxh128, format!("{expected:032x}"));
    }

    #[test]
    fn rejects_invalid_block_size() {
        let file_path = create_temp_file_with_bytes(b"test").unwrap();
        let error = hash_file_buffered(&file_path, 128).unwrap_err();

        assert!(matches!(
            error,
            StreamEngineError::InvalidBlockSize { .. }
        ));
    }

    #[test]
    fn reports_progress_for_each_block_read() {
        let payload = vec![1_u8; MIN_BLOCK_SIZE + (MIN_BLOCK_SIZE / 2)];
        let file_path = create_temp_file_with_bytes(&payload).unwrap();

        let mut progress_events = Vec::new();
        let result = hash_file_buffered_while(&file_path, MIN_BLOCK_SIZE, |bytes| {
            progress_events.push(bytes);
            true
        })
        .unwrap();

        assert_eq!(result.bytes_read as usize, payload.len());
        assert_eq!(progress_events.len(), 2);
        assert_eq!(progress_events[0] as usize, MIN_BLOCK_SIZE);
        assert_eq!(progress_events[1] as usize, MIN_BLOCK_SIZE / 2);
    }

    fn create_temp_file_with_bytes(bytes: &[u8]) -> Result<PathBuf, std::io::Error> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("guardiancopy_test_{stamp}.bin"));
        let mut file = File::create(&path)?;
        file.write_all(bytes)?;
        Ok(path)
    }
}
