//! For drives and cards that someone else may have prepared: a link must not lead a copy or a
//! report to another place, and a list must be a plain file of a sane size.

use std::fs::{self, File, Metadata};
use std::io::{Error, ErrorKind, Read, Result};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// How much of one drive's lists is read. Far more than the lists of a million files need.
pub const ALL_LISTS: u64 = 512 * 1024 * 1024;

/// Creates `folder`, which is `root` or inside it. Fails when a link or another volume is in the
/// way: what is written behind that would not be on the target at all.
pub fn create_folder(root: &Path, folder: &Path) -> Result<()> {
    walk(root, folder, true).map(|_| ())
}

/// Fails unless `folder` is there and really inside `root`.
pub fn check_folder(root: &Path, folder: &Path) -> Result<()> {
    walk(root, folder, false).map(|_| ())
}

/// The details of a real file inside `root`. A link does not count, even when it leads to a file.
pub fn plain_file(root: &Path, path: &Path) -> Result<Metadata> {
    let folder = path.parent().unwrap_or(root);
    let device = walk(root, folder, false)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.dev() != device {
        return Err(refused(path, "不是普通文件"));
    }
    Ok(meta)
}

/// Checks every level from `root` down to `folder`. Returns the device they are all on.
fn walk(root: &Path, folder: &Path, create: bool) -> Result<u64> {
    // The user chose the root, so that one may be a link.
    let device = fs::metadata(root)?.dev();
    let inside = folder.strip_prefix(root).map_err(|_| refused(folder, "不在目标里面"))?;
    let mut current = root.to_path_buf();
    for part in inside.components() {
        let Component::Normal(part) = part else { return Err(refused(folder, "路径无效")) };
        current.push(part);
        let meta = match fs::symlink_metadata(&current) {
            Err(err) if create && err.kind() == ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Err(err) if err.kind() != ErrorKind::AlreadyExists => return Err(err),
                    _ => fs::symlink_metadata(&current)?,
                }
            }
            other => other?,
        };
        if !meta.is_dir() {
            return Err(refused(&current, "是链接或文件，不是文件夹"));
        }
        if meta.dev() != device {
            return Err(refused(&current, "在另一块盘上"));
        }
    }
    Ok(device)
}

fn refused(path: &Path, reason: &str) -> Error {
    Error::other(format!("{} {reason}", path.file_name().unwrap_or(path.as_os_str()).to_string_lossy()))
}

/// Reads a list that came with a drive. A pipe would block forever and a device never ends.
/// `left` is how much all lists together may still take.
pub fn read_list(path: &Path, left: &mut u64) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(refused(path, "不是普通文件"));
    }
    if meta.len() > *left {
        return Err(refused(path, "太大，或清单太多"));
    }
    let mut content = Vec::new();
    File::open(path)?.take(*left).read_to_end(&mut content)?;
    *left -= content.len() as u64;
    Ok(content)
}

/// A new file with a name of its own in `folder`. Never opens something that is there already.
pub fn create_temporary(folder: &Path) -> Result<(PathBuf, File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = folder.join(format!(".guardiancopy-{}-{now}-{count}.new", std::process::id()));
    let file = File::options().write(true).create_new(true).open(&path)?;
    Ok((path, file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn links_do_not_lead_out_of_the_root() {
        let dir = std::env::temp_dir().join(format!("guardiancopy_safe_path_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (root, elsewhere) = (dir.join("root"), dir.join("elsewhere"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("1"), b"x").unwrap();
        symlink(&elsewhere, root.join("folder")).unwrap();
        symlink(elsewhere.join("1"), root.join("file")).unwrap();

        create_folder(&root, &root.join("a/b")).unwrap();
        create_folder(&root, &root.join("a/b")).unwrap();
        fs::write(root.join("a/b/1"), b"x").unwrap();
        assert_eq!(plain_file(&root, &root.join("a/b/1")).unwrap().len(), 1);
        for folder in ["folder", "folder/new", "a/b/1", "../elsewhere"] {
            assert!(create_folder(&root, &root.join(folder)).is_err(), "{folder}");
        }
        for file in ["folder/1", "file", "a"] {
            assert!(plain_file(&root, &root.join(file)).is_err(), "{file}");
        }
        assert_eq!(plain_file(&root, &root.join("none/1")).unwrap_err().kind(), ErrorKind::NotFound);
        assert!(!elsewhere.join("new").exists());

        // The chosen folder itself may be a link.
        symlink(&root, dir.join("chosen")).unwrap();
        create_folder(&dir.join("chosen"), &dir.join("chosen/c")).unwrap();
        let mut left = 1;
        assert!(read_list(&root.join("file"), &mut left).is_err() && read_list(Path::new("/dev/zero"), &mut left).is_err());
        assert_eq!(read_list(&elsewhere.join("1"), &mut left).unwrap(), b"x");
        assert!(read_list(&elsewhere.join("1"), &mut left).is_err(), "nothing is left");
    }
}
