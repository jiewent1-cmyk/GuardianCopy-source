//! Turns templates like "{日期}/{项目}/{相机}_{卡号}" into folders and file names on the target.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::history::local_time;
use crate::core::source::{is_photo, SourceFile};

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rules {
    /// Empty: straight into the target folder.
    pub folder: String,
    /// Empty: files keep their names.
    pub rename: String,
}

/// What the placeholders stand for in one task.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Values {
    pub date: String,
    pub project: String,
    pub camera: String,
    pub card: String,
    pub volume: String,
}

const SHOT_DATE: &str = "{拍摄日期}";

/// Where each file goes, relative to the target. The folders of the card are kept inside.
pub fn destinations(files: &[SourceFile], rules: &Rules, values: &Values) -> Result<Vec<PathBuf>, String> {
    let renames = !rules.rename.trim().is_empty();
    if renames && !rules.rename.contains("{原名}") && !rules.rename.contains("{序号}") {
        return Err("改名规则里要有 {原名} 或 {序号}，否则文件会重名".to_string());
    }
    // A RAW, its JPEG and its sidecar share one number, so they stay together.
    let mut numbers: HashMap<PathBuf, usize> = HashMap::new();
    for file in files.iter().filter(|f| is_photo(&f.relative)) {
        let next = numbers.len() + 1;
        numbers.entry(file.relative.with_extension("")).or_insert(next);
    }

    let mut seen = HashSet::new();
    let mut result = Vec::with_capacity(files.len());
    for file in files {
        let shot = file.modified.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        let shot = shot.map_or_else(|| "未知日期".to_string(), |d| day(&local_time(d.as_secs())));
        let mut path = folder(&rules.folder, values, &shot)?;
        path.push(&file.relative);
        // Video folders have a fixed structure with links by name, so only photos are renamed.
        let number = numbers.get(&file.relative.with_extension("")).filter(|_| renames);
        if let Some(number) = number {
            let stem = file.relative.file_stem().unwrap_or_default().to_string_lossy();
            let name = rules.rename.replace(SHOT_DATE, &shot).replace("{序号}", &format!("{number:04}"));
            // Last, because a file name may look like a placeholder.
            let parts: Result<Vec<String>, String> = name.split("{原名}").map(|part| fill(part, values)).collect();
            let mut name = clean(&parts?.join(&stem));
            if name.is_empty() {
                return Err("改名后文件名是空的".to_string());
            }
            if let Some(extension) = file.relative.extension() {
                name = format!("{name}.{}", extension.to_string_lossy());
            }
            path.set_file_name(name);
        }
        // Most drives do not tell upper from lower case.
        if !seen.insert(path.to_string_lossy().to_lowercase()) {
            return Err(format!("改名后有文件重名：{}", path.display()));
        }
        result.push(path);
    }
    Ok(result)
}

/// The part of the folder that all files of the task share.
pub fn common_folder(rules: &Rules, values: &Values) -> Result<PathBuf, String> {
    let shared: Vec<&str> = rules.folder.split('/').take_while(|part| !part.contains(SHOT_DATE)).collect();
    folder(&shared.join("/"), values, "")
}

/// "2026-12-23 09:05" is on "2026-12-23".
pub fn day(time: &str) -> String {
    time.split(' ').next().unwrap_or_default().to_string()
}

fn folder(template: &str, values: &Values, shot: &str) -> Result<PathBuf, String> {
    let mut path = PathBuf::new();
    for part in template.split('/').filter(|part| !part.trim().is_empty()) {
        let name = clean(&fill(&part.replace(SHOT_DATE, shot), values)?);
        if !matches!(Path::new(&name).components().next(), Some(Component::Normal(_))) {
            return Err(format!("文件夹名无效：{part}"));
        }
        path.push(name);
    }
    Ok(path)
}

fn fill(template: &str, values: &Values) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once('{') {
        let (name, tail) = after.split_once('}').ok_or("规则里的 { 没有配对的 }")?;
        let value = match name {
            "日期" => &values.date,
            "项目" => &values.project,
            "相机" => &values.camera,
            "卡号" => &values.card,
            "卡名" => &values.volume,
            _ => return Err(format!("不认识 {{{name}}}")),
        };
        if clean(value).is_empty() {
            return Err(format!("规则用到了{name}，请先填写{name}"));
        }
        out += before;
        out += &clean(value);
        rest = tail;
    }
    Ok(out + rest)
}

/// Leaves out what a file name cannot have on some drive.
fn clean(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if "/\\:*?\"<>|".contains(c) { '-' } else { c })
        .collect();
    name.trim().trim_start_matches('.').trim_end_matches(['.', ' ']).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn file(path: &str) -> SourceFile {
        let modified = Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        SourceFile { relative: path.into(), bytes: 1, modified }
    }

    fn values() -> Values {
        Values {
            date: "2026-12-23".into(),
            project: "张三/李四 婚礼".into(),
            camera: "NIKON Z 8".into(),
            card: "001".into(),
            volume: "EOS".into(),
        }
    }

    fn place(files: &[&str], folder: &str, rename: &str) -> Result<Vec<String>, String> {
        let files: Vec<SourceFile> = files.iter().map(|f| file(f)).collect();
        let rules = Rules { folder: folder.into(), rename: rename.into() };
        let paths = destinations(&files, &rules, &values())?;
        Ok(paths.iter().map(|p| p.display().to_string()).collect())
    }

    #[test]
    fn fills_in_folders_and_keeps_the_cards_own() {
        assert_eq!(place(&["DCIM/1.NEF"], "", "").unwrap(), ["DCIM/1.NEF"]);
        assert_eq!(
            place(&["DCIM/1.NEF"], "{日期}/{项目}/{相机}_{卡号}/", "").unwrap(),
            ["2026-12-23/张三-李四 婚礼/NIKON Z 8_001/DCIM/1.NEF"]
        );
        let by_day = place(&["1.NEF"], "{项目}/{拍摄日期}/x", "").unwrap();
        assert!(by_day[0].starts_with("张三-李四 婚礼/2023-11-1"), "{by_day:?}");
        let rules = Rules { folder: "{项目}/{拍摄日期}/x".into(), rename: String::new() };
        assert_eq!(common_folder(&rules, &values()).unwrap(), Path::new("张三-李四 婚礼"));
    }

    #[test]
    fn renames_photos_with_their_companions_and_leaves_videos() {
        let files = ["a/1.JPG", "a/1.NEF", "a/1.xmp", "a/2.NEF", "b/1.NEF", "v/C0001.MP4"];
        assert_eq!(
            place(&files, "", "{卡名}_{序号}").unwrap(),
            ["a/EOS_0001.JPG", "a/EOS_0001.NEF", "a/EOS_0001.xmp", "a/EOS_0002.NEF", "b/EOS_0003.NEF", "v/C0001.MP4"]
        );
        assert_eq!(place(&["{项目}.NEF"], "", "x_{原名}").unwrap(), ["x_{项目}.NEF"]);
    }

    #[test]
    fn refuses_rules_that_would_clash_or_escape() {
        for (folder, rename) in [("{没有}", ""), ("{日期", ""), ("a/../b", ""), ("..", ""), ("", "{项目}")] {
            assert!(place(&["1.NEF"], folder, rename).is_err(), "{folder} {rename}");
        }
        assert!(place(&["1.NEF", "x.txt", "X.TXT"], "", "").is_err());
        let empty = Values::default();
        assert!(folder("{项目}", &empty, "").unwrap_err().contains("请先填写项目"));
    }
}
