//! 查看系统 crontab，并把其中的计划任务迁移到任务调度（`jobs` 模块）。

use super::Context;
use crate::exec::{self, DEFAULT_TIMEOUT};
use crate::util;
use anyhow::{bail, Context as _, Result};
use ops_proto::{Blocking, CronEntry, Job, JobKind, Schedule};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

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

/// crontab 文件的格式
#[derive(Debug, Clone, PartialEq)]
pub enum Format {
    /// `/etc/crontab`、`/etc/cron.d/*`：第 6 列是用户
    System,
    /// 用户自己的 crontab：用户就是文件名
    User(String),
}

const MIGRATED: &str = "#opsd-migrated: ";
const SKIP_ENV: [&str; 4] = ["SHELL", "MAILTO", "LOGNAME", "HOME"];

fn candidate_files(ctx: &Context) -> Vec<(PathBuf, Format)> {
    let mut list = vec![(PathBuf::from("/etc/crontab"), Format::System)];
    let mut add = |dir: &str, user_files: bool| {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let skip = name.starts_with('.')
                || name.ends_with('~')
                || name.ends_with(".opsd-bak")
                || name.ends_with(".bak")
                || name.contains(".dpkg-")
                || path == ctx.paths.cron_file
                || !path.is_file();
            if !skip {
                let format = if user_files {
                    Format::User(name)
                } else {
                    Format::System
                };
                list.push((path, format));
            }
        }
    };
    add("/etc/cron.d", false);
    add("/var/spool/cron", true);
    add("/var/spool/cron/crontabs", true);
    list.sort_by(|a, b| a.0.cmp(&b.0));
    list
}

/// `NAME=value` 形式的环境变量行
fn env_assignment(line: &str) -> Option<(String, String)> {
    let (name, value) = line.split_once('=')?;
    let name = name.trim();
    let ok = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !ok {
        return None;
    }
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(value);
    Some((name.to_string(), value.to_string()))
}

/// 取出前 `n` 个以空白分隔的字段，返回字段与剩余部分
fn take_fields(line: &str, n: usize) -> Option<(Vec<&str>, &str)> {
    let mut rest = line.trim_start();
    let mut fields = Vec::new();
    for _ in 0..n {
        let end = rest.find(char::is_whitespace)?;
        fields.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    Some((fields, rest))
}

fn macro_schedule(name: &str) -> Option<&'static str> {
    Some(match name {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        "@yearly" | "@annually" => "0 0 1 1 *",
        _ => return None,
    })
}

/// 命令里没有被转义的 `%`（cron 把它当作换行）
fn has_percent(command: &str) -> bool {
    let mut escaped = false;
    for c in command.chars() {
        match (escaped, c) {
            (false, '%') => return true,
            (_, '\\') => escaped = !escaped,
            _ => escaped = false,
        }
    }
    false
}

fn entry_id(file: &str, line: &str) -> String {
    let digest = Sha256::digest(format!("{file}\n{line}"));
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// 解析一个 crontab 文件。已经迁移（被注释）的行不再出现。
pub fn parse(text: &str, format: &Format, file: &str) -> Vec<CronEntry> {
    let mut env: Vec<(String, String)> = Vec::new();
    let mut entries = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = env_assignment(line) {
            env.retain(|(name, _)| *name != k);
            env.push((k, v));
            continue;
        }
        let mut unsupported = None;
        let parsed = if line.starts_with('@') {
            take_fields(line, 1).map(|(f, rest)| {
                let schedule = macro_schedule(f[0]);
                if schedule.is_none() {
                    unsupported = Some(format!("不支持 {}", f[0]));
                }
                (schedule.unwrap_or("* * * * *").to_string(), rest)
            })
        } else {
            take_fields(line, 5).map(|(f, rest)| (f.join(" "), rest))
        };
        let Some((schedule, rest)) = parsed else {
            continue;
        };
        let valid_fields = schedule.split(' ').all(|f| {
            f.chars()
                .all(|c| c.is_ascii_alphanumeric() || "*/,-?".contains(c))
        });
        if !valid_fields {
            continue;
        }
        let (user, command) = match format {
            Format::System => match take_fields(rest, 1) {
                Some((f, cmd)) => (f[0].to_string(), cmd),
                None => continue,
            },
            Format::User(name) => (name.clone(), rest),
        };
        if command.trim().is_empty() {
            continue;
        }
        if unsupported.is_none() && has_percent(command) {
            unsupported = Some("命令里有 %（cron 会把它当作换行），请手动迁移".to_string());
        }
        entries.push(CronEntry {
            id: entry_id(file, line),
            file: file.to_string(),
            line: i as u32 + 1,
            user,
            schedule,
            command: command.replace("\\%", "%"),
            name: None,
            env: env.clone(),
            packaged: false,
            unsupported,
        });
    }
    entries
}

/// 该文件是否由系统软件包安装（certbot、php 等自带的计划任务）
async fn packaged(path: &Path) -> bool {
    let Some(path) = path.to_str() else {
        return false;
    };
    if !path.starts_with("/etc/") {
        return false;
    }
    if exec::which("dpkg").is_some() {
        return exec::run("dpkg", &["-S", path], DEFAULT_TIMEOUT)
            .await
            .is_ok_and(|o| o.success);
    }
    if exec::which("rpm").is_some() {
        return exec::run("rpm", &["-qf", path], DEFAULT_TIMEOUT)
            .await
            .is_ok_and(|o| o.success);
    }
    false
}

/// 宝塔把计划任务写成 `/www/server/cron/<echo>` 脚本，任务名只存在面板的 sqlite 里
const BAOTA_CRON_DIR: &str = "/www/server/cron/";
/// 新版在 data/db/crontab.db，旧版在 data/default.db
const BAOTA_DBS: [&str; 2] = [
    "/www/server/panel/data/db/crontab.db",
    "/www/server/panel/data/default.db",
];
const BAOTA_NAMES_PY: &str = "import sqlite3,json,sys\n\
rows=[]\n\
for f in sys.argv[1:]:\n\
    try:\n\
        c=sqlite3.connect('file:'+f+'?mode=ro',uri=True)\n\
        rows+=[[r[0],r[1]] for r in c.execute('select echo,name from crontab')]\n\
    except Exception:\n\
        pass\n\
print(json.dumps(rows))";

/// 命令里引用的宝塔任务标识
fn baota_echo(command: &str) -> Option<&str> {
    let rest = command.split(BAOTA_CRON_DIR).nth(1)?;
    let echo = rest.split(|c: char| c.is_whitespace() || c == '.').next()?;
    (!echo.is_empty()).then_some(echo)
}

async fn baota_names() -> std::collections::HashMap<String, String> {
    let dbs: Vec<&str> = BAOTA_DBS
        .into_iter()
        .filter(|f| Path::new(f).is_file())
        .collect();
    if dbs.is_empty() {
        return Default::default();
    }
    let mut args = vec!["-c", BAOTA_NAMES_PY];
    args.extend(dbs);
    for py in [
        "/www/server/panel/pyenv/bin/python3",
        "/www/server/panel/pyenv/bin/python",
        "python3",
    ] {
        let Ok(out) = exec::run(py, &args, DEFAULT_TIMEOUT).await else {
            continue;
        };
        if !out.success {
            continue;
        }
        if let Ok(rows) = serde_json::from_str::<Vec<(String, String)>>(out.stdout.trim()) {
            return rows.into_iter().collect();
        }
    }
    Default::default()
}

pub async fn entries(ctx: &Context) -> Result<Vec<CronEntry>> {
    let mut all = Vec::new();
    for (path, format) in candidate_files(ctx) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let file = path.display().to_string();
        let mut found = parse(&text, &format, &file);
        if found.is_empty() {
            continue;
        }
        let is_packaged = packaged(&path).await;
        for e in &mut found {
            e.packaged = is_packaged;
        }
        all.extend(found);
    }
    if all.iter().any(|e| baota_echo(&e.command).is_some()) {
        let names = baota_names().await;
        for e in &mut all {
            e.name = baota_echo(&e.command)
                .and_then(|echo| names.get(echo))
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty());
        }
    }
    Ok(all)
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 最后一条命令的第一个词（程序）
fn last_program<'a>(tokens: &[&'a str]) -> Option<&'a str> {
    let start = tokens
        .iter()
        .rposition(|t| matches!(*t, "&&" | "||" | "|" | ";"))
        .map_or(0, |i| i + 1);
    tokens.get(start).copied()
}

/// 把宝塔生成的任务脚本还原成任务本身的命令：去掉它的 pid 文件、日志统计、
/// 结尾的“Successful”横幅；“每隔 N 秒”的任务（由 second_task.py 反复拉起）改成循环。
/// 认不出内容时返回 None，仍然引用原脚本。
fn inline_baota_script(text: &str) -> Option<String> {
    let mut body: Vec<&str> = Vec::new();
    let mut every_secs: Option<u32> = None;
    let mut skipping = false;
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.split("second_task.py").nth(1) {
            every_secs = rest.split_whitespace().next().and_then(|n| n.parse().ok());
        }
        if skipping {
            if line == "fi" {
                skipping = false;
            }
            continue;
        }
        let bookkeeping = line.is_empty()
            || line.starts_with("#!")
            || line.starts_with("echo $$ >")
            || line.starts_with("rm -f /www/server/cron/")
            || line.starts_with("echo \"-----")
            || line.starts_with("endDate=")
            || line.starts_with("echo \"★[")
            || line == "export PATH";
        if bookkeeping {
            continue;
        }
        if line.starts_with("if [[") && line.contains("\"start\"") {
            // 日志统计，或由 second_task.py 反复拉起的秒级任务
            skipping = true;
            continue;
        }
        body.push(line);
    }
    let body: Vec<&str> = body
        .into_iter()
        .filter(|l| !l.contains("second_task.py") && *l != "exit 0")
        .collect();
    if body.is_empty() {
        return None;
    }
    let (env, commands): (Vec<&str>, Vec<&str>) = body
        .into_iter()
        .partition(|l| l.starts_with("PATH=") || l.starts_with("export PATH="));
    let mut out = String::new();
    // 脚本里的 PATH 在 export 之前赋值，合并成一行
    for l in &env {
        if let Some(v) = l.strip_prefix("PATH=") {
            out.push_str(&format!("export PATH={v}\n"));
        } else {
            out.push_str(l);
            out.push('\n');
        }
    }
    match every_secs {
        Some(n) if (1..60).contains(&n) => {
            out.push_str(&format!(
                "# 原宝塔任务为每隔 {n} 秒执行：每分钟触发一次，内部循环 {} 次\n",
                60 / n
            ));
            out.push_str(&format!("for _ in $(seq {}); do\n", 60 / n));
            for c in &commands {
                out.push_str(&format!("  {c}\n"));
            }
            out.push_str(&format!("  sleep {n}\ndone"));
        }
        _ => out.push_str(&commands.join("\n")),
    }
    Some(out)
}

/// 读取命令引用的宝塔脚本并还原成内联命令
fn baota_inline(command: &str) -> Option<String> {
    let echo = baota_echo(command)?;
    if !echo.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let text = fs::read_to_string(format!("{BAOTA_CRON_DIR}{echo}")).ok()?;
    inline_baota_script(&text)
}

/// 去掉输出重定向后命令的最后一个词，用来给任务起名
fn job_name(entry: &CronEntry) -> String {
    if let Some(name) = &entry.name {
        return name.chars().filter(|c| !c.is_control()).take(64).collect();
    }
    let tokens: Vec<&str> = entry.command.split_whitespace().collect();
    let mut words: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i];
        let redirect = t.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
        if redirect.starts_with('>') {
            // “>>” 与目标分开写时，目标是下一个词
            if redirect.trim_start_matches('>').is_empty() {
                i += 1;
            }
        } else if !matches!(t, "&&" | "||" | "|" | ";") {
            words.push(t);
        }
        i += 1;
    }
    let last = words.last().copied().unwrap_or("").trim_end_matches('/');
    // 最后一个词只是参数（`/usr/sbin/foo cron-msp`、`foo --crond`）时，用程序名
    let last = match last_program(&tokens) {
        Some(p) if p.starts_with('/') && !last.starts_with('/') && !last.contains('/') => {
            p.trim_end_matches('/')
        }
        _ => last,
    };
    let name = if last.starts_with('/') {
        last.rsplit('/').next().unwrap_or(last).to_string()
    } else {
        let parts: Vec<&str> = last.split('/').collect();
        parts[parts.len().saturating_sub(2)..].join("/")
    };
    let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
    if name.is_empty() {
        format!("cron-{}", &entry.id[..8])
    } else {
        name
    }
}

/// 迁移后的任务：保持原来的用户、时间和命令，环境变量写在脚本开头
pub(crate) fn job_of(entry: &CronEntry) -> Job {
    let mut script = String::new();
    for (k, v) in &entry.env {
        if !SKIP_ENV.contains(&k.as_str()) {
            script.push_str(&format!("export {k}={}\n", shell_quote(v)));
        }
    }
    script.push_str(&entry.command);
    Job {
        name: job_name(entry),
        description: format!("从 {} 第 {} 行迁移", entry.file, entry.line),
        schedule: Schedule::Cron(entry.schedule.clone()),
        kind: JobKind::Shell,
        user: entry.user.clone(),
        script,
        // cron 没有超时；重叠触发时丢弃新的，避免每分钟的任务堆积
        timeout_secs: 0,
        blocking: Blocking::DiscardLater,
        ..Job::default()
    }
}

/// 把 `lines` 在文件中注释掉（先备份一次），保留权限与属主
fn comment_out(path: &Path, lines: &[String]) -> Result<usize> {
    let meta = fs::metadata(path)?;
    let backup = PathBuf::from(format!("{}.opsd-bak", path.display()));
    if !backup.exists() {
        fs::copy(path, &backup).context("无法备份原文件")?;
        // 备份不能放在 cron 会读取的目录里以外的地方，扩展名已让 cron 忽略它
        fs::set_permissions(&backup, fs::Permissions::from_mode(0o600))?;
    }
    let text = fs::read_to_string(path)?;
    let mut remaining: Vec<&str> = lines.iter().map(String::as_str).collect();
    let mut changed = 0;
    let mut out = String::new();
    for raw in text.split_inclusive('\n') {
        let body = raw.trim_end_matches('\n');
        if let Some(pos) = remaining.iter().position(|l| *l == body.trim()) {
            remaining.remove(pos);
            out.push_str(MIGRATED);
            out.push_str(body.trim_start());
            if raw.ends_with('\n') {
                out.push('\n');
            }
            changed += 1;
        } else {
            out.push_str(raw);
        }
    }
    let mode = meta.permissions().mode() & 0o7777;
    util::write_atomic(path, out.as_bytes(), mode)?;
    // 改名替换会换成 root 所有；用户 crontab 要求属主是该用户
    let _ = std::os::unix::fs::lchown(path, Some(meta.uid()), Some(meta.gid()));
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(changed)
}

pub async fn import(ctx: &Context, ids: &[String], comment: bool) -> Result<String> {
    if ids.is_empty() {
        bail!("没有选择任务");
    }
    let scheduler = ctx.jobs()?;
    let all = entries(ctx).await?;
    let existing = scheduler.list()?;
    let (mut created, mut notes) = (Vec::new(), Vec::new());
    let mut inlined = 0;
    for id in ids {
        let Some(e) = all.iter().find(|e| &e.id == id) else {
            notes.push(format!("{id}：计划任务已不存在或已改动，请重新读取"));
            continue;
        };
        let label = format!("{}（{}）", job_name(e), e.file);
        if let Some(why) = &e.unsupported {
            notes.push(format!("{label}：{why}"));
            continue;
        }
        let mut job = job_of(e);
        if let Some(body) = baota_inline(&e.command) {
            // 脚本内容直接放进任务，之后可以在宝塔面板里删除原任务
            job.script.truncate(job.script.len() - e.command.len());
            job.script.push_str(&body);
            inlined += 1;
        }
        let duplicate = existing.jobs.iter().any(|v| {
            v.job.script == job.script && v.job.schedule == job.schedule && v.job.user == job.user
        });
        if duplicate {
            // 已经迁移过：只处理原来的行
            created.push(e.clone());
            continue;
        }
        match scheduler.save(job) {
            Ok(_) => created.push(e.clone()),
            Err(err) => notes.push(format!("{label}：{err}")),
        }
    }
    let mut commented = 0;
    if comment {
        let mut by_file: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for e in &created {
            // 与 parse 里取的整行一致：整行去掉首尾空白
            if let Ok(text) = fs::read_to_string(&e.file) {
                if let Some(line) = text.lines().nth(e.line as usize - 1) {
                    by_file
                        .entry(&e.file)
                        .or_default()
                        .push(line.trim().to_string());
                }
            }
        }
        for (file, lines) in by_file {
            match comment_out(Path::new(file), &lines) {
                Ok(n) => commented += n,
                Err(err) => notes.push(format!("{file}：注释原计划任务失败：{err}")),
            }
        }
    }
    let mut out = format!("已迁移 {} 个计划任务到任务调度", created.len());
    if comment {
        out.push_str(&format!(
            "，注释了原文件中的 {commented} 行（原文件已备份为 .opsd-bak）"
        ));
    } else {
        out.push_str("。原计划任务没有改动，会和调度里的任务重复执行，请尽快处理");
    }
    if inlined > 0 {
        out.push_str(&format!(
            "\n\n其中 {inlined} 个宝塔任务已把脚本内容复制进任务，迁移后可在宝塔面板删除原任务"
        ));
    }
    if !notes.is_empty() {
        out.push_str("\n\n未处理：\n");
        out.push_str(&notes.join("\n"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEETING: &str = "SHELL=/bin/bash\nPATH=/usr/local/bin:/usr/bin\nAPP=/data/www/meeting\nLOG=/var/log/meeting-cron\n*/3 * * * *  www-data  cd $APP && php index.php daemons/check_meeting_status/check >> $LOG/check.log 2>&1\n30 0 * * *   root      /usr/local/sbin/backup.sh >> $LOG/db.log 2>&1\n@daily root echo hi\n@reboot root echo boot\n0 1 * * * root date +%F > /tmp/d\n0 2 * * * root date +\\%F\\%T\n";

    #[test]
    fn parses_system_crontab_files() {
        let list = parse(MEETING, &Format::System, "/etc/cron.d/meeting");
        assert_eq!(list.len(), 6);
        let first = &list[0];
        assert_eq!(
            (first.schedule.as_str(), first.user.as_str()),
            ("*/3 * * * *", "www-data")
        );
        assert!(first.command.starts_with("cd $APP && php index.php"));
        // 之前声明的环境变量跟随每一行
        assert!(first
            .env
            .iter()
            .any(|(k, v)| k == "APP" && v == "/data/www/meeting"));
        assert_eq!(first.line, 5);
        assert_eq!(list[2].schedule, "0 0 * * *");
        assert!(list[3].unsupported.as_deref().unwrap().contains("@reboot"));
        // 未转义的 % 不支持；转义的还原
        assert!(list[4].unsupported.as_deref().unwrap().contains('%'));
        assert_eq!(list[5].command, "date +%F%T");
        assert!(list[5].unsupported.is_none());
        let with_percent = parse("0 3 * * * root date +%F\n", &Format::System, "f");
        assert!(with_percent[0].unsupported.is_some());
        // 编号只由文件和内容决定
        let again = parse(MEETING, &Format::System, "/etc/cron.d/meeting");
        assert_eq!(list[0].id, again[0].id);
        assert_ne!(list[0].id, list[1].id);
    }

    #[test]
    fn user_crontabs_have_no_user_column() {
        let list = parse(
            "0 5 * * 1 /opt/run.sh\n#opsd-migrated: 0 6 * * * old\n",
            &Format::User("deploy".into()),
            "/var/spool/cron/deploy",
        );
        assert_eq!(list.len(), 1);
        assert_eq!(
            (list[0].user.as_str(), list[0].command.as_str()),
            ("deploy", "/opt/run.sh")
        );
    }

    #[test]
    fn jobs_keep_user_schedule_and_environment() {
        let list = parse(MEETING, &Format::System, "/etc/cron.d/meeting");
        let job = job_of(&list[0]);
        assert_eq!(job.name, "check_meeting_status/check");
        assert_eq!(job.user, "www-data");
        assert_eq!(job.schedule, Schedule::Cron("*/3 * * * *".into()));
        assert!(job.script.starts_with(
            "export PATH='/usr/local/bin:/usr/bin'\nexport APP='/data/www/meeting'\nexport LOG="
        ));
        assert!(!job.script.contains("SHELL"));
        assert!(job.script.ends_with("2>&1"));
        assert_eq!(job.timeout_secs, 0);
        assert_eq!(job_name(&list[1]), "backup.sh");
    }

    #[test]
    fn baota_tasks_use_panel_name() {
        let cmd = "/www/server/cron/17be7b2c >> /www/server/cron/17be7b2c.log 2>&1";
        assert_eq!(baota_echo(cmd), Some("17be7b2c"));
        assert_eq!(baota_echo("/usr/bin/true"), None);
        let mut e = parse(
            "*/1 * * * * root /usr/bin/true\n",
            &Format::System,
            "/etc/crontab",
        )
        .remove(0);
        e.name = Some("生产环境领取表审核任务".into());
        assert_eq!(job_of(&e).name, "生产环境领取表审核任务");
    }

    #[test]
    fn names_use_program_when_last_word_is_an_argument() {
        let name = |cmd: &str| {
            let line = format!("* * * * * root {cmd}\n");
            job_name(&parse(&line, &Format::System, "/etc/cron.d/x")[0])
        };
        assert_eq!(
            name("test -x /usr/bin/x && /usr/share/sendmail/sendmail cron-msp"),
            "sendmail"
        );
        assert_eq!(
            name("test -x /e/pc && /etc/cron.daily/popularity-contest --crond"),
            "popularity-contest"
        );
        assert_eq!(
            name("cd /var/www && php artisan schedule:run"),
            "schedule:run"
        );
        assert_eq!(name("/usr/bin/php /var/www/artisan"), "artisan");
    }

    #[test]
    fn baota_scripts_are_inlined() {
        let plain = "#!/bin/bash\nPATH=/bin:/usr/bin\nexport PATH\necho $$ > /www/server/cron/ab.pl\n\
cd /www/app; php run job\necho \"-----\"\nendDate=`date`\necho \"★[$endDate] Successful\"\n\
echo \"-----\"\nif [[ \"$1\" != \"start\" ]]; then\n    btpython /x/log_task_analyzer.py /a.log\nfi\n\
rm -f /www/server/cron/ab.pl\n";
        assert_eq!(
            inline_baota_script(plain).unwrap(),
            "export PATH=/bin:/usr/bin\ncd /www/app; php run job"
        );
        let secs = "#!/bin/bash\nPATH=/bin\nexport PATH\nif [[ $1 != \"start\" ]]; then\n    \
btpython /p/second_task.py 5 ab\n    exit 0\nfi\necho $$ > /a.pl\ncd /app; php webman x\n";
        let out = inline_baota_script(secs).unwrap();
        assert!(out.contains("for _ in $(seq 12); do\n  cd /app; php webman x\n  sleep 5\ndone"));
        assert!(!out.contains("second_task") && !out.contains("exit 0"));
        assert_eq!(inline_baota_script("#!/bin/bash\n"), None);
    }

    #[test]
    fn commenting_out_keeps_other_lines_and_backs_up() {
        let dir = std::env::temp_dir().join(format!("opsd-cron-{}", util::random_hex(6).unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("meeting");
        fs::write(&file, MEETING).unwrap();
        let line = "30 0 * * *   root      /usr/local/sbin/backup.sh >> $LOG/db.log 2>&1"
            .trim()
            .to_string();
        assert_eq!(comment_out(&file, &[line]).unwrap(), 1);
        let after = fs::read_to_string(&file).unwrap();
        assert!(after.contains("#opsd-migrated: 30 0 * * *   root"));
        assert!(after.contains("*/3 * * * *  www-data"));
        assert_eq!(after.lines().count(), MEETING.lines().count());
        assert_eq!(
            fs::read_to_string(dir.join("meeting.opsd-bak")).unwrap(),
            MEETING
        );
        // 再次解析时已迁移的行不再出现
        let list = parse(&after, &Format::System, "f");
        assert!(list.iter().all(|e| !e.command.contains("backup.sh")));
        fs::remove_dir_all(dir).unwrap();
    }
}
