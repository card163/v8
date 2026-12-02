//! 保存任务前的校验与规范化。

use super::{runner, schedule};
use anyhow::{bail, Result};
use ops_proto::{Job, JobKind};
use std::collections::{HashMap, HashSet};

const MAX_SCRIPT: usize = 64 * 1024;
const METHODS: [&str; 5] = ["GET", "POST", "PUT", "DELETE", "HEAD"];

pub fn params(p: &str) -> Result<()> {
    if p.len() > 4096 || p.contains('\0') {
        bail!("参数过长或包含非法字符");
    }
    Ok(())
}

fn url(what: &str, value: &str) -> Result<()> {
    let ok = (value.starts_with("http://") || value.starts_with("https://"))
        && value.len() <= 2048
        && !value.chars().any(|c| c.is_whitespace() || c.is_control());
    if !ok {
        bail!("{what}需以 http:// 或 https:// 开头且不含空格");
    }
    Ok(())
}

fn header(line: &str) -> Result<()> {
    let Some((name, value)) = line.split_once(':') else {
        bail!("请求头需为 `名称: 值` 格式");
    };
    let name_ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
    if !name_ok || value.contains(['\r', '\n', '\0']) || line.len() > 4096 {
        bail!("请求头无效: {name:?}");
    }
    Ok(())
}

/// 子任务不能形成环，否则会无限触发
fn has_cycle(start: &str, children: &[String], all: &HashMap<&str, &Job>) -> bool {
    let mut stack: Vec<&str> = children.iter().map(String::as_str).collect();
    let mut seen = HashSet::new();
    while let Some(id) = stack.pop() {
        if id == start {
            return true;
        }
        if seen.insert(id) {
            if let Some(job) = all.get(id) {
                stack.extend(job.children.iter().map(String::as_str));
            }
        }
    }
    false
}

pub fn job(mut job: Job, existing: &HashMap<&str, &Job>) -> Result<Job> {
    if !job.id.is_empty() && !existing.contains_key(job.id.as_str()) {
        bail!("任务不存在");
    }
    job.name = job.name.trim().to_string();
    if job.name.is_empty()
        || job.name.chars().count() > 64
        || job.name.chars().any(char::is_control)
    {
        bail!("任务名称长度需为 1-64 个字符");
    }
    job.description = job.description.trim().to_string();
    if job.description.chars().count() > 256 {
        bail!("描述过长");
    }
    if let ops_proto::Schedule::Cron(text) = &mut job.schedule {
        *text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    schedule::compile(&job.schedule)?;
    if job.kind == JobKind::Backup {
        // 备份目录仅 root 可写，数据库也以 root 的套接字认证访问
        job.user = "root".into();
        job.backup.database = job.backup.database.trim().to_string();
        if !job.backup.database.is_empty() {
            crate::modules::mysql::validate_database(&job.backup.database)?;
        }
        if !(1..=365).contains(&job.backup.keep) {
            bail!("保留份数需在 1 到 365 之间");
        }
        job.params.clear();
    }
    runner::lookup_user(&job.user)?;
    match job.kind {
        JobKind::Backup => {}
        JobKind::Shell | JobKind::Python => {
            job.script = job.script.replace("\r\n", "\n").trim_end().to_string();
            if job.script.is_empty() || job.script.len() > MAX_SCRIPT || job.script.contains('\0') {
                bail!("脚本为空或超过 64 KB");
            }
        }
        JobKind::Http => {
            if !METHODS.contains(&job.http.method.as_str()) {
                bail!("不支持的请求方法");
            }
            url("请求地址", &job.http.url)?;
            job.http.headers.retain(|h| !h.trim().is_empty());
            if job.http.headers.len() > 20 {
                bail!("请求头最多 20 个");
            }
            job.http.headers.iter().try_for_each(|h| header(h))?;
            if job.http.body.len() > MAX_SCRIPT || job.http.body.contains('\0') {
                bail!("请求体超过 64 KB 或包含非法字符");
            }
        }
    }
    params(&job.params)?;
    if job.timeout_secs > 7 * 86400 {
        bail!("超时时间最长 7 天");
    }
    if job.retries > 5 {
        bail!("最多重试 5 次");
    }
    if job.retries > 0 && !(1..=86400).contains(&job.retry_interval_secs) {
        bail!("重试间隔需在 1 秒到 1 天之间");
    }
    let mut unique = HashSet::new();
    job.children.retain(|c| unique.insert(c.clone()));
    for child in &job.children {
        if !existing.contains_key(child.as_str()) {
            bail!("子任务不存在");
        }
    }
    if !job.id.is_empty() && has_cycle(&job.id, &job.children, existing) {
        bail!("子任务形成了循环触发");
    }
    job.alert_webhook = job.alert_webhook.trim().to_string();
    if !job.alert_webhook.is_empty() {
        url("告警地址", &job.alert_webhook)?;
    } else {
        job.notify_success = false;
    }
    Ok(job)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(id: &str, children: &[&str]) -> Job {
        Job {
            id: id.into(),
            name: "n".into(),
            script: "true".into(),
            user: super::super::tests::current_user(),
            children: children.iter().map(|s| s.to_string()).collect(),
            ..Job::default()
        }
    }

    #[test]
    fn rejects_cycles_and_bad_input() {
        let (a, b) = (base("a", &[]), base("b", &["a"]));
        let all: HashMap<&str, &Job> = [("a", &a), ("b", &b)].into();
        assert!(job(base("a", &["b"]), &all).is_err());
        assert!(job(base("a", &["a"]), &all).is_err());
        assert!(job(base("b", &["a"]), &all).is_ok());
        assert!(job(base("zz", &[]), &all).is_err());
        let mut http = base("", &[]);
        http.kind = JobKind::Http;
        http.http.url = "file:///etc/passwd".into();
        assert!(job(http.clone(), &all).is_err());
        http.http.url = "https://example.test/x".into();
        http.http.headers = vec!["@/etc/passwd".into()];
        assert!(job(http.clone(), &all).is_err());
        http.http.headers = vec!["X-Token: abc".into()];
        assert!(job(http, &all).is_ok());
        let mut backup = base("", &[]);
        backup.kind = JobKind::Backup;
        backup.script.clear();
        backup.user = "nobody".into();
        backup.notify_success = true;
        let saved = job(backup.clone(), &all).unwrap();
        assert_eq!(saved.user, "root");
        assert!(!saved.notify_success);
        backup.backup.database = "mysql".into();
        assert!(job(backup.clone(), &all).is_err());
        backup.backup.database = "a;b".into();
        assert!(job(backup.clone(), &all).is_err());
        backup.backup.database = "shop".into();
        backup.backup.keep = 0;
        assert!(job(backup, &all).is_err());
    }
}
