//! 备份数据库任务联调：在一次性容器里对真实数据库备份、清理旧备份并恢复。
//! 由 `scripts/backup-test.sh` 调用，切勿对生产服务器运行。

use anyhow::{bail, Context, Result};
use ops_client::net::{self, Client, Event};
use ops_proto::*;
use std::process::Command;
use std::time::Duration;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

struct Run {
    client: Client,
    rx: UnboundedReceiver<Event>,
    container: String,
    failures: u32,
}

impl Run {
    async fn call(&mut self, request: Request) -> Result<Result<Response, String>> {
        self.client.call(request);
        match self.rx.recv().await.context("连接关闭")? {
            Event::Reply { result, .. } => Ok(result),
            Event::Closed(reason) => bail!("连接关闭: {reason}"),
        }
    }

    fn check(&mut self, name: &str, passed: bool, detail: &str) {
        let short: String = detail.replace('\n', " | ").chars().take(300).collect();
        println!("[{}] {name}: {short}", if passed { "PASS" } else { "FAIL" });
        self.failures += u32::from(!passed);
    }

    fn sh(&self, script: &str) -> Result<String> {
        let out = Command::new("docker")
            .args(["exec", &self.container, "sh", "-c", script])
            .output()?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    async fn save(&mut self, job: Job) -> Result<String> {
        let name = job.name.clone();
        self.call(Request::JobSave(Box::new(job)))
            .await?
            .map_err(anyhow::Error::msg)?;
        let Ok(Response::Jobs(list)) = self.call(Request::JobList { follow: false }).await? else {
            bail!("无法列出任务");
        };
        Ok(list
            .jobs
            .iter()
            .find(|v| v.job.name == name)
            .context("找不到任务")?
            .job
            .id
            .clone())
    }

    /// 手动执行并等待结束，返回 (状态, 日志)
    async fn execute(&mut self, id: &str) -> Result<(RunStatus, String)> {
        let request = Request::JobTrigger {
            id: id.into(),
            params: None,
        };
        self.call(request).await?.map_err(anyhow::Error::msg)?;
        for _ in 0..300 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let request = Request::RunList {
                job_id: Some(id.into()),
                filter: RunFilter::All,
                offset: 0,
                limit: 1,
                follow: false,
            };
            let Ok(Response::Runs(page)) = self.call(request).await? else {
                bail!("无法列出执行记录");
            };
            let run = page.runs.first().context("没有执行记录")?;
            if run.status.finished() {
                let run_id = run.id;
                // 通知在结束之后异步发送
                tokio::time::sleep(Duration::from_millis(800)).await;
                let request = Request::RunLog {
                    run_id,
                    offset: 0,
                    follow: false,
                };
                let Ok(Response::Log(chunk)) = self.call(request).await? else {
                    bail!("无法读取日志");
                };
                return Ok((chunk.run.status, chunk.data));
            }
        }
        bail!("等待任务结束超时")
    }

    fn files(&self, pattern: &str) -> Result<Vec<String>> {
        let out = self.sh(&format!(
            "cd /var/backups/opsd && ls -1 2>/dev/null | grep -E -e '{pattern}' | sort"
        ))?;
        Ok(out.lines().map(str::to_string).collect())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let var = |k: &str| std::env::var(k).with_context(|| format!("缺少环境变量 {k}"));
    let (tx, rx) = unbounded_channel();
    let client = net::connect(
        &var("OPS_ADDR")?,
        &var("OPS_USER")?,
        &var("OPS_PASSWORD")?,
        &var("OPS_FINGERPRINT")?,
        move |e| {
            let _ = tx.send(e);
        },
    )
    .await?;
    let supported = client.supports(FEATURE_BACKUP_JOB);
    let mut r = Run {
        client,
        rx,
        container: var("OPS_CONTAINER")?,
        failures: 0,
    };
    r.check("服务端声明支持", supported, "");
    r.sh("mysql --default-character-set=utf8mb4 -e \"CREATE DATABASE shop CHARACTER SET utf8mb4; CREATE DATABASE \\`blog-v2\\`; CREATE TABLE shop.t(v VARCHAR(40)); INSERT INTO shop.t VALUES ('原始数据'); CREATE TABLE \\`blog-v2\\`.p(i INT); INSERT INTO \\`blog-v2\\`.p VALUES (1),(2)\"")?;

    let seeded = r.sh("mysql -N --default-character-set=utf8mb4 -e 'SELECT v FROM shop.t'")?;
    r.check("测试数据已写入", seeded == "原始数据", &seeded);

    let job = Job {
        name: "备份数据库[全部]".into(),
        kind: JobKind::Backup,
        user: "nobody".into(),
        backup: BackupSpec {
            database: String::new(),
            keep: 2,
        },
        alert_webhook: "http://127.0.0.1:9999/hook".into(),
        notify_success: true,
        ..Job::default()
    };
    let id = r.save(job.clone()).await?;
    // 手动备份不应被清理
    r.call(Request::DbBackup {
        name: "shop".into(),
    })
    .await?
    .map_err(anyhow::Error::msg)?;
    let manual = r.files("^shop-2")?;
    for round in 1..=3 {
        let (status, log) = r.execute(&id).await?;
        r.check(
            &format!("第 {round} 次备份全部"),
            status == RunStatus::Success && log.contains("全部备份完成"),
            &log,
        );
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
    let pattern = format!("-job{id}-");
    let files = r.files(&pattern)?;
    // 部分发行版自带 test 库
    let of = |db: &str| files.iter().filter(|f| f.starts_with(db)).count();
    r.check(
        "每个库保留 2 份",
        of("shop-") == 2 && of("blog-v2-") == 2 && files.len() <= 6,
        &files.join(" "),
    );
    r.check(
        "系统库未备份、手动备份保留",
        r.files("^(mysql|sys|information_schema|performance_schema)-")?
            .is_empty()
            && r.files("^shop-2")? == manual
            && manual.len() == 1,
        &r.files(".")?.join(" "),
    );
    let modes = r.sh("stat -c '%a %U' /var/backups/opsd /var/backups/opsd/*.sql.gz | sort -u")?;
    r.check("备份文件权限", modes == "600 root\n700 root", &modes);
    let hooks = r.sh("cat /tmp/hooks")?;
    r.check(
        "成功通知",
        hooks.matches("job_succeeded").count() == 3,
        &hooks,
    );

    // 恢复最新的备份
    let latest = files
        .iter()
        .rfind(|f| f.starts_with("shop-"))
        .context("没有备份")?
        .clone();
    r.sh("mysql -e 'DROP DATABASE shop'")?;
    let restored = r.call(Request::DbRestore { file: latest }).await?;
    let value = r.sh("mysql -N --default-character-set=utf8mb4 -e 'SELECT v FROM shop.t'")?;
    r.check(
        "从任务备份恢复",
        restored.is_ok() && value == "原始数据",
        &format!("{restored:?} {value}"),
    );

    // 单库任务与失败通知
    let single = Job {
        name: "备份数据库[missing]".into(),
        backup: BackupSpec {
            database: "missing".into(),
            keep: 1,
        },
        notify_success: false,
        ..job.clone()
    };
    r.sh(": > /tmp/hooks")?;
    let id2 = r.save(single).await?;
    let (status, log) = r.execute(&id2).await?;
    r.check(
        "不存在的库记为失败",
        status == RunStatus::Failed && log.contains("[失败] missing"),
        &log,
    );
    let hooks = r.sh("cat /tmp/hooks")?;
    r.check("失败通知", hooks.contains("job_failed"), &hooks);
    r.check(
        "失败不留半成品",
        r.files("missing|\\.part$")?.is_empty(),
        "",
    );
    // 在界面上改备份目录后，计划任务与手动备份都写到新目录
    let supported = r.client.supports(FEATURE_SETTINGS);
    let rejected = r
        .call(Request::SettingsSet(ServerSettings {
            site_dir: "/www/wwwroot".into(),
            backup_dir: "/etc/backup".into(),
        }))
        .await?;
    r.check(
        "拒绝系统目录",
        supported && rejected.is_err(),
        &format!("{rejected:?}"),
    );
    let applied = r
        .call(Request::SettingsSet(ServerSettings {
            site_dir: "/srv/sites".into(),
            backup_dir: "/srv/backup".into(),
        }))
        .await?;
    let read = r.call(Request::SettingsGet).await?;
    r.check(
        "保存目录设置",
        applied.is_ok()
            && matches!(&read, Ok(Response::Settings(s)) if s.backup_dir == "/srv/backup"),
        &format!("{applied:?} {read:?}"),
    );
    let (status, log) = r.execute(&id).await?;
    let moved =
        r.sh("ls /srv/backup | grep -c -e '-job' ; stat -c '%a %U' /srv/backup /srv/sites")?;
    r.check(
        "计划备份写到新目录",
        status == RunStatus::Success
            && moved.ends_with("700 root\n755 root")
            && !moved.starts_with("0\n"),
        &format!("{moved} {log}"),
    );
    r.call(Request::DbBackup {
        name: "shop".into(),
    })
    .await?
    .map_err(anyhow::Error::msg)?;
    let listed = r.call(Request::DbBackups).await?;
    let manual_there = r.sh("ls /srv/backup | grep -c -e '^shop-2'")?;
    r.check(
        "手动备份与列表使用新目录",
        manual_there == "1" && matches!(&listed, Ok(Response::Table(t)) if t.rows.len() >= 2),
        &manual_there,
    );
    r.call(Request::SettingsSet(ServerSettings {
        site_dir: "/srv/sites".into(),
        backup_dir: "/var/backups/opsd".into(),
    }))
    .await?
    .map_err(anyhow::Error::msg)?;

    // 数据库停止时保留已有备份
    let before = r.files(&pattern)?;
    r.sh("mysqladmin shutdown; sleep 2")?;
    let (status, log) = r.execute(&id).await?;
    r.check(
        "数据库停止时失败且旧备份保留",
        status == RunStatus::Failed && r.files(&pattern)? == before,
        &log,
    );

    println!("失败项: {}", r.failures);
    std::process::exit(i32::from(r.failures > 0));
}
