//! Decides where a copy goes on the target. Files already there are never overwritten.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::core::metadata::sync_basic_file_metadata;
use crate::core::pipeline::{copy_and_verify_file_cancelable, PipelineError};
use crate::core::progress::{Phase, TargetProgress};
use crate::core::stream_engine::{hash_file_buffered_while, StreamEngineError};

const PART_SUFFIX: &str = ".guardiancopy-part";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placed {
    /// Copied under the wanted name.
    Copied,
    /// The wanted name was taken by a different file, so the copy got this one.
    Renamed(PathBuf),
    /// A file with the same content was already there.
    AlreadyThere(PathBuf),
}

/// Copies `source` to `wanted` through a temporary file that only gets its final name
/// after it was read back from the disk and matched.
pub fn place_file(
    source: &Path,
    wanted: &Path,
    block_size: usize,
    channel_depth: usize,
    cancel: &Arc<AtomicBool>,
    progress: &Arc<TargetProgress>,
) -> Result<Placed, PipelineError> {
    let source_len = std::fs::metadata(source)?.len();
    let mut source_hash: Option<String> = None;
    let mut number = 1;
    let mut candidate = wanted.to_path_buf();
    while exists(&candidate) {
        let meta = std::fs::metadata(&candidate).ok();
        if meta.is_some_and(|m| m.is_file() && m.len() == source_len) {
            progress.set_phase(Phase::Verifying);
            if source_hash.is_none() {
                source_hash = Some(hash(source, block_size, cancel)?);
            }
            if source_hash.as_deref() == Some(&hash(&candidate, block_size, cancel)?) {
                return Ok(Placed::AlreadyThere(candidate));
            }
        }
        number += 1;
        candidate = numbered(wanted, number);
    }

    let part = part_path(wanted);
    // Left over from a crash or a pulled cable.
    remove_if_there(&part)?;
    let result = copy_and_verify_file_cancelable(
        source,
        &part,
        block_size,
        channel_depth,
        Arc::clone(cancel),
        Arc::clone(progress),
    )
    .and_then(|done| {
        if !done.verification.hash_matched {
            return Err(PipelineError::HashMismatch);
        }
        sync_basic_file_metadata(source, &part)
            .map_err(|err| PipelineError::Io(std::io::Error::other(err.to_string())))?;
        rename_without_replacing(&part, &candidate)?;
        Ok(())
    });
    if let Err(err) = result {
        let _ = std::fs::remove_file(&part);
        return Err(err);
    }
    Ok(if number == 1 { Placed::Copied } else { Placed::Renamed(candidate) })
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn remove_if_there(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// `DSC_0001.NEF` becomes `DSC_0001_2.NEF`.
fn numbered(path: &Path, number: u32) -> PathBuf {
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(format!("_{number}"));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

fn part_path(path: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(PART_SUFFIX);
    path.with_file_name(name)
}

fn rename_without_replacing(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    use rustix::io::Errno;
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        // Some filesystems cannot do this in one step.
        Err(Errno::NOTSUP | Errno::INVAL | Errno::NOSYS) => {
            if exists(to) {
                return Err(std::io::ErrorKind::AlreadyExists.into());
            }
            std::fs::rename(from, to)
        }
        other => Ok(other?),
    }
}

fn hash(path: &Path, block_size: usize, cancel: &AtomicBool) -> Result<String, PipelineError> {
    hash_file_buffered_while(path, block_size, |_| !cancel.load(Ordering::Relaxed))
        .map(|result| result.blake3_hex)
        .map_err(|err| match err {
            StreamEngineError::InvalidBlockSize { provided } => {
                PipelineError::InvalidBlockSize { provided }
            }
            StreamEngineError::Io(err) => PipelineError::Io(err),
            StreamEngineError::Stopped => PipelineError::Cancelled,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::stream_engine::MIN_BLOCK_SIZE;
    use std::fs;

    fn setup(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("guardiancopy_place_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("out")).unwrap();
        (dir.join("a.NEF"), dir.join("out/a.NEF"))
    }

    fn place(source: &Path, wanted: &Path, cancel: bool) -> Result<Placed, PipelineError> {
        let cancel = Arc::new(AtomicBool::new(cancel));
        place_file(source, wanted, MIN_BLOCK_SIZE, 2, &cancel, &Arc::default())
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn different_file_with_the_same_name_is_kept() {
        let (source, wanted) = setup("rename");
        fs::write(&source, b"new!").unwrap();
        fs::write(&wanted, b"old!").unwrap();
        let second = wanted.with_file_name("a_2.NEF");

        assert_eq!(place(&source, &wanted, false).unwrap(), Placed::Renamed(second.clone()));
        assert_eq!(fs::read(&wanted).unwrap(), b"old!");
        assert_eq!(fs::read(&second).unwrap(), b"new!");
        // Copying again finds the renamed copy instead of piling up more.
        assert_eq!(place(&source, &wanted, false).unwrap(), Placed::AlreadyThere(second));
        assert_eq!(names(wanted.parent().unwrap()), ["a.NEF", "a_2.NEF"]);
    }

    #[test]
    fn cancel_and_failure_leave_nothing_behind() {
        let (source, wanted) = setup("cancel");
        fs::write(&source, b"data").unwrap();
        fs::write(part_path(&wanted), b"stale").unwrap();
        assert!(matches!(place(&source, &wanted, true), Err(PipelineError::Cancelled)));
        assert!(names(wanted.parent().unwrap()).is_empty());
        assert_eq!(place(&source, &wanted, false).unwrap(), Placed::Copied);
        assert_eq!(names(wanted.parent().unwrap()), ["a.NEF"]);
    }

    #[test]
    fn rename_never_replaces() {
        let (a, b) = setup("noreplace");
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"b").unwrap();
        assert!(rename_without_replacing(&a, &b).is_err());
        assert_eq!(fs::read(&b).unwrap(), b"b");
    }
}
