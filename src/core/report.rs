//! Writes what happened in a task as PDF and as plain text.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::core::pdf::{write_pdf, Column, Doc, Row, Tone};
use crate::core::settings::write_whole;
use crate::core::verdict::{Safety, Verdict};

pub struct Line {
    pub status: &'static str,
    pub tone: Option<Tone>,
    pub path: String,
    pub bytes: u64,
    pub blake3: String,
    pub remark: String,
}

pub struct Report {
    pub title: String,
    pub verdict: Verdict,
    pub facts: Vec<(String, String)>,
    /// Problems that belong to no single file.
    pub notes: Vec<String>,
    pub lines: Vec<Line>,
}

/// Writes `stem.txt` and `stem.pdf`. Returns the PDF, or the text if there is no PDF.
/// The text comes first because it hardly ever fails.
pub fn write(directory: &Path, stem: &str, report: &Report) -> std::io::Result<(PathBuf, Option<String>)> {
    let text = directory.join(format!("{stem}.txt"));
    write_whole(&text, build_text(report).as_bytes())?;
    let pdf = directory.join(format!("{stem}.pdf"));
    Ok(match write_pdf(&pdf, &build_doc(report)) {
        Ok(()) => (pdf, None),
        Err(err) => (text, Some(err.to_string())),
    })
}

/// A name that no report in any of the folders has yet.
pub fn free_stem(directories: &[PathBuf], wanted: &str) -> String {
    let taken = |stem: &str| {
        let used = |d: &PathBuf| ["json", "txt", "pdf"].iter().any(|e| d.join(format!("{stem}.{e}")).exists());
        directories.iter().any(used)
    };
    let numbered = (2..).map(|n| format!("{wanted}_{n}"));
    std::iter::once(wanted.to_string()).chain(numbered).find(|stem| !taken(stem)).unwrap_or_default()
}

/// A damaged file must not hide on page 80. The order is kept otherwise.
fn problems_first(lines: &[Line]) -> Vec<&Line> {
    let (mut sorted, fine): (Vec<&Line>, Vec<&Line>) = lines.iter().partition(|line| line.tone.is_some());
    sorted.extend(fine);
    sorted
}

fn build_text(report: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}\n", report.title);
    let _ = writeln!(out, "结论: {}（{}）", report.verdict.title, report.verdict.detail);
    for (label, value) in &report.facts {
        let _ = writeln!(out, "{label}: {value}");
    }
    for note in &report.notes {
        let _ = writeln!(out, "注意: {note}");
    }
    let _ = writeln!(out, "\n状态\t文件\t字节\tBLAKE3\t说明");
    for line in problems_first(&report.lines) {
        let _ = writeln!(out, "{}\t{}\t{}\t{}\t{}", line.status, line.path, line.bytes, line.blake3, line.remark);
    }
    out
}

fn build_doc(report: &Report) -> Doc {
    let column = |title: &str, weight, mono| Column { title: title.to_string(), weight, mono };
    let rows = problems_first(&report.lines).into_iter().map(|line| {
        let path = if line.remark.is_empty() { line.path.clone() } else { format!("{}\n{}", line.path, line.remark) };
        Row { cells: vec![line.status.to_string(), path, bytes_text(line.bytes), line.blake3.clone()], tone: line.tone }
    });
    Doc {
        title: report.title.clone(),
        headline: report.verdict.title.clone(),
        detail: report.verdict.detail.clone(),
        tone: match report.verdict.safety {
            Safety::Safe => Tone::Good,
            Safety::OneDisk | Safety::FolderOnly => Tone::Warn,
            Safety::Unsafe => Tone::Bad,
        },
        facts: report.facts.clone(),
        notes: report.notes.clone(),
        columns: vec![column("状态", 0.09, false), column("文件", 0.44, false), column("大小", 0.11, false), column("BLAKE3", 0.36, true)],
        rows: rows.collect(),
        footer: format!("GuardianCopy 卫士拷贝 {}", env!("CARGO_PKG_VERSION")),
    }
}

/// Decimal units, like Finder and the capacity printed on memory cards.
pub fn bytes_text(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < units.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    let digits = if unit == 0 || value >= 100.0 { 0 } else if value >= 10.0 { 1 } else { 2 };
    format!("{value:.digits$} {}", units[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_both_files_and_never_reuses_a_name() {
        let directory = std::env::temp_dir().join(format!("guardiancopy_report_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let verdict = Verdict { safety: Safety::Unsafe, title: "先别格式化 CARD".into(), detail: "1 处读不了".into() };
        let line = |path: &str, tone| Line {
            status: "",
            tone,
            path: path.into(),
            bytes: 5,
            blake3: "ab".repeat(32),
            remark: String::new(),
        };
        let facts = vec![("数据源".to_string(), "/Volumes/CARD".to_string())];
        let report = Report { title: "报告".into(), verdict, facts, notes: vec!["DCIM/locked".into()], lines: vec![line("1.NEF", None), line("2.NEF", Some(Tone::Bad))] };
        let folders = [directory.clone()];
        assert_eq!(free_stem(&folders, "a"), "a");
        let (path, problem) = write(&directory, "a", &report).unwrap();
        assert_eq!((path, problem), (directory.join("a.pdf"), None));
        let text = std::fs::read_to_string(directory.join("a.txt")).unwrap();
        for part in ["先别格式化 CARD", "DCIM/locked", &"ab".repeat(32)] {
            assert!(text.contains(part));
        }
        assert!(text.find("2.NEF") < text.find("1.NEF"), "problems come first");
        assert!(std::fs::read(directory.join("a.pdf")).unwrap().starts_with(b"%PDF"));
        assert_eq!(free_stem(&folders, "a"), "a_2");
    }
}
