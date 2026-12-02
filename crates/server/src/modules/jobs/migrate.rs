//! 将旧版（基于 /etc/cron.d）的计划任务迁移到内置调度器。

use super::store::Store;
use crate::config::Paths;
use anyhow::{Context, Result};
use ops_proto::{Job, Schedule};
use serde::Deserialize;
use std::fs;

#[derive(Deserialize)]
struct OldTask {
    id: String,
    name: String,
    schedule: String,
    user: String,
    command: String,
    enabled: bool,
}

fn convert(old: OldTask) -> Job {
    let reboot = old.schedule == "@reboot";
    Job {
        id: old.id,
        name: old.name,
        description: if reboot {
            "原为开机执行任务，请重新设置调度方式".into()
        } else {
            String::new()
        },
        schedule: if reboot {
            Schedule::Manual
        } else {
            Schedule::Cron(old.schedule)
        },
        user: old.user,
        script: old.command,
        // cron 不限制执行时长
        timeout_secs: 0,
        enabled: old.enabled && !reboot,
        ..Job::default()
    }
}

pub fn legacy_cron(paths: &Paths, store: &Store, now: i64) -> Result<()> {
    let list = paths.data_dir.join("tasks.json");
    let data = match fs::read(&list) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("读取旧任务清单失败"),
    };
    let old: Vec<OldTask> = serde_json::from_slice(&data).context("旧任务清单损坏")?;
    // 必须先停掉系统 cron 中的条目，否则任务会被执行两次
    match fs::remove_file(&paths.cron_file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).context("无法删除旧的 cron 文件")
        }
        _ => {}
    }
    let count = old.len();
    for task in old {
        // 任务 id 会用作日志目录名
        if task.id.chars().all(|c| c.is_ascii_alphanumeric()) && !task.id.is_empty() {
            store.save_job(&convert(task), now)?;
        }
    }
    fs::rename(&list, list.with_extension("json.migrated"))?;
    let _ = fs::remove_dir_all(paths.data_dir.join("cron"));
    tracing::info!("已迁移 {count} 个旧版计划任务到内置调度器");
    Ok(())
}
