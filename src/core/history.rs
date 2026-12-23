//! Remembers finished tasks: one JSON object per line, only ever appended to.

use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::core::settings::write_whole;
use crate::core::verdict::Safety;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Seconds since 1970, when the task ended.
    pub ended: u64,
    pub source: String,
    /// Path, size and time of the first file, to recognise a card that was copied before.
    /// Only set when a whole volume was copied.
    pub first_file: Option<String>,
    pub files: usize,
    pub bytes: u64,
    pub targets: Vec<PathBuf>,
    pub seconds: u64,
    pub safety: Safety,
    pub detail: String,
    pub report: Option<PathBuf>,
    /// Date, project and card number used for the folder names.
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub card: String,
    /// An old backup was checked; nothing was copied.
    #[serde(default)]
    pub recheck: bool,
}

pub fn default_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join("Library/Application Support/GuardianCopy/history.jsonl"))
}

pub fn append(path: &Path, record: &Record) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new().create(true).read(true).append(true).open(path)?;
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    // A line that was cut off by a crash must not swallow this one.
    if file.metadata()?.len() > 0 {
        let mut last = [0];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last != *b"\n" {
            line.insert(0, '\n');
        }
    }
    file.write_all(line.as_bytes())?;
    file.sync_all()
}

/// All records, newest first. Lines that cannot be understood are left out.
pub fn load(path: &Path) -> std::io::Result<Vec<Record>> {
    let content = match fs::read(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        content => content?,
    };
    Ok(content.split(|b| *b == b'\n').rev().filter_map(|line| serde_json::from_slice(line).ok()).collect())
}

/// The number after the highest one used for this project on this day.
pub fn next_card(records: &[Record], date: &str, project: &str) -> String {
    let same = records.iter().filter(|r| !r.recheck && r.date == date && r.project == project);
    let highest = same.filter_map(|r| r.card.parse::<u32>().ok()).max().unwrap_or(0);
    format!("{:03}", highest.saturating_add(1))
}

/// Keeps which files of a card were copied, next to the history. `first` is the card's first file.
fn list_path(history: &Path, first: &str) -> PathBuf {
    let name = blake3::hash(first.as_bytes()).to_hex();
    history.with_file_name("cards").join(format!("{}.txt", &name[..32]))
}

/// Fingerprints of the files that were copied from this card before. Empty for a new card.
pub fn copied_files(history: &Path, first: &str) -> std::io::Result<HashSet<String>> {
    match fs::read_to_string(list_path(history, first)) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(HashSet::new()),
        content => Ok(content?.lines().map(str::to_string).collect()),
    }
}

pub fn add_copied_files(history: &Path, first: &str, files: Vec<String>) -> std::io::Result<()> {
    // An unreadable list only costs the "new" marks, so it is started again.
    let mut all = copied_files(history, first).unwrap_or_default();
    all.extend(files);
    let mut lines: Vec<String> = all.into_iter().collect();
    lines.sort();
    write_whole(&list_path(history, first), lines.join("\n").as_bytes())
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// "2026-12-23 09:05" in the local time zone.
pub fn local_time(seconds: u64) -> String {
    let seconds = seconds as libc::time_t;
    // SAFETY: tm is plain data, and localtime_r only writes to the struct it is given.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&seconds, &mut tm) }.is_null() {
        return "--".to_string();
    }
    format!("{}-{:02}-{:02} {:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_survive_a_line_that_was_cut_off() {
        let dir = std::env::temp_dir().join(format!("guardiancopy_history_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("sub/history.jsonl");
        assert!(load(&path).unwrap().is_empty());
        let record = |files| Record {
            ended: 1_700_000_000,
            source: "EOS \"数字\"\n".into(),
            first_file: Some("ab".into()),
            files,
            bytes: 5,
            targets: vec!["/Volumes/素材盘".into()],
            seconds: 1,
            safety: Safety::OneDisk,
            detail: "x".into(),
            report: None,
            date: "2026-12-23".into(),
            project: String::new(),
            card: "001".into(),
            recheck: false,
        };
        append(&path, &record(1)).unwrap();
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"ended\":12").unwrap();
        append(&path, &record(2)).unwrap();
        append(&path, &record(3)).unwrap();
        assert_eq!(load(&path).unwrap(), [record(3), record(2), record(1)]);
        assert_eq!(next_card(&[record(1)], "2026-12-23", ""), "002");
        assert_eq!(next_card(&[record(1)], "2026-12-24", ""), "001");
        add_copied_files(&path, "first", vec!["a".into(), "b".into()]).unwrap();
        add_copied_files(&path, "first", vec!["b".into(), "c".into()]).unwrap();
        assert_eq!(copied_files(&path, "first").unwrap().len(), 3);
        assert!(copied_files(&path, "other").unwrap().is_empty());
        // Records of 0.5 lack the newer fields.
        let old = r#"{"ended":1,"source":"x","first_file":null,"files":1,"bytes":1,"targets":[],"seconds":0,"safety":"Safe","detail":"","report":null}"#;
        assert!(serde_json::from_str::<Record>(old).is_ok());
        assert_eq!(local_time(1_700_000_000).len(), 16);
    }
}
