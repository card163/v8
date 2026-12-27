//! 加密 TCP 服务：连接限制、登录认证与请求分发。

use crate::auth::{RateLimiter, UserStore};
use crate::config::{Cidr, Config, DEFAULT_CONFIG};
use crate::{modules, tls};
use anyhow::{bail, Context, Result};
use ops_proto::{frame, ClientMessage, Request, Response, ServerMessage, PROTOCOL_VERSION};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

const MAX_CONNECTIONS: usize = 256;
const MAX_CONNECTIONS_PER_IP: u32 = 16;
/// 单个连接上同时执行的请求数
const MAX_INFLIGHT: usize = 8;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(15);
/// 超过该时间收不到任何数据（含心跳）则认为连接已失效
const DEAD_PEER_TIMEOUT: Duration = Duration::from_secs(ops_proto::PING_INTERVAL_SECS * 3);
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

pub struct App {
    pub ctx: modules::Context,
    users: UserStore,
    limiter: RateLimiter,
    /// 限制并发的密码哈希运算，避免内存被耗尽
    hashing: Semaphore,
    idle_timeout: Duration,
    max_session: Duration,
    allow_exec: bool,
}

impl App {
    pub fn new(cfg: &Config) -> Arc<App> {
        let ctx = modules::Context::new(cfg.paths.clone());
        // 账号、私钥、审计日志和程序本身不能经文件管理读取或改动
        let mut private = vec![
            PathBuf::from(DEFAULT_CONFIG).with_file_name(""),
            cfg.users_file.clone(),
            cfg.tls_key.clone(),
            cfg.paths.log_dir.clone(),
        ];
        private.extend(cfg.paths.mysql_defaults_file.clone());
        private.extend(std::env::current_exe().ok());
        ctx.protect(private);
        Arc::new(App {
            ctx,
            users: UserStore::new(&cfg.users_file),
            limiter: RateLimiter::default(),
            hashing: Semaphore::new(4),
            idle_timeout: Duration::from_secs(cfg.idle_timeout_mins.max(1) * 60),
            max_session: Duration::from_secs(cfg.max_session_hours.max(1) * 3600),
            allow_exec: cfg.allow_exec,
        })
    }
}

/// 一条已认证的连接
struct Session {
    user: String,
    ip: IpAddr,
    /// 登录时的密码哈希；账号被删除或改密后会话失效
    password_hash: Mutex<String>,
}

pub async fn serve(cfg: Config) -> Result<()> {
    let listener = TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("无法监听 {}", cfg.listen))?;
    tracing::info!("opsd 已启动，监听 tcp://{} (TLS 1.3)", cfg.listen);
    tracing::info!("证书指纹 SHA-256: {}", tls::fingerprint(&cfg.tls_cert)?);
    serve_on(listener, cfg).await
}

pub async fn serve_on(listener: TcpListener, cfg: Config) -> Result<()> {
    let acceptor = TlsAcceptor::from(tls::server_config(&cfg.tls_cert, &cfg.tls_key)?);
    let allow: Vec<Cidr> = cfg.allow_list()?;
    let app = App::new(&cfg);
    app.ctx.prepare()?;
    app.ctx.start_jobs(cfg.job_retention_days)?;
    app.ctx.start_software()?;
    // 重新拉起应该处于挂载状态的对象存储，不阻塞启动
    let paths = cfg.paths.clone();
    tokio::spawn(async move { crate::modules::storage::restore(&paths).await });

    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let counts = Arc::new(Mutex::new(HashMap::new()));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("accept 失败: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let ip = peer.ip().to_canonical();
        if !allow.is_empty() && !allow.iter().any(|c| c.contains(ip)) {
            tracing::warn!(%ip, "来源不在允许列表中");
            continue;
        }
        let Some(guard) = ConnGuard::acquire(&counts, ip) else {
            continue;
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let (acceptor, app) = (acceptor.clone(), app.clone());
        tokio::spawn(async move {
            let _held = (guard, slot);
            if let Err(e) = handle(app, acceptor, stream, peer).await {
                tracing::debug!(%ip, "连接结束: {e:#}");
            }
        });
    }
}

async fn handle(
    app: Arc<App>,
    acceptor: TlsAcceptor,
    stream: TcpStream,
    peer: SocketAddr,
) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let tls = timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await??;
    if tls.get_ref().1.alpn_protocol() != Some(ops_proto::ALPN) {
        bail!("客户端协议不匹配");
    }
    let (mut reader, mut writer) = tokio::io::split(tls);
    let session = match login(&app, &mut reader, peer.ip().to_canonical()).await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            let msg = ServerMessage::Fatal {
                error: e.to_string(),
            };
            send(&mut writer, &msg).await?;
            let _ = writer.shutdown().await;
            return Err(e);
        }
    };
    let mut features: Vec<String> = vec![
        ops_proto::FEATURE_SOFTWARE.into(),
        ops_proto::FEATURE_SITES.into(),
        ops_proto::FEATURE_BACKUP_JOB.into(),
        ops_proto::FEATURE_FILES.into(),
        ops_proto::FEATURE_SETTINGS.into(),
        ops_proto::FEATURE_STORAGE.into(),
    ];
    if app.allow_exec {
        features.push(ops_proto::FEATURE_EXEC.into());
        features.push(ops_proto::FEATURE_EXEC_STREAM.into());
    }
    let hello = ServerMessage::LoggedIn {
        idle_timeout_secs: app.idle_timeout.as_secs(),
        features,
    };
    send(&mut writer, &hello).await?;

    let (tx, mut rx) = mpsc::channel::<ServerMessage>(MAX_INFLIGHT * 2);
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if send(&mut writer, &msg).await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });
    let result = session_loop(&app, &session, &mut reader, &tx).await;
    if let Err(e) = &result {
        let _ = tx
            .send(ServerMessage::Fatal {
                error: e.to_string(),
            })
            .await;
    }
    drop(tx);
    // 进行中的请求持有发送端，写任务会在它们全部完成后退出
    let _ = writer_task.await;
    app.ctx.audit(&session.user, session.ip, "disconnect");
    result
}

async fn send(w: &mut (impl AsyncWrite + Unpin), msg: &ServerMessage) -> Result<()> {
    let write = frame::write(w, msg, frame::MAX_REPLY_FRAME);
    timeout(WRITE_TIMEOUT, write).await??;
    Ok(())
}

/// 返回的错误信息会发送给客户端，不得包含敏感内容。
async fn login(
    app: &Arc<App>,
    reader: &mut (impl AsyncRead + Unpin),
    ip: IpAddr,
) -> Result<Session> {
    let msg: ClientMessage = timeout(LOGIN_TIMEOUT, frame::read(reader, frame::MAX_LOGIN_FRAME))
        .await
        .context("登录超时")?
        .context("登录请求无效")?;
    let ClientMessage::Login {
        protocol,
        username,
        password,
    } = msg
    else {
        bail!("请先登录");
    };
    if protocol != PROTOCOL_VERSION {
        bail!("协议版本不一致（服务端 {PROTOCOL_VERSION}，客户端 {protocol}），请升级");
    }
    if !app.limiter.try_attempt(ip) {
        tracing::warn!(%ip, "登录尝试过于频繁，已拒绝");
        bail!("登录失败次数过多，请 15 分钟后再试");
    }
    let user: String = username.chars().take(32).collect();
    let verified = verify(app, username, password).await.map_err(|e| {
        tracing::error!("校验密码时出错: {e:#}");
        anyhow::anyhow!("服务器内部错误")
    })?;
    let Some(hash) = verified else {
        tracing::warn!(%ip, user = ?user, "登录失败");
        app.ctx.audit(&user, ip, "login failed");
        bail!("用户名或密码错误");
    };
    app.limiter.success(ip);
    app.ctx.audit(&user, ip, "login ok");
    Ok(Session {
        user,
        ip,
        password_hash: Mutex::new(hash),
    })
}

async fn verify(app: &Arc<App>, username: String, password: String) -> Result<Option<String>> {
    let _permit = app.hashing.acquire().await?;
    let app = app.clone();
    tokio::task::spawn_blocking(move || app.users.verify(&username, &password)).await?
}

async fn session_loop(
    app: &Arc<App>,
    session: &Arc<Session>,
    reader: &mut (impl AsyncRead + Unpin),
    tx: &mpsc::Sender<ServerMessage>,
) -> Result<()> {
    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT));
    let started = Instant::now();
    let mut last_call = Instant::now();
    // 正在执行的非轮询请求数
    let active = Arc::new(AtomicUsize::new(0));
    loop {
        let read = frame::read(reader, frame::MAX_REQUEST_FRAME);
        let msg: ClientMessage = match timeout(DEAD_PEER_TIMEOUT, read).await {
            Ok(Ok(m)) => m,
            // 对端关闭或无响应
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => return Ok(()),
        };
        if started.elapsed() > app.max_session {
            bail!("会话已达最长时限，请重新登录");
        }
        if active.load(Ordering::SeqCst) > 0 {
            last_call = Instant::now();
        } else if last_call.elapsed() > app.idle_timeout {
            bail!("长时间未操作，会话已过期");
        }
        let hash = session.password_hash.lock().unwrap().clone();
        if !app.users.unchanged(&session.user, &hash)? {
            bail!("账号已变更，请重新登录");
        }
        match msg {
            ClientMessage::Ping => {
                // 队列满时丢弃心跳回复，不能阻塞读循环
                let _ = tx.try_send(ServerMessage::Pong);
            }
            ClientMessage::Login { .. } => bail!("重复登录"),
            ClientMessage::Call { id, request } => {
                // 自动轮询不能让会话一直保持活跃
                let passive = request.is_passive();
                if !passive {
                    last_call = Instant::now();
                }
                let Ok(permit) = inflight.clone().try_acquire_owned() else {
                    let result = Err("同时进行的操作过多，请稍后再试".to_string());
                    tx.send(ServerMessage::Reply { id, result }).await?;
                    continue;
                };
                let (app, session, tx) = (app.clone(), session.clone(), tx.clone());
                // 独立任务执行：即使客户端中途断开，配置写入/回滚等操作也会完整结束
                let active = active.clone();
                if !passive {
                    active.fetch_add(1, Ordering::SeqCst);
                }
                tokio::spawn(async move {
                    let result = execute(&app, &session, request)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    drop(permit);
                    if !passive {
                        active.fetch_sub(1, Ordering::SeqCst);
                    }
                    let _ = tx.send(ServerMessage::Reply { id, result }).await;
                });
            }
        }
    }
}

async fn execute(app: &Arc<App>, session: &Session, request: Request) -> Result<Response> {
    let summary = request.audited().then(|| modules::summary(&request));
    let result = match request {
        Request::ChangePassword { old, new } => change_password(app, session, old, new).await,
        Request::ExecRun { .. }
        | Request::ExecStart { .. }
        | Request::ExecPoll { .. }
        | Request::ExecKill { .. }
        | Request::ExecReadFile { .. }
        | Request::ExecWriteFile { .. }
            if !app.allow_exec =>
        {
            Err(anyhow::anyhow!("服务器已关闭命令执行（配置项 allow_exec）"))
        }
        other => modules::dispatch(&app.ctx, other).await,
    };
    if let Some(s) = summary {
        let outcome = if result.is_ok() { "ok" } else { "failed" };
        app.ctx
            .audit(&session.user, session.ip, &format!("{s} -> {outcome}"));
    }
    result
}

async fn change_password(
    app: &Arc<App>,
    session: &Session,
    old: String,
    new: String,
) -> Result<Response> {
    anyhow::ensure!(
        app.limiter.try_attempt(session.ip),
        "尝试次数过多，请 15 分钟后再试"
    );
    anyhow::ensure!(
        verify(app, session.user.clone(), old).await?.is_some(),
        "原密码错误"
    );
    app.limiter.success(session.ip);
    let _permit = app.hashing.acquire().await?;
    let worker = app.clone();
    let name = session.user.clone();
    let hash = tokio::task::spawn_blocking(move || -> Result<String> {
        worker.users.set_password(&name, &new, false)?;
        worker
            .users
            .load()?
            .remove(&name)
            .map(|u| u.password_hash)
            .context("用户不存在")
    })
    .await??;
    *session.password_hash.lock().unwrap() = hash;
    Ok(Response::Ok("密码已修改，其他会话已失效".into()))
}

/// 按来源 IP 统计的连接数，离开作用域时自动减少。
struct ConnGuard {
    counts: Arc<Mutex<HashMap<IpAddr, u32>>>,
    ip: IpAddr,
}

impl ConnGuard {
    fn acquire(counts: &Arc<Mutex<HashMap<IpAddr, u32>>>, ip: IpAddr) -> Option<ConnGuard> {
        let mut map = counts.lock().unwrap();
        let n = map.entry(ip).or_insert(0);
        if *n >= MAX_CONNECTIONS_PER_IP {
            return None;
        }
        *n += 1;
        Some(ConnGuard {
            counts: counts.clone(),
            ip,
        })
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut map = self.counts.lock().unwrap();
        if let Some(n) = map.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                map.remove(&self.ip);
            }
        }
    }
}
