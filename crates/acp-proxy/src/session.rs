//! 一个 WebSocket 连接 = 一个 agent 子进程。ACP 的 JSON-RPC 消息原样双向转发，只做三处调整（与 V8 的 ACP 代理一致）：
//!
//! - `session/new` 等请求里的工作目录在本机不存在时，换成用户目录；
//! - 对方在 `initialize` 里声明 `v8.tools` 时，在本机起一个 MCP 服务提供 V8 的服务器工具，
//!   并关掉 agent 自带的本机工具；工具调用经 `_v8/tool` 请求交给对方执行；
//! - 握手时校验令牌并按 `agent` 参数选择 agent。

use crate::{mcp, util, Agent, Config};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{interval_at, Instant};
use tokio_tungstenite::tungstenite::handshake::server::{
    ErrorResponse, Request as HttpRequest, Response as HttpResponse,
};
use tokio_tungstenite::tungstenite::{http, Message};

/// 对方客户端执行服务器命令（含等待用户确认）的最长时间
const CLIENT_CALL_TIMEOUT_SECS: u64 = 900;
/// 声明想用 V8 服务器工具的 `initialize` 能力名
const TOOLS_CAPABILITY: &str = "v8.tools";
/// Claude Code 自带的、会在本机执行的工具；有 V8 的服务器工具时全部关闭
const LOCAL_TOOLS: [&str; 12] = [
    "Bash",
    "BashOutput",
    "KillShell",
    "KillBash",
    "Read",
    "Write",
    "Edit",
    "MultiEdit",
    "NotebookEdit",
    "NotebookRead",
    "Glob",
    "Grep",
];

fn reject(status: u16, message: &str) -> ErrorResponse {
    http::Response::builder()
        .status(status)
        .body(Some(message.to_string()))
        .unwrap_or_else(|_| http::Response::new(None))
}

/// 握手时校验令牌并选定 agent
fn authorize(cfg: &Config, request: &HttpRequest) -> Result<Agent, ErrorResponse> {
    let query = request.uri().query().unwrap_or_default();
    let bearer = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);
    let given = bearer
        .or_else(|| util::query_param(query, "token"))
        .unwrap_or_default();
    if !util::same_token(&given, &cfg.token) {
        return Err(reject(401, "unauthorized"));
    }
    let named = |n: &str| cfg.agents.iter().find(|a| a.name.eq_ignore_ascii_case(n));
    let agent = match util::query_param(query, "agent").filter(|a| !a.is_empty()) {
        Some(w) => named(&w),
        None => cfg
            .default_agent
            .as_deref()
            .and_then(named)
            .or_else(|| cfg.agents.first()),
    };
    agent.cloned().ok_or_else(|| reject(404, "unknown agent"))
}

fn rpc_error(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}).to_string()
}

/// 代理向对方客户端发起请求并等待回复；可随意克隆
#[derive(Clone)]
struct Peer {
    tx: mpsc::UnboundedSender<String>,
    waiters: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    next: Arc<AtomicU64>,
    timeout: Duration,
}

impl Peer {
    fn new(tx: mpsc::UnboundedSender<String>, timeout_secs: u64) -> Peer {
        Peer {
            tx,
            waiters: Arc::default(),
            next: Arc::new(AtomicU64::new(1)),
            timeout: Duration::from_secs(timeout_secs),
        }
    }

    /// 回复是代理自己的请求的回复时交给等待者，返回是否已处理
    fn deliver(&self, message: &Value) -> bool {
        let Some(key) = message["id"].as_str() else {
            return false;
        };
        match self.waiters.lock().unwrap().remove(key) {
            Some(waiter) => {
                let _ = waiter.send(message.clone());
                true
            }
            None => false,
        }
    }

    async fn ask(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = format!("v8-req-{}", self.next.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.waiters.lock().unwrap().insert(id.clone(), tx);
        let message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        if self.tx.send(message.to_string()).is_err() {
            self.waiters.lock().unwrap().remove(&id);
            return Err("the connection has closed".into());
        }
        let reply = match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => return Err("the connection has closed".into()),
            Err(_) => {
                self.waiters.lock().unwrap().remove(&id);
                return Err(format!("{method} timed out"));
            }
        };
        if let Some(error) = reply.get("error") {
            let text = error["message"].as_str().unwrap_or("error");
            let detail = error["data"]["details"].as_str().unwrap_or_default();
            return Err(format!("{text} {detail}").trim().to_string());
        }
        Ok(reply["result"].clone())
    }
}

/// 一个连接的状态
struct Link {
    to_client: mpsc::UnboundedSender<String>,
    to_agent: mpsc::UnboundedSender<String>,
    client: Peer,
    /// 本机 MCP 服务（提供 V8 的服务器工具）的连接信息，交给 agent
    bridge: Value,
    /// 对方在 initialize 里请求代理提供 V8 的服务器工具
    v8_tools: Arc<AtomicBool>,
    /// agent 支持 HTTP MCP
    mcp_http: AtomicBool,
    /// 对方 initialize 请求的编号；回复到达时记下 agent 的能力
    init_id: Mutex<Option<Value>>,
    home: PathBuf,
}

impl Link {
    /// 来自对方客户端的一条消息
    fn on_client(&self, text: &str) {
        let Ok(mut message) = serde_json::from_str::<Value>(text) else {
            return;
        };
        if message.get("method").is_none() && self.client.deliver(&message) {
            return;
        }
        match message["method"].as_str() {
            Some("initialize") => {
                *self.init_id.lock().unwrap() = Some(message["id"].clone());
                let wanted = message["params"]["clientCapabilities"]["_meta"][TOOLS_CAPABILITY]
                    .as_bool()
                    .unwrap_or(false);
                self.v8_tools.store(wanted, Ordering::Relaxed);
            }
            Some("session/new" | "session/load" | "session/resume" | "session/fork") => {
                // agent 在本机运行：对方给的目录在本机不存在时换成用户目录
                let usable = message["params"]["cwd"]
                    .as_str()
                    .is_some_and(|c| std::fs::read_dir(c).is_ok());
                if !usable {
                    message["params"]["cwd"] = json!(self.home.to_string_lossy());
                }
                if self.v8_tools.load(Ordering::Relaxed) {
                    if !self.mcp_http.load(Ordering::Relaxed) {
                        let error =
                            "this agent cannot use the V8 server tools (no HTTP MCP support)";
                        let _ = self
                            .to_client
                            .send(rpc_error(&message["id"], -32603, error));
                        return;
                    }
                    // 对方要用自己的服务器：关掉 agent 在这台电脑上执行的工具，改用 V8 的服务器工具
                    let params = &mut message["params"];
                    let mut servers = params["mcpServers"].as_array().cloned().unwrap_or_default();
                    servers.push(self.bridge.clone());
                    params["mcpServers"] = json!(servers);
                    params["_meta"]["claudeCode"]["options"]["disallowedTools"] =
                        json!(LOCAL_TOOLS);
                }
            }
            _ => {}
        }
        let _ = self.to_agent.send(message.to_string());
    }

    /// 来自 agent 的一行输出
    fn on_agent(&self, line: &str) {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if message.get("method").is_none() {
            let mut init = self.init_id.lock().unwrap();
            if init.as_ref().is_some_and(|id| *id == message["id"]) {
                *init = None;
                self.mcp_http.store(
                    message["result"]["agentCapabilities"]["mcpCapabilities"]["http"]
                        .as_bool()
                        .unwrap_or(false),
                    Ordering::Relaxed,
                );
            }
        }
        let _ = self.to_client.send(line.to_string());
    }
}

/// agent 调用了代理这一侧的 MCP 服务器工具：经 ACP 的 `_v8/tool` 请求交给对方客户端，在它的服务器上执行
async fn serve_tool(client: Peer, enabled: bool, call: mcp::ToolCall) {
    let mcp::ToolCall { name, args, reply } = call;
    if !enabled {
        let _ = reply.send(Err("no server is attached to this connection".into()));
        return;
    }
    let outcome = client
        .ask("_v8/tool", json!({"name": name, "args": args}))
        .await
        .map(|result| result["text"].as_str().unwrap_or_default().to_string());
    let _ = reply.send(outcome);
}

pub async fn serve(
    stream: TcpStream,
    peer: SocketAddr,
    cfg: Arc<Config>,
    sessions: Arc<Semaphore>,
    pending: OwnedSemaphorePermit,
) {
    if let Err(e) = run(stream, peer, &cfg, &sessions, pending).await {
        log!("{peer}: {e}");
    }
}

async fn run(
    stream: TcpStream,
    peer: SocketAddr,
    cfg: &Config,
    sessions: &Arc<Semaphore>,
    pending: OwnedSemaphorePermit,
) -> Result<(), String> {
    let ip = peer.ip();
    if !cfg.allow.is_empty()
        && !ip.to_canonical().is_loopback()
        && !cfg.allow.iter().any(|c| c.contains(ip))
    {
        return Err("refused: source address not allowed".into());
    }
    let mut chosen = None;
    let mut slot = None;
    let handshake = tokio_tungstenite::accept_hdr_async(
        stream,
        |request: &HttpRequest, response: HttpResponse| {
            let agent = authorize(cfg, request)?;
            // 通过鉴权才占会话名额；满了直接回 503，客户端能看到明确的错误
            slot = Some(
                sessions
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| reject(503, "too many sessions"))?,
            );
            chosen = Some(agent);
            Ok(response)
        },
    );
    // 连上不说话的连接（扫描器、半开连接）在这里被丢掉，不会一直占着握手名额
    let socket = tokio::time::timeout(cfg.handshake_timeout, handshake)
        .await
        .map_err(|_| "handshake timed out".to_string())?
        .map_err(|e| format!("handshake rejected: {e}"))?;
    drop(pending);
    let _slot = slot.ok_or("no slot")?;
    let agent = chosen.ok_or("no agent")?;

    let home = cfg
        .cwd
        .clone()
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let mut child = Command::new(&agent.program)
        .args(&agent.args)
        // 令牌是代理自己的，不交给 agent
        .env_remove("ACP_TOKEN")
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot start agent {:?}: {e}", agent.program))?;
    log!(
        "{peer}: session started (agent {}, pid {:?})",
        agent.name,
        child.id()
    );
    let stdin = child.stdin.take().ok_or("stdin")?;
    let stdout = child.stdout.take().ok_or("stdout")?;
    let stderr = child.stderr.take().ok_or("stderr")?;
    // 不读 stderr 会在管道写满后卡住 agent
    let name = agent.name.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            log!("{peer}: [{name}] {l}");
        }
    });

    let (to_client, mut client_rx) = mpsc::unbounded_channel::<String>();
    let (to_agent, mut agent_rx) = mpsc::unbounded_channel::<String>();
    let (tool_tx, mut tool_rx) = mpsc::unbounded_channel();
    let bridge = mcp::start(tool_tx).await.map_err(|e| format!("mcp: {e}"))?;
    let v8_tools = Arc::new(AtomicBool::new(false));
    let link = Link {
        client: Peer::new(to_client.clone(), CLIENT_CALL_TIMEOUT_SECS),
        to_client,
        to_agent,
        bridge: bridge.server(),
        v8_tools: v8_tools.clone(),
        mcp_http: AtomicBool::new(false),
        init_id: Mutex::default(),
        home,
    };

    let (mut sink, mut incoming) = socket.split();
    let closing = Arc::new(Notify::new());
    let writer = {
        let closing = closing.clone();
        tokio::spawn(async move {
            let mut ping = interval_at(
                Instant::now() + Duration::from_secs(30),
                Duration::from_secs(30),
            );
            loop {
                tokio::select! {
                    text = client_rx.recv() => match text {
                        Some(text) => if sink.send(Message::text(text)).await.is_err() { break },
                        None => break,
                    },
                    _ = ping.tick() => {
                        if sink.send(Message::Ping(Default::default())).await.is_err() { break }
                    }
                    _ = closing.notified() => {
                        // 先把已排队的消息（agent 退出前的最后输出）发完
                        while let Ok(text) = client_rx.try_recv() {
                            if sink.send(Message::text(text)).await.is_err() { break }
                        }
                        break;
                    }
                }
            }
            let _ = sink.close().await;
        })
    };
    let agent_writer = tokio::spawn(async move {
        let mut stdin = stdin;
        while let Some(mut line) = agent_rx.recv().await {
            line.push('\n');
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
    });

    let mut tasks: JoinSet<()> = JoinSet::new();
    let mut lines = BufReader::new(stdout).lines();
    let reason = loop {
        tokio::select! {
            frame = incoming.next() => match frame {
                Some(Ok(Message::Text(text))) => link.on_client(text.as_str()),
                Some(Ok(Message::Close(_))) | None => break "client closed",
                Some(Err(_)) => break "connection error",
                Some(Ok(_)) => {}
            },
            line = lines.next_line() => match line {
                Ok(Some(line)) => link.on_agent(&line),
                _ => break "agent exited",
            },
            Some(call) = tool_rx.recv() => {
                tasks.spawn(serve_tool(link.client.clone(), v8_tools.load(Ordering::Relaxed), call));
            }
        }
    };
    drop(bridge);
    tasks.abort_all();
    agent_writer.abort();
    let _ = child.start_kill();
    closing.notify_one();
    if tokio::time::timeout(Duration::from_secs(2), writer)
        .await
        .is_err()
    {
        log!("{peer}: client too slow to drain, dropping");
    }
    log!("{peer}: session ended ({reason})");
    Ok(())
}
