//! 只读查看系统 crontab。任务调度见 `jobs` 模块。

use super::Context;
use anyhow::Result;
use std::fs;
use std::path::PathBuf;

/// 只读展示系统中已有的其他计划任务
pub fn system(ctx: &Context) -> Result<String> {
    let mut files = vec![PathBuf::from("/etc/crontab")];
    for dir in ["/etc/cron.d", "/var/spool/cron", "/var/spool/cron/crontabs"] {
        files.extend(
            fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path()),
        );
    }
    files.sort();
    let mut out = String::new();
    for f in files {
        if f == ctx.paths.cron_file || !f.is_file() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&f) else {
            continue;
        };
        let body: Vec<&str> = text
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
            .collect();
        if !body.is_empty() {
            out.push_str(&format!(
                "===== {} =====\n{}\n\n",
                f.display(),
                body.join("\n")
            ));
        }
        if out.len() > 512 * 1024 {
            break;
        }
    }
    if out.is_empty() {
        out.push_str("没有发现其他计划任务");
    }
    Ok(out)
}
