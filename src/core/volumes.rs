use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    pub name: String,
    pub path: PathBuf,
    pub total: u64,
    pub available: u64,
    /// Has a DCIM folder, so it is most likely a camera card.
    pub is_card: bool,
}

/// Lists mounted external volumes, camera cards first.
pub fn list_volumes() -> Vec<Volume> {
    let Ok(entries) = std::fs::read_dir("/Volumes") else {
        return Vec::new();
    };
    let mut volumes: Vec<Volume> = entries
        .flatten()
        // The boot volume shows up here as a symlink to "/".
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let path = entry.path();
            let (total, available) = disk_space(&path)?;
            let is_card = path.join("DCIM").is_dir();
            Some(Volume { name, path, total, available, is_card })
        })
        .collect();
    volumes.sort_by(|a, b| b.is_card.cmp(&a.is_card).then_with(|| a.name.cmp(&b.name)));
    volumes
}

/// Total and available bytes of the filesystem that holds `path`.
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    // Not statvfs: its block counts are 32-bit on macOS and overflow on disks of a few TB.
    let stat = rustix::fs::statfs(path).ok()?;
    let block = u64::from(stat.f_bsize);
    Some((stat.f_blocks * block, stat.f_bavail * block))
}

/// Names in /Volumes, without touching the volumes themselves.
pub fn mounted_names() -> Vec<OsString> {
    let mut names: Vec<OsString> = std::fs::read_dir("/Volumes")
        .map(|entries| entries.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    names.sort();
    names
}
