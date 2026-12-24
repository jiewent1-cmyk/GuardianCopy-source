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
/// and most other cards in the same slot from the first. Not all: the UUID of a card comes from
/// a number its camera chose, so what is on the card has to be compared as well.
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

    pub fn point(&self) -> &Path {
        &self.point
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

/// Names the physical disk that holds `path`. Two volumes on one disk are lost together, so `None`
/// means that nobody can tell, and all servers count as one: the same one can have several names.
pub fn physical_disk(path: &Path) -> Option<String> {
    disk_below(path, 0)
}

fn disk_below(path: &Path, images: usize) -> Option<String> {
    let stat = rustix::fs::statfs(path).ok()?;
    // SAFETY: the kernel fills in NUL-terminated names.
    let text = |name: &[libc::c_char]| unsafe { CStr::from_ptr(name.as_ptr()) }.to_string_lossy().into_owned();
    let device = text(&stat.f_mntfromname);
    if !device.starts_with("/dev/") {
        return is_remote(&text(&stat.f_fstypename), &device).then(|| "network".to_string());
    }
    let info = output_of("/usr/sbin/diskutil", &["info", "-plist", &device])?;
    let whole = whole_disk(backing_store(&info)?);
    if plist_string(&info, "BusProtocol") != Some("Disk Image") {
        return Some(whole.to_string());
    }
    // The disk that counts is the one with the image file on it. An image can be inside another one.
    let list = output_of("/usr/bin/hdiutil", &["info", "-plist"])?;
    let file = image_file(&list, whole).filter(|_| images < 8)?;
    disk_below(&file, images + 1)
}

/// An APFS volume is on a virtual disk of its own; its physical store tells the real one.
fn backing_store(info: &str) -> Option<&str> {
    plist_string(info, "APFSPhysicalStore").or_else(|| plist_string(info, "ParentWholeDisk"))
}

fn output_of(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program).args(args).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Encrypted vaults and the like are mounted as if they were on a server, but are on this Mac.
fn is_remote(kind: &str, device: &str) -> bool {
    let server = device.trim_start_matches('/').split('/').next().unwrap_or_default().to_lowercase();
    let host = server.rsplit('@').next().unwrap_or_default();
    let first = |name: &str| name.split(['.', ':']).next().unwrap_or_default().to_lowercase();
    let this_mac = rustix::system::uname().nodename().to_string_lossy().into_owned();
    let local = ["localhost", "127.", "[::1]", "::1"].iter().any(|own| host.starts_with(own))
        || first(host) == first(&this_mac);
    // WebDAV is left out: that is how vault programs mount local folders.
    ["smbfs", "nfs", "afpfs"].contains(&kind) && !local && !server.contains("fuse")
}

/// Finds the file behind the disk image that is attached as `disk` in the output of `hdiutil info`.
fn image_file(list: &str, disk: &str) -> Option<PathBuf> {
    let options = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    let document = roxmltree::Document::parse_with_options(list, options).ok()?;
    let value = |key: roxmltree::Node| key.next_sibling_element()?.text().map(str::to_string);
    let is_key = |node: &roxmltree::Node, name: &str| node.has_tag_name("key") && node.text() == Some(name);
    let device = format!("/dev/{disk}");
    let entry = document.descendants().find(|n| is_key(n, "dev-entry") && value(*n).as_ref() == Some(&device))?;
    // The innermost dictionary around it that names a file.
    entry.ancestors().find_map(|dict| {
        let named = |name| dict.children().find(|n| is_key(n, name));
        // With a shadow file the image itself is not what is written to.
        let path = named("image-path").filter(|_| named("shadow-path").is_none())?;
        value(path).map(PathBuf::from)
    })
}

fn plist_string<'a>(plist: &'a str, key: &str) -> Option<&'a str> {
    let after = plist.split_once(&format!("<key>{key}</key>"))?.1;
    after.trim_start().strip_prefix("<string>")?.split_once('<').map(|(value, _)| value)
}

/// "disk12s3s1" is on "disk12".
fn whole_disk(partition: &str) -> &str {
    let digits = partition.strip_prefix("disk").unwrap_or("");
    let end = digits.find(|c: char| !c.is_ascii_digit()).map_or(partition.len(), |i| i + 4);
    if digits.is_empty() { partition } else { &partition[..end] }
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
        .filter(|(path, bytes)| !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == *bytes))
        // Even a tiny file takes a whole block, which is megabytes on some exFAT drives.
        .map(|(_, bytes)| bytes.div_ceil(block) * block)
        .sum();
    Ok((volume, missing, stat.f_bavail * block))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumes_are_traced_to_their_physical_disk() {
        assert_eq!(whole_disk("disk12s3s1"), "disk12");
        assert_eq!(whole_disk("disk4"), "disk4");
        let plist = "<key>APFSPhysicalStores</key><array><dict>\n<key>APFSPhysicalStore</key>\n\t<string>disk0s2</string>";
        assert_eq!(plist_string(plist, "APFSPhysicalStore"), Some("disk0s2"));
        assert_eq!(plist_string(plist, "ParentWholeDisk"), None);
        // The system volume and the data volume are two volumes of one disk.
        let system = physical_disk(Path::new("/")).unwrap();
        assert_eq!(physical_disk(&std::env::temp_dir()), Some(system));
    }

    #[test]
    fn a_disk_image_is_traced_to_its_file() {
        let list = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>images</key><array>
<dict><key>image-path</key><string>/a.dmg</string><key>system-entities</key><array>
  <dict><key>dev-entry</key><string>/dev/disk4</string></dict></array></dict>
<dict><key>image-path</key><string>/Volumes/T7/b &amp; c.sparsebundle</string><key>system-entities</key><array>
  <dict><key>dev-entry</key><string>/dev/disk5</string></dict>
  <dict><key>dev-entry</key><string>/dev/disk5s1</string></dict></array></dict>
</array></dict></plist>"#;
        assert_eq!(image_file(list, "disk5"), Some("/Volumes/T7/b & c.sparsebundle".into()));
        assert_eq!(image_file(list, "disk4"), Some("/a.dmg".into()));
        assert_eq!(image_file(list, "disk6"), None);
        assert_eq!(image_file("", "disk4"), None);
    }

    #[test]
    fn only_real_servers_count_as_another_place() {
        assert!(is_remote("smbfs", "//me@nas.local/photos") && is_remote("nfs", "nas:/photos"));
        for (kind, device) in [
            ("nfs", "fuse-t:/Vault"),
            ("nfs", "localhost:/Vault"),
            ("smbfs", "//me@127.0.0.1/x"),
            ("macfuse", "Vault@macfuse0"),
            ("webdav", "http://localhost:42427/x/Vault/"),
            ("devfs", "devfs"),
        ] {
            assert!(!is_remote(kind, device), "{device}");
        }
        let this_mac = rustix::system::uname().nodename().to_string_lossy().into_owned();
        assert!(!is_remote("smbfs", &format!("//me@{this_mac}/x")));
    }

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
