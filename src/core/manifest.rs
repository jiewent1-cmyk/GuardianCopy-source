//! The list of copied files with their hashes that is kept on every target, so that the
//! copies can be checked again years later.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::core::safe_path::{read_list, ALL_LISTS};
use crate::core::settings::write_whole;
use crate::core::source::{is_clutter, is_own_report, scan, SourceFile, REPORT_DIR};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative to the target folder.
    pub path: PathBuf,
    pub bytes: u64,
    /// Seconds since 1970.
    pub modified: Option<u64>,
    pub blake3: String,
    pub xxh128: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub created: u64,
    pub source: String,
    pub files: Vec<Entry>,
}

pub fn save(path: &Path, manifest: &Manifest) -> std::io::Result<()> {
    write_whole(path, &serde_json::to_vec(manifest)?)
}

/// What a backup folder should contain.
#[derive(Debug, Default)]
pub struct Expected {
    /// Relative to the chosen folder, sorted by path.
    pub files: Vec<SourceFile>,
    /// BLAKE3 of each of them.
    pub hashes: Vec<String>,
    /// Files in the folder that no list mentions, and places that could not be looked into.
    pub unlisted: usize,
    /// Lists that could not be read, with the reason.
    pub broken: Vec<String>,
}

/// Collects the lists for `folder`, which may be the target itself or a folder inside. Every folder
/// above it can have lists: the nearest ones alone may know only a part of the files.
/// `keep_going` may stop it, which gives `None`.
pub fn expected(folder: &Path, mut keep_going: impl FnMut() -> bool) -> std::io::Result<Option<Expected>> {
    let folder = folder.canonicalize()?;
    let mut result = Expected::default();
    // With the place of `folder` inside the target that the list belongs to.
    let mut lists: Vec<(Manifest, &Path)> = Vec::new();
    let mut any = false;
    let mut left = ALL_LISTS;
    for root in folder.ancestors() {
        let reports = root.join(REPORT_DIR);
        if !fs::symlink_metadata(&reports).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        any = true;
        let inside = folder.strip_prefix(root).unwrap_or(Path::new(""));
        for item in fs::read_dir(reports)? {
            let path = item?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with('.') || path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            match read_list(&path, &mut left).and_then(|content| Ok(serde_json::from_slice(&content)?)) {
                Ok(list) => lists.push((list, inside)),
                Err(err) => result.broken.push(format!("{name}（{err}）")),
            }
        }
    }
    if !any {
        let message = "这里没有拷卡清单。只能复查 0.7 及以后版本拷贝的文件夹";
        return Err(std::io::Error::new(ErrorKind::NotFound, message));
    }
    // The newest list wins when a file is in several.
    lists.sort_by_key(|(list, _)| list.created);
    let mut entries: BTreeMap<PathBuf, Entry> = BTreeMap::new();
    for (list, inside) in lists {
        for entry in list.files {
            if let Ok(relative) = entry.path.strip_prefix(inside) {
                entries.insert(relative.to_path_buf(), entry);
            }
        }
    }
    for (relative, entry) in entries {
        // Lists come from the drive, so they are not trusted to stay inside the folder.
        if !relative.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
            result.broken.push(format!("清单里的路径无效：{}", entry.path.display()));
            continue;
        }
        let modified = entry.modified.and_then(|s| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(s)));
        result.files.push(SourceFile { relative, bytes: entry.bytes, modified });
        result.hashes.push(entry.blake3);
    }
    let Some(found) = scan(&folder, |_, _| keep_going())? else { return Ok(None) };
    let listed = |f: &SourceFile| result.files.binary_search_by(|e| e.relative.cmp(&f.relative)).is_ok();
    let own = |f: &SourceFile| {
        let within = |name: &str| f.relative.components().any(|c| c.as_os_str() == name);
        is_clutter(&f.relative) || within("ascmhl") || (within(REPORT_DIR) && is_own_report(&f.relative))
    };
    result.unlisted = found.files.iter().filter(|f| !own(f) && !listed(f)).count() + found.unreadable.len();
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_list_counts_and_subfolders_can_be_chosen() {
        let root = std::env::temp_dir().join(format!("guardiancopy_manifest_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a/b")).unwrap();
        for file in ["a/b/1", "a/2", "3", "a/new"] {
            fs::write(root.join(file), b"x").unwrap();
        }
        assert!(expected(&root, || true).is_err());
        let entry = |path: &str, hash: &str| Entry {
            path: path.into(),
            bytes: 1,
            modified: Some(5),
            blake3: hash.into(),
            xxh128: String::new(),
        };
        let list = |created, files| Manifest { created, source: "card".into(), files };
        let reports = root.join(REPORT_DIR);
        save(&reports.join("z.json"), &list(1, vec![entry("a/2", "old"), entry("3", "c")])).unwrap();
        save(&reports.join("a.json"), &list(2, vec![entry("a/2", "new"), entry("a/b/1", "a"), entry("../x", "")])).unwrap();
        fs::write(reports.join("bad.json"), b"[").unwrap();

        let all = expected(&root, || true).unwrap().unwrap();
        assert_eq!(all.hashes, ["c", "new", "a"]);
        assert_eq!((all.unlisted, all.broken.len()), (1, 2));
        let part = expected(&root.join("a"), || true).unwrap().unwrap();
        let names: Vec<_> = part.files.iter().map(|f| f.relative.to_str().unwrap()).collect();
        assert_eq!(names, ["2", "b/1"]);
        assert!(expected(&root, || false).unwrap().is_none());

        // A folder with a list of its own does not hide what the list above knows.
        save(&root.join("a").join(REPORT_DIR).join("x.json"), &list(3, vec![entry("new", "n")])).unwrap();
        let part = expected(&root.join("a"), || true).unwrap().unwrap();
        assert_eq!(part.hashes, ["new", "a", "n"]);
        assert_eq!(part.unlisted, 0);
    }

    #[test]
    fn hostile_lists_are_reported_and_do_not_stop_the_app() {
        let root = std::env::temp_dir().join(format!("guardiancopy_hostile_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let reports = root.join(REPORT_DIR);
        fs::create_dir_all(&reports).unwrap();
        let huge = br#"{"created":1,"source":"c","files":[{"path":"a","bytes":1,"modified":18446744073709551615,"blake3":"","xxh128":""}]}"#;
        fs::write(reports.join("huge.json"), huge).unwrap();
        std::os::unix::fs::symlink("/dev/zero", reports.join("endless.json")).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(reports.join("pipe.json")).status().unwrap().success());
        let found = expected(&root, || true).unwrap().unwrap();
        assert_eq!((found.files.len(), found.files[0].modified, found.broken.len()), (1, None, 2));
        // The links and pipes make the folder one that is not looked into.
        assert_eq!(found.unlisted, 1);
    }
}
