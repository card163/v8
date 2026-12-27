//! 命令行工具（v8ctl 等）的授权与转发服务。
//!
//! 桌面客户端启动后在回环地址监听一个 WebSocket 服务，协议见 `ops_proto::bridge`。
//! 流程：命令行工具 **注册**（`/register`）→ 用户在 V8 里批准，并选择可管理的服务器、是否允许使用
//! AI 助手、是否只读 → 命令行工具拿到令牌 → 之后经 `/ops` 直接管理被授权的服务器，
//! 经 `/acp` 调用客户端里配置的 AI 助手。
//!
//! 服务器的密码、证书指纹始终留在客户端的密码库里，命令行工具接触不到：连接由这里代为建立
//! （建立时向界面线程取密码，密码库未解锁则失败）。令牌只保存哈希，随时可以撤销。

use crate::acp_proxy;
use crate::agents::AgentConfig;
use futures_util::{SinkExt, StreamExt};
use ops_client::net::{self, Event};
use ops_proto::{
    BridgeInfo, GrantInfo, OpsCall, OpsOp, OpsReply, OpsResult, RegisterEvent, RegisterRequest,
    Request, Response, ServerInfo, BRIDGE_FILE,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::handshake::server::{
    ErrorResponse, Request as HttpRequest, Response as HttpResponse,
};
use tokio_tungstenite::tungstenite::{http, Message};

/// 批准请求等待用户操作的最长时间
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
/// 向界面线程取服务器密码的最长等待
const CREDENTIAL_TIMEOUT: Duration = Duration::from_secs(30);
const CALL_TIMEOUT: Duration = Duration::from_secs(900);
const MAX_NAME: usize = 40;

// ───────────────────────── 授权记录 ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    pub name: String,
    /// 令牌的 SHA-256（十六进制），不保存令牌本身
    pub token_hash: String,
    pub servers: Vec<ServerInfo>,
    pub ai: bool,
    #[serde(default)]
    pub read_only: bool,
    pub created: i64,
    #[serde(default)]
    pub last_used: i64,
}

impl Grant {
    pub fn info(&self) -> GrantInfo {
        GrantInfo {
            name: self.name.clone(),
            servers: self.servers.clone(),
            ai: self.ai,
            read_only: self.read_only,
        }
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("system random number generator unavailable");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

pub struct GrantStore {
    path: PathBuf,
    pub grants: Vec<Grant>,
}

impl GrantStore {
    pub fn load(dir: &Path) -> GrantStore {
        let path = dir.join("cli-grants.json");
        let grants = std::fs::read(&path)
            .ok()
            .and_then(|d| serde_json::from_slice(&d).ok())
            .unwrap_or_default();
        GrantStore { path, grants }
    }

    fn save(&self) {
        let write = || -> std::io::Result<()> {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = self.path.with_extension("tmp");
            write_private(&tmp, &serde_json::to_vec_pretty(&self.grants)?)?;
            std::fs::rename(tmp, &self.path)
        };
        if let Err(e) = write() {
            eprintln!("cannot save cli grants: {e}");
        }
    }

    /// 新增授权，返回令牌（只此一次可见）
    pub fn add(
        &mut self,
        name: &str,
        servers: Vec<ServerInfo>,
        ai: bool,
        read_only: bool,
    ) -> (String, Grant) {
        let token = random_hex(32);
        let grant = Grant {
            id: random_hex(6),
            name: name.to_string(),
            token_hash: hash(&token),
            servers,
            ai,
            read_only,
            created: now(),
            last_used: 0,
        };
        self.grants.push(grant.clone());
        self.save();
        (token, grant)
    }

    pub fn find(&self, token: &str) -> Option<&Grant> {
        let h = hash(token);
        self.grants.iter().find(|g| same(&g.token_hash, &h))
    }

    pub fn get(&self, id: &str) -> Option<&Grant> {
        self.grants.iter().find(|g| g.id == id)
    }

    pub fn touch(&mut self, id: &str) {
        if let Some(g) = self.grants.iter_mut().find(|g| g.id == id) {
            // 一分钟内只写一次盘
            if now() - g.last_used >= 60 {
                g.last_used = now();
                self.save();
            }
        }
    }

    pub fn revoke(&mut self, id: &str) -> bool {
        let before = self.grants.len();
        self.grants.retain(|g| g.id != id);
        let changed = self.grants.len() != before;
        if changed {
            self.save();
        }
        changed
    }
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(data)
}

/// 在被授权的服务器里按名称、地址或 `用户名@地址` 找一台；`query` 为空且只有一台时用它
pub fn resolve<'a>(servers: &'a [ServerInfo], query: &str) -> Result<&'a ServerInfo, String> {
    let q = query.trim();
    if q.is_empty() {
        return match servers {
            [one] => Ok(one),
            [] => Err("this grant includes no servers".into()),
            _ => Err("specify a server (name or address)".into()),
        };
    }
    servers
        .iter()
        .find(|s| s.id == q)
        .or_else(|| servers.iter().find(|s| s.name.eq_ignore_ascii_case(q)))
        .or_else(|| servers.iter().find(|s| s.address.eq_ignore_ascii_case(q)))
        .ok_or_else(|| format!("not authorized for server {q}"))
}

// ───────────────────────── 与界面线程的交互 ─────────────────────────

/// 用户对注册请求的决定
pub enum Decision {
    Allow {
        servers: Vec<ServerInfo>,
        ai: bool,
        read_only: bool,
    },
    Deny,
}

pub struct Registration {
    pub name: String,
    /// 与命令行里显示的一致，供用户核对
    pub code: String,
    pub reply: oneshot::Sender<Decision>,
}

pub struct Credentials {
    pub address: String,
    pub username: String,
    pub fingerprint: String,
    pub password: String,
}

pub enum UiEvent {
    Register(Registration),
    /// 需要某台服务器的登录信息（`用户名@地址`）；界面线程从密码库取
    Credentials {
        key: String,
        reply: oneshot::Sender<Result<Credentials, String>>,
    },
}

// ───────────────────────── 到服务器的连接 ─────────────────────────

/// 请求失败的两种情形：服务器明确拒绝（连接仍好），或连接中断
enum CallError {
    Server(String),
    /// 连接在回复之前断了（服务端会话到期、网络中断等）
    Lost(String),
}

type Waiters = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Response, CallError>>>>>;

struct Conn {
    client: net::Client,
    waiters: Waiters,
    dead: Arc<AtomicBool>,
    features: Vec<String>,
}

impl Conn {
    async fn connect(creds: Credentials) -> Result<Conn, String> {
        let waiters: Waiters = Arc::default();
        let dead = Arc::new(AtomicBool::new(false));
        let on_event = {
            let (waiters, dead) = (waiters.clone(), dead.clone());
            move |event: Event| match event {
                Event::Reply { id, result } => {
                    if let Some(w) = waiters.lock().unwrap().remove(&id) {
                        let _ = w.send(result.map_err(CallError::Server));
                    }
                }
                Event::Closed(reason) => {
                    dead.store(true, Ordering::SeqCst);
                    for (_, w) in waiters.lock().unwrap().drain() {
                        let _ = w.send(Err(CallError::Lost(reason.clone())));
                    }
                }
            }
        };
        let client = net::connect(
            &creds.address,
            &creds.username,
            &creds.password,
            &creds.fingerprint,
            on_event,
        )
        .await
        .map_err(|e| format!("cannot connect to the server: {e:#}"))?;
        let features = FEATURES
            .iter()
            .filter(|f| client.supports(f))
            .map(|f| f.to_string())
            .collect();
        Ok(Conn {
            client,
            waiters,
            dead,
            features,
        })
    }

    async fn call(&self, request: Request) -> Result<Response, CallError> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(CallError::Lost(
                "the connection to the server was closed".into(),
            ));
        }
        let (tx, rx) = oneshot::channel();
        {
            // 持锁发送：回复回调要等这里登记完才能取走
            let mut w = self.waiters.lock().unwrap();
            let id = self.client.call(request);
            w.insert(id, tx);
        }
        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(CallError::Lost(
                "the connection to the server was closed".into(),
            )),
            Err(_) => Err(CallError::Server("timed out waiting for the server".into())),
        }
    }
}

/// 服务端可选功能里命令行工具会用到的
const FEATURES: [&str; 8] = [
    ops_proto::FEATURE_EXEC,
    ops_proto::FEATURE_EXEC_STREAM,
    ops_proto::FEATURE_FILES,
    ops_proto::FEATURE_SOFTWARE,
    ops_proto::FEATURE_SITES,
    ops_proto::FEATURE_SETTINGS,
    ops_proto::FEATURE_STORAGE,
    ops_proto::FEATURE_BACKUP_JOB,
];

// ───────────────────────── 服务本体 ─────────────────────────

/// 一台服务器的连接槽：同一台服务器的并发请求排队，只建立一条连接
type Slot = Arc<tokio::sync::Mutex<Option<Arc<Conn>>>>;

struct Inner {
    dir: PathBuf,
    grants: Mutex<GrantStore>,
    agents: Mutex<Vec<AgentConfig>>,
    events: Sender<UiEvent>,
    repaint: Box<dyn Fn() + Send + Sync>,
    slots: Mutex<HashMap<String, Slot>>,
    /// 是否已有等待批准的注册请求（同时只处理一个，防止被刷屏）
    registering: AtomicBool,
    clients: Arc<AtomicUsize>,
}

/// 可复制的句柄，供界面（设置页）查看和撤销授权
#[derive(Clone)]
pub struct Handle(Arc<Inner>);

impl Handle {
    pub fn grants(&self) -> Vec<Grant> {
        self.0.grants.lock().unwrap().grants.clone()
    }

    pub fn revoke(&self, id: &str) {
        self.0.grants.lock().unwrap().revoke(id);
    }

    /// AI 助手列表变了
    pub fn set_agents(&self, agents: &[AgentConfig]) {
        *self.0.agents.lock().unwrap() = agents.to_vec();
    }
}

pub struct Bridge {
    pub handle: Handle,
    pub events: Receiver<UiEvent>,
    info_path: PathBuf,
    task: tokio::task::AbortHandle,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.info_path);
    }
}

impl Bridge {
    /// 开始监听；`repaint` 用来在有新事件时唤醒界面
    pub fn start(
        rt: &tokio::runtime::Handle,
        dir: &Path,
        agents: Vec<AgentConfig>,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<Bridge> {
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        std_listener.set_nonblocking(true)?;
        let port = std_listener.local_addr()?.port();
        let listener = {
            let _guard = rt.enter();
            TcpListener::from_std(std_listener)?
        };
        let (tx, events) = channel();
        let inner = Arc::new(Inner {
            dir: dir.to_path_buf(),
            grants: Mutex::new(GrantStore::load(dir)),
            agents: Mutex::new(agents),
            events: tx,
            repaint: Box::new(repaint),
            slots: Mutex::default(),
            registering: AtomicBool::new(false),
            clients: Arc::default(),
        });
        let info_path = dir.join(BRIDGE_FILE);
        std::fs::create_dir_all(dir)?;
        let info = BridgeInfo {
            port,
            pid: std::process::id(),
        };
        write_private(&info_path, &serde_json::to_vec(&info)?)?;
        let shared = inner.clone();
        let task = rt.spawn(async move {
            loop {
                let Ok((stream, peer)) = listener.accept().await else {
                    break;
                };
                let shared = shared.clone();
                tokio::spawn(async move {
                    let _ = route(stream, peer, shared).await;
                });
            }
        });
        Ok(Bridge {
            handle: Handle(inner),
            events,
            info_path,
            task: task.abort_handle(),
        })
    }
}

fn reject(status: u16, message: &str) -> ErrorResponse {
    http::Response::builder()
        .status(status)
        .body(Some(message.to_string()))
        .unwrap_or_else(|_| http::Response::new(None))
}

/// 浏览器页面发起的连接带 `Origin`，一律拒绝：命令行工具不会带
fn no_origin(request: &HttpRequest) -> Result<(), ErrorResponse> {
    if request.headers().contains_key("origin") {
        return Err(reject(403, "forbidden"));
    }
    Ok(())
}

fn bearer(request: &HttpRequest) -> String {
    request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string)
        .unwrap_or_default()
}

/// 不消耗数据地读出请求行，按路径分流
async fn request_path(stream: &TcpStream) -> Option<String> {
    let mut buf = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut last = 0;
    loop {
        let n = stream.peek(&mut buf).await.ok()?;
        if let Some(end) = buf[..n].windows(2).position(|w| w == b"\r\n") {
            let line = std::str::from_utf8(&buf[..end]).ok()?;
            let target = line.split_whitespace().nth(1)?;
            return Some(target.split('?').next()?.to_string());
        }
        if n == buf.len() || tokio::time::Instant::now() > deadline {
            return None;
        }
        if n == last {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        last = n;
    }
}

async fn route(mut stream: TcpStream, peer: SocketAddr, inner: Arc<Inner>) -> anyhow::Result<()> {
    if !peer.ip().is_loopback() {
        return Ok(());
    }
    match request_path(&stream).await.as_deref() {
        Some("/register") => register(stream, inner).await,
        Some("/ops") => ops(stream, inner).await,
        Some("/acp") => {
            let agents = inner.agents.lock().unwrap().clone();
            let checker = inner.clone();
            let ctx = acp_proxy::bridge_context(
                agents,
                inner.clients.clone(),
                Arc::new(move |token: &str| {
                    let mut grants = checker.grants.lock().unwrap();
                    let id = grants.find(token).filter(|g| g.ai).map(|g| g.id.clone());
                    match id {
                        Some(id) => {
                            grants.touch(&id);
                            true
                        }
                        None => false,
                    }
                }),
            );
            acp_proxy::serve(stream, peer, ctx).await
        }
        _ => {
            let _ = stream
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                .await;
            Ok(())
        }
    }
}

type Socket = tokio_tungstenite::WebSocketStream<TcpStream>;

async fn send_json<T: Serialize>(
    sink: &mut (impl SinkExt<Message> + Unpin),
    value: &T,
) -> Result<(), ()> {
    let text = serde_json::to_string(value).map_err(|_| ())?;
    sink.send(Message::text(text)).await.map_err(|_| ())
}

fn clean_name(raw: &str) -> Option<String> {
    let name: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
    let name: String = name.chars().take(MAX_NAME).collect();
    (!name.trim().is_empty()).then_some(name)
}

async fn register(stream: TcpStream, inner: Arc<Inner>) -> anyhow::Result<()> {
    let socket: Socket =
        tokio_tungstenite::accept_hdr_async(stream, |r: &HttpRequest, resp: HttpResponse| {
            no_origin(r)?;
            Ok(resp)
        })
        .await?;
    let (mut sink, mut incoming) = socket.split();
    let first = tokio::time::timeout(Duration::from_secs(10), incoming.next()).await;
    let Ok(Some(Ok(Message::Text(text)))) = first else {
        return Ok(());
    };
    let denied = |reason: &str| RegisterEvent::Denied {
        reason: reason.to_string(),
    };
    let Some(name) = serde_json::from_str::<RegisterRequest>(text.as_str())
        .ok()
        .and_then(|r| clean_name(&r.name))
    else {
        let _ = send_json(&mut sink, &denied("invalid application name")).await;
        return Ok(());
    };
    if inner.registering.swap(true, Ordering::SeqCst) {
        let _ = send_json(
            &mut sink,
            &denied("another authorization request is already waiting for approval"),
        )
        .await;
        return Ok(());
    }
    // 无论如何结束都释放占用
    struct Release<'a>(&'a AtomicBool);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let _release = Release(&inner.registering);

    let code = format!(
        "{:06}",
        u32::from_str_radix(&random_hex(4), 16).unwrap_or(0) % 1_000_000
    );
    if send_json(&mut sink, &RegisterEvent::Pending { code: code.clone() })
        .await
        .is_err()
    {
        return Ok(());
    }
    let (reply, decision) = oneshot::channel();
    let registration = Registration {
        name: name.clone(),
        code,
        reply,
    };
    if inner.events.send(UiEvent::Register(registration)).is_err() {
        let _ = send_json(&mut sink, &denied("V8 is not running")).await;
        return Ok(());
    }
    (inner.repaint)();
    // 等用户决定；命令行一端中途退出（连接关闭）则放弃
    let outcome = tokio::select! {
        d = tokio::time::timeout(APPROVAL_TIMEOUT, decision) => match d {
            Ok(Ok(d)) => Ok(d),
            Ok(Err(_)) => Err("the request was cancelled"),
            Err(_) => Err("timed out waiting for approval"),
        },
        _ = async { while let Some(Ok(_)) = incoming.next().await {} } => return Ok(()),
    };
    let event = match outcome {
        Ok(Decision::Allow {
            servers,
            ai,
            read_only,
        }) => {
            let (token, grant) = inner
                .grants
                .lock()
                .unwrap()
                .add(&name, servers, ai, read_only);
            RegisterEvent::Granted {
                token,
                grant: grant.info(),
            }
        }
        Ok(Decision::Deny) => denied("the user denied the request"),
        Err(reason) => denied(reason),
    };
    let _ = send_json(&mut sink, &event).await;
    let _ = sink.close().await;
    Ok(())
}

async fn ops(stream: TcpStream, inner: Arc<Inner>) -> anyhow::Result<()> {
    let mut grant_id = None;
    let socket: Socket =
        tokio_tungstenite::accept_hdr_async(stream, |r: &HttpRequest, resp: HttpResponse| {
            no_origin(r)?;
            let mut grants = inner.grants.lock().unwrap();
            let id = grants
                .find(&bearer(r))
                .map(|g| g.id.clone())
                .ok_or_else(|| reject(401, "unauthorized"))?;
            grants.touch(&id);
            grant_id = Some(id);
            Ok(resp)
        })
        .await?;
    let grant_id = grant_id.ok_or_else(|| anyhow::anyhow!("unauthorized"))?;
    let (mut sink, mut incoming) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(text) = out_rx.recv().await {
            if sink.send(Message::text(text)).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    while let Some(Ok(message)) = incoming.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(call) = serde_json::from_str::<OpsCall>(text.as_str()) else {
            continue;
        };
        let (inner, out_tx, grant_id) = (inner.clone(), out_tx.clone(), grant_id.clone());
        // 每个请求独立执行：慢请求不挡住后面的
        tokio::spawn(async move {
            let result = run_op(&inner, &grant_id, call.op).await;
            let reply = OpsReply {
                id: call.id,
                result,
            };
            if let Ok(text) = serde_json::to_string(&reply) {
                let _ = out_tx.send(text);
            }
        });
    }
    writer.abort();
    Ok(())
}

fn variant(request: &Request) -> String {
    format!("{request:?}")
        .chars()
        .take_while(|c| c.is_alphanumeric())
        .collect()
}

fn audit(dir: &Path, grant: &str, server: &str, what: &str) {
    use std::io::Write;
    let line = format!("{} grant={grant:?} server={server:?} {what}\n", now());
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    if let Ok(mut f) = options.open(dir.join("cli-audit.log")) {
        let _ = f.write_all(line.as_bytes());
    }
}

async fn run_op(inner: &Arc<Inner>, grant_id: &str, op: OpsOp) -> Result<OpsResult, String> {
    // 每次都重新查：授权被撤销后，已建立的连接也立刻失效
    let grant = inner
        .grants
        .lock()
        .unwrap()
        .get(grant_id)
        .cloned()
        .ok_or("this authorization was revoked; register again (v8ctl register)")?;
    match op {
        OpsOp::Info => Ok(OpsResult::Info(grant.info())),
        OpsOp::Revoke => {
            inner.grants.lock().unwrap().revoke(grant_id);
            audit(&inner.dir, &grant.name, "-", "revoked by itself");
            Ok(OpsResult::Revoked)
        }
        OpsOp::Connect { server } => {
            let info = resolve(&grant.servers, &server)?.clone();
            let conn = conn_for(inner, &info).await?;
            Ok(OpsResult::Connected {
                server: info,
                features: conn.features.clone(),
                idle_timeout_secs: conn.client.idle_timeout_secs,
            })
        }
        OpsOp::Call { server, request } => {
            let info = resolve(&grant.servers, &server)?.clone();
            if matches!(request, Request::ChangePassword { .. }) {
                return Err(
                    "changing the server account password is not allowed through a grant".into(),
                );
            }
            let mutation = request.is_mutation();
            if grant.read_only && mutation {
                return Err("this grant is read-only and cannot modify the server".into());
            }
            let what = variant(&request);
            let mut conn = conn_for(inner, &info).await?;
            let mut result = conn.call(request.clone()).await;
            if matches!(result, Err(CallError::Lost(_))) && !mutation {
                // 服务端会话到期（空闲 / 最长时限）或网络中断：对授权方透明地重连，重试一次。
                // 修改类请求不重试，避免执行两次
                conn = conn_for(inner, &info).await?;
                result = conn.call(request).await;
            }
            let result = result.map_err(|e| match e {
                CallError::Server(m) => m,
                CallError::Lost(m) => {
                    format!("{m} (the operation may or may not have been applied)")
                }
            });
            if mutation {
                let outcome = if result.is_ok() { "ok" } else { "failed" };
                audit(
                    &inner.dir,
                    &grant.name,
                    &info.id,
                    &format!("{what} -> {outcome}"),
                );
            }
            result.map(OpsResult::Response)
        }
    }
}

/// 取得（必要时建立）到服务器的连接
async fn conn_for(inner: &Arc<Inner>, info: &ServerInfo) -> Result<Arc<Conn>, String> {
    let slot = inner
        .slots
        .lock()
        .unwrap()
        .entry(info.id.clone())
        .or_default()
        .clone();
    // 同一台服务器的并发请求在这里排队，只建立一条连接
    let mut guard = slot.lock().await;
    if let Some(conn) = guard.as_ref().filter(|c| !c.dead.load(Ordering::SeqCst)) {
        return Ok(conn.clone());
    }
    let (reply, rx) = oneshot::channel();
    inner
        .events
        .send(UiEvent::Credentials {
            key: info.id.clone(),
            reply,
        })
        .map_err(|_| "V8 is not running".to_string())?;
    (inner.repaint)();
    let creds = tokio::time::timeout(CREDENTIAL_TIMEOUT, rx)
        .await
        .map_err(|_| "V8 did not respond".to_string())?
        .map_err(|_| "V8 did not respond".to_string())??;
    let conn = Arc::new(Conn::connect(creds).await?);
    *guard = Some(conn.clone());
    Ok(conn)
}

// ───────────────────────── 测试 ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, addr: &str) -> ServerInfo {
        ServerInfo {
            id: format!("root@{addr}"),
            name: name.into(),
            address: addr.into(),
            username: "root".into(),
        }
    }

    #[test]
    fn resolves_servers_by_name_address_or_id() {
        let list = vec![server("Web", "10.0.0.1"), server("DB", "10.0.0.2:7810")];
        assert_eq!(resolve(&list, "web").unwrap().address, "10.0.0.1");
        assert_eq!(resolve(&list, "10.0.0.2:7810").unwrap().name, "DB");
        assert_eq!(resolve(&list, "root@10.0.0.1").unwrap().name, "Web");
        assert!(resolve(&list, "").is_err());
        assert!(resolve(&list, "nope").is_err());
        assert_eq!(resolve(&list[..1], "").unwrap().name, "Web");
    }

    #[test]
    fn grants_store_only_token_hashes() {
        let dir = std::env::temp_dir().join(format!("v8grants-{}", random_hex(4)));
        let mut store = GrantStore::load(&dir);
        let (token, grant) = store.add("V9CODE", vec![server("a", "1.1.1.1")], true, false);
        assert!(store.find(&token).is_some());
        assert!(store.find("wrong").is_none());
        let disk = std::fs::read_to_string(dir.join("cli-grants.json")).unwrap();
        assert!(!disk.contains(&token) && disk.contains(&grant.token_hash));
        // 重新载入后仍有效，撤销后失效
        let mut again = GrantStore::load(&dir);
        assert!(again.find(&token).is_some());
        assert!(again.revoke(&grant.id));
        assert!(GrantStore::load(&dir).find(&token).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("  V9CODE\n").as_deref(), Some("V9CODE"));
        assert_eq!(clean_name("\u{7}\n "), None);
        assert_eq!(
            clean_name(&"x".repeat(100)).unwrap().chars().count(),
            MAX_NAME
        );
    }

    #[test]
    fn audit_names_only_the_variant() {
        let r = Request::DbUserCreate {
            user: "u".into(),
            host: "h".into(),
            password: "secret".into(),
        };
        assert_eq!(variant(&r), "DbUserCreate");
    }

    // ───── 端到端：真实的 opsd + 本服务 + WebSocket 客户端 ─────
    #[cfg(unix)]
    mod e2e {
        use super::*;
        use opsd::config::{Config, Paths};
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        const PASSWORD: &str = "correct horse battery";

        struct Server {
            dir: PathBuf,
            address: String,
            fingerprint: String,
        }

        async fn start_server() -> Server {
            let dir = std::env::temp_dir().join(format!("v8bridge-{}", random_hex(4)));
            std::fs::create_dir_all(&dir).unwrap();
            let config = Config {
                tls_cert: dir.join("tls/server.crt"),
                tls_key: dir.join("tls/server.key"),
                users_file: dir.join("users.json"),
                paths: Paths {
                    data_dir: dir.join("data"),
                    log_dir: dir.join("log"),
                    backup_dir: dir.join("backup"),
                    cert_dir: dir.join("certs"),
                    letsencrypt_dir: dir.join("le"),
                    caddy_data_dir: dir.join("caddy-data"),
                    nginx_dir: dir.join("nginx"),
                    caddy_dir: dir.join("caddy"),
                    cron_file: dir.join("cron.d-opsd"),
                    ..Paths::default()
                },
                ..Config::default()
            };
            opsd::tls::generate(&config.tls_cert, &config.tls_key, vec!["localhost".into()])
                .unwrap();
            opsd::auth::UserStore::new(&config.users_file)
                .set_password("admin", PASSWORD, true)
                .unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let fingerprint = opsd::tls::fingerprint(&config.tls_cert).unwrap();
            tokio::spawn(opsd::net::serve_on(listener, config));
            Server {
                dir,
                address,
                fingerprint,
            }
        }

        /// 扮演界面线程：按预设批准注册，并提供服务器登录信息
        fn fake_ui(
            bridge: Bridge,
            server: &ServerInfo,
            creds: (String, String),
            read_only: bool,
            allow: bool,
            ai: bool,
        ) {
            let server = server.clone();
            std::thread::spawn(move || {
                while let Ok(event) = bridge.events.recv() {
                    match event {
                        UiEvent::Register(r) => {
                            let _ = r.reply.send(if allow {
                                Decision::Allow {
                                    servers: vec![server.clone()],
                                    ai,
                                    read_only,
                                }
                            } else {
                                Decision::Deny
                            });
                        }
                        UiEvent::Credentials { key, reply } => {
                            let _ = reply.send(if key == server.id {
                                Ok(Credentials {
                                    address: server.address.clone(),
                                    username: "admin".into(),
                                    fingerprint: creds.1.clone(),
                                    password: creds.0.clone(),
                                })
                            } else {
                                Err("unknown".into())
                            });
                        }
                    }
                }
            });
        }

        async fn ws(
            port: u16,
            path: &str,
            token: Option<&str>,
            origin: bool,
        ) -> Result<Socket2, tokio_tungstenite::tungstenite::Error> {
            let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let mut request = format!("ws://127.0.0.1:{port}{path}")
                .into_client_request()
                .unwrap();
            if let Some(t) = token {
                request
                    .headers_mut()
                    .insert("authorization", format!("Bearer {t}").parse().unwrap());
            }
            if origin {
                request
                    .headers_mut()
                    .insert("origin", "https://evil.example".parse().unwrap());
            }
            tokio_tungstenite::client_async(request, stream)
                .await
                .map(|(s, _)| s)
        }
        type Socket2 = tokio_tungstenite::WebSocketStream<TcpStream>;

        async fn next_text(s: &mut Socket2) -> String {
            loop {
                match tokio::time::timeout(Duration::from_secs(20), s.next())
                    .await
                    .expect("timeout")
                {
                    Some(Ok(Message::Text(t))) => return t.as_str().to_string(),
                    Some(Ok(_)) => continue,
                    other => panic!("socket closed: {other:?}"),
                }
            }
        }

        async fn op(s: &mut Socket2, id: u64, op: OpsOp) -> OpsReply {
            let text = serde_json::to_string(&OpsCall { id, op }).unwrap();
            s.send(Message::text(text)).await.unwrap();
            serde_json::from_str(&next_text(s).await).unwrap()
        }

        async fn register(port: u16, name: &str) -> RegisterEvent {
            let mut s = ws(port, "/register", None, false).await.unwrap();
            let req = serde_json::to_string(&RegisterRequest { name: name.into() }).unwrap();
            s.send(Message::text(req)).await.unwrap();
            let first: RegisterEvent = serde_json::from_str(&next_text(&mut s).await).unwrap();
            let RegisterEvent::Pending { code } = first else {
                return first;
            };
            assert_eq!(code.len(), 6);
            serde_json::from_str(&next_text(&mut s).await).unwrap()
        }

        fn start_bridge(dir: &Path) -> (Bridge, u16, Handle) {
            let bridge =
                Bridge::start(&tokio::runtime::Handle::current(), dir, Vec::new(), || {}).unwrap();
            let info: BridgeInfo =
                serde_json::from_slice(&std::fs::read(dir.join(BRIDGE_FILE)).unwrap()).unwrap();
            let handle = bridge.handle.clone();
            (bridge, info.port, handle)
        }

        #[tokio::test]
        async fn register_authorize_and_manage() {
            let server = start_server().await;
            let info = ServerInfo {
                id: format!("admin@{}", server.address),
                name: "Test".into(),
                address: server.address.clone(),
                username: "admin".into(),
            };
            let (bridge, port, handle) = start_bridge(&server.dir.join("client"));
            fake_ui(
                bridge,
                &info,
                (PASSWORD.into(), server.fingerprint.clone()),
                false,
                true,
                false,
            );

            // 没有令牌、令牌错误、带 Origin 的连接都被拒绝
            assert!(ws(port, "/ops", None, false).await.is_err());
            assert!(ws(port, "/ops", Some("nope"), false).await.is_err());
            assert!(ws(port, "/register", None, true).await.is_err());

            let RegisterEvent::Granted { token, grant } = register(port, "V9CODE").await else {
                panic!("not granted");
            };
            assert_eq!(grant.name, "V9CODE");
            assert_eq!(grant.servers, vec![info.clone()]);
            // 磁盘上只有令牌哈希
            let disk = std::fs::read_to_string(server.dir.join("client/cli-grants.json")).unwrap();
            assert!(!disk.contains(&token));

            let mut s = ws(port, "/ops", Some(&token), false).await.unwrap();
            assert!(matches!(
                op(&mut s, 1, OpsOp::Info).await.result,
                Ok(OpsResult::Info(g)) if g.name == "V9CODE"
            ));
            // 名称解析：只有一台时可省略
            let connected = op(
                &mut s,
                2,
                OpsOp::Connect {
                    server: String::new(),
                },
            )
            .await;
            let Ok(OpsResult::Connected { features, .. }) = connected.result else {
                panic!("{connected:?}");
            };
            assert!(features.iter().any(|f| f == ops_proto::FEATURE_EXEC));
            let reply = op(
                &mut s,
                3,
                OpsOp::Call {
                    server: "test".into(),
                    request: Request::SystemInfo,
                },
            )
            .await;
            assert!(matches!(
                reply.result,
                Ok(OpsResult::Response(Response::System(_)))
            ));
            // 密码不能经授权修改；不在授权范围内的服务器被拒绝
            let reply = op(
                &mut s,
                4,
                OpsOp::Call {
                    server: "Test".into(),
                    request: Request::ChangePassword {
                        old: PASSWORD.into(),
                        new: "another password!".into(),
                    },
                },
            )
            .await;
            assert!(reply.result.is_err());
            assert!(op(
                &mut s,
                5,
                OpsOp::Connect {
                    server: "other".into()
                }
            )
            .await
            .result
            .is_err());
            // 修改类操作写入本机审计日志（只记请求名，不含内容）
            let reply = op(
                &mut s,
                6,
                OpsOp::Call {
                    server: "Test".into(),
                    request: Request::ExecRun {
                        command: "echo secret-in-command".into(),
                        cwd: None,
                        timeout_secs: 10,
                    },
                },
            )
            .await;
            assert!(matches!(
                reply.result,
                Ok(OpsResult::Response(Response::Exec(_)))
            ));
            let log = std::fs::read_to_string(server.dir.join("client/cli-audit.log")).unwrap();
            assert!(log.contains("ExecRun") && !log.contains("secret-in-command"));

            // 撤销后已建立的连接也立刻失效
            handle.revoke(&handle.grants()[0].id);
            let reply = op(&mut s, 7, OpsOp::Info).await;
            assert!(reply.result.unwrap_err().contains("revoked"));
            assert!(ws(port, "/ops", Some(&token), false).await.is_err());
        }

        /// 授权没有会话超时：服务器那一侧的连接断了（空闲到期、网络中断），
        /// 下一次请求对命令行透明地重连
        #[tokio::test]
        async fn grant_survives_server_session_loss() {
            let server = start_server().await;
            let info = ServerInfo {
                id: format!("admin@{}", server.address),
                name: "Test".into(),
                address: server.address.clone(),
                username: "admin".into(),
            };
            let (bridge, port, handle) = start_bridge(&server.dir.join("client"));
            let slots = bridge.handle.0.clone();
            fake_ui(
                bridge,
                &info,
                (PASSWORD.into(), server.fingerprint.clone()),
                false,
                true,
                false,
            );
            let RegisterEvent::Granted { token, .. } = register(port, "long-lived").await else {
                panic!()
            };
            let mut s = ws(port, "/ops", Some(&token), false).await.unwrap();
            let call = || OpsOp::Call {
                server: "Test".into(),
                request: Request::SystemInfo,
            };
            assert!(op(&mut s, 1, call()).await.result.is_ok());
            // 模拟服务端因会话到期关闭了这条连接
            let conn = slots.slots.lock().unwrap().values().next().unwrap().clone();
            let old = conn.lock().await.clone().unwrap();
            old.dead.store(true, Ordering::SeqCst);
            assert!(op(&mut s, 2, call()).await.result.is_ok());
            // 连接已被换成新的
            let new = conn.lock().await.clone().unwrap();
            assert!(!Arc::ptr_eq(&old, &new));
            // 授权本身不会过期
            assert_eq!(handle.grants().len(), 1);
        }

        #[tokio::test]
        async fn read_only_denied_and_self_revoke() {
            let server = start_server().await;
            let info = ServerInfo {
                id: format!("admin@{}", server.address),
                name: "Test".into(),
                address: server.address.clone(),
                username: "admin".into(),
            };
            let (bridge, port, handle) = start_bridge(&server.dir.join("client"));
            fake_ui(
                bridge,
                &info,
                (PASSWORD.into(), server.fingerprint.clone()),
                true,
                true,
                false,
            );
            let RegisterEvent::Granted { token, .. } = register(port, "ro").await else {
                panic!()
            };
            let mut s = ws(port, "/ops", Some(&token), false).await.unwrap();
            let read = op(
                &mut s,
                1,
                OpsOp::Call {
                    server: "".into(),
                    request: Request::SystemInfo,
                },
            )
            .await;
            assert!(read.result.is_ok());
            let write = op(
                &mut s,
                2,
                OpsOp::Call {
                    server: "".into(),
                    request: Request::ExecRun {
                        command: "true".into(),
                        cwd: None,
                        timeout_secs: 5,
                    },
                },
            )
            .await;
            assert!(write.result.unwrap_err().contains("read-only"));
            assert!(matches!(
                op(&mut s, 3, OpsOp::Revoke).await.result,
                Ok(OpsResult::Revoked)
            ));
            assert!(handle.grants().is_empty());
        }

        #[tokio::test]
        async fn acp_requires_an_ai_grant_and_reaches_the_agent() {
            let server = start_server().await;
            let info = ServerInfo {
                id: "admin@x".into(),
                name: "x".into(),
                address: "x".into(),
                username: "admin".into(),
            };
            let dir = server.dir.join("client");
            let script = server.dir.join("agent.py");
            std::fs::write(
                &script,
                r#"
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    method, i = m.get("method"), m.get("id")
    def reply(result):
        print(json.dumps({"jsonrpc": "2.0", "id": i, "result": result}), flush=True)
    if method == "initialize":
        reply({"protocolVersion": 1, "agentCapabilities": {"mcpCapabilities": {"http": True}}})
    elif method == "session/new":
        reply({"sessionId": "s1"})
    elif method == "session/prompt":
        print(json.dumps({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1",
              "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hello from agent"}}}}), flush=True)
        reply({"stopReason": "end_turn"})
"#,
            )
            .unwrap();
            let agent = AgentConfig {
                id: "fake".into(),
                name: "Fake".into(),
                executable: script.to_string_lossy().into_owned(),
                interpreter: "python3".into(),
                ..Default::default()
            };
            let bridge =
                Bridge::start(&tokio::runtime::Handle::current(), &dir, vec![agent], || {})
                    .unwrap();
            let info_file: BridgeInfo =
                serde_json::from_slice(&std::fs::read(dir.join(BRIDGE_FILE)).unwrap()).unwrap();
            let port = info_file.port;
            fake_ui(
                bridge,
                &info,
                (String::new(), String::new()),
                false,
                true,
                true,
            );
            let RegisterEvent::Granted { token, grant } = register(port, "ai").await else {
                panic!()
            };
            assert!(grant.ai);

            let mut s = ws(port, "/acp?agent=fake", Some(&token), false)
                .await
                .unwrap();
            let send = |id: u64, method: &str, params: serde_json::Value| {
                Message::text(
                    serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
                        .to_string(),
                )
            };
            s.send(send(
                1,
                "initialize",
                serde_json::json!({"protocolVersion": 1}),
            ))
            .await
            .unwrap();
            let init: serde_json::Value = serde_json::from_str(&next_text(&mut s).await).unwrap();
            assert_eq!(init["result"]["protocolVersion"], 1);
            s.send(send(
                2,
                "session/new",
                serde_json::json!({"cwd": "/", "mcpServers": []}),
            ))
            .await
            .unwrap();
            let new: serde_json::Value = serde_json::from_str(&next_text(&mut s).await).unwrap();
            assert_eq!(new["result"]["sessionId"], "s1");
            s.send(send(
                3,
                "session/prompt",
                serde_json::json!({"sessionId": "s1", "prompt": []}),
            ))
            .await
            .unwrap();
            let update = next_text(&mut s).await;
            assert!(update.contains("hello from agent"), "{update}");
            assert!(next_text(&mut s).await.contains("end_turn"));
            drop(s);

            // 没有允许 AI 助手的授权被拒绝（401），未知的助手名称是 404
            assert!(ws(port, "/acp", Some("bad"), false).await.is_err());
            assert!(ws(port, "/acp?agent=missing", Some(&token), false)
                .await
                .is_err());
        }

        #[tokio::test]
        async fn denied_and_ai_gate() {
            let server = start_server().await;
            let info = ServerInfo {
                id: "admin@x".into(),
                name: "x".into(),
                address: "x".into(),
                username: "admin".into(),
            };
            let (bridge, port, _handle) = start_bridge(&server.dir.join("client"));
            fake_ui(
                bridge,
                &info,
                (String::new(), String::new()),
                false,
                false,
                false,
            );
            let RegisterEvent::Denied { reason } = register(port, "nope").await else {
                panic!()
            };
            assert!(reason.contains("denied"));
            // 无效名称
            let RegisterEvent::Denied { .. } = register(port, "  ").await else {
                panic!()
            };
            // /acp 需要令牌；没有令牌时被拒绝
            assert!(ws(port, "/acp", None, false).await.is_err());
            assert!(ws(port, "/acp", Some("bad"), false).await.is_err());
            assert!(ws(port, "/unknown", None, false).await.is_err());
        }
    }
}
