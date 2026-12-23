use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::placement::Placed;
use crate::core::resilient::{FileCopyOutcome, FileCopyStatus};

#[derive(Debug, Clone)]
pub struct AuditReportInput {
    pub source_root: PathBuf,
    pub target_roots: Vec<PathBuf>,
    pub total_source_files: usize,
    pub total_target_jobs: usize,
    pub succeeded_jobs: usize,
    pub failed_jobs: usize,
    pub bytes_processed: u64,
    pub elapsed: Duration,
    pub outcomes: Vec<FileCopyOutcome>,
    /// Source files that were never finished on every target.
    pub unfinished_files: usize,
    /// Places in the source that could not be read, with the reason.
    pub unreadable: Vec<String>,
    /// Whether the card may be formatted, and why.
    pub conclusion: String,
}

#[derive(Debug, Clone)]
pub struct AuditReportPaths {
    pub markdown: PathBuf,
    #[allow(dead_code)]
    pub text: PathBuf,
}

pub fn write_audit_report(
    output_dir: &Path,
    input: &AuditReportInput,
) -> Result<AuditReportPaths, std::io::Error> {
    std::fs::create_dir_all(output_dir)?;
    let stamp = unix_timestamp();

    let markdown_path = output_dir.join(format!("audit_report_{stamp}.md"));
    let text_path = output_dir.join(format!("audit_report_{stamp}.txt"));

    std::fs::write(&markdown_path, build_markdown(input))?;
    std::fs::write(&text_path, build_text(input))?;

    Ok(AuditReportPaths {
        markdown: markdown_path,
        text: text_path,
    })
}

fn build_markdown(input: &AuditReportInput) -> String {
    let mut out = String::new();
    let _ = writeln!(&mut out, "# GuardianCopy 审计报告");
    let _ = writeln!(&mut out);
    let _ = writeln!(&mut out, "**结论: {}**", input.conclusion);
    let _ = writeln!(&mut out);
    let _ = writeln!(&mut out, "## 任务摘要");
    let _ = writeln!(&mut out, "- 源目录: `{}`", input.source_root.display());
    let targets = input
        .target_roots
        .iter()
        .map(|p| format!("`{}`", p.display()))
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(&mut out, "- 目标目录: {targets}");
    let _ = writeln!(&mut out, "- 源文件数: {}", input.total_source_files);
    let _ = writeln!(&mut out, "- 目标任务数: {}", input.total_target_jobs);
    let _ = writeln!(&mut out, "- 成功: {}", input.succeeded_jobs);
    let _ = writeln!(&mut out, "- 失败: {}", input.failed_jobs);
    if input.unfinished_files > 0 {
        let _ = writeln!(&mut out, "- **未完成的文件: {}**", input.unfinished_files);
    }
    for place in &input.unreadable {
        let _ = writeln!(&mut out, "- **读不了，没有拷贝: {place}**");
    }
    let _ = writeln!(&mut out, "- 处理字节: {}", input.bytes_processed);
    let _ = writeln!(&mut out, "- 总耗时: {}", human_duration(input.elapsed));
    let _ = writeln!(
        &mut out,
        "- 平均吞吐: {}/s",
        human_bytes(average_bytes_per_second(input.bytes_processed, input.elapsed))
    );
    let _ = writeln!(&mut out);
    let _ = writeln!(&mut out, "## 详细结果");
    let _ = writeln!(&mut out);
    let _ = writeln!(&mut out, "| 状态 | 源文件 | 目标文件 | 尝试次数 | 说明 |");
    let _ = writeln!(&mut out, "|---|---|---|---:|---|");
    for outcome in &input.outcomes {
        let status = status_label(&outcome.status);
        let error = remark(outcome).replace('|', "/");
        let _ = writeln!(
            &mut out,
            "| {status} | `{}` | `{}` | {} | {} |",
            outcome.source.display(),
            outcome.destination.display(),
            outcome.attempts,
            error
        );
    }

    out
}

fn build_text(input: &AuditReportInput) -> String {
    let mut out = String::new();
    let _ = writeln!(&mut out, "GuardianCopy 审计报告");
    let _ = writeln!(&mut out, "======================");
    let _ = writeln!(&mut out, "结论: {}", input.conclusion);
    let _ = writeln!(&mut out, "源目录: {}", input.source_root.display());
    let _ = writeln!(
        &mut out,
        "目标目录: {}",
        input
            .target_roots
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let _ = writeln!(&mut out, "源文件数: {}", input.total_source_files);
    let _ = writeln!(&mut out, "目标任务数: {}", input.total_target_jobs);
    let _ = writeln!(&mut out, "成功: {}", input.succeeded_jobs);
    let _ = writeln!(&mut out, "失败: {}", input.failed_jobs);
    if input.unfinished_files > 0 {
        let _ = writeln!(&mut out, "未完成的文件: {}", input.unfinished_files);
    }
    for place in &input.unreadable {
        let _ = writeln!(&mut out, "读不了，没有拷贝: {place}");
    }
    let _ = writeln!(&mut out, "处理字节: {}", input.bytes_processed);
    let _ = writeln!(&mut out, "总耗时: {}", human_duration(input.elapsed));
    let _ = writeln!(
        &mut out,
        "平均吞吐: {}/s",
        human_bytes(average_bytes_per_second(input.bytes_processed, input.elapsed))
    );
    let _ = writeln!(&mut out);
    let _ = writeln!(&mut out, "详细结果:");
    for (index, outcome) in input.outcomes.iter().enumerate() {
        let _ = writeln!(
            &mut out,
            "{}. [{}] {} -> {} | attempts={} | {}",
            index + 1,
            status_label(&outcome.status),
            outcome.source.display(),
            outcome.destination.display(),
            outcome.attempts,
            remark(outcome)
        );
    }

    out
}

fn average_bytes_per_second(bytes: u64, elapsed: Duration) -> u64 {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        0
    } else {
        (bytes as f64 / secs) as u64
    }
}

fn remark(outcome: &FileCopyOutcome) -> &str {
    match (&outcome.last_error, &outcome.placed) {
        (Some(error), _) => error,
        (None, Placed::Copied) => "-",
        (None, Placed::Renamed(_)) => "目标有同名的不同文件，已改名保存",
        (None, Placed::AlreadyThere(_)) => "目标已有内容相同的文件，没有重复写入",
    }
}

fn status_label(status: &FileCopyStatus) -> &'static str {
    match status {
        FileCopyStatus::Succeeded => "OK",
        FileCopyStatus::FailedAndSkipped => "FAIL",
        FileCopyStatus::Cancelled => "CANCELLED",
    }
}

fn human_bytes(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, units[unit])
    } else {
        format!("{value:.2} {}", units[unit])
    }
}

fn human_duration(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    if total < 60 {
        return format!("{total}s");
    }
    let minutes = total / 60;
    let seconds = total % 60;
    if minutes < 60 {
        return format!("{minutes}m {seconds}s");
    }
    let hours = minutes / 60;
    let remain_minutes = minutes % 60;
    format!("{hours}h {remain_minutes}m")
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_markdown_and_text_reports() {
        let output_dir = std::env::temp_dir().join(format!("guardiancopy_report_{}", unix_timestamp()));
        let outcome = FileCopyOutcome {
            source: PathBuf::from("/tmp/src.bin"),
            destination: PathBuf::from("/tmp/dst.bin"),
            placed: Placed::Copied,
            status: FileCopyStatus::Succeeded,
            attempts: 1,
            last_error: None,
        };
        let input = AuditReportInput {
            source_root: PathBuf::from("/tmp/source"),
            target_roots: vec![PathBuf::from("/tmp/target-a")],
            total_source_files: 1,
            total_target_jobs: 1,
            succeeded_jobs: 1,
            failed_jobs: 0,
            bytes_processed: 1024,
            elapsed: Duration::from_secs(1),
            outcomes: vec![outcome],
            unfinished_files: 1,
            unreadable: vec!["DCIM/locked".to_string()],
            conclusion: "先别格式化 CARD".to_string(),
        };

        let paths = write_audit_report(&output_dir, &input).unwrap();
        assert!(std::fs::read_to_string(&paths.markdown).unwrap().contains("DCIM/locked"));
        assert!(std::fs::read_to_string(&paths.text).unwrap().contains("先别格式化 CARD"));
    }
}
