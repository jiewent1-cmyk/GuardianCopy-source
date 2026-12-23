//! The list of copied files with their hashes that is kept on every target, so that the
//! copies can be checked again years later.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::core::settings::write_whole;
use crate::core::source::{scan, SourceFile, REPORT_DIR};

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
    /// Files in the folder that no list mentions.
    pub unlisted: usize,
    /// Lists that could not be read, with the reason.
    pub broken: Vec<String>,
}

/// Collects the lists for `folder`, which may be the target itself or a folder inside.
/// `keep_going` may stop it, which gives `None`.
pub fn expected(folder: &Path, mut keep_going: impl FnMut() -> bool) -> std::io::Result<Option<Expected>> {
    let folder = folder.canonicalize()?;
    let Some(root) = folder.ancestors().find(|f| f.join(REPORT_DIR).is_dir()) else {
        let message = "这里没有拷卡清单。只能复查 0.7 及以后版本拷贝的文件夹";
        return Err(std::io::Error::new(ErrorKind::NotFound, message));
    };
    let inside = folder.strip_prefix(root).unwrap_or(Path::new(""));
    let mut result = Expected::default();
    let mut lists: Vec<Manifest> = Vec::new();
    for item in fs::read_dir(root.join(REPORT_DIR))? {
        let path = item?.path();
        let hidden = path.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
        if hidden || path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        match fs::read(&path).and_then(|content| Ok(serde_json::from_slice(&content)?)) {
            Ok(list) => lists.push(list),
            Err(err) => result.broken.push(format!("{}（{err}）", path.display())),
        }
    }
    // The newest list wins when a file is in several.
    lists.sort_by_key(|list| list.created);
    let entries: BTreeMap<PathBuf, Entry> =
        lists.into_iter().flat_map(|list| list.files).map(|entry| (entry.path.clone(), entry)).collect();
    for (path, entry) in entries {
        let Ok(relative) = path.strip_prefix(inside) else { continue };
        // Lists come from the drive, so they are not trusted to stay inside the folder.
        if !relative.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
            result.broken.push(format!("清单里的路径无效：{}", path.display()));
            continue;
        }
        let modified = entry.modified.map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s));
        result.files.push(SourceFile { relative: relative.to_path_buf(), bytes: entry.bytes, modified });
        result.hashes.push(entry.blake3);
    }
    let Some(found) = scan(&folder, |_, _| keep_going())? else { return Ok(None) };
    let listed = |f: &SourceFile| result.files.binary_search_by(|e| e.relative.cmp(&f.relative)).is_ok();
    let own = |f: &SourceFile| f.relative.components().any(|c| c.as_os_str() == "ascmhl");
    result.unlisted = found.files.iter().filter(|f| !own(f) && !listed(f)).count();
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
    }
}
