//! MySQL / MariaDB 管理。SQL 一律经标准输入传递，密码不会出现在进程参数中。

use super::{settings, Context};
use crate::exec::{self, LONG_TIMEOUT};
use crate::util;
use anyhow::{bail, Context as _, Result};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use ops_proto::Table;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SYSTEM_DBS: [&str; 4] = ["mysql", "information_schema", "performance_schema", "sys"];
const SYSTEM_USERS: [&str; 6] = [
    "root",
    "mysql",
    "mysql.sys",
    "mysql.session",
    "mariadb.sys",
    "debian-sys-maint",
];

fn first_installed(names: [&'static str; 2]) -> &'static str {
    if exec::which(names[0]).is_some() {
        names[0]
    } else {
        names[1]
    }
}

fn client() -> &'static str {
    first_installed(["mariadb", "mysql"])
}

/// `--defaults-extra-file` 必须是第一个参数
fn auth_args(ctx: &Context) -> Vec<String> {
    ctx.paths
        .mysql_defaults_file
        .iter()
        .map(|f| format!("--defaults-extra-file={}", f.display()))
        .collect()
}

async fn query(ctx: &Context, sql: &str) -> Result<Vec<Vec<String>>> {
    let mut cmd = exec::command(client())?;
    cmd.args(auth_args(ctx)).args([
        "--batch",
        "--binary-mode",
        "--default-character-set=utf8mb4",
        "--connect-timeout=10",
    ]);
    // 固定 sql_mode，保证字符串转义规则一致
    let script = format!("SET SESSION sql_mode='';\n{sql};\n");
    let out = exec::run_command(cmd, Some(script.into_bytes()), LONG_TIMEOUT).await?;
    exec::ensure_success("mysql", &out)?;
    // 第一行是列名
    Ok(out
        .stdout
        .lines()
        .skip(1)
        .map(|l| l.split('\t').map(str::to_string).collect())
        .collect())
}

async fn table(ctx: &Context, columns: &[&str], sql: &str) -> Result<Table> {
    Ok(Table {
        columns: columns.iter().map(|s| s.to_string()).collect(),
        rows: query(ctx, sql).await?,
    })
}

/// SQL 字符串字面量
fn literal(s: &str) -> Result<String> {
    if s.contains('\0') {
        bail!("包含非法字符");
    }
    Ok(format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''")))
}

fn db_name(name: &str) -> Result<&str> {
    util::check_name("数据库名", name, "_-", 64)?;
    Ok(name)
}

fn user_db_name(name: &str) -> Result<&str> {
    if SYSTEM_DBS.iter().any(|s| s.eq_ignore_ascii_case(name)) {
        bail!("不允许对系统数据库执行此操作");
    }
    db_name(name)
}

fn account(user: &str, host: &str) -> Result<String> {
    util::check_name("用户名", user, "_.-", 32)?;
    let host_ok = !host.is_empty()
        && host.len() <= 255
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-:%/".contains(c));
    if !host_ok {
        bail!("主机名无效: {host:?}");
    }
    Ok(format!("{}@{}", literal(user)?, literal(host)?))
}

fn managed_account(user: &str, host: &str) -> Result<String> {
    if SYSTEM_USERS.contains(&user) {
        bail!("为避免锁定数据库，不允许修改系统账号 {user}");
    }
    account(user, host)
}

/// 库级授权中 `_` 和 `%` 是通配符，需要转义
fn grant_target(database: &str) -> Result<String> {
    let name = user_db_name(database)?;
    Ok(format!("`{}`.*", name.replace('_', "\\_")))
}

pub async fn databases(ctx: &Context) -> Result<Table> {
    table(
        ctx,
        &["数据库", "表数量", "大小 (MB)"],
        "SELECT s.schema_name, COUNT(t.table_name), \
         ROUND(COALESCE(SUM(t.data_length + t.index_length), 0) / 1048576, 2) \
         FROM information_schema.schemata s \
         LEFT JOIN information_schema.tables t ON t.table_schema = s.schema_name \
         GROUP BY s.schema_name ORDER BY s.schema_name",
    )
    .await
}

pub async fn create_db(ctx: &Context, name: &str) -> Result<String> {
    let sql = format!(
        "CREATE DATABASE `{}` CHARACTER SET utf8mb4",
        user_db_name(name)?
    );
    query(ctx, &sql).await?;
    Ok(format!("已创建数据库 {name}"))
}

pub async fn drop_db(ctx: &Context, name: &str) -> Result<String> {
    let sql = format!("DROP DATABASE `{}`", user_db_name(name)?);
    query(ctx, &sql).await?;
    Ok(format!("已删除数据库 {name}"))
}

pub async fn users(ctx: &Context) -> Result<Table> {
    table(
        ctx,
        &["用户", "主机"],
        "SELECT user, host FROM mysql.user ORDER BY user, host",
    )
    .await
}

pub async fn create_user(ctx: &Context, user: &str, host: &str, password: &str) -> Result<String> {
    let acct = managed_account(user, host)?;
    if password.is_empty() {
        bail!("密码不能为空");
    }
    let sql = format!("CREATE USER {acct} IDENTIFIED BY {}", literal(password)?);
    query(ctx, &sql).await.map_err(redact)?;
    Ok(format!("已创建用户 {user}@{host}"))
}

/// 语法错误信息会回显 SQL 片段，其中可能带有密码
fn redact(e: anyhow::Error) -> anyhow::Error {
    let msg = e.to_string();
    match msg.find(" near '") {
        Some(i) => anyhow::anyhow!("{}（详细语句已隐藏）", &msg[..i]),
        None => e,
    }
}

pub async fn drop_user(ctx: &Context, user: &str, host: &str) -> Result<String> {
    let sql = format!("DROP USER {}", managed_account(user, host)?);
    query(ctx, &sql).await?;
    Ok(format!("已删除用户 {user}@{host}"))
}

pub async fn set_password(ctx: &Context, user: &str, host: &str, password: &str) -> Result<String> {
    let acct = managed_account(user, host)?;
    if password.is_empty() {
        bail!("密码不能为空");
    }
    let pw = literal(password)?;
    if let Err(e) = query(ctx, &format!("ALTER USER {acct} IDENTIFIED BY {pw}")).await {
        // MariaDB 5.5（CentOS 7 默认）不支持 ALTER USER
        if !e.to_string().contains("1064") {
            return Err(redact(e));
        }
        let sql = format!("SET PASSWORD FOR {acct} = PASSWORD({pw})");
        query(ctx, &sql).await.map_err(redact)?;
    }
    Ok(format!("已修改 {user}@{host} 的密码"))
}

pub async fn grant(
    ctx: &Context,
    user: &str,
    host: &str,
    database: &str,
    readonly: bool,
) -> Result<String> {
    let privileges = if readonly {
        "SELECT, SHOW VIEW"
    } else {
        "ALL PRIVILEGES"
    };
    let sql = format!(
        "GRANT {privileges} ON {} TO {}",
        grant_target(database)?,
        managed_account(user, host)?
    );
    query(ctx, &sql).await?;
    Ok(format!("已授权 {user}@{host} 访问 {database}"))
}

pub async fn revoke(ctx: &Context, user: &str, host: &str, database: &str) -> Result<String> {
    let sql = format!(
        "REVOKE ALL PRIVILEGES ON {} FROM {}",
        grant_target(database)?,
        managed_account(user, host)?
    );
    query(ctx, &sql).await?;
    Ok(format!("已撤销 {user}@{host} 对 {database} 的权限"))
}

pub async fn processes(ctx: &Context) -> Result<Table> {
    table(
        ctx,
        &[
            "ID",
            "用户",
            "主机",
            "库",
            "命令",
            "时间(秒)",
            "状态",
            "SQL",
        ],
        "SELECT id, user, host, db, command, time, state, LEFT(info, 200) \
         FROM information_schema.processlist ORDER BY time DESC",
    )
    .await
}

fn backup_path(ctx: &Context, file: &str) -> Result<PathBuf> {
    util::check_name("备份文件名", file, "_.-", 128)?;
    if !file.ends_with(".sql.gz") {
        bail!("不是备份文件");
    }
    Ok(settings::backup_dir(&ctx.paths)?.join(file))
}

fn read_stderr(r: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = r {
            let mut chunk = [0u8; 4096];
            while let Ok(n @ 1..) = r.read(&mut chunk) {
                if buf.len() < 64 * 1024 {
                    buf.extend_from_slice(&chunk[..n]);
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
}

fn std_command(program: &str) -> Result<Command> {
    let path = exec::which(program).with_context(|| format!("服务器上未安装命令 {program}"))?;
    let mut cmd = Command::new(path);
    cmd.env("PATH", exec::SAFE_PATH).env("LC_ALL", "C.UTF-8");
    Ok(cmd)
}

pub async fn backup(ctx: &Context, name: &str) -> Result<String> {
    let name = user_db_name(name)?;
    let file = format!(
        "{name}-{}-{}.sql.gz",
        util::timestamp(util::unix_now()),
        util::random_hex(2)?
    );
    let path = dump(ctx, name, &file).await?;
    Ok(format!("备份完成: {}", path.display()))
}

/// 把一个数据库导出为备份目录中的压缩文件
async fn dump(ctx: &Context, name: &str, file: &str) -> Result<PathBuf> {
    let program = first_installed(["mariadb-dump", "mysqldump"]);
    let mut cmd = std_command(program)?;
    cmd.args(auth_args(ctx))
        .args([
            "--single-transaction",
            "--routines",
            "--triggers",
            "--events",
            "--default-character-set=utf8mb4",
            "--databases",
            name,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let dir = settings::backup_dir(&ctx.paths)?;
    if !dir.is_dir() {
        util::ensure_dir(&dir, 0o700)?;
    }
    let path = dir.join(file);
    let part = dir.join(format!("{file}.part"));

    tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        let result = (|| -> Result<()> {
            let out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&part)?;
            let mut gz = GzEncoder::new(out, Compression::default());
            let mut child = cmd.spawn()?;
            let errors = read_stderr(child.stderr.take());
            let mut stdout = child.stdout.take().context("stdout")?;
            let copied = std::io::copy(&mut stdout, &mut gz);
            if copied.is_err() {
                let _ = child.kill();
            }
            let status = child.wait()?;
            let errors = errors.join().unwrap_or_default();
            copied?;
            if !status.success() {
                bail!("备份失败：\n{}", util::last_lines(&errors, 20));
            }
            gz.finish()?.sync_all()?;
            fs::rename(&part, &path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&part);
        }
        result.map(|_| path)
    })
    .await?
}

/// 计划任务生成的备份：`<库名>-job<任务编号>-<时间>-<随机>.sql.gz`
fn job_prefix(database: &str, job: &str) -> String {
    format!("{database}-job{job}-")
}

/// 删除本任务对某个库超出保留份数的旧备份，手动备份与其他任务的备份不受影响
fn prune(dir: &Path, database: &str, job: &str, keep: usize) -> Result<Vec<String>> {
    let prefix = job_prefix(database, job);
    // 时间戳形如 20261201-013000，后接 4 位随机字符
    let generated = |name: &str| {
        name.strip_prefix(&prefix)
            .and_then(|r| r.strip_suffix(".sql.gz"))
            .is_some_and(|r| {
                let parts: Vec<&str> = r.split('-').collect();
                matches!(parts[..], [d, t, x] if d.len() == 8 && t.len() == 6 && x.len() == 4
                    && d.chars().chain(t.chars()).all(|c| c.is_ascii_digit()))
            })
    };
    let mut files: Vec<String> = fs::read_dir(dir)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| generated(n))
        .collect();
    // 文件名按时间排序，新的在前
    files.sort_by(|a, b| b.cmp(a));
    let old = files.split_off(keep.max(1).min(files.len()));
    for name in &old {
        fs::remove_file(dir.join(name)).with_context(|| format!("删除旧备份 {name} 失败"))?;
    }
    Ok(old)
}

/// 清理本任务上次被终止时遗留的半成品
fn remove_partial(dir: &Path, job: &str) {
    let marker = format!("-job{job}-");
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(&marker) && name.ends_with(".part") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// 执行备份任务，进度写到标准输出。`database` 为空时备份全部用户数据库；
/// 某个库失败不影响其余的库，但整个任务记为失败。
pub async fn run_backup_job(ctx: &Context, database: &str, job: &str, keep: usize) -> Result<()> {
    util::check_name("任务编号", job, "", 32)?;
    let dir = settings::backup_dir(&ctx.paths)?;
    // 只在不存在时创建，不改动管理员指定目录的权限
    if !dir.is_dir() {
        util::ensure_dir(&dir, 0o700)?;
    }
    remove_partial(&dir, job);
    let databases: Vec<String> = if database.is_empty() {
        query(
            ctx,
            "SELECT schema_name FROM information_schema.schemata ORDER BY 1",
        )
        .await?
        .into_iter()
        .filter_map(|row| row.into_iter().next())
        .filter(|n| !SYSTEM_DBS.iter().any(|s| s.eq_ignore_ascii_case(n)))
        .collect()
    } else {
        vec![database.to_string()]
    };
    if databases.is_empty() {
        bail!("没有可备份的数据库");
    }
    println!(
        "准备备份 {} 个数据库，每个保留最新 {keep} 份",
        databases.len()
    );
    let mut failed = Vec::new();
    for name in &databases {
        let result = async {
            user_db_name(name)?;
            let file = format!(
                "{}{}-{}.sql.gz",
                job_prefix(name, job),
                util::timestamp(util::unix_now()),
                util::random_hex(2)?
            );
            dump(ctx, name, &file).await
        }
        .await;
        match result {
            Ok(path) => {
                let size = fs::metadata(&path).map_or(0, |m| m.len());
                println!(
                    "[成功] {name}: {}（{:.2} MB）",
                    path.display(),
                    size as f64 / 1048576.0
                );
                // 只有新备份成功后才删除旧的
                for old in prune(&dir, name, job, keep)? {
                    println!("       已删除旧备份 {old}");
                }
            }
            Err(e) => {
                println!("[失败] {name}: {e:#}");
                failed.push(name.as_str());
            }
        }
    }
    if !failed.is_empty() {
        bail!("{} 个数据库备份失败: {}", failed.len(), failed.join(" "));
    }
    println!("全部备份完成");
    Ok(())
}

pub fn validate_database(name: &str) -> Result<()> {
    user_db_name(name).map(|_| ())
}

pub fn backups(ctx: &Context) -> Result<Table> {
    let mut rows = Vec::new();
    let dir = settings::backup_dir(&ctx.paths)?;
    for entry in fs::read_dir(&dir)
        .with_context(|| format!("读取备份目录 {} 失败", dir.display()))?
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".sql.gz") {
            continue;
        }
        let size = entry.metadata()?.len();
        rows.push(vec![name, format!("{:.2}", size as f64 / 1048576.0)]);
    }
    rows.sort_by(|a, b| b[0].cmp(&a[0]));
    Ok(Table {
        columns: vec!["文件".into(), "大小 (MB)".into()],
        rows,
    })
}

pub async fn restore(ctx: &Context, file: &str) -> Result<String> {
    let path = backup_path(ctx, file)?;
    let mut cmd = std_command(client())?;
    cmd.args(auth_args(ctx))
        // binary-mode 禁用 `\!` 等客户端命令
        .args(["--binary-mode", "--default-character-set=utf8mb4"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut gz = GzDecoder::new(fs::File::open(&path).context("备份文件不存在")?);
        // 先完整校验压缩包，避免把损坏的备份导入一半
        std::io::copy(&mut gz, &mut std::io::sink()).context("备份文件已损坏")?;
        let mut gz = GzDecoder::new(fs::File::open(&path)?);
        let mut child = cmd.spawn()?;
        let errors = read_stderr(child.stderr.take());
        let copied = {
            let mut stdin = child.stdin.take().context("stdin")?;
            std::io::copy(&mut gz, &mut stdin).and_then(|_| stdin.flush())
        };
        let status = child.wait()?;
        let errors = errors.join().unwrap_or_default();
        if !status.success() {
            bail!("恢复失败：\n{}", util::last_lines(&errors, 20));
        }
        copied?;
        Ok(())
    })
    .await??;
    Ok(format!("已从 {file} 恢复"))
}

pub fn delete_backup(ctx: &Context, file: &str) -> Result<String> {
    fs::remove_file(backup_path(ctx, file)?).context("删除失败")?;
    Ok(format!("已删除备份 {file}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_keeps_newest_of_this_job_only() {
        let dir = std::env::temp_dir().join(format!("opsd-bk-{}", util::random_hex(6).unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let touch = |n: &str| fs::write(dir.join(n), "x").unwrap();
        let mine = |day: u32| format!("shop-jobab12-202612{day:02}-013000-a1b2.sql.gz");
        for day in 1..=5 {
            touch(&mine(day));
        }
        let others = [
            // 手动备份、其他任务、名称相近的库
            "shop-20260101-000000-ffff.sql.gz",
            "shop-jobzz99-20260101-000000-ffff.sql.gz",
            "shop-old-jobab12-20260101-000000-ffff.sql.gz",
            "shop-jobab12-notes.sql.gz",
        ];
        others.iter().for_each(|n| touch(n));
        let removed = prune(&dir, "shop", "ab12", 2).unwrap();
        assert_eq!(removed, [mine(3), mine(2), mine(1)]);
        assert!(dir.join(mine(5)).exists() && dir.join(mine(4)).exists());
        assert!(others.iter().all(|n| dir.join(n).exists()));
        assert!(prune(&dir, "shop", "ab12", 9).unwrap().is_empty());
        touch("shop-jobab12-20261209-000000-0000.sql.gz.part");
        remove_partial(&dir, "ab12");
        assert!(!dir
            .join("shop-jobab12-20261209-000000-0000.sql.gz.part")
            .exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn escaping() {
        assert_eq!(literal(r"a'b\c").unwrap(), r"'a''b\\c'");
        assert_eq!(grant_target("my_db").unwrap(), r"`my\_db`.*");
        assert!(account("bob", "%").is_ok());
        assert!(account("bob'--", "%").is_err());
        assert!(account("bob", "x' OR 1").is_err());
        assert!(db_name("a`b").is_err());
        assert!(user_db_name("MySQL").is_err());
        assert!(managed_account("root", "localhost").is_err());
    }
}
