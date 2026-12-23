use std::fs::Metadata;
use std::path::Path;

pub fn sync_basic_file_metadata(source: &Metadata, destination: &Path) -> std::io::Result<()> {
    let accessed = filetime::FileTime::from_last_access_time(source);
    let modified = filetime::FileTime::from_last_modification_time(source);
    filetime::set_file_times(destination, accessed, modified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn syncs_modified_time_from_source_to_destination() {
        let source = create_temp_file_with_bytes("metadata_src", b"abc").unwrap();
        let destination = create_temp_file_with_bytes("metadata_dest", b"xyz").unwrap();

        let desired_time = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        filetime::set_file_mtime(&source, desired_time).unwrap();

        sync_basic_file_metadata(&std::fs::metadata(&source).unwrap(), &destination).unwrap();

        let dst_meta = std::fs::metadata(&destination).unwrap();
        let dst_mtime = filetime::FileTime::from_last_modification_time(&dst_meta);
        assert_eq!(dst_mtime.unix_seconds(), desired_time.unix_seconds());
    }

    fn create_temp_file_with_bytes(prefix: &str, bytes: &[u8]) -> Result<PathBuf, std::io::Error> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("{prefix}_{stamp}.bin"));
        let mut file = std::fs::File::create(&path)?;
        file.write_all(bytes)?;
        std::thread::sleep(Duration::from_millis(1));
        Ok(path)
    }
}
