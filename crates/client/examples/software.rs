//! 软件管理联调：在一次性测试服务器上实际安装并卸载软件。切勿对生产服务器运行。
//! 由 `scripts/software-test.sh` 调用。

use anyhow::{bail, Context, Result};
use ops_client::net::{self, Client, Event};
use ops_proto::*;
use std::time::Duration;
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

    fn check(&mut self, name: &str, passed: bool, detail: &str) {
        let short: String = detail.replace('\n', " | ").chars().take(220).collect();
        println!("[{}] {name}: {short}", if passed { "PASS" } else { "FAIL" });
        self.failures += u32::from(!passed);
    }

    async fn list(&mut self) -> Result<Vec<SoftwareStatus>> {
        match self.call(Request::SoftwareList).await? {
            Ok(Response::Software(l)) => Ok(l.items),
            other => bail!("无法读取软件列表: {other:?}"),
        }
    }

    async fn status(&mut self, s: Software) -> Result<SoftwareStatus> {
        self.list()
            .await?
            .into_iter()
            .find(|i| i.software == s)
            .context("列表中缺少软件")
    }

    async fn plan(
        &mut self,
        s: Software,
        action: PackageAction,
    ) -> Result<Result<SoftwarePlan, String>> {
        let request = Request::SoftwarePlan {
            software: s,
            action,
        };
        Ok(match self.call(request).await? {
            Ok(Response::Plan(p)) => Ok(p),
            Ok(other) => bail!("响应类型错误: {other:?}"),
            Err(e) => Err(e),
        })
    }

    async fn apply(
        &mut self,
        software: Option<Software>,
        action: PackageAction,
        confirmed_remove: Vec<String>,
    ) -> Result<Result<Response, String>> {
        self.call(Request::SoftwareApply {
            software,
            action,
            confirmed_remove,
        })
        .await
    }

    async fn queue(&mut self) -> Result<Vec<SoftwareTask>> {
        match self.call(Request::SoftwareQueue { follow: true }).await? {
            Ok(Response::TaskQueue(t)) => Ok(t),
            other => bail!("无法读取队列: {other:?}"),
        }
    }

    /// 等队列空闲，返回最后一个任务和它的日志
    async fn drain(&mut self) -> Result<Vec<SoftwareTask>> {
        for _ in 0..900 {
            let tasks = self.queue().await?;
            if tasks.iter().all(|t| t.state.finished()) {
                return Ok(tasks);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        bail!("等待队列超时")
    }

    async fn log(&mut self, id: u64) -> Result<String> {
        let (mut text, mut offset) = (String::new(), 0);
        loop {
            let request = Request::SoftwareTaskLog {
                id,
                offset,
                follow: false,
            };
            let Ok(Response::TaskLog(chunk)) = self.call(request).await? else {
                bail!("无法读取任务日志");
            };
            if chunk.data.is_empty() {
                return Ok(text);
            }
            text.push_str(&chunk.data);
            offset = chunk.next_offset;
        }
    }

    async fn report(&mut self, task: &SoftwareTask) -> Result<()> {
        let ok = task.state == TaskState::Success;
        self.check(&task.title(), ok, &task.message);
        if !ok {
            let log = self.log(task.id).await?;
            let tail: Vec<&str> = log.lines().rev().take(25).collect();
            for line in tail.into_iter().rev() {
                println!("    {line}");
            }
        }
        Ok(())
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
    let supported = client.supports(FEATURE_SOFTWARE);
    let mut r = Run {
        client,
        rx,
        failures: 0,
    };
    r.check("服务端声明支持", supported, "");
    use PackageAction::*;

    r.apply(None, Refresh, vec![])
        .await?
        .map_err(anyhow::Error::msg)?;
    let tasks = r.drain().await?;
    r.report(tasks.last().context("没有任务")?).await?;

    let items = r.list().await?;
    for i in &items {
        println!(
            "    {:<8} 已装={} 可装={:?} 阻止={:?}",
            i.software.label(),
            i.installed,
            i.candidate,
            i.blocked
        );
    }
    let available: Vec<Software> = items
        .iter()
        .filter(|i| !i.installed && i.blocked.is_none())
        .map(|i| i.software)
        .collect();
    // OPS_SUBMIT="Redis,Nginx"：只提交安装后退出，用于测试服务端重启
    let named = |text: String| -> Vec<Software> {
        text.split(',')
            .filter_map(|n| {
                Software::ALL
                    .into_iter()
                    .find(|s| format!("{s:?}").eq_ignore_ascii_case(n))
            })
            .collect()
    };
    if let Ok(list) = std::env::var("OPS_SUBMIT") {
        for s in named(list) {
            let result = r.apply(Some(s), Install, vec![]).await?;
            r.check(
                &format!("提交安装 {}", s.label()),
                result.is_ok(),
                &format!("{result:?}"),
            );
        }
        std::process::exit(i32::from(r.failures > 0));
    }
    // MySQL 与 MariaDB 只装一个
    let defaults = [
        Software::Redis,
        Software::Nginx,
        Software::Php,
        Software::Mariadb,
        Software::Caddy,
        Software::Docker,
    ];
    // OPS_SOFTWARE 指定顺序；最后一项会在排队时取消
    let wanted: Vec<Software> = std::env::var("OPS_SOFTWARE")
        .map_or_else(|_| defaults.to_vec(), named)
        .into_iter()
        .filter(|s| available.contains(s))
        .collect();
    r.check(
        "至少四种软件可安装",
        wanted.len() >= 4,
        &format!("{wanted:?}"),
    );

    let first = r.plan(wanted[0], Install).await?;
    let ok = first
        .as_ref()
        .is_ok_and(|p| !p.install.is_empty() && !p.deferred);
    r.check("空闲时预览安装清单", ok, &format!("{first:?}"));

    // 连续提交，立即返回
    for s in &wanted {
        let result = r.apply(Some(*s), Install, vec![]).await?;
        r.check(
            &format!("提交安装 {}", s.label()),
            result.is_ok(),
            &format!("{result:?}"),
        );
    }
    let again = r
        .apply(Some(*wanted.last().unwrap()), Install, vec![])
        .await?;
    r.check("重复提交被拒绝", again.is_err(), &format!("{again:?}"));
    if wanted.contains(&Software::Mariadb) {
        let rival = r.apply(Some(Software::Mysql), Install, vec![]).await?;
        r.check("数据库冲突被拒绝", rival.is_err(), &format!("{rival:?}"));
    }
    let tasks = r.queue().await?;
    let queued = tasks
        .iter()
        .filter(|t| t.state == TaskState::Queued)
        .count();
    let running = tasks
        .iter()
        .filter(|t| t.state == TaskState::Running)
        .count();
    r.check(
        "同时只执行一个",
        running == 1 && queued + 1 >= wanted.len() - 1,
        &format!("执行 {running} 排队 {queued}"),
    );
    // 取消最后一个排队任务
    let last = tasks.last().context("没有任务")?.clone();
    let cancel = r.call(Request::SoftwareTaskCancel { id: last.id }).await?;
    r.check("取消排队任务", cancel.is_ok(), &format!("{cancel:?}"));
    let busy = r.plan(*wanted.last().unwrap(), Install).await?;
    r.check(
        "忙碌时预览改为延后校验",
        busy.as_ref().is_ok_and(|p| p.deferred),
        &format!("{busy:?}"),
    );

    let tasks = r.drain().await?;
    for t in tasks
        .iter()
        .filter(|t| t.software.is_some() && t.id != last.id)
    {
        r.report(t).await?;
    }
    for s in &wanted[..wanted.len() - 1] {
        let st = r.status(*s).await?;
        r.check(
            &format!("{} 状态为已安装", s.label()),
            st.installed && !st.version.is_empty(),
            &st.version,
        );
    }
    let skipped = r.status(*wanted.last().unwrap()).await?;
    r.check("取消的软件没有安装", !skipped.installed, "");

    // 有 systemd 时检查服务控制与日志
    for s in &wanted[..wanted.len() - 1] {
        let st = r.status(*s).await?;
        let Some(unit) = st.unit.clone() else {
            continue;
        };
        r.check(
            &format!("{} 安装后运行并开机启动", s.label()),
            st.active && st.enabled,
            &format!("{unit} active={} enabled={}", st.active, st.enabled),
        );
        for (action, active) in [(ServiceAction::Stop, false), (ServiceAction::Start, true)] {
            let result = r
                .call(Request::SoftwareService {
                    software: *s,
                    action,
                })
                .await?;
            let now = r.status(*s).await?.active;
            r.check(
                &format!("{} {action:?}", s.label()),
                result.is_ok() && now == active,
                &format!("{result:?}"),
            );
        }
        let logs = r
            .call(Request::SoftwareLogs {
                software: *s,
                lines: 20,
            })
            .await?;
        r.check(
            &format!("{} 服务日志", s.label()),
            logs.is_ok(),
            &format!("{logs:?}"),
        );
    }

    // 卸载：未确认删除清单时必须中止
    let target = wanted[0];
    r.apply(Some(target), Remove, vec![])
        .await?
        .map_err(anyhow::Error::msg)?;
    let tasks = r.drain().await?;
    let t = tasks.last().context("没有任务")?;
    r.check(
        "未确认清单时拒绝卸载",
        t.state == TaskState::Failed && t.message.contains("未经确认"),
        &t.message,
    );
    for s in &wanted[..wanted.len() - 1] {
        let plan = r.plan(*s, Remove).await?.map_err(anyhow::Error::msg)?;
        r.check(
            &format!("{} 卸载清单", s.label()),
            !plan.remove.is_empty(),
            &plan.remove.join(" "),
        );
        r.apply(Some(*s), Remove, plan.remove)
            .await?
            .map_err(anyhow::Error::msg)?;
        let tasks = r.drain().await?;
        r.report(tasks.last().context("没有任务")?).await?;
        let st = r.status(*s).await?;
        r.check(
            &format!("{} 已卸载", s.label()),
            !st.installed,
            &format!("{:?}", st.external),
        );
    }
    let cleared = r.call(Request::SoftwareTaskClear).await?;
    let empty = r.queue().await?.is_empty();
    r.check(
        "清理记录",
        cleared.is_ok() && empty,
        &format!("{cleared:?}"),
    );

    println!("失败项: {}", r.failures);
    std::process::exit(i32::from(r.failures > 0));
}
