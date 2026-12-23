use std::ffi::{CStr, CString, OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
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

/// The volume a folder lives on, so an unplugged drive can be told from a broken one
/// and a different card in the same slot is not mistaken for the first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    point: PathBuf,
    identity: Identity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Identity {
    Uuid([u8; 16]),
    /// Some network shares have no UUID.
    Size(u64),
}

impl Mount {
    pub fn of(path: &Path) -> Option<Self> {
        let stat = rustix::fs::statfs(path).ok()?;
        // SAFETY: the kernel fills in a NUL-terminated path.
        let point = unsafe { CStr::from_ptr(stat.f_mntonname.as_ptr()) };
        let point = PathBuf::from(OsStr::from_bytes(point.to_bytes()));
        let identity = match volume_uuid(&point) {
            Some(uuid) => Identity::Uuid(uuid),
            None => Identity::Size(stat.f_blocks * u64::from(stat.f_bsize)),
        };
        Some(Self { point, identity })
    }

    #[cfg(test)]
    pub fn unplugged() -> Self {
        Self { point: "/Volumes/not there".into(), identity: Identity::Size(1) }
    }

    /// Whether this same volume is mounted right now, at the same place.
    pub fn is_online(&self) -> bool {
        Self::of(&self.point).as_ref() == Some(self)
    }
}

fn volume_uuid(mount_point: &Path) -> Option<[u8; 16]> {
    #[repr(C, packed(4))]
    struct Reply {
        length: u32,
        uuid: [u8; 16],
    }
    let path = CString::new(mount_point.as_os_str().as_bytes()).ok()?;
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut reply = Reply { length: 0, uuid: [0; 16] };
    // SAFETY: both structs match the layout getattrlist expects, and the size passed is the reply's own.
    let status = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            std::ptr::from_mut(&mut request).cast(),
            std::ptr::from_mut(&mut reply).cast(),
            size_of::<Reply>(),
            0,
        )
    };
    let complete = status == 0 && reply.length as usize == size_of::<Reply>();
    (complete && reply.uuid != [0; 16]).then_some(reply.uuid)
}

/// What one target still needs: `(volume, bytes missing there, bytes free there)`.
pub type SpaceNeed = (u64, u64, u64);

/// Bytes each target is short of. Folders on the same volume share its free space.
pub fn shortfalls(needs: &[SpaceNeed]) -> Vec<u64> {
    needs
        .iter()
        .map(|(volume, _, free)| {
            let together: u64 = needs.iter().filter(|n| n.0 == *volume).map(|n| n.1).sum();
            together.saturating_sub(*free)
        })
        .collect()
}

/// `files` are the sizes and the places they would be copied to. Files that are there already
/// with the same size need no more space.
pub fn space_need(root: &Path, files: impl Iterator<Item = (PathBuf, u64)>) -> std::io::Result<SpaceNeed> {
    use std::os::unix::fs::MetadataExt;
    let volume = std::fs::metadata(root)?.dev();
    let stat = rustix::fs::statfs(root)?;
    let block = u64::from(stat.f_bsize).max(1);
    let missing = files
        .filter(|(path, bytes)| !std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == *bytes))
        // Even a tiny file takes a whole block, which is megabytes on some exFAT drives.
        .map(|(_, bytes)| bytes.div_ceil(block) * block)
        .sum();
    Ok((volume, missing, stat.f_bavail * block))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_on_one_volume_share_its_space() {
        assert_eq!(shortfalls(&[(1, 60, 100), (1, 60, 100), (2, 60, 100)]), [20, 20, 0]);
    }

    #[test]
    fn files_already_there_need_no_space() {
        let dir = std::env::temp_dir().join(format!("guardiancopy_space_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a"), b"1234").unwrap();
        let files = [(dir.join("a"), 4), (dir.join("b"), 1)];
        let (_, missing, _) = space_need(&dir, files.into_iter()).unwrap();
        let block = u64::from(rustix::fs::statfs(&dir).unwrap().f_bsize);
        assert_eq!(missing, block);
    }

    #[test]
    fn the_boot_volume_is_recognised_and_stays_online() {
        let mount = Mount::of(&std::env::temp_dir()).unwrap();
        assert!(matches!(mount.identity, Identity::Uuid(_)));
        assert!(mount.is_online());
        assert!(!Mount { identity: Identity::Uuid([1; 16]), ..mount }.is_online());
    }
}
