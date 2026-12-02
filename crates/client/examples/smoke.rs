//! 对一台测试服务器做联调：会创建并删除名为 `smoke*` 的数据库、站点、证书和任务。
//!
//! OPS_ADDR=127.0.0.1:7810 OPS_USER=admin OPS_PASSWORD=... OPS_FINGERPRINT=... \
//!     cargo run -p ops-client --example smoke

use anyhow::{bail, Context, Result};
use ops_client::net::{self, Client, Event};
use ops_proto::*;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

struct Run {
    client: Client,
    rx: UnboundedReceiver<Event>,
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

    /// `expect_ok` 为 false 表示这一步应当被拒绝
    async fn step(&mut self, name: &str, request: Request, expect_ok: bool) -> Result<String> {
        let result = self.call(request).await?;
        let passed = result.is_ok() == expect_ok;
        let text = match &result {
            Ok(r) => format!("{r:?}"),
            Err(e) => e.clone(),
        };
        let short: String = text.replace('\n', " | ").chars().take(150).collect();
        println!("[{}] {name}: {short}", if passed { "PASS" } else { "FAIL" });
        if !passed {
            self.failures += 1;
        }
        Ok(text)
    }
}

impl Run {
    fn check(&mut self, name: &str, passed: bool, detail: &str) {
        let short: String = detail.replace('\n', " | ").chars().take(150).collect();
        println!("[{}] {name}: {short}", if passed { "PASS" } else { "FAIL" });
        self.failures += u32::from(!passed);
    }

    async fn job_id(&mut self, name: &str) -> Result<String> {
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
    async fn execute(&mut self, id: &str, params: Option<&str>) -> Result<(RunStatus, String)> {
        let request = Request::JobTrigger {
            id: id.into(),
            params: params.map(str::to_string),
        };
        self.step("手动执行", request, true).await?;
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let Ok(Response::Runs(page)) = self
                .call(Request::RunList {
                    job_id: Some(id.into()),
                    filter: RunFilter::All,
                    offset: 0,
                    limit: 1,
                    follow: false,
                })
                .await?
            else {
                bail!("无法列出执行记录");
            };
            let run = page.runs.first().context("没有执行记录")?;
            if run.status.finished() {
                let request = Request::RunLog {
                    run_id: run.id,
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
    let mut r = Run {
        client,
        rx,
        failures: 0,
    };
    use Request::*;
    r.step("系统信息", SystemInfo, true).await?;

    // SSL 证书
    r.step(
        "生成自签证书",
        CertSelfSigned {
            name: "smoke".into(),
            domains: vec!["smoke.test".into()],
            days: 30,
        },
        true,
    )
    .await?;
    r.step("证书列表", CertList, true).await?;

    // Nginx
    let server = WebServer::Nginx;
    r.step("配置文件列表", WebFiles { server }, true).await?;
    r.step("配置测试", WebTest { server }, true).await?;
    r.step(
        "创建 HTTPS 站点",
        WebCreateSite {
            server,
            site: SiteSpec {
                name: "smoke".into(),
                domains: "smoke.test".into(),
                kind: SiteKind::Static {
                    root: "/var/www/html".into(),
                },
                tls_cert: Some("/etc/ssl/opsd/smoke/fullchain.pem".into()),
                tls_key: Some("/etc/ssl/opsd/smoke/privkey.pem".into()),
            },
        },
        true,
    )
    .await?;
    r.step(
        "删除使用中的证书应被拒绝",
        CertDelete {
            name: "smoke".into(),
            source: CertSource::Local,
        },
        false,
    )
    .await?;
    let Ok(Response::Files(files)) = r.call(WebFiles { server }).await? else {
        bail!("无法列出配置");
    };
    let site = files
        .iter()
        .find(|f| f.path.ends_with("smoke.conf"))
        .context("找不到新建的站点")?
        .path
        .clone();
    r.step(
        "错误配置应回滚",
        WebWrite {
            server,
            path: site.clone(),
            content: "server { broken".into(),
            reload: false,
        },
        false,
    )
    .await?;
    let kept = r
        .step(
            "回滚后内容保持",
            WebRead {
                server,
                path: site.clone(),
            },
            true,
        )
        .await?;
    if !kept.contains("ssl_certificate") {
        println!("[FAIL] 回滚内容不正确");
        r.failures += 1;
    }
    r.step(
        "越界路径应被拒绝",
        WebRead {
            server,
            path: "/etc/nginx/../passwd".into(),
        },
        false,
    )
    .await?;
    r.step("删除站点", WebDelete { server, path: site }, true)
        .await?;
    r.step(
        "删除证书",
        CertDelete {
            name: "smoke".into(),
            source: CertSource::Local,
        },
        true,
    )
    .await?;

    // MySQL / MariaDB
    let db = || "smoke_db".to_string();
    let (user, host) = (|| "smoke_user".to_string(), || "localhost".to_string());
    r.step("创建数据库", DbCreate { name: db() }, true).await?;
    r.step("数据库列表", DbList, true).await?;
    r.step(
        "创建用户",
        DbUserCreate {
            user: user(),
            host: host(),
            password: r"p'a\ss; DROP DATABASE smoke_db;--".into(),
        },
        true,
    )
    .await?;
    r.step(
        "修改密码",
        DbUserPassword {
            user: user(),
            host: host(),
            password: "another'password".into(),
        },
        true,
    )
    .await?;
    r.step(
        "授权",
        DbGrant {
            user: user(),
            host: host(),
            database: db(),
            readonly: true,
        },
        true,
    )
    .await?;
    r.step(
        "撤销授权",
        DbRevoke {
            user: user(),
            host: host(),
            database: db(),
        },
        true,
    )
    .await?;
    r.step("进程列表", DbProcesses, true).await?;
    let backup = r.step("备份", DbBackup { name: db() }, true).await?;
    r.step("删除数据库", DbDrop { name: db() }, true).await?;
    let file = backup
        .split('/')
        .next_back()
        .map(|s| s.trim_end_matches("\")").to_string())
        .context("备份文件名")?;
    r.step("从备份恢复", DbRestore { file: file.clone() }, true)
        .await?;
    let list = r.step("恢复后列表", DbList, true).await?;
    if !list.contains("smoke_db") {
        println!("[FAIL] 恢复后未找到数据库");
        r.failures += 1;
    }
    r.step("删除备份", DbBackupDelete { file }, true).await?;
    r.step(
        "删除用户",
        DbUserDrop {
            user: user(),
            host: host(),
        },
        true,
    )
    .await?;
    r.step("清理数据库", DbDrop { name: db() }, true).await?;
    r.step(
        "删除系统库应被拒绝",
        DbDrop {
            name: "mysql".into(),
        },
        false,
    )
    .await?;

    // 任务调度（以普通用户运行）
    let job = Job {
        name: "smoke".into(),
        schedule: Schedule::Cron("*/2 * * * * *".into()),
        user: "nobody".into(),
        script: "id -un; id -G; echo \"param=$1\"; echo err >&2".into(),
        params: "默认".into(),
        blocking: Blocking::DiscardLater,
        enabled: false,
        ..Job::default()
    };
    r.step("创建任务", JobSave(Box::new(job.clone())), true)
        .await?;
    let id = r.job_id("smoke").await?;
    r.step(
        "预览触发时间",
        JobPreview {
            schedule: job.schedule.clone(),
        },
        true,
    )
    .await?;
    let out = r.execute(&id, Some("hello")).await?;
    r.check(
        "以指定用户执行并传参",
        out.0 == RunStatus::Success
            && out.1.starts_with("nobody\n")
            && out.1.contains("param=hello\nerr"),
        &format!("{:?} {:?}", out.0, out.1),
    );
    r.check(
        "附加组中不含 root",
        !out.1
            .lines()
            .nth(1)
            .unwrap_or("0")
            .split(' ')
            .any(|g| g == "0"),
        &out.1,
    );

    // 超时应结束整个进程组
    let slow = Job {
        name: "smoke-slow".into(),
        schedule: Schedule::Manual,
        script: "sleep 61 & sleep 62".into(),
        timeout_secs: 2,
        ..job.clone()
    };
    r.step("创建超时任务", JobSave(Box::new(slow)), true)
        .await?;
    let slow_id = r.job_id("smoke-slow").await?;
    let out = r.execute(&slow_id, None).await?;
    r.check(
        "超时终止",
        out.0 == RunStatus::Timeout,
        &format!("{:?}", out.0),
    );

    let python = Job {
        name: "smoke-py".into(),
        schedule: Schedule::Manual,
        kind: JobKind::Python,
        script: "import os\nprint(os.getuid() != 0, os.environ['OPS_PARAM'])".into(),
        ..job.clone()
    };
    r.step("创建 Python 任务", JobSave(Box::new(python)), true)
        .await?;
    let py_id = r.job_id("smoke-py").await?;
    let out = r.execute(&py_id, Some("p1")).await?;
    r.check(
        "Python 执行",
        out.0 == RunStatus::Success && out.1.contains("True p1"),
        &format!("{:?} {:?}", out.0, out.1),
    );

    // HTTP 任务访问本机 nginx
    let mut http = Job {
        name: "smoke-http".into(),
        schedule: Schedule::Manual,
        kind: JobKind::Http,
        ..job.clone()
    };
    http.http.url = "http://127.0.0.1/?q=${param}".into();
    r.step("创建 HTTP 任务", JobSave(Box::new(http)), true)
        .await?;
    let http_id = r.job_id("smoke-http").await?;
    let out = r.execute(&http_id, Some("a b")).await?;
    r.check(
        "HTTP 执行",
        out.1.contains("HTTP "),
        &format!("{:?} {:?}", out.0, out.1.lines().last()),
    );

    r.step(
        "启动调度",
        JobSetEnabled {
            id: id.clone(),
            enabled: true,
        },
        true,
    )
    .await?;
    tokio::time::sleep(std::time::Duration::from_secs(7)).await;
    r.step(
        "停止调度",
        JobSetEnabled {
            id: id.clone(),
            enabled: false,
        },
        true,
    )
    .await?;
    let Ok(Response::Runs(page)) = r
        .call(RunList {
            job_id: Some(id.clone()),
            filter: RunFilter::All,
            offset: 0,
            limit: 50,
            follow: false,
        })
        .await?
    else {
        bail!("无法列出执行记录");
    };
    let scheduled = page
        .runs
        .iter()
        .filter(|x| x.trigger == Trigger::Schedule && x.status == RunStatus::Success)
        .count();
    r.check("秒级定时触发", scheduled >= 2, &format!("{scheduled} 次"));
    r.step("运行报表", JobReport { days: 7 }, true).await?;
    r.step("系统计划任务", CronSystem, true).await?;
    for id in [id, slow_id, py_id, http_id] {
        // 等待可能仍在执行的实例结束
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        r.step("删除任务", JobDelete { id }, true).await?;
    }

    if r.failures > 0 {
        bail!("{} 项失败", r.failures);
    }
    println!("全部通过");
    Ok(())
}
