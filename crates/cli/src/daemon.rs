//! 常驻连接（类似 SSH 的 ControlMaster）：一个后台进程保持到服务器的长连接，
//! 其他 `v8ctl` 进程通过本机 Unix socket 复用它，省去每次的 TCP + TLS 握手与登录，
//! 也不再需要密码。
//!
//! 本机 socket 上说的是同一套帧协议（`ClientMessage` / `ServerMessage`），
//! 所以复用方只需把 [`Session`] 建在 socket 上。socket 位于仅当前用户可进入的目录，
//! 权限 0600，凭据只在 daemon 进程内存中。

use crate::{Client, ConnectOptions, ServerError, Session};
use anyhow::{bail, Context, Result};
use ops_proto::{frame, ClientMessage, ServerMessage};
use sha2::{Digest, Sha256};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{UnixListener, UnixStream};

/// 同一台服务器、同一账号共用一个 daemon
pub struct Paths {
    pub socket: PathBuf,
    pub pid: PathBuf,
    pub log: PathBuf,
}

pub fn paths(address: &str, user: &str) -> Result<Paths> {
    let base = match std::env::var_os("V8_RUNTIME_DIR").filter(|p| !p.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => dirs::runtime_dir()
            .or_else(dirs::cache_dir)
            .context("找不到运行时目录，请设置 V8_RUNTIME_DIR")?
            .join("v8ctl"),
    };
    // unix socket 路径长度有限（macOS 约 104 字节），文件名用短哈希
    let hash = Sha256::digest(format!("{user}@{address}"));
    let name: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&base)
        .with_context(|| format!("无法创建 {}", base.display()))?;
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))?;
    Ok(Paths {
        socket: base.join(format!("{name}.sock")),
        pid: base.join(format!("{name}.pid")),
        log: base.join(format!("{name}.log")),
    })
}

/// 连接正在运行的 daemon；没有则返回 `None`
pub async fn connect_local(address: &str, user: &str) -> Option<Session> {
    let p = paths(address, user).ok()?;
    let mut stream = UnixStream::connect(&p.socket).await.ok()?;
    let hello = tokio::time::timeout(
        Duration::from_secs(5),
        frame::read::<ServerMessage>(&mut stream, frame::MAX_REPLY_FRAME),
    )
    .await
    .ok()?
    .ok()?;
    match hello {
        ServerMessage::LoggedIn {
            idle_timeout_secs,
            features,
        } => Some(Session::from_stream(
            Box::new(stream),
            idle_timeout_secs,
            features,
        )),
        _ => None,
    }
}

pub fn running_pid(p: &Paths) -> Option<u32> {
    std::fs::read_to_string(&p.pid).ok()?.trim().parse().ok()
}

struct Guard(PathBuf, PathBuf);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(&self.1);
    }
}

/// 运行 daemon，直到收到终止信号或空闲超过 `idle`（没有本机连接且没有请求）
pub async fn serve(opts: ConnectOptions, idle: Duration) -> Result<()> {
    let p = paths(&opts.address, &opts.username)?;
    // 已有 daemon 在运行则不重复启动；残留的 socket 文件直接清理
    if UnixStream::connect(&p.socket).await.is_ok() {
        bail!("已有 daemon 在运行（{}）", p.socket.display());
    }
    let _ = std::fs::remove_file(&p.socket);
    let client = Client::connect(opts).await?;
    let listener = UnixListener::bind(&p.socket)
        .with_context(|| format!("无法监听 {}", p.socket.display()))?;
    std::fs::set_permissions(&p.socket, std::fs::Permissions::from_mode(0o600))?;
    std::fs::write(&p.pid, std::process::id().to_string())?;
    let _guard = Guard(p.socket.clone(), p.pid.clone());

    let connections = Arc::new(AtomicUsize::new(0));
    let last_used = Arc::new(Mutex::new(Instant::now()));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                let (client, connections, last_used) =
                    (client.clone(), connections.clone(), last_used.clone());
                connections.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let _ = handle(stream, client, &last_used).await;
                    *last_used.lock().unwrap() = Instant::now();
                    connections.fetch_sub(1, Ordering::SeqCst);
                });
            }
            _ = tick.tick() => {
                let quiet = last_used.lock().unwrap().elapsed() > idle;
                if quiet && connections.load(Ordering::SeqCst) == 0 {
                    return Ok(());
                }
            }
            _ = term.recv() => return Ok(()),
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}

async fn handle(mut stream: UnixStream, client: Client, last_used: &Mutex<Instant>) -> Result<()> {
    let hello = ServerMessage::LoggedIn {
        idle_timeout_secs: client.idle_timeout_secs(),
        features: client.features(),
    };
    frame::write(&mut stream, &hello, frame::MAX_REPLY_FRAME).await?;
    loop {
        let msg: ClientMessage = frame::read(&mut stream, frame::MAX_REQUEST_FRAME).await?;
        *last_used.lock().unwrap() = Instant::now();
        match msg {
            ClientMessage::Ping => frame::write(&mut stream, &ServerMessage::Pong, 1024).await?,
            ClientMessage::Login { .. } => bail!("本机连接无需登录"),
            ClientMessage::Call { id, request } => {
                // 本机转发不设超时：由调用方（v8ctl --timeout）决定放弃等待
                let reply = match client
                    .call_timeout(request, Duration::from_secs(3600))
                    .await
                {
                    Ok(r) => ServerMessage::Reply { id, result: Ok(r) },
                    Err(e) => match e.downcast_ref::<ServerError>() {
                        Some(s) => ServerMessage::Reply {
                            id,
                            result: Err(s.0.clone()),
                        },
                        // 连接层错误：告诉调用方并断开这条本机连接，daemon 下次请求时会重连服务器
                        None => {
                            let fatal = ServerMessage::Fatal {
                                error: format!("{e:#}"),
                            };
                            frame::write(&mut stream, &fatal, frame::MAX_REPLY_FRAME).await?;
                            return Ok(());
                        }
                    },
                };
                frame::write(&mut stream, &reply, frame::MAX_REPLY_FRAME).await?;
                *last_used.lock().unwrap() = Instant::now();
            }
        }
    }
}
