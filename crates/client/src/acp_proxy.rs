//! ACP 代理服务：把本机已配置的 agent 以 WebSocket 形式提供给其他 ACP 客户端使用。
//!
//! 其他客户端连接 `ws://地址:端口/?token=令牌[&agent=名称]`（或带 `Authorization: Bearer 令牌`），
//! 每个连接对应一个独立的 agent 子进程，ACP 的 JSON-RPC 消息原样双向转发。服务器由对方客户端自己管理，
//! 这里不涉及 V8 连接的服务器，也不提供服务器工具。只做两处调整：
//!
//! - `session/new` 等请求里的工作目录在本机不存在时，换成用户目录（agent 在本机运行）；
//! - agent 配置了自定义模型提供商时，在 `initialize` 完成后经 `providers/set` 应用，再把回复交给对方。

use crate::agents::{AgentConfig, ProviderConfig};
use crate::mcp;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::handshake::server::{
    ErrorResponse, Request as HttpRequest, Response as HttpResponse,
};
use tokio_tungstenite::tungstenite::{http, Message};

const AGENT_CALL_TIMEOUT_SECS: u64 = 30;

/// 监听范围
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Listen {
    /// 仅本机（127.0.0.1）
    #[default]
    Local,
    /// 局域网：监听所有网卡，但只接受私有地址与本机的来源
    Lan,
    /// 所有网络：监听所有网卡，不限来源（务必保管好令牌）
    All,
    /// 指定一个本机 IP
    Custom,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    pub listen: Listen,
    /// `listen` 为 Custom 时使用
    pub custom_ip: String,
    pub port: u16,
    pub token: String,
    /// 默认使用的 agent（`AgentConfig::id`）；为空用第一个
    pub agent: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            enabled: false,
            listen: Listen::Local,
            custom_ip: String::new(),
            port: 8765,
            token: mcp::token(),
            agent: String::new(),
        }
    }
}

impl Settings {
    fn path() -> anyhow::Result<PathBuf> {
        Ok(crate::profiles::config_dir()?.join("acp-proxy.json"))
    }

    pub fn load() -> Settings {
        let loaded: Option<Settings> = Self::path()
            .ok()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|d| serde_json::from_slice(&d).ok());
        let mut settings = loaded.unwrap_or_default();
        if settings.token.is_empty() {
            settings.token = mcp::token();
        }
        settings
    }

    pub fn save(&self) -> anyhow::Result<()> {
        use anyhow::Context as _;
        let p = Self::path()?;
        std::fs::create_dir_all(p.parent().context("path")?)?;
        let tmp = p.with_extension("tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        std::io::Write::write_all(&mut options.open(&tmp)?, &serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, p)?;
        Ok(())
    }

    /// 实际绑定的地址
    pub fn bind_ip(&self) -> Result<IpAddr, String> {
        match self.listen {
            Listen::Local => Ok(Ipv4Addr::LOCALHOST.into()),
            Listen::Lan | Listen::All => Ok(Ipv4Addr::UNSPECIFIED.into()),
            Listen::Custom => self
                .custom_ip
                .trim()
                .parse()
                .map_err(|_| ops_client::i18n::tr("监听 IP 无效").to_string()),
        }
    }

    /// 还不能应用的原因
    pub fn problem(&self) -> Option<String> {
        use ops_client::i18n::tr;
        if self.port == 0 {
            Some(tr("请填写端口").into())
        } else if self.token.trim().len() < 16 {
            Some(tr("令牌至少 16 个字符").into())
        } else {
            self.bind_ip().err()
        }
    }

    /// 给其他客户端的连接地址（不含令牌）；监听所有网卡时会尽量给出本机的局域网地址
    pub fn urls(&self) -> Vec<String> {
        let host = |ip: IpAddr| match ip {
            IpAddr::V6(v6) => format!("ws://[{v6}]:{}", self.port),
            IpAddr::V4(v4) => format!("ws://{v4}:{}", self.port),
        };
        match self.listen {
            Listen::Local => vec![host(Ipv4Addr::LOCALHOST.into())],
            Listen::Custom => self.bind_ip().map(host).into_iter().collect(),
            Listen::Lan | Listen::All => {
                let mut list = vec![host(Ipv4Addr::LOCALHOST.into())];
                if let Some(ip) = lan_address() {
                    list.push(host(ip));
                }
                list
            }
        }
    }
}

/// 本机用于访问局域网的地址（不发送任何数据包）
fn lan_address() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

fn is_local_network(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_local_network(v4.into()),
            None => {
                let first = v6.segments()[0];
                v6.is_loopback() || first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80
            }
        },
    }
}

/// 正在运行的代理服务；丢弃即停止监听并断开所有连接
pub struct Service {
    pub addr: SocketAddr,
    pub clients: Arc<AtomicUsize>,
    task: tokio::task::AbortHandle,
}

impl Drop for Service {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Shared {
    settings: Settings,
    agents: Vec<AgentConfig>,
    clients: Arc<AtomicUsize>,
}

pub fn start(
    rt: &tokio::runtime::Handle,
    settings: &Settings,
    agents: Vec<AgentConfig>,
) -> Result<Service, String> {
    if let Some(problem) = settings.problem() {
        return Err(problem);
    }
    if agents.is_empty() {
        return Err(ops_client::i18n::tr("请先在设置中添加 AI 助手").into());
    }
    let ip = settings.bind_ip()?;
    let std_listener = std::net::TcpListener::bind((ip, settings.port))
        .map_err(|e| format!("{ip}:{}: {e}", settings.port))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| e.to_string())?;
    let addr = std_listener.local_addr().map_err(|e| e.to_string())?;
    let listener = {
        let _guard = rt.enter();
        tokio::net::TcpListener::from_std(std_listener).map_err(|e| e.to_string())?
    };
    let clients = Arc::new(AtomicUsize::new(0));
    let shared = Arc::new(Shared {
        settings: settings.clone(),
        agents,
        clients: clients.clone(),
    });
    let task = rt.spawn(async move {
        // JoinSet 随任务一起被丢弃，所有连接随之中止
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, peer)) = accepted else { break };
                    let shared = shared.clone();
                    connections.spawn(async move {
                        let _ = serve(stream, peer, shared).await;
                    });
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    });
    Ok(Service {
        addr,
        clients,
        task: task.abort_handle(),
    })
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or_default();
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn reject(status: u16, message: &str) -> ErrorResponse {
    http::Response::builder()
        .status(status)
        .body(Some(message.to_string()))
        .unwrap_or_else(|_| http::Response::new(None))
}

/// 握手时校验令牌并选定 agent
fn authorize(shared: &Shared, request: &HttpRequest) -> Result<AgentConfig, ErrorResponse> {
    let query = request.uri().query().unwrap_or_default();
    let bearer = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);
    let given = bearer
        .or_else(|| query_param(query, "token"))
        .unwrap_or_default();
    if !same_token(&given, &shared.settings.token) {
        return Err(reject(401, "unauthorized"));
    }
    let wanted = query_param(query, "agent").filter(|a| !a.is_empty());
    let agent = match wanted {
        Some(w) => shared
            .agents
            .iter()
            .find(|a| a.id == w || a.name.eq_ignore_ascii_case(&w)),
        None => shared
            .agents
            .iter()
            .find(|a| a.id == shared.settings.agent)
            .or_else(|| shared.agents.first()),
    };
    agent.cloned().ok_or_else(|| reject(404, "unknown agent"))
}

struct CountGuard(Arc<AtomicUsize>);

impl CountGuard {
    fn new(counter: &Arc<AtomicUsize>) -> CountGuard {
        counter.fetch_add(1, Ordering::Relaxed);
        CountGuard(counter.clone())
    }
}

impl Drop for CountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn rpc_error(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}).to_string()
}

/// 代理自己向 agent 发起请求并等待回复（用于 providers/*）；可随意克隆
#[derive(Clone)]
struct Requester {
    to_agent: mpsc::UnboundedSender<String>,
    waiters: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    next: Arc<AtomicU64>,
}

impl Requester {
    async fn ask(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = format!("v8-agent-{}", self.next.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.waiters.lock().unwrap().insert(id.clone(), tx);
        let message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        if self.to_agent.send(message.to_string()).is_err() {
            return Err("agent has exited".into());
        }
        let reply =
            tokio::time::timeout(std::time::Duration::from_secs(AGENT_CALL_TIMEOUT_SECS), rx)
                .await
                .map_err(|_| format!("{method} timed out"))?
                .map_err(|_| "agent has exited".to_string())?;
        if let Some(error) = reply.get("error") {
            let text = error["message"].as_str().unwrap_or("agent error");
            let detail = error["data"]["details"].as_str().unwrap_or_default();
            return Err(format!("{text} {detail}").trim().to_string());
        }
        Ok(reply["result"].clone())
    }

    async fn apply_provider(&self, provider: &ProviderConfig) -> Result<(), String> {
        let listed = self.ask("providers/list", json!({})).await?;
        let slot = listed["providers"].as_array().and_then(|l| l.first());
        let id = slot.and_then(|p| p["providerId"].as_str());
        let supported: Vec<&str> = slot
            .and_then(|p| p["supported"].as_array())
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let api = ["anthropic", "openai"]
            .into_iter()
            .find(|a| supported.contains(a))
            .or_else(|| supported.first().copied());
        let (Some(id), Some(api)) = (id, api) else {
            return Err(ops_client::i18n::tr("这个 agent 没有可配置的模型提供商").into());
        };
        self.ask(
            "providers/set",
            json!({
                "providerId": id,
                "apiType": api,
                "baseUrl": provider.url.trim(),
                "headers": provider.headers(),
            }),
        )
        .await
        .map(|_| ())
    }
}

/// 一个远端客户端连接的状态
struct Link {
    to_client: mpsc::UnboundedSender<String>,
    to_agent: mpsc::UnboundedSender<String>,
    requester: Requester,
    provider: Option<ProviderConfig>,
    /// 对方 initialize 请求的编号；回复到达时才处理提供商
    init_id: Mutex<Option<Value>>,
    tasks: Mutex<JoinSet<()>>,
}

impl Link {
    /// 来自对方客户端的一条消息
    fn on_client(&self, text: &str) {
        let Ok(mut message) = serde_json::from_str::<Value>(text) else {
            return;
        };
        match message["method"].as_str() {
            Some("initialize") => {
                *self.init_id.lock().unwrap() = Some(message["id"].clone());
            }
            Some("session/new" | "session/load" | "session/resume" | "session/fork") => {
                // agent 在本机运行：对方给的目录在本机不存在时换成用户目录
                let usable = message["params"]["cwd"]
                    .as_str()
                    .is_some_and(|c| std::path::Path::new(c).is_dir());
                if !usable {
                    let home = dirs::home_dir().unwrap_or_else(std::env::temp_dir);
                    message["params"]["cwd"] = json!(home.to_string_lossy());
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
            // 代理自己发出的请求的回复
            if let Some(key) = message["id"].as_str() {
                let waiter = self.requester.waiters.lock().unwrap().remove(key);
                if let Some(waiter) = waiter {
                    let _ = waiter.send(message);
                    return;
                }
            }
            if let Some(provider) = self.provider_for_init(&message) {
                // 先应用自定义模型提供商，再把 initialize 的回复交给对方
                let id = message["id"].clone();
                let supported = message["result"]["agentCapabilities"]["providers"].is_object();
                let (line, to_client, requester) = (
                    line.to_string(),
                    self.to_client.clone(),
                    self.requester.clone(),
                );
                self.tasks.lock().unwrap().spawn(async move {
                    let outcome = if supported {
                        requester.apply_provider(&provider).await
                    } else {
                        Err(ops_client::i18n::tr("这个 agent 不支持自定义模型提供商").to_string())
                    };
                    let _ = to_client.send(match outcome {
                        Ok(()) => line,
                        Err(e) => rpc_error(&id, -32603, &e),
                    });
                });
                return;
            }
        }
        let _ = self.to_client.send(line.to_string());
    }

    /// 这条回复是 initialize 的回复，且配置了自定义模型提供商
    fn provider_for_init(&self, message: &Value) -> Option<ProviderConfig> {
        let mut init = self.init_id.lock().unwrap();
        if init.as_ref().is_some_and(|id| *id == message["id"]) {
            *init = None;
            return self.provider.clone();
        }
        None
    }
}

async fn serve(
    stream: tokio::net::TcpStream,
    peer: SocketAddr,
    shared: Arc<Shared>,
) -> anyhow::Result<()> {
    if shared.settings.listen == Listen::Lan && !is_local_network(peer.ip()) {
        return Ok(());
    }
    let mut chosen = None;
    let socket = tokio_tungstenite::accept_hdr_async(
        stream,
        |request: &HttpRequest, response: HttpResponse| {
            chosen = Some(authorize(&shared, request)?);
            Ok(response)
        },
    )
    .await?;
    let agent = chosen.ok_or_else(|| anyhow::anyhow!("no agent"))?;
    let _count = CountGuard::new(&shared.clients);

    let cwd = dirs::home_dir().unwrap_or_else(std::env::temp_dir);
    let mut child = crate::acp::spawn_agent(&agent, &cwd)?;
    let (stdin, stdout, stderr) = (
        child.stdin.take().ok_or_else(|| anyhow::anyhow!("stdin"))?,
        child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("stdout"))?,
        child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("stderr"))?,
    );
    // 不读 stderr 会在管道写满后卡住 agent
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(_)) = lines.next_line().await {}
    });

    let (to_client, mut client_rx) = mpsc::unbounded_channel::<String>();
    let (to_agent, mut agent_rx) = mpsc::unbounded_channel::<String>();
    let link = Link {
        requester: Requester {
            to_agent: to_agent.clone(),
            waiters: Arc::default(),
            next: Arc::new(AtomicU64::new(1)),
        },
        to_client,
        to_agent,
        provider: agent.provider.clone(),
        init_id: Mutex::default(),
        tasks: Mutex::default(),
    };

    let (mut sink, mut incoming) = socket.split();
    let writer = tokio::spawn(async move {
        while let Some(text) = client_rx.recv().await {
            if sink.send(Message::text(text)).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    let agent_writer = tokio::spawn(async move {
        let mut stdin = stdin;
        while let Some(mut line) = agent_rx.recv().await {
            line.push('\n');
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
    });

    let mut lines = BufReader::new(stdout).lines();
    loop {
        tokio::select! {
            frame = incoming.next() => match frame {
                Some(Ok(Message::Text(text))) => link.on_client(text.as_str()),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            line = lines.next_line() => match line {
                Ok(Some(line)) => link.on_agent(&line),
                _ => break,
            },
        }
    }
    link.tasks.lock().unwrap().abort_all();
    writer.abort();
    agent_writer.abort();
    let _ = child.start_kill();
    Ok(())
}

/// 界面一侧：保存设置、启动停止服务
pub struct Host {
    /// 已应用（运行中或将要运行）的设置
    pub settings: Settings,
    /// 设置页里正在编辑的内容
    pub draft: Settings,
    pub service: Option<Service>,
    pub error: Option<String>,
    pub reveal_token: bool,
    /// 设置有变，需要（重新）启动
    pub dirty: bool,
}

impl Host {
    pub fn new() -> Host {
        let settings = Settings::load();
        Host {
            dirty: settings.enabled,
            draft: settings.clone(),
            settings,
            service: None,
            error: None,
            reveal_token: false,
        }
    }

    /// 应用编辑中的设置并保存
    pub fn apply(&mut self) -> anyhow::Result<()> {
        self.settings = self.draft.clone();
        self.settings.save()?;
        self.dirty = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_accepts_private_networks_only() {
        for ok in [
            "127.0.0.1",
            "192.168.1.5",
            "10.0.0.2",
            "172.16.3.4",
            "169.254.1.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:192.168.0.9",
        ] {
            assert!(is_local_network(ok.parse().unwrap()), "{ok}");
        }
        for no in ["8.8.8.8", "120.79.212.79", "2001:db8::1", "::ffff:8.8.8.8"] {
            assert!(!is_local_network(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn query_values_are_decoded() {
        assert_eq!(
            query_param("token=a%20b&agent=Claude+Code", "token").as_deref(),
            Some("a b")
        );
        assert_eq!(
            query_param("token=a%20b&agent=Claude+Code", "agent").as_deref(),
            Some("Claude Code")
        );
        assert_eq!(query_param("x=1", "token"), None);
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
    }

    #[test]
    fn tokens_compare_by_content() {
        assert!(same_token("abcdef", "abcdef"));
        assert!(!same_token("abcdef", "abcdeg"));
        assert!(!same_token("abc", "abcdef"));
    }

    #[test]
    fn listen_modes_choose_the_bind_address() {
        let mut s = Settings::default();
        assert_eq!(s.bind_ip().unwrap(), IpAddr::from(Ipv4Addr::LOCALHOST));
        s.listen = Listen::Lan;
        assert_eq!(s.bind_ip().unwrap(), IpAddr::from(Ipv4Addr::UNSPECIFIED));
        s.listen = Listen::Custom;
        assert!(s.bind_ip().is_err());
        s.custom_ip = "192.168.1.8".into();
        assert_eq!(s.bind_ip().unwrap().to_string(), "192.168.1.8");
    }

    const FAKE_AGENT: &str = r#"
import sys, json
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
seen = {}
pending = None
for line in sys.stdin:
    m = json.loads(line)
    if "method" in m:
        meth, i = m["method"], m.get("id")
        if meth == "initialize":
            seen["caps"] = m["params"]["clientCapabilities"]
            send({"jsonrpc":"2.0","id":i,"result":{"protocolVersion":1,"agentCapabilities":{"providers":{}}}})
        elif meth == "providers/list":
            send({"jsonrpc":"2.0","id":i,"result":{"providers":[{"providerId":"main","supported":["anthropic","bedrock"],"required":False,"current":{"apiType":"anthropic","baseUrl":"x"}}]}})
        elif meth == "providers/set":
            seen["provider"] = m["params"]
            send({"jsonrpc":"2.0","id":i,"result":{}})
        elif meth == "session/new":
            seen["new"] = m["params"]
            send({"jsonrpc":"2.0","id":i,"result":{"sessionId":"s1","seen":seen}})
        elif meth == "session/prompt":
            pending = (i, m["params"])
            send({"jsonrpc":"2.0","id":100,"method":"fs/read_text_file","params":{"sessionId":"s1","path":"/x"}})
    elif m.get("id") == 100:
        i, p = pending
        send({"jsonrpc":"2.0","id":i,"result":{"stopReason":"end_turn","file":m.get("result"),"prompt":p["prompt"]}})
"#;

    async fn next_json<S>(socket: &mut tokio_tungstenite::WebSocketStream<S>) -> Value
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        loop {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(20), socket.next())
                .await
                .expect("timed out")
                .expect("closed")
                .expect("error");
            if let Message::Text(text) = frame {
                return serde_json::from_str(text.as_str()).unwrap();
            }
        }
    }

    fn free_port() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn relays_acp_to_the_local_agent() {
        let dir = std::env::temp_dir().join(format!("v8-proxy-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("agent.py");
        std::fs::write(&script, FAKE_AGENT).unwrap();
        let mut agent = AgentConfig::new("Fake", script.to_str().unwrap(), &[]);
        agent.interpreter = "python3".into();
        agent.provider = Some(ProviderConfig {
            url: "https://gateway.example/v1".into(),
            api_key: "sk-test".into(),
            key_header: "Authorization".into(),
        });

        let port = free_port();
        let settings = Settings {
            enabled: true,
            port,
            token: "0123456789abcdef-token".into(),
            ..Settings::default()
        };
        let service = start(&tokio::runtime::Handle::current(), &settings, vec![agent]).unwrap();

        let connect = |query: String| async move {
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            tokio_tungstenite::client_async(format!("ws://127.0.0.1:{port}/{query}"), stream).await
        };
        // 令牌错误、agent 不存在都被拒绝
        assert!(connect("?token=wrong".into()).await.is_err());
        assert!(connect("?token=0123456789abcdef-token&agent=nope".into())
            .await
            .is_err());

        let (mut ws, _) = connect("?token=0123456789abcdef-token&agent=fake".into())
            .await
            .unwrap();
        assert_eq!(service.clients.load(Ordering::Relaxed), 1);
        let send = |v: Value| Message::text(v.to_string());

        // initialize：能力原样交给 agent；回复在应用提供商之后才到达
        ws.send(send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"terminal":true,"fs":{"readTextFile":true}}}}))).await.unwrap();
        let reply = next_json(&mut ws).await;
        assert_eq!(reply["id"], 1);
        assert!(reply["result"]["agentCapabilities"]["providers"].is_object());

        // session/new：本机不存在的目录换成用户目录，对方的 mcpServers 原样保留
        let remote_mcp =
            json!({"type":"http","name":"theirs","url":"http://example.test/mcp","headers":[]});
        ws.send(send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/remote/path","mcpServers":[remote_mcp]}}))).await.unwrap();
        let reply = next_json(&mut ws).await;
        let seen = &reply["result"]["seen"];
        assert_eq!(seen["caps"]["terminal"], true);
        assert_eq!(seen["caps"]["fs"]["readTextFile"], true);
        assert_ne!(seen["new"]["cwd"], "/remote/path");
        assert!(std::path::Path::new(seen["new"]["cwd"].as_str().unwrap()).is_dir());
        assert_eq!(seen["new"]["mcpServers"], json!([remote_mcp]));
        assert_eq!(seen["provider"]["providerId"], "main");
        assert_eq!(seen["provider"]["apiType"], "anthropic");
        assert_eq!(seen["provider"]["baseUrl"], "https://gateway.example/v1");
        assert_eq!(
            seen["provider"]["headers"]["Authorization"],
            "Bearer sk-test"
        );

        // agent 发给客户端的请求（这里是读文件）转给对方，对方的回复回到 agent
        ws.send(send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"s1","prompt":[{"type":"text","text":"hi"}]}}))).await.unwrap();
        let request = next_json(&mut ws).await;
        assert_eq!(request["method"], "fs/read_text_file");
        ws.send(send(json!({"jsonrpc":"2.0","id":request["id"],"result":{"content":"from the other client"}}))).await.unwrap();
        let reply = next_json(&mut ws).await;
        assert_eq!(reply["id"], 3);
        assert_eq!(reply["result"]["file"]["content"], "from the other client");
        // 没有加任何服务器说明
        assert_eq!(
            reply["result"]["prompt"],
            json!([{"type":"text","text":"hi"}])
        );

        drop(ws);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(service.clients.load(Ordering::Relaxed), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 用真实的 agent 适配器试一遍：`V8_TEST_AGENT=/路径/codex-acp cargo test real_agent -- --ignored`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn real_agent_starts_a_session_through_the_proxy() {
        let exe = std::env::var("V8_TEST_AGENT").expect("set V8_TEST_AGENT");
        let port = free_port();
        let settings = Settings {
            enabled: true,
            port,
            token: "0123456789abcdef-token".into(),
            ..Settings::default()
        };
        let _service = start(
            &tokio::runtime::Handle::current(),
            &settings,
            vec![AgentConfig::new("Real", &exe, &[])],
        )
        .unwrap();
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let (mut ws, _) = tokio_tungstenite::client_async(
            format!("ws://127.0.0.1:{port}/?token=0123456789abcdef-token"),
            stream,
        )
        .await
        .unwrap();
        let send = |v: Value| Message::text(v.to_string());
        ws.send(send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}))).await.unwrap();
        let reply = next_json(&mut ws).await;
        assert!(reply["result"]["agentCapabilities"].is_object(), "{reply}");
        ws.send(send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/nonexistent/remote","mcpServers":[]}}))).await.unwrap();
        loop {
            let reply = next_json(&mut ws).await;
            if reply["id"] == 2 {
                assert!(reply["result"]["sessionId"].is_string(), "{reply}");
                break;
            }
        }
    }
}
