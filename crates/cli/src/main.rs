//! `v8ctl`：V8 命令行客户端。
//!
//! 连接信息来源（优先级从高到低）：命令行参数 → 环境变量 → `profile` 配置。
//! 密码只来自 `--password-file`、环境变量 `V8_PASSWORD` 或交互输入，从不落盘。

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use clap::{Args, Parser, Subcommand};
use ops_proto::*;
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use v8ctl::config::{Profile, Profiles};
use v8ctl::{bridge, ExecStream, Proxy, ServerError, Session};

#[derive(Parser)]
#[command(
    name = "v8ctl",
    version,
    about = "V8 命令行客户端：管理运行 opsd 的 Linux 服务器"
)]
struct Cli {
    #[command(flatten)]
    conn: Conn,
    /// 输出完整 JSON（便于脚本和 AI 工具解析）
    #[arg(long, global = true)]
    json: bool,
    /// 单个请求的等待秒数
    #[arg(long, global = true, default_value_t = 600)]
    timeout: u64,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Args)]
struct Conn {
    /// 使用已保存的配置（默认配置见 `profile use`）
    #[arg(short = 'p', long, global = true, env = "V8_PROFILE")]
    profile: Option<String>,
    /// 服务器地址 host[:port]，默认端口 7810
    #[arg(short = 'a', long, global = true, env = "V8_ADDR")]
    addr: Option<String>,
    #[arg(short = 'u', long, global = true, env = "V8_USER")]
    user: Option<String>,
    /// 证书指纹（SHA-256），与服务器上 `sudo opsd fingerprint` 核对
    #[arg(long, global = true, env = "V8_FINGERPRINT")]
    fingerprint: Option<String>,
    /// 经代理连接：http://[用户:密码@]主机:端口 或 socks5://…（本机地址始终直连）
    #[arg(long, global = true, env = "V8_PROXY", hide_env_values = true)]
    proxy: Option<String>,
    /// 不使用代理（忽略配置中保存的代理）
    #[arg(long, global = true, conflicts_with = "proxy")]
    no_proxy: bool,
    /// 经 V8 桌面客户端的授权管理这台服务器（名称或地址，见 `v8ctl servers`）；
    /// 只有一台被授权的服务器时可省略
    #[arg(short = 's', long, global = true, env = "V8_SERVER")]
    server: Option<String>,
    /// 不复用后台 daemon，每次新建连接
    #[arg(long, global = true, env = "V8_NO_DAEMON")]
    no_daemon: bool,
    /// 从文件读取密码（也可用环境变量 V8_PASSWORD）
    #[arg(long, global = true)]
    password_file: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Cmd {
    /// 常驻连接：后台保持到服务器的长连接，之后的命令自动复用（无需再输入密码）
    #[command(subcommand)]
    Daemon(DaemonCmd),
    /// 向 V8 桌面客户端申请授权（需要在 V8 里批准），之后可直接管理所选服务器、调用 AI 助手
    Register {
        /// 显示在批准弹窗里的应用名称
        #[arg(long, default_value = "v8ctl")]
        name: String,
        /// 等待批准的秒数
        #[arg(long, default_value_t = 120)]
        wait: u64,
    },
    /// 撤销本工具的授权并删除保存的令牌
    Logout,
    /// 列出已授权的服务器
    Servers,
    /// 向 V8 里配置的 AI 助手提问；助手通过本授权在被授权的服务器上工作
    Ask {
        /// 助手名称（V8 设置 → AI 助手 中的名称），默认用 V8 的默认助手
        #[arg(long)]
        agent: Option<String>,
        /// 自动批准助手的权限请求
        #[arg(long)]
        yes: bool,
        /// 同时显示助手的思考与工具调用
        #[arg(long)]
        verbose: bool,
        #[arg(required = true, trailing_var_arg = true)]
        prompt: Vec<String>,
    },
    /// 获取服务器证书指纹（不发送账号信息）
    Fingerprint { addr: String },
    /// 管理已保存的连接配置
    #[command(subcommand)]
    Profile(ProfileCmd),
    /// 系统概览与服务状态
    Info,
    /// 控制服务：nginx、caddy、mysql、docker、cron
    Service { service: SvcArg, action: ActionArg },
    /// 在服务器上以 root 执行命令（服务端需允许 exec）
    Exec {
        #[arg(long)]
        cwd: Option<String>,
        /// 命令超时秒数（服务端上限 5 分钟）
        #[arg(long, default_value_t = 60)]
        cmd_timeout: u32,
        /// 要执行的命令，经 shell 解释
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// 列出服务器目录
    Ls { path: String },
    /// 输出服务器上的文本文件（1 MB 以内）
    Cat { path: String },
    /// 写入服务器文本文件，内容来自 --from 或标准输入
    Write {
        path: String,
        #[arg(long)]
        from: Option<PathBuf>,
    },
    /// 上传本地文件
    Upload {
        local: PathBuf,
        remote: String,
        #[arg(long)]
        overwrite: bool,
    },
    /// 下载服务器文件
    Download { remote: String, local: PathBuf },
    /// 新建目录
    Mkdir { path: String },
    /// 删除文件或目录（默认移入回收站）
    Rm {
        paths: Vec<String>,
        #[arg(long)]
        permanent: bool,
    },
    /// Docker 容器
    #[command(subcommand)]
    Docker(DockerCmd),
    /// MySQL / MariaDB 数据库
    #[command(subcommand)]
    Db(DbCmd),
    /// Nginx / Caddy 站点列表
    Sites {
        #[arg(long, default_value = "nginx")]
        server: WebArg,
    },
    /// 校验 Web 服务配置
    WebTest {
        #[arg(long, default_value = "nginx")]
        server: WebArg,
    },
    /// SSL 证书列表
    Certs,
    /// 任务调度
    #[command(subcommand)]
    Job(JobCmd),
    /// 直接发送协议请求（Request 的 JSON；`-` 表示读标准输入），用于尚未封装的功能
    Call { json: String },
}

#[derive(Subcommand)]
enum DaemonCmd {
    /// 启动（需要密码，只在 daemon 内存中保留）
    Start {
        /// 没有任何本机连接和请求超过这么多秒后自动退出
        #[arg(long, default_value_t = 900)]
        idle: u64,
    },
    Stop,
    Status,
    /// 内部使用：在前台运行 daemon，从标准输入读取启动参数
    #[command(hide = true)]
    Run,
}

#[derive(Subcommand)]
enum ProfileCmd {
    /// 添加或更新配置；未给 --fingerprint 时只显示指纹，核对后加 --trust 或 --fingerprint 再执行
    Add {
        name: String,
        #[arg(long)]
        addr: String,
        #[arg(long)]
        user: String,
        #[arg(long)]
        fingerprint: Option<String>,
        /// 该配置连接时使用的代理（不要在其中写密码）
        #[arg(long = "use-proxy", value_name = "URL")]
        use_proxy: Option<String>,
        /// 信任服务器当前出示的指纹（首次连接，请先通过可信渠道核对）
        #[arg(long)]
        trust: bool,
    },
    List,
    Remove {
        name: String,
    },
    /// 设为默认配置
    Use {
        name: String,
    },
}

#[derive(Subcommand)]
enum DockerCmd {
    Ps,
    Logs {
        id: String,
        #[arg(long, default_value_t = 200)]
        lines: u32,
    },
    Start {
        id: String,
    },
    Stop {
        id: String,
    },
    Restart {
        id: String,
    },
    Rm {
        id: String,
    },
}

#[derive(Subcommand)]
enum DbCmd {
    List,
    Users,
    Backup { name: String },
    Backups,
}

#[derive(Subcommand)]
enum JobCmd {
    List,
    /// 立即执行一次
    Run {
        id: String,
        params: Option<String>,
    },
    /// 最近的执行记录
    Runs {
        id: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// 查看某次执行的日志
    Log {
        run_id: i64,
    },
}

#[derive(Clone, clap::ValueEnum)]
enum SvcArg {
    Nginx,
    Caddy,
    Mysql,
    Docker,
    Cron,
}

#[derive(Clone, clap::ValueEnum)]
enum ActionArg {
    Start,
    Stop,
    Restart,
    Reload,
    Enable,
    Disable,
}

#[derive(Clone, clap::ValueEnum)]
enum WebArg {
    Nginx,
    Caddy,
}

impl From<SvcArg> for Service {
    fn from(s: SvcArg) -> Self {
        match s {
            SvcArg::Nginx => Service::Nginx,
            SvcArg::Caddy => Service::Caddy,
            SvcArg::Mysql => Service::Mysql,
            SvcArg::Docker => Service::Docker,
            SvcArg::Cron => Service::Cron,
        }
    }
}

impl From<ActionArg> for ServiceAction {
    fn from(a: ActionArg) -> Self {
        match a {
            ActionArg::Start => ServiceAction::Start,
            ActionArg::Stop => ServiceAction::Stop,
            ActionArg::Restart => ServiceAction::Restart,
            ActionArg::Reload => ServiceAction::Reload,
            ActionArg::Enable => ServiceAction::Enable,
            ActionArg::Disable => ServiceAction::Disable,
        }
    }
}

impl From<WebArg> for WebServer {
    fn from(w: WebArg) -> Self {
        match w {
            WebArg::Nginx => WebServer::Nginx,
            WebArg::Caddy => WebServer::Caddy,
        }
    }
}

#[tokio::main]
async fn main() {
    let code = match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("错误: {e:#}");
            // 服务端拒绝与本地/连接错误区分开，便于脚本判断
            if e.downcast_ref::<ServerError>().is_some() {
                3
            } else {
                1
            }
        }
    };
    std::process::exit(code);
}

fn password(conn: &Conn) -> Result<String> {
    if let Some(file) = &conn.password_file {
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("无法读取密码文件 {}", file.display()))?;
        return Ok(text.trim_end_matches(['\n', '\r']).to_string());
    }
    if let Ok(p) = std::env::var("V8_PASSWORD") {
        return Ok(p);
    }
    if std::io::stdin().is_terminal() {
        return Ok(rpassword::prompt_password("密码: ")?);
    }
    bail!("需要密码：设置 V8_PASSWORD、使用 --password-file，或在终端中交互输入")
}

fn resolve(conn: &Conn) -> Result<Profile> {
    let saved = Profiles::load()?;
    let base = saved
        .resolve(conn.profile.as_deref())?
        .map(|(_, p)| p.clone())
        .unwrap_or_default();
    let pick = |flag: &Option<String>, stored: String| flag.clone().unwrap_or(stored);
    let p = Profile {
        addr: pick(&conn.addr, base.addr),
        user: pick(&conn.user, base.user),
        fingerprint: pick(&conn.fingerprint, base.fingerprint),
        proxy: base.proxy,
    };
    if p.addr.is_empty() || p.user.is_empty() || p.fingerprint.is_empty() {
        bail!("缺少连接信息：用 `v8ctl profile add` 保存，或提供 --addr/--user/--fingerprint（环境变量 V8_ADDR/V8_USER/V8_FINGERPRINT）");
    }
    Ok(p)
}

/// 命令行/环境变量优先于配置中保存的代理（返回原始地址，可能含凭据）
fn proxy_str(conn: &Conn, saved: Option<&str>) -> Option<String> {
    if conn.no_proxy {
        return None;
    }
    conn.proxy
        .as_deref()
        .or(saved)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn proxy_of(conn: &Conn, saved: Option<&str>) -> Result<Option<Proxy>> {
    proxy_str(conn, saved)
        .as_deref()
        .map(Proxy::parse)
        .transpose()
}

/// 没有给出直连信息时才走授权；给了 `--server` 则一定走授权
fn has_direct_info(conn: &Conn) -> bool {
    conn.addr.is_some() || conn.profile.is_some()
}

async fn open(conn: &Conn) -> Result<Session> {
    if let Some(server) = &conn.server {
        let grant = bridge::SavedGrant::load()?
            .context("还没有授权：先运行 `v8ctl register`，并在 V8 里批准")?;
        return bridge::session(&grant.token, server).await;
    }
    let p = match resolve(conn) {
        Ok(p) => p,
        Err(e) => {
            // 没有配置直连信息：有授权就用授权
            if !has_direct_info(conn) {
                if let Some(grant) = bridge::SavedGrant::load()? {
                    return bridge::session(&grant.token, "").await;
                }
            }
            return Err(e);
        }
    };
    // 优先复用后台 daemon 的连接
    #[cfg(unix)]
    if !conn.no_daemon {
        if let Some(s) = v8ctl::daemon::connect_local(&p.addr, &p.user).await {
            return Ok(s);
        }
    }
    let proxy = proxy_of(conn, p.proxy.as_deref())?;
    let pw = password(conn)?;
    v8ctl::connect_with(&p.addr, &p.user, &pw, &p.fingerprint, proxy.as_ref()).await
}

#[cfg(unix)]
mod daemon_cmd {
    use super::*;
    use std::os::unix::process::CommandExt;
    use v8ctl::daemon;

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Boot {
        address: String,
        username: String,
        password: String,
        fingerprint: String,
        proxy: Option<String>,
        idle_secs: u64,
    }

    pub async fn run(cmd: &DaemonCmd, conn: &Conn) -> Result<i32> {
        if let DaemonCmd::Run = cmd {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            let b: Boot = serde_json::from_str(&text).context("启动参数无效")?;
            let proxy = b.proxy.as_deref().map(Proxy::parse).transpose()?;
            let opts = v8ctl::ConnectOptions {
                address: b.address,
                username: b.username,
                password: b.password,
                fingerprint: v8ctl::normalize_fingerprint(&b.fingerprint)?,
                proxy,
            };
            daemon::serve(opts, Duration::from_secs(b.idle_secs)).await?;
            return Ok(0);
        }
        let p = resolve(conn)?;
        let paths = daemon::paths(&p.addr, &p.user)?;
        match cmd {
            DaemonCmd::Status => match daemon::connect_local(&p.addr, &p.user).await {
                Some(s) => {
                    println!(
                        "运行中  pid={}  {}",
                        daemon::running_pid(&paths).unwrap_or(0),
                        paths.socket.display()
                    );
                    println!("服务端功能: {}", s.features().join(" "));
                    Ok(0)
                }
                None => {
                    println!("未运行");
                    Ok(1)
                }
            },
            DaemonCmd::Stop => {
                let Some(pid) = daemon::running_pid(&paths) else {
                    println!("未运行");
                    return Ok(0);
                };
                std::process::Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .status()
                    .context("无法执行 kill")?;
                for _ in 0..30 {
                    if !paths.socket.exists() {
                        println!("已停止");
                        return Ok(0);
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                bail!("daemon 没有及时退出（pid {pid}）")
            }
            DaemonCmd::Start { idle } => {
                if daemon::connect_local(&p.addr, &p.user).await.is_some() {
                    println!("已在运行");
                    return Ok(0);
                }
                let boot = Boot {
                    address: p.addr.clone(),
                    username: p.user.clone(),
                    password: password(conn)?,
                    fingerprint: p.fingerprint.clone(),
                    proxy: proxy_str(conn, p.proxy.as_deref()),
                    idle_secs: *idle,
                };
                // 日志只含 daemon 自己的错误信息，不含凭据
                let log = {
                    use std::os::unix::fs::OpenOptionsExt;
                    std::fs::OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .mode(0o600)
                        .open(&paths.log)?
                };
                let mut child = std::process::Command::new(std::env::current_exe()?)
                    .args(["daemon", "run"])
                    .stdin(std::process::Stdio::piped())
                    .stdout(log.try_clone()?)
                    .stderr(log)
                    // 脱离当前终端的进程组，关闭终端或 Ctrl-C 不影响它
                    .process_group(0)
                    .spawn()
                    .context("无法启动 daemon")?;
                // 凭据经管道传递，不出现在命令行参数或环境变量里
                child
                    .stdin
                    .take()
                    .context("stdin")?
                    .write_all(serde_json::to_string(&boot)?.as_bytes())?;
                for _ in 0..300 {
                    if daemon::connect_local(&p.addr, &p.user).await.is_some() {
                        println!("已启动  pid={}", child.id());
                        return Ok(0);
                    }
                    if child.try_wait()?.is_some() {
                        let log = std::fs::read_to_string(&paths.log).unwrap_or_default();
                        bail!("daemon 启动失败：{}", log.trim());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                bail!("等待 daemon 启动超时，日志: {}", paths.log.display())
            }
            DaemonCmd::Run => unreachable!(),
        }
    }
}

async fn run(cli: Cli) -> Result<i32> {
    let json = cli.json;
    let limit = Duration::from_secs(cli.timeout);
    match &cli.command {
        Cmd::Fingerprint { addr } => {
            let proxy = proxy_of(&cli.conn, None)?;
            println!(
                "{}",
                v8ctl::probe_fingerprint_with(addr, proxy.as_ref()).await?
            );
            return Ok(0);
        }
        Cmd::Register { name, wait } => {
            let saved = bridge::register(name, Duration::from_secs(*wait), |code| {
                eprintln!("请在 V8 桌面客户端里批准这次授权，验证码 {code}（与弹窗里的一致）…");
            })
            .await?;
            saved.save()?;
            let g = &saved.grant;
            println!("已授权 {}", g.name);
            for s in &g.servers {
                println!("  服务器 {}  {}@{}", s.name, s.username, s.address);
            }
            println!(
                "  AI 助手: {}  只读: {}",
                if g.ai { "允许" } else { "不允许" },
                if g.read_only { "是" } else { "否" }
            );
            return Ok(0);
        }
        Cmd::Logout => {
            if let Some(grant) = bridge::SavedGrant::load()? {
                // 先在 V8 里撤销；V8 没有运行或已撤销时只删除本地令牌
                if let Ok(mut ops) = bridge::Ops::connect(&grant.token).await {
                    let _ = ops.call(ops_proto::OpsOp::Revoke).await;
                }
            }
            bridge::SavedGrant::remove()?;
            println!("已撤销授权");
            return Ok(0);
        }
        Cmd::Servers => {
            let grant = bridge::SavedGrant::load()?
                .context("还没有授权：先运行 `v8ctl register`，并在 V8 里批准")?;
            let info = bridge::Ops::connect(&grant.token).await?.info().await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                for s in &info.servers {
                    println!("{}\t{}@{}", s.name, s.username, s.address);
                }
            }
            return Ok(0);
        }
        Cmd::Ask {
            agent,
            yes,
            verbose,
            prompt,
        } => {
            let grant = bridge::SavedGrant::load()?
                .context("还没有授权：先运行 `v8ctl register`，并在 V8 里批准")?;
            let info = bridge::Ops::connect(&grant.token).await?.info().await?;
            if !info.ai {
                bail!("这个授权没有允许使用 AI 助手：请重新注册，并在批准时勾选“允许使用 AI 助手”");
            }
            let options = v8ctl::ask::Options {
                prompt: prompt.join(" "),
                server: cli.conn.server.clone().unwrap_or_default(),
                agent: agent.clone(),
                yes: *yes,
                json,
                verbose: *verbose,
            };
            return v8ctl::ask::run(&grant.token, info.servers, options).await;
        }
        Cmd::Profile(cmd) => return profile(cmd, &cli.conn).await,
        #[cfg(unix)]
        Cmd::Daemon(cmd) => return daemon_cmd::run(cmd, &cli.conn).await,
        #[cfg(not(unix))]
        Cmd::Daemon(_) => bail!("daemon 仅支持 macOS 和 Linux"),
        _ => {}
    }
    let mut s = open(&cli.conn).await?;
    macro_rules! call {
        ($req:expr) => {
            s.call_timeout($req, limit)
        };
    }
    // 把常见命令映射为请求
    let request = match cli.command {
        Cmd::Info => Request::SystemInfo,
        Cmd::Service { service, action } => Request::ServiceControl {
            service: service.into(),
            action: action.into(),
        },
        Cmd::Exec {
            cwd,
            cmd_timeout,
            command,
        } => {
            let mut stream =
                ExecStream::start(&mut s, &command.join(" "), cwd.as_deref(), cmd_timeout).await?;
            // Ctrl-C：第一次请求服务端终止命令并等它收尾，第二次直接退出
            let interrupts = Arc::new(AtomicU32::new(0));
            {
                let n = interrupts.clone();
                tokio::spawn(async move {
                    while tokio::signal::ctrl_c().await.is_ok() {
                        n.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
            let mut killed = false;
            let mut last = None;
            // 轮询等待取短值，便于及时响应 Ctrl-C；有新输出时服务端会立即返回
            while let Some(chunk) = stream.next_wait(&mut s, 1000).await? {
                if json {
                    if !chunk.data.is_empty() || chunk.done {
                        println!("{}", serde_json::to_string(&chunk)?);
                    }
                } else {
                    if chunk.skipped > 0 {
                        eprintln!("（输出过长，丢失了 {} 字节）", chunk.skipped);
                    }
                    print!("{}", chunk.data);
                    std::io::stdout().flush()?;
                }
                let done = chunk.done;
                last = Some(chunk);
                if done {
                    break;
                }
                let n = interrupts.load(Ordering::SeqCst);
                if n >= 2 {
                    return Ok(130);
                }
                if n == 1 && !killed {
                    killed = true;
                    stream.kill(&mut s).await?;
                }
            }
            let Some(r) = last else {
                bail!("服务器响应异常");
            };
            if !json && r.timed_out {
                eprintln!("命令超时，已被服务端结束");
            }
            return Ok(match (r.exit_code, r.timed_out, r.killed) {
                (Some(c), _, _) => c,
                (None, true, _) => 124,
                (None, _, true) => 130,
                _ => 1,
            });
        }
        Cmd::Ls { path } => Request::FileList { path },
        Cmd::Cat { path } => Request::FileRead { path },
        Cmd::Write { path, from } => {
            let mut content = String::new();
            match from {
                Some(f) => content = std::fs::read_to_string(&f)?,
                None => {
                    std::io::stdin().read_to_string(&mut content)?;
                }
            }
            Request::ExecWriteFile { path, content }
        }
        Cmd::Upload {
            local,
            remote,
            overwrite,
        } => {
            let data =
                std::fs::read(&local).with_context(|| format!("无法读取 {}", local.display()))?;
            let id = format!("v8ctl-{}", std::process::id());
            let mut offset = 0u64;
            let total = data.len();
            let mut chunks: Vec<&[u8]> = data.chunks(FILE_CHUNK).collect();
            if chunks.is_empty() {
                chunks.push(&[]);
            }
            let last = chunks.len() - 1;
            for (i, chunk) in chunks.into_iter().enumerate() {
                let req = Request::FileUpload {
                    path: remote.clone(),
                    id: id.clone(),
                    offset,
                    data: STANDARD.encode(chunk),
                    done: i == last,
                    overwrite,
                };
                if let Err(e) = call!(req).await {
                    let _ = call!(Request::FileOperate(FileOp::AbortUpload {
                        path: remote.clone(),
                        id: id.clone(),
                    }))
                    .await;
                    return Err(e);
                }
                offset += chunk.len() as u64;
            }
            println!("已上传 {total} 字节到 {remote}");
            return Ok(0);
        }
        Cmd::Download { remote, local } => {
            let mut file = std::fs::File::create(&local)
                .with_context(|| format!("无法创建 {}", local.display()))?;
            let mut offset = 0u64;
            loop {
                let Response::Chunk(c) = call!(Request::FileDownload {
                    path: remote.clone(),
                    offset,
                })
                .await?
                else {
                    bail!("服务器响应异常");
                };
                let bytes = STANDARD.decode(&c.data).context("数据块格式错误")?;
                file.write_all(&bytes)?;
                offset += bytes.len() as u64;
                if bytes.is_empty() || offset >= c.size {
                    break;
                }
            }
            println!("已下载 {offset} 字节到 {}", local.display());
            return Ok(0);
        }
        Cmd::Mkdir { path } => Request::FileOperate(FileOp::Create { path, dir: true }),
        Cmd::Rm { paths, permanent } => Request::FileOperate(FileOp::Delete { paths, permanent }),
        Cmd::Docker(d) => match d {
            DockerCmd::Ps => Request::DockerContainers,
            DockerCmd::Logs { id, lines } => Request::DockerLogs { id, lines },
            DockerCmd::Start { id } => container(id, ContainerAction::Start),
            DockerCmd::Stop { id } => container(id, ContainerAction::Stop),
            DockerCmd::Restart { id } => container(id, ContainerAction::Restart),
            DockerCmd::Rm { id } => container(id, ContainerAction::Remove),
        },
        Cmd::Db(d) => match d {
            DbCmd::List => Request::DbList,
            DbCmd::Users => Request::DbUsers,
            DbCmd::Backup { name } => Request::DbBackup { name },
            DbCmd::Backups => Request::DbBackups,
        },
        Cmd::Sites { server } => Request::SiteList {
            server: server.into(),
        },
        Cmd::WebTest { server } => Request::WebTest {
            server: server.into(),
        },
        Cmd::Certs => Request::CertList,
        Cmd::Job(j) => match j {
            JobCmd::List => Request::JobList { follow: false },
            JobCmd::Run { id, params } => Request::JobTrigger { id, params },
            JobCmd::Runs { id, limit } => Request::RunList {
                job_id: id,
                filter: RunFilter::All,
                offset: 0,
                limit,
                follow: false,
            },
            JobCmd::Log { run_id } => Request::RunLog {
                run_id,
                offset: 0,
                follow: false,
            },
        },
        Cmd::Call { json: text } => {
            let text = if text == "-" {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            } else {
                text
            };
            serde_json::from_str(&text).context("请求 JSON 无法解析为 Request")?
        }
        Cmd::Fingerprint { .. }
        | Cmd::Profile(_)
        | Cmd::Daemon(_)
        | Cmd::Register { .. }
        | Cmd::Logout
        | Cmd::Servers
        | Cmd::Ask { .. } => unreachable!(),
    };
    let reply = call!(request).await?;
    if json {
        print_json(&reply)?;
    } else {
        render(&reply);
    }
    Ok(0)
}

fn container(id: String, action: ContainerAction) -> Request {
    Request::DockerContainerAction { id, action }
}

async fn profile(cmd: &ProfileCmd, conn: &Conn) -> Result<i32> {
    let mut store = Profiles::load()?;
    match cmd {
        ProfileCmd::Add {
            name,
            addr,
            user,
            fingerprint,
            use_proxy,
            trust,
        } => {
            // 保存的代理不含凭据；--proxy / V8_PROXY 仅用于本次探测
            let saved_proxy = match use_proxy {
                Some(u) => {
                    let p = Proxy::parse(u)?;
                    if p.has_credentials() {
                        bail!("配置文件不保存代理的用户名和密码：请去掉凭据，连接时用 V8_PROXY 或 --proxy 提供");
                    }
                    Some(u.trim().to_string())
                }
                None => None,
            };
            let probe_proxy = proxy_of(conn, saved_proxy.as_deref())?;
            let fp = match (fingerprint, trust) {
                (Some(f), _) => v8ctl::normalize_fingerprint(f)?,
                (None, true) => v8ctl::probe_fingerprint_with(addr, probe_proxy.as_ref()).await?,
                (None, false) => {
                    let seen = v8ctl::probe_fingerprint_with(addr, probe_proxy.as_ref()).await?;
                    println!("服务器证书指纹: {seen}");
                    println!("请与服务器上 `sudo opsd fingerprint` 的输出核对，一致后重新执行并加 --trust");
                    return Ok(2);
                }
            };
            if store.profiles.is_empty() {
                store.default = Some(name.clone());
            }
            store.profiles.insert(
                name.clone(),
                Profile {
                    addr: addr.clone(),
                    user: user.clone(),
                    fingerprint: fp.clone(),
                    proxy: saved_proxy,
                },
            );
            store.save()?;
            println!("已保存配置 {name}（指纹 {fp}）");
        }
        ProfileCmd::List => {
            for (n, p) in &store.profiles {
                let mark = if store.default.as_deref() == Some(n) {
                    "*"
                } else {
                    " "
                };
                println!(
                    "{mark} {n}\t{}@{}\t{}\t{}",
                    p.user,
                    p.addr,
                    p.fingerprint,
                    p.proxy.as_deref().unwrap_or("-")
                );
            }
        }
        ProfileCmd::Remove { name } => {
            if store.profiles.remove(name).is_none() {
                bail!("没有名为 {name} 的配置");
            }
            if store.default.as_deref() == Some(name) {
                store.default = None;
            }
            store.save()?;
        }
        ProfileCmd::Use { name } => {
            if !store.profiles.contains_key(name) {
                bail!("没有名为 {name} 的配置");
            }
            store.default = Some(name.clone());
            store.save()?;
        }
    }
    Ok(0)
}

fn print_json(r: &Response) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(r)?);
    Ok(())
}

fn render(r: &Response) {
    match r {
        Response::Ok(s) | Response::Text(s) => println!("{s}"),
        Response::Table(t) => table(t),
        Response::TextFile(f) => print!("{}", f.content),
        Response::Listing(l) => {
            for e in &l.entries {
                let kind = match e.kind {
                    FileKind::Dir => "d",
                    FileKind::File => "-",
                    FileKind::Other => "?",
                };
                let slash = if e.kind == FileKind::Dir { "/" } else { "" };
                println!(
                    "{kind}{:04o} {:<8} {:<8} {:>12} {}{slash}",
                    e.mode & 0o7777,
                    e.owner,
                    e.group,
                    e.size,
                    e.name
                );
            }
            if l.truncated {
                eprintln!("（条目过多，只显示了一部分）");
            }
        }
        Response::System(i) => {
            println!(
                "{}  {}  内核 {}  opsd {}",
                i.hostname, i.os, i.kernel, i.server_version
            );
            println!(
                "运行 {} 天  CPU {} 核  负载 {:.2} {:.2} {:.2}",
                i.uptime_secs / 86400,
                i.cpus,
                i.load[0],
                i.load[1],
                i.load[2]
            );
            println!(
                "内存 {}/{} MB",
                (i.mem_total_kb - i.mem_available_kb.min(i.mem_total_kb)) / 1024,
                i.mem_total_kb / 1024
            );
            for d in &i.disks {
                println!(
                    "磁盘 {:<20} {}/{} GB",
                    d.mount,
                    d.used_kb / 1048576,
                    d.total_kb / 1048576
                );
            }
            for s in &i.services {
                let state = match (s.installed, s.active) {
                    (false, _) => "未安装",
                    (true, true) => "运行中",
                    (true, false) => "已停止",
                };
                println!("服务 {:<14} {state}  {}", s.service.label(), s.version);
            }
        }
        Response::Certs(list) => {
            for c in list {
                println!(
                    "{:<24} 剩余 {:>4} 天  {}",
                    c.name,
                    c.days_left,
                    c.domains.join(" ")
                );
            }
        }
        Response::Jobs(l) => {
            for v in &l.jobs {
                println!(
                    "{}\t{}\t{}\t运行 {}",
                    v.job.id,
                    v.job.name,
                    if v.job.enabled { "启用" } else { "停用" },
                    v.running
                );
            }
        }
        Response::Log(c) => print!("{}", c.data),
        Response::TaskLog(l) => print!("{}", l.data),
        Response::Exec(e) => print!("{}", e.output),
        // 其余类型没有专门的排版，直接给 JSON
        other => match serde_json::to_string_pretty(other) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("无法显示结果: {e}"),
        },
    }
}

fn table(t: &Table) {
    let mut widths: Vec<usize> = t.columns.iter().map(|c| c.chars().count()).collect();
    for row in &t.rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }
    let line = |cells: &[String]| {
        let parts: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let w = widths.get(i).copied().unwrap_or(0);
                format!("{c:<w$}")
            })
            .collect();
        println!("{}", parts.join("  ").trim_end());
    };
    line(&t.columns);
    for row in &t.rows {
        line(row);
    }
}
