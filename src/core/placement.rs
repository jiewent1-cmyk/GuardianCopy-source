//! Decides where a copy goes on the target. Files already there are never overwritten.

use std::ffi::OsString;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;

use crate::core::metadata::sync_basic_file_metadata;
use crate::core::pipeline::{copy_and_verify, hash_file, CopyJob, PipelineError};
use crate::core::progress::{Phase, TargetProgress};
use crate::core::stream_engine::FileHash;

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

/// Where a target wants the file, and where to report its progress.
#[derive(Clone, Copy)]
pub struct Wanted<'a> {
    pub path: &'a Path,
    pub progress: &'a TargetProgress,
}

enum Spot {
    Free(PathBuf),
    AlreadyThere(PathBuf, FileHash),
}

/// Copies `source` to every target while reading it once. Each copy goes through a temporary
/// file that only gets its final name after it was read back from the disk and matched.
/// The results are in the order of `targets`.
pub fn place_file(
    source: &Path,
    targets: &[Wanted],
    block_size: usize,
    channel_depth: usize,
    cancel: &AtomicBool,
) -> Vec<Result<(Placed, FileHash), PipelineError>> {
    let meta = match std::fs::metadata(source) {
        Ok(meta) => meta,
        Err(err) => {
            let err = Arc::new(err);
            return targets.iter().map(|_| Err(PipelineError::Source(Arc::clone(&err)))).collect();
        }
    };

    // Only needed when a target already has a file of the same name and size.
    let source_hash: Mutex<Option<FileHash>> = Mutex::new(None);
    let hash_source = || {
        let mut slot = source_hash.lock().unwrap();
        if let Some(hash) = slot.as_ref() {
            return Ok(hash.clone());
        }
        let hash = hash_file(source, block_size, cancel, |_| ()).map_err(|err| match err {
                PipelineError::Io(err) => PipelineError::Source(Arc::new(err)),
                other => other,
            })?;
        Ok(slot.insert(hash).clone())
    };
    let spots: Vec<Result<Spot, PipelineError>> = thread::scope(|scope| {
        let searches: Vec<_> = targets
            .iter()
            .map(|t| scope.spawn(|| find_spot(t, meta.len(), block_size, cancel, &hash_source)))
            .collect();
        searches.into_iter().map(|s| s.join().unwrap_or(Err(PipelineError::ThreadPanic))).collect()
    });

    let parts: Vec<PathBuf> = targets.iter().map(|t| part_path(t.path)).collect();
    let jobs: Vec<CopyJob> = spots
        .iter()
        .zip(targets.iter().zip(&parts))
        .filter(|(spot, _)| matches!(spot, Ok(Spot::Free(_))))
        .map(|(_, (target, part))| CopyJob { destination: part, progress: target.progress })
        .collect();
    let mut copies = if jobs.is_empty() {
        Vec::new()
    } else {
        copy_and_verify(source, meta.len(), &jobs, block_size, channel_depth, cancel)
    }
    .into_iter();

    spots
        .into_iter()
        .zip(targets.iter().zip(&parts))
        .map(|(spot, (target, part))| {
            let spot = match spot? {
                Spot::AlreadyThere(path, hash) => return Ok((Placed::AlreadyThere(path), hash)),
                Spot::Free(path) => path,
            };
            let copy = copies.next().unwrap_or(Err(PipelineError::ThreadPanic));
            let hash = copy.and_then(|hash| finish(&meta, part, &spot).map(|()| hash)).inspect_err(|_| {
                let _ = std::fs::remove_file(part);
            })?;
            Ok((if spot == target.path { Placed::Copied } else { Placed::Renamed(spot) }, hash))
        })
        .collect()
}

/// Finds a free name on one target, or the copy that is already there.
fn find_spot(
    target: &Wanted,
    source_len: u64,
    block_size: usize,
    cancel: &AtomicBool,
    hash_source: &dyn Fn() -> Result<FileHash, PipelineError>,
) -> Result<Spot, PipelineError> {
    if let Some(folder) = target.path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    remove_leftovers(target.path)?;
    let mut number = 1;
    let mut candidate = target.path.to_path_buf();
    while exists(&candidate) {
        let meta = std::fs::metadata(&candidate).ok();
        if meta.is_some_and(|m| m.is_file() && m.len() == source_len) {
            target.progress.set_phase(Phase::Verifying);
            let hash = hash_source()?;
            if hash == hash_file(&candidate, block_size, cancel, |_| ())? {
                return Ok(Spot::AlreadyThere(candidate, hash));
            }
        }
        number += 1;
        candidate = numbered(target.path, number);
    }
    Ok(Spot::Free(candidate))
}

/// Removes what a crash or a pulled cable left of an unfinished copy to `path`.
pub fn remove_leftovers(path: &Path) -> std::io::Result<()> {
    let part = part_path(path);
    remove_if_there(&part)?;
    // macOS keeps attributes in a second file, which a pulled cable can leave under the old name.
    let mut companion = OsString::from("._");
    companion.push(part.file_name().unwrap_or_default());
    remove_if_there(&part.with_file_name(companion))
}

fn finish(source: &Metadata, part: &Path, spot: &Path) -> Result<(), PipelineError> {
    sync_basic_file_metadata(source, part)?;
    Ok(rename_without_replacing(part, spot)?)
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
        let target = Wanted { path: wanted, progress: &TargetProgress::default() };
        let result = place_file(source, &[target], MIN_BLOCK_SIZE, 2, &AtomicBool::new(cancel)).remove(0);
        result.map(|(placed, hash)| {
            assert_eq!(hash.blake3, blake3::hash(&fs::read(source).unwrap()).to_hex().to_string());
            placed
        })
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
    fn targets_in_different_states_are_served_by_one_call() {
        let (source, fresh) = setup("mixed");
        fs::write(&source, b"new!").unwrap();
        let taken = fresh.with_file_name("taken/a.NEF");
        let present = fresh.with_file_name("present/a.NEF");
        for (path, content) in [(&taken, b"old!"), (&present, b"new!")] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let progress = TargetProgress::default();
        let targets = [&present, &taken, &fresh].map(|path| Wanted { path, progress: &progress });
        let placed: Vec<Placed> = place_file(&source, &targets, MIN_BLOCK_SIZE, 2, &AtomicBool::new(false))
            .into_iter()
            .map(|result| result.unwrap().0)
            .collect();
        let second = taken.with_file_name("a_2.NEF");
        assert_eq!(placed, [Placed::AlreadyThere(present), Placed::Renamed(second.clone()), Placed::Copied]);
        assert_eq!(fs::read(second).unwrap(), b"new!");
        assert_eq!(fs::read(fresh).unwrap(), b"new!");
    }

    #[test]
    fn cancel_and_failure_leave_nothing_behind() {
        let (source, wanted) = setup("cancel");
        fs::write(&source, b"data").unwrap();
        fs::write(part_path(&wanted), b"stale").unwrap();
        let name = part_path(&wanted).file_name().unwrap().to_string_lossy().into_owned();
        let companion = wanted.with_file_name(format!("._{name}"));
        fs::write(&companion, b"stale").unwrap();
        assert!(matches!(place(&source, &wanted, true), Err(PipelineError::Cancelled)));
        assert!(names(wanted.parent().unwrap()).is_empty());
        assert_eq!(place(&source, &wanted, false).unwrap(), Placed::Copied);
        assert_eq!(names(wanted.parent().unwrap()), ["a.NEF"]);
        assert!(!companion.exists());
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
