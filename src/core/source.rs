//! The files on a card or in a folder.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Reports and file lists go into this folder on every target.
pub const REPORT_DIR: &str = "GuardianCopy 报告";
/// Its name before 0.7.
const OLD_REPORT_DIR: &str = ".guardiancopy-reports";

pub const RAW_PHOTOS: &[&str] =
    &["NEF", "NRW", "CR2", "CR3", "ARW", "DNG", "RAF", "ORF", "RW2", "PEF", "3FR", "FFF", "IIQ"];
pub const PHOTOS: &[&str] = &["JPG", "JPEG", "HEIC", "HIF", "PNG", "TIF", "TIFF"];

/// Folders the system keeps on every volume. They are not user data and macOS denies access to them.
const SYSTEM_DIRS: [&str; 5] = [
    ".Trashes",
    ".Spotlight-V100",
    ".fseventsd",
    ".TemporaryItems",
    ".DocumentRevisions-V100",
];
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    pub relative: PathBuf,
    pub bytes: u64,
    pub modified: Option<SystemTime>,
}

impl SourceFile {
    /// Tells this file from others with the same name, in one line of text.
    pub fn fingerprint(&self) -> String {
        let since_1970 = self.modified.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok());
        format!("{}|{}|{}", self.relative.display(), self.bytes, since_1970.map_or(0, |d| d.as_secs()))
    }
}

/// What a scan found.
#[derive(Debug, Default)]
pub struct Scan {
    pub files: Vec<SourceFile>,
    /// Folders or files that could not be read, with the reason.
    pub unreadable: Vec<String>,
    /// How many `._name` companions of macOS were left out.
    pub companions: usize,
}

pub fn is_photo(path: &Path) -> bool {
    let extension = path.extension().unwrap_or_default().to_string_lossy().to_uppercase();
    RAW_PHOTOS.contains(&extension.as_str()) || PHOTOS.contains(&extension.as_str())
}

/// Lists every file under `root`. `keep_going` gets the running file count and size;
/// returning `false` abandons the scan. Only an unreadable `root` is an error: anything else
/// that cannot be read is listed, so that the rest can still be copied.
pub fn scan(root: &Path, mut keep_going: impl FnMut(usize, u64) -> bool) -> std::io::Result<Option<Scan>> {
    let mut found = Scan::default();
    let mut bytes = 0_u64;
    let mut stack = vec![root.to_path_buf()];

    while let Some(current) = stack.pop() {
        if !keep_going(found.files.len(), bytes) {
            return Ok(None);
        }
        let relative = |path: &Path| path.strip_prefix(root).unwrap_or(path).to_path_buf();
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(err) if current == root => return Err(err),
            Err(err) => {
                found.unreadable.push(format!("{}（{err}）", relative(&current).display()));
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    // The listing broke off, so nobody knows what else is in there.
                    found.unreadable.push(format!("{} 的部分内容（{err}）", relative(&current).display()));
                    break;
                }
            };
            let path = entry.path();
            let details = entry.file_type().and_then(|kind| {
                let meta = if kind.is_file() { Some(entry.metadata()?) } else { None };
                Ok((kind, meta))
            });
            match details {
                Err(err) => found.unreadable.push(format!("{}（{err}）", relative(&path).display())),
                Ok((kind, _)) if kind.is_dir() => {
                    let name = entry.file_name();
                    let system = SYSTEM_DIRS.iter().any(|d| name == *d);
                    if !(current == root && (system || name == REPORT_DIR || name == OLD_REPORT_DIR)) {
                        stack.push(path);
                    }
                }
                Ok((_, Some(meta))) => {
                    bytes += meta.len();
                    let modified = meta.modified().ok();
                    found.files.push(SourceFile { relative: relative(&path), bytes: meta.len(), modified });
                }
                Ok(_) => {}
            }
        }
    }

    found.files.sort_by(|a, b| a.relative.cmp(&b.relative));
    let companions: Vec<bool> = found.files.iter().map(|f| is_companion(root, f)).collect();
    let mut left_out = companions.iter();
    found.files.retain(|_| !left_out.next().unwrap_or(&false));
    found.companions = companions.len() - found.files.len();
    Ok(Some(found))
}

/// On drives without extended attributes macOS keeps them in a `._name` file next to `name`.
/// It writes the same files on the target by itself, so copying them only causes clashes.
fn is_companion(root: &Path, file: &SourceFile) -> bool {
    const APPLE_DOUBLE: [u8; 4] = [0, 5, 0x16, 7];
    let Some(owner) = file.relative.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix("._")) else {
        return false;
    };
    // Folders have them too.
    let owner = root.join(&file.relative).with_file_name(owner);
    let mut magic = [0; 4];
    owner.symlink_metadata().is_ok()
        && fs::File::open(root.join(&file.relative)).and_then(|mut f| f.read_exact(&mut magic)).is_ok()
        && magic == APPLE_DOUBLE
}

/// A quick look at the first and last file, to notice that a card was swapped for a similar one.
pub fn looks_unchanged(root: &Path, files: &[SourceFile]) -> bool {
    files.first().into_iter().chain(files.last()).all(|file| {
        fs::symlink_metadata(root.join(&file.relative))
            .is_ok_and(|meta| meta.len() == file.bytes && meta.modified().ok() == file.modified)
    })
}

fn find<'a>(list: &'a [SourceFile], file: &SourceFile) -> Option<&'a SourceFile> {
    list.binary_search_by(|f| f.relative.cmp(&file.relative)).ok().map(|i| &list[i])
}

/// How many files of `before` are not in `after` as they were. Both are sorted by path.
pub fn missing_or_changed(before: &[SourceFile], after: &[SourceFile]) -> usize {
    before.iter().filter(|f| find(after, f) != Some(*f)).count()
}

/// How many files were added, removed or changed between two scans.
pub fn differences(before: &[SourceFile], after: &[SourceFile]) -> usize {
    missing_or_changed(before, after) + after.iter().filter(|f| find(before, f).is_none()).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_companion_files_are_left_out() {
        let root = std::env::temp_dir().join(format!("guardiancopy_companions_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("DCIM")).unwrap();
        for (name, content) in [
            ("1.NEF", &b"photo"[..]),
            ("._1.NEF", &[0, 5, 0x16, 7, 0, 2]),
            ("._DCIM", &[0, 5, 0x16, 7, 0, 2]),
            ("2.NEF", b"photo"),
            ("._2.NEF", b"not one"),
            ("._3.NEF", &[0, 5, 0x16, 7, 0, 2]),
        ] {
            fs::write(root.join(name), content).unwrap();
        }
        let found = scan(&root, |_, _| true).unwrap().unwrap();
        let names: Vec<_> = found.files.iter().map(|f| f.relative.to_str().unwrap()).collect();
        assert_eq!(names, ["._2.NEF", "._3.NEF", "1.NEF", "2.NEF"]);
        assert_eq!(found.companions, 2);
    }
}
