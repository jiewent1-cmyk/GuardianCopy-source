//! File access that bypasses the memory cache, so reading back a copy really reads the disk.
//! Both sides need it: pages cached while writing would also serve an uncached read.

use std::fs::File;
use std::path::Path;

pub fn open(path: &Path) -> std::io::Result<File> {
    disable_cache(File::open(path)?)
}

/// Creates a new file; fails when it already exists.
pub fn create_new(path: &Path) -> std::io::Result<File> {
    disable_cache(File::options().write(true).create_new(true).open(path)?)
}

fn disable_cache(file: File) -> std::io::Result<File> {
    #[cfg(target_vendor = "apple")]
    match rustix::fs::fcntl_nocache(&file, true) {
        // Network shares may not know the call. The copy still gets checked, just not from the disk itself.
        Ok(()) | Err(rustix::io::Errno::NOTSUP | rustix::io::Errno::INVAL | rustix::io::Errno::NOTTY) => {}
        Err(err) => return Err(err.into()),
    }
    Ok(file)
}

/// Pushes the file through the drive's own write cache as well, where that is supported.
pub fn flush_to_disk(file: &File) -> std::io::Result<()> {
    // On macOS sync_all is F_FULLFSYNC.
    file.sync_all().or_else(|_| Ok(rustix::fs::fsync(file)?))
}
