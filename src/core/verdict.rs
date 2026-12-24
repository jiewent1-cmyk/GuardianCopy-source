//! Answers the question behind every copy: may this card be formatted now?

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Safety {
    /// Everything is verified on at least two disks.
    Safe,
    /// Everything is verified, but one broken disk would lose it.
    OneDisk,
    /// Something is missing or could not be checked.
    Unsafe,
    /// Only a part was copied or checked, so nothing is known about the rest.
    FolderOnly,
}

/// What is known when a task ends.
#[derive(Debug, Default, Clone)]
pub struct Facts {
    pub name: String,
    /// The source was a whole volume, not just a folder on one.
    pub whole_volume: bool,
    pub failed: usize,
    pub unfinished: usize,
    pub unreadable: usize,
    /// A target was unplugged at the end, so its last files could not be checked.
    pub target_missing: bool,
    /// File names that may not have reached the disk.
    pub unflushed: bool,
    /// Differences between the card now and the list that was copied. `None` if it could not be read again.
    pub changed: Option<usize>,
    /// Different physical disks that surely hold a copy, the source's own disk not counted.
    pub disks: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub safety: Safety,
    pub title: String,
    pub detail: String,
}

pub fn judge(facts: &Facts) -> Verdict {
    let name = &facts.name;
    let mut problems = Vec::new();
    if facts.failed > 0 {
        problems.push(format!("{} 份拷贝失败", facts.failed));
    }
    if facts.unfinished > 0 {
        problems.push(format!("{} 个文件没拷完", facts.unfinished));
    }
    if facts.unreadable > 0 {
        problems.push(format!("{} 处读不了", facts.unreadable));
    }
    if facts.target_missing {
        problems.push("有目标盘断开，没能确认".to_string());
    }
    if facts.unflushed {
        problems.push("有文件名没能确认写入硬盘".to_string());
    }
    match facts.changed {
        // Not worth saying when the task did not get to the end anyway.
        None if problems.is_empty() => problems.push("结束时没能重新读取数据源做核对".to_string()),
        Some(n) if n > 0 => problems.push(format!("数据源里有 {n} 个文件在拷贝期间变了")),
        _ => {}
    }
    if facts.disks == 0 && problems.is_empty() {
        problems.push("没有备份能确认在另一块盘上".to_string());
    }

    let (safety, title, detail) = if !problems.is_empty() {
        let title = if facts.whole_volume { format!("先别格式化 {name}") } else { format!("{name} 没有完整备份") };
        (Safety::Unsafe, title, problems.join("；"))
    } else if !facts.whole_volume {
        let detail = "只拷了这个文件夹，同一张卡上的其他内容没有检查，格式化前请另外确认";
        (Safety::FolderOnly, format!("{name} 已备份"), detail.to_string())
    } else if facts.disks == 1 {
        let detail = "全部内容已校验，但能确认的备份只在一块盘上。建议再加一块盘拷一次，然后再格式化";
        (Safety::OneDisk, format!("{name} 只有一份备份"), detail.to_string())
    } else {
        let detail = format!("全部内容已校验，备份在 {} 块不同的盘上", facts.disks);
        (Safety::Safe, format!("可以格式化 {name}"), detail)
    };
    Verdict { safety, title, detail }
}

/// What is known after an old backup was checked again.
#[derive(Debug, Default, Clone)]
pub struct Recheck {
    pub name: String,
    pub files: usize,
    pub damaged: usize,
    pub unfinished: usize,
    pub unlisted: usize,
    pub broken_lists: usize,
}

pub fn judge_recheck(facts: &Recheck) -> Verdict {
    let name = &facts.name;
    let mut remarks = Vec::new();
    if facts.unfinished > 0 {
        remarks.push(format!("还有 {} 个文件没查", facts.unfinished));
    }
    if facts.broken_lists > 0 {
        remarks.push(format!("清单里有 {} 处读不了，可能有文件没查到", facts.broken_lists));
    }
    let complete = remarks.is_empty();
    if facts.unlisted > 0 {
        remarks.push(format!("另有 {} 处内容不在清单里或读不了，没有检查", facts.unlisted));
    }
    let checked = facts.files - facts.unfinished;
    let (safety, title) = if facts.damaged > 0 {
        remarks.insert(0, "请从其他备份恢复，报告开头列出了这些文件".to_string());
        (Safety::Unsafe, format!("{name} 有 {} 个文件损坏或缺失", facts.damaged))
    } else if !complete {
        (Safety::Unsafe, format!("{name} 没有查完"))
    } else {
        remarks.insert(0, format!("{checked} 个文件和拷贝时一样"));
        match facts.unlisted {
            0 => (Safety::Safe, format!("{name} 完好")),
            _ => (Safety::FolderOnly, format!("{name} 只查了清单里的文件")),
        }
    };
    Verdict { safety, title, detail: remarks.join("；") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> Facts {
        Facts { name: "CARD".into(), whole_volume: true, changed: Some(0), disks: 2, ..Default::default() }
    }

    #[test]
    fn only_a_complete_copy_on_two_disks_is_safe() {
        assert_eq!(judge(&good()).safety, Safety::Safe);
        assert_eq!(judge(&Facts { disks: 1, ..good() }).safety, Safety::OneDisk);
        assert_eq!(judge(&Facts { whole_volume: false, ..good() }).safety, Safety::FolderOnly);
    }

    #[test]
    fn a_recheck_is_only_good_when_every_file_was_seen() {
        let good = Recheck { name: "盘".into(), files: 3, ..Default::default() };
        assert_eq!(judge_recheck(&good).safety, Safety::Safe);
        let partly = judge_recheck(&Recheck { unlisted: 1, ..good.clone() });
        assert_eq!(partly.safety, Safety::FolderOnly);
        assert!(partly.detail.contains("没有检查") && !partly.title.contains("完好"));
        for facts in [
            Recheck { damaged: 1, ..good.clone() },
            Recheck { unfinished: 1, ..good.clone() },
            Recheck { broken_lists: 1, ..good.clone() },
        ] {
            assert_eq!(judge_recheck(&facts).safety, Safety::Unsafe, "{facts:?}");
        }
    }

    #[test]
    fn any_gap_makes_it_unsafe() {
        for facts in [
            Facts { failed: 1, ..good() },
            Facts { unfinished: 1, ..good() },
            Facts { unreadable: 1, ..good() },
            Facts { target_missing: true, ..good() },
            Facts { unflushed: true, ..good() },
            Facts { changed: Some(1), ..good() },
            Facts { changed: None, ..good() },
            Facts { disks: 0, ..good() },
            Facts { failed: 1, whole_volume: false, ..good() },
        ] {
            let verdict = judge(&facts);
            assert_eq!(verdict.safety, Safety::Unsafe, "{facts:?}");
            assert!(!verdict.detail.is_empty() && !verdict.title.contains("可以"));
        }
    }
}
