use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod core;

use core::report::{write_audit_report, AuditReportInput};
use core::resilient::{
    execute_jobs_with_retry, execute_multi_target_copy_with_retry_cancelable, FileCopyJob,
    FileCopyOutcome, FileCopyStatus, RetryConfig,
};

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    let ui = MainWindow::new()?;
    ui.set_version_text(format!("v{}", env!("CARGO_PKG_VERSION")).into());
    let target_paths: Rc<RefCell<Vec<slint::SharedString>>> = Rc::new(RefCell::new(Vec::new()));
    let cancel_flag = Arc::new(AtomicBool::new(false));

    {
        let ui_weak = ui.as_weak();
        ui.on_choose_source(move || {
            if let Some(path) = rfd::FileDialog::new().pick_folder() {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_source_path(path.display().to_string().into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let targets = Rc::clone(&target_paths);
        ui.on_add_target(move || {
            if let Some(path) = rfd::FileDialog::new().pick_folder() {
                let path_text = path.display().to_string();
                let mut state = targets.borrow_mut();
                if !state.iter().any(|p| p.as_str() == path_text) {
                    state.push(path_text.into());
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_target_paths(state.as_slice().into());
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let targets = Rc::clone(&target_paths);
        ui.on_remove_target(move |index| {
            let mut state = targets.borrow_mut();
            let idx = usize::try_from(index).unwrap_or(usize::MAX);
            if idx < state.len() {
                state.remove(idx);
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_target_paths(state.as_slice().into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let targets = Rc::clone(&target_paths);
        let cancel_for_start = Arc::clone(&cancel_flag);
        ui.on_start_copy(move || {
            let source = if let Some(ui) = ui_weak.upgrade() {
                ui.get_source_path().to_string()
            } else {
                return;
            };

            let selected_targets: Vec<String> = targets
                .borrow()
                .iter()
                .map(|s| s.as_str().to_string())
                .collect();

            if selected_targets.is_empty() || source.is_empty() {
                return;
            }

            if let Some(ui) = ui_weak.upgrade() {
                ui.set_is_copying(true);
                ui.set_status_text("正在准备任务...".into());
                ui.set_speed_text("0 B/s".into());
                ui.set_eta_text("--".into());
                ui.set_hash_status_text("待计算".into());
                ui.set_error_count(0);
                ui.set_progress_ratio(0.0);
                ui.set_progress_line_text(build_cli_progress_line(0.0).into());
                ui.set_terminal_line("扫描目录并建立拷贝计划...".into());
            }

            cancel_for_start.store(false, Ordering::Relaxed);
            let weak_for_thread = ui_weak.clone();
            let cancel_for_thread = Arc::clone(&cancel_for_start);
            std::thread::spawn(move || {
                run_copy_task(source, selected_targets, weak_for_thread, cancel_for_thread);
            });
        });
    }

    {
        let ui_weak = ui.as_weak();
        let cancel_for_button = Arc::clone(&cancel_flag);
        ui.on_cancel_copy(move || {
            cancel_for_button.store(true, Ordering::Relaxed);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_terminal_line("收到中断请求，正在安全停止...".into());
                ui.set_status_text("正在中断任务...".into());
            }
        });
    }

    ui.run()
}

fn run_copy_task(
    source_root: String,
    target_roots: Vec<String>,
    ui_weak: slint::Weak<MainWindow>,
    cancel_flag: Arc<AtomicBool>,
) {
    let source_root = PathBuf::from(source_root);
    if !source_root.is_dir() {
        update_ui(&ui_weak, |ui| {
            ui.set_status_text("源路径不是有效目录".into());
            ui.set_is_copying(false);
        });
        return;
    }

    let source_files = match collect_files_recursively(&source_root) {
        Ok(files) => files,
        Err(err) => {
            let message = format!("扫描源目录失败: {err}");
            update_ui(&ui_weak, move |ui| {
                ui.set_status_text(message.into());
                ui.set_is_copying(false);
            });
            return;
        }
    };

    if source_files.is_empty() {
        update_ui(&ui_weak, |ui| {
            ui.set_status_text("源目录中没有可拷贝文件".into());
            ui.set_is_copying(false);
        });
        return;
    }

    let total_files = source_files.len();
    let total_bytes = source_files
        .iter()
        .filter_map(|file| fs::metadata(file).ok().map(|m| m.len()))
        .sum::<u64>();
    let target_roots: Vec<PathBuf> = target_roots.into_iter().map(PathBuf::from).collect();

    let mut processed_files = 0usize;
    let mut processed_bytes = 0u64;
    let mut matched_count = 0usize;
    let mut mismatch_count = 0usize;
    let mut error_count = 0i32;
    let mut all_outcomes: Vec<FileCopyOutcome> = Vec::new();
    let start = Instant::now();

    for file in source_files {
        if cancel_flag.load(Ordering::Relaxed) {
            update_ui(&ui_weak, |ui| {
                ui.set_terminal_line("任务已被用户中断".into());
            });
            break;
        }

        let relative = match file.strip_prefix(&source_root) {
            Ok(p) => p.to_path_buf(),
            Err(_) => file.clone(),
        };

        let mut destination_files = Vec::with_capacity(target_roots.len());
        for target_root in &target_roots {
            let destination = target_root.join(&relative);
            if let Some(parent) = destination.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    error_count += 1;
                    mismatch_count += 1;
                    let error_count_value = error_count;
                    let message = format!("创建目标目录失败: {} ({err})", parent.display());
                    all_outcomes.push(FileCopyOutcome {
                        source: file.clone(),
                        destination: destination.clone(),
                        status: FileCopyStatus::FailedAndSkipped,
                        attempts: 1,
                        verification_passed: false,
                        last_error: Some(message.clone()),
                    });
                    update_ui(&ui_weak, move |ui| {
                        ui.set_error_count(error_count_value);
                        ui.set_status_text(message.into());
                        ui.set_terminal_line("mkdir failed -> skip".into());
                    });
                    continue;
                }
            }
            destination_files.push(destination);
        }

        if destination_files.is_empty() {
            processed_files += 1;
            continue;
        }

        let config = RetryConfig::default();
        let batch = if destination_files.len() == 1 {
            let jobs = vec![FileCopyJob {
                source: file.clone(),
                destination: destination_files[0].clone(),
            }];
            execute_jobs_with_retry(&jobs, &config)
        } else {
            execute_multi_target_copy_with_retry_cancelable(
                &file,
                &destination_files,
                &config,
                Some(Arc::clone(&cancel_flag)),
            )
        };
        all_outcomes.extend(batch.files.clone());
        matched_count += batch.succeeded_files;
        mismatch_count += batch.skipped_files;
        error_count += i32::try_from(batch.skipped_files).unwrap_or(i32::MAX);
        processed_files += 1;
        processed_bytes += fs::metadata(&file).map(|m| m.len()).unwrap_or(0);

        let elapsed = start.elapsed().max(Duration::from_millis(1));
        let speed = (processed_bytes as f64) / elapsed.as_secs_f64();
        let remaining_bytes = total_bytes.saturating_sub(processed_bytes);
        let eta_seconds = if speed > 0.0 {
            (remaining_bytes as f64 / speed).round() as u64
        } else {
            0
        };

        let progress_text = format!(
            "处理中 ({processed_files}/{total_files}): {}",
            relative.display()
        );
        let speed_text = format!("{}/s", human_readable_bytes(speed as u64));
        let eta_text = human_readable_duration(eta_seconds);
        let hash_text = format!("匹配 {} | 失败 {}", matched_count, mismatch_count);
        let error_count_value = error_count;
        let total_jobs_estimate = total_files.saturating_mul(target_roots.len()).max(1);
        let jobs_done = matched_count + mismatch_count;
        let progress_ratio = (jobs_done as f32 / total_jobs_estimate as f32).clamp(0.0, 1.0);
        let progress_line = build_cli_progress_line(progress_ratio);
        let terminal_line = format!(
            "{} | {}/{} files | {}",
            relative.display(),
            processed_files,
            total_files,
            speed_text
        );

        update_ui(&ui_weak, move |ui| {
            ui.set_status_text(progress_text.into());
            ui.set_speed_text(speed_text.into());
            ui.set_eta_text(eta_text.into());
            ui.set_hash_status_text(hash_text.into());
            ui.set_error_count(error_count_value);
            ui.set_progress_ratio(progress_ratio);
            ui.set_progress_line_text(progress_line.into());
            ui.set_terminal_line(terminal_line.into());
        });
    }

    let interrupted = cancel_flag.load(Ordering::Relaxed);
    let done_message = if interrupted {
        format!(
            "任务已中断：已处理文件 {} 个，匹配 {}，失败 {}",
            processed_files, matched_count, mismatch_count
        )
    } else {
        format!(
            "任务完成：文件 {} 个，匹配 {}，失败 {}",
            total_files, matched_count, mismatch_count
        )
    };
    let elapsed = start.elapsed();
    let report_output_dir = source_root.join(".guardiancopy-reports");
    let report_input = AuditReportInput {
        source_root: source_root.clone(),
        target_roots: target_roots.clone(),
        total_source_files: total_files,
        total_target_jobs: all_outcomes.len(),
        succeeded_jobs: matched_count,
        failed_jobs: mismatch_count,
        bytes_processed: processed_bytes,
        elapsed,
        outcomes: all_outcomes,
    };
    let report_result = write_audit_report(&report_output_dir, &report_input);
    update_ui(&ui_weak, move |ui| {
        let final_message = match report_result {
            Ok(paths) => format!(
                "{done_message}，报告已导出: {} / {}",
                paths.markdown.display(),
                paths.text.display()
            ),
            Err(err) => format!("{done_message}，报告导出失败: {err}"),
        };
        ui.set_status_text(final_message.into());
        ui.set_eta_text("0s".into());
        ui.set_progress_ratio(1.0);
        ui.set_progress_line_text(build_cli_progress_line(1.0).into());
        ui.set_terminal_line(if interrupted {
            "任务已中断并保存审计报告".into()
        } else {
            "任务执行完成，审计报告已生成".into()
        });
        ui.set_is_copying(false);
    });
}

fn collect_files_recursively(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(current)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                files.push(path);
            }
        }
    }

    files.sort();
    Ok(files)
}

fn update_ui(ui_weak: &slint::Weak<MainWindow>, f: impl FnOnce(&MainWindow) + Send + 'static) {
    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            f(&ui);
        }
    });
}

fn human_readable_bytes(bytes: u64) -> String {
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

fn human_readable_duration(seconds: u64) -> String {
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    let remain_seconds = seconds % 60;
    if minutes < 60 {
        return format!("{minutes}m {remain_seconds}s");
    }
    let hours = minutes / 60;
    let remain_minutes = minutes % 60;
    format!("{hours}h {remain_minutes}m")
}

fn build_cli_progress_line(ratio: f32) -> String {
    let clamped = ratio.clamp(0.0, 1.0);
    let total = 30usize;
    let filled = (clamped * total as f32).round() as usize;
    let bar = format!(
        "{}{}",
        "#".repeat(filled.min(total)),
        "-".repeat(total.saturating_sub(filled.min(total)))
    );
    format!("[{bar}] {:>6.2}%", clamped * 100.0)
}
