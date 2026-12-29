//! stdio ⇄ WebSocket 转换，让只会启动命令的 ACP 客户端也能使用远程 ACP 代理服务。
//!
//! ```text
//! ops-client --acp-bridge ws://IP:端口 [--agent 名称] [--token 令牌]
//! ```
//!
//! 令牌也可以放在环境变量 `V8_ACP_TOKEN` 里（避免出现在进程参数中），或直接写在地址的 `?token=` 里。
//! 连接中断时自动重连（指数退避），并重放 `initialize` / `session/load` 恢复会话。
//! 标准输入的每一行 JSON-RPC 消息发给代理，代理发来的消息逐行写到标准输出；日志写到标准错误。

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Notify};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::tungstenite::Message;

pub const FLAG: &str = "--acp-bridge";
pub const TOKEN_ENV: &str = "V8_ACP_TOKEN";
/// `initialize` 的 `clientCapabilities._meta` 里的开关：请代理提供 V8 的服务器工具（经 `_v8/tool` 回调）
pub const TOOLS_CAPABILITY: &str = "v8.tools";

/// 命令行是桥接模式时运行并返回退出码，否则返回 `None`
pub fn run(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some(FLAG) {
        return None;
    }
    let mut url = None;
    let (mut token, mut agent) = (std::env::var(TOKEN_ENV).ok(), None);
    let mut rest = args[2..].iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--token" => token = rest.next().cloned(),
            "--agent" => agent = rest.next().cloned(),
            other if url.is_none() && !other.starts_with("--") => url = Some(other.to_string()),
            other => {
                eprintln!("unknown argument: {other}");
                return Some(2);
            }
        }
    }
    let Some(url) = url else {
        eprintln!("usage: ops-client {FLAG} ws://IP:PORT [--agent NAME] [--token TOKEN]");
        return Some(2);
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return Some(1);
        }
    };
    let result = runtime.block_on(bridge(
        &url,
        token.as_deref(),
        agent.as_deref(),
        tokio::io::stdin(),
        tokio::io::stdout(),
    ));
    Some(match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    })
}

/// 给地址加上查询参数
fn with_query(url: &str, name: &str, value: &str) -> String {
    let encoded: String = value
        .bytes()
        .map(|b| match b {
            b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    let (base, query) = match url.split_once('?') {
        Some((base, query)) => (base.to_string(), query.to_string()),
        None => (url.to_string(), String::new()),
    };
    let base = if base.trim_start_matches("ws://").contains('/') {
        base
    } else {
        format!("{base}/")
    };
    if query.is_empty() {
        format!("{base}?{name}={encoded}")
    } else {
        format!("{base}?{query}&{name}={encoded}")
    }
}

/// `ws://主机:端口/路径` 中的 `主机:端口`
fn host_port(url: &str) -> Result<String, String> {
    if url.starts_with("wss://") {
        return Err(
            "wss:// is not supported by the bridge; use ws:// (through a VPN or SSH tunnel)".into(),
        );
    }
    let rest = url
        .strip_prefix("ws://")
        .ok_or("the address must start with ws://")?;
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err("missing host".into());
    }
    let has_port = authority
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok());
    Ok(if has_port {
        authority.to_string()
    } else {
        format!("{authority}:80")
    })
}

/// 断线重连：指数退避（1s 起，每次翻倍，最长 30s）、±25% 抖动、最多 10 次；认证/找不到 agent 不重试
const RECONNECT_BASE: Duration = Duration::from_secs(1);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(30);
const RECONNECT_MAX_ATTEMPTS: u32 = 10;
/// 首次连接遇到可重试错误时的尝试次数（含第一次）
const INITIAL_CONNECT_ATTEMPTS: u32 = 4;
/// 代理每 30 秒发一次 Ping；超过这个时间什么都没收到，视为连接已死（半开连接）
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// 重连后重放握手的等待时间
const RESYNC_TIMEOUT: Duration = Duration::from_secs(30);
const RESYNC_INIT_ID: &str = "v8-bridge-resync-init";
const RESYNC_LOAD_ID: &str = "v8-bridge-resync-load";

type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

enum ConnectError {
    /// 重试没有意义（令牌错误、没有这个 agent、地址无效）
    Fatal(String),
    Retry(String),
}

async fn connect(target: &str, request: &Request<()>) -> Result<Socket, ConnectError> {
    let stream = tokio::net::TcpStream::connect(target)
        .await
        .map_err(|e| ConnectError::Retry(format!("{target}: {e}")))?;
    tokio_tungstenite::client_async(request.clone(), stream)
        .await
        .map(|(socket, _)| socket)
        .map_err(|e| match e {
            tokio_tungstenite::tungstenite::Error::Http(response) => {
                match response.status().as_u16() {
                    401 => ConnectError::Fatal("the ACP proxy rejected the token".into()),
                    404 => ConnectError::Fatal("the ACP proxy has no such agent".into()),
                    code => ConnectError::Retry(format!("the ACP proxy answered HTTP {code}")),
                }
            }
            other => ConnectError::Retry(other.to_string()),
        })
}

/// 第 `attempt`（从 1 起）次重连前的等待时间
fn backoff(attempt: u32) -> Duration {
    let base = RECONNECT_BASE
        .saturating_mul(1u32 << (attempt - 1).min(8))
        .min(RECONNECT_MAX_DELAY);
    // 不引入随机数库：用时钟的纳秒部分做 ±25% 抖动
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let jitter = 0.75 + f64::from(nanos % 1000) / 2000.0;
    base.mul_f64(jitter)
}

/// 记录握手与会话状态，重连后据此恢复；并知道哪些请求还没有收到回复
#[derive(Default)]
struct Tracker {
    /// 已发给代理、尚未回复的请求 id
    pending: HashMap<String, Value>,
    init: Option<Value>,
    load_supported: bool,
    /// 尚未回复的 session/new、session/load：id → (已知的 sessionId, 参数)
    session_reqs: HashMap<String, (Option<String>, Value)>,
    /// 最近使用的会话：(sessionId, session/load 的参数)
    session: Option<(String, Value)>,
}

impl Tracker {
    fn outgoing(&mut self, line: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let (Some(method), Some(id)) = (msg.get("method").and_then(Value::as_str), msg.get("id"))
        else {
            return;
        };
        let key = id.to_string();
        self.pending.insert(key.clone(), id.clone());
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" if self.init.is_none() => self.init = Some(msg.clone()),
            "session/new" => {
                self.session_reqs.insert(key, (None, params));
            }
            "session/load" => {
                let sid = params["sessionId"].as_str().map(str::to_string);
                self.session_reqs.insert(key, (sid, params));
            }
            _ => {}
        }
    }

    fn incoming(&mut self, text: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(text) else {
            return;
        };
        if msg.get("method").is_some() {
            return;
        }
        let Some(id) = msg.get("id") else { return };
        let key = id.to_string();
        self.pending.remove(&key);
        if self.init.as_ref().and_then(|i| i.get("id")) == Some(id) {
            self.load_supported = msg["result"]["agentCapabilities"]["loadSession"] == true;
        }
        if let Some((known, mut params)) = self.session_reqs.remove(&key) {
            let sid = msg["result"]["sessionId"]
                .as_str()
                .map(str::to_string)
                .or(known);
            if let (Some(sid), true) = (sid, msg.get("result").is_some()) {
                params["sessionId"] = json!(sid);
                self.session = Some((sid, params));
            }
        }
    }
}

async fn emit<W: AsyncWrite + Unpin>(output: &mut W, text: &str) -> Result<(), String> {
    let write = async {
        output.write_all(text.as_bytes()).await?;
        output.write_all(b"\n").await?;
        output.flush().await
    };
    write.await.map_err(|e| e.to_string())
}

/// 等待指定 id 的回复，期间的其它消息（如 session/load 回放的历史）丢弃
async fn wait_response(socket: &mut Socket, id: &str) -> Result<Value, String> {
    let wait = async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(msg) = serde_json::from_str::<Value>(text.as_str()) {
                        if msg.get("method").is_none() && msg["id"] == id {
                            return Ok(msg);
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err("the ACP proxy closed the connection".to_string())
                }
                Some(Err(e)) => return Err(e.to_string()),
                Some(Ok(_)) => {}
            }
        }
    };
    tokio::time::timeout(RESYNC_TIMEOUT, wait)
        .await
        .map_err(|_| "timed out restoring the session".to_string())?
}

/// 新连接对应新的 agent 进程：重放 `initialize`，agent 支持时再 `session/load` 恢复会话。回复不交给客户端
async fn resync(socket: &mut Socket, tracker: &Tracker) -> Result<(), String> {
    let Some(mut init) = tracker.init.clone() else {
        return Ok(());
    };
    init["id"] = json!(RESYNC_INIT_ID);
    socket
        .send(Message::text(init.to_string()))
        .await
        .map_err(|e| e.to_string())?;
    let reply = wait_response(socket, RESYNC_INIT_ID).await?;
    if reply.get("error").is_some() {
        return Err(format!(
            "initialize failed after reconnect: {}",
            reply["error"]
        ));
    }
    let loadable = reply["result"]["agentCapabilities"]["loadSession"] == true;
    if let (true, Some((sid, params))) = (loadable, &tracker.session) {
        let load =
            json!({"jsonrpc":"2.0","id":RESYNC_LOAD_ID,"method":"session/load","params":params});
        socket
            .send(Message::text(load.to_string()))
            .await
            .map_err(|e| e.to_string())?;
        let reply = wait_response(socket, RESYNC_LOAD_ID).await?;
        if reply.get("error").is_some() {
            eprintln!("could not restore session {sid}: {}", reply["error"]);
        } else {
            eprintln!("session {sid} restored");
        }
    }
    Ok(())
}

enum Exit {
    StdinClosed,
    OutputFailed(String),
    Lost(String),
}

/// 正常转发，直到标准输入关闭、标准输出失败或连接断开
async fn pump<W: AsyncWrite + Unpin>(
    socket: Socket,
    lines: &mut mpsc::UnboundedReceiver<String>,
    tracker: &mut Tracker,
    output: &mut W,
) -> Exit {
    let (mut sink, mut incoming) = socket.split();
    let mut deadline = Instant::now() + IDLE_TIMEOUT;
    loop {
        tokio::select! {
            line = lines.recv() => match line {
                Some(line) => {
                    tracker.outgoing(&line);
                    if let Err(e) = sink.send(Message::text(line)).await {
                        return Exit::Lost(e.to_string());
                    }
                }
                None => {
                    let _ = sink.close().await;
                    return Exit::StdinClosed;
                }
            },
            frame = incoming.next() => {
                deadline = Instant::now() + IDLE_TIMEOUT;
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        tracker.incoming(text.as_str());
                        if let Err(e) = emit(output, text.as_str()).await {
                            return Exit::OutputFailed(e);
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        return Exit::Lost("the ACP proxy closed the connection".into())
                    }
                    Some(Err(e)) => return Exit::Lost(e.to_string()),
                    Some(Ok(_)) => {}
                }
            },
            _ = tokio::time::sleep_until(deadline) => {
                return Exit::Lost("no data from the ACP proxy (connection timed out)".into());
            }
        }
    }
}

/// 在标准输入输出与代理之间转发消息。连接中断后自动重连并恢复会话；标准输入关闭时返回
pub async fn bridge<R, W>(
    url: &str,
    token: Option<&str>,
    agent: Option<&str>,
    input: R,
    mut output: W,
) -> Result<(), String>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let target = host_port(url)?;
    let mut full = url.to_string();
    if let Some(agent) = agent.filter(|a| !a.is_empty()) {
        full = with_query(&full, "agent", agent);
    }
    let mut request = full
        .as_str()
        .into_client_request()
        .map_err(|e| e.to_string())?;
    if let Some(token) = token.filter(|t| !t.is_empty()) {
        let value = format!("Bearer {token}")
            .parse()
            .map_err(|_| "the token has invalid characters".to_string())?;
        request.headers_mut().insert("authorization", value);
    }

    // 标准输入单独读：断线期间客户端发来的行先排队，重连后再发
    let (tx, mut lines) = mpsc::unbounded_channel::<String>();
    let eof = Arc::new(Notify::new());
    tokio::spawn({
        let eof = eof.clone();
        async move {
            let mut reader = BufReader::new(input).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if !line.trim().is_empty() && tx.send(line).is_err() {
                    return;
                }
            }
            drop(tx);
            eof.notify_one();
        }
    });

    // 首次连接：地址、令牌有误（Fatal）立刻报错；网络抖动（连接被重置等）短暂重试几次
    let mut socket = {
        let mut attempt = 0;
        loop {
            match connect(&target, &request).await {
                Ok(s) => break s,
                Err(ConnectError::Fatal(m)) => return Err(m),
                Err(ConnectError::Retry(m)) => {
                    attempt += 1;
                    if attempt >= INITIAL_CONNECT_ATTEMPTS {
                        return Err(m);
                    }
                    eprintln!(
                        "connect failed ({m}); retrying ({attempt}/{INITIAL_CONNECT_ATTEMPTS})…"
                    );
                    tokio::time::sleep(backoff(attempt)).await;
                }
            }
        }
    };
    let mut tracker = Tracker::default();
    loop {
        match pump(socket, &mut lines, &mut tracker, &mut output).await {
            Exit::StdinClosed => return Ok(()),
            Exit::OutputFailed(e) => return Err(e),
            Exit::Lost(reason) => eprintln!("connection lost: {reason}"),
        }
        // 没有回复的请求不会再有回复了：立即报错，免得客户端一直等
        for (_, id) in tracker.pending.drain() {
            let error = json!({"jsonrpc":"2.0","id":id,"error":{
                "code": -32000,
                "message": "the connection to the ACP proxy was lost before this request completed"
            }});
            emit(&mut output, &error.to_string()).await?;
        }
        tracker.session_reqs.clear();

        socket = 'reconnect: {
            let mut last = String::new();
            for attempt in 1..=RECONNECT_MAX_ATTEMPTS {
                let delay = backoff(attempt);
                eprintln!(
                    "reconnecting ({attempt}/{RECONNECT_MAX_ATTEMPTS}) in {:.1}s…",
                    delay.as_secs_f32()
                );
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = eof.notified() => return Ok(()),
                }
                let mut fresh = match connect(&target, &request).await {
                    Ok(s) => s,
                    Err(ConnectError::Fatal(m)) => return Err(m),
                    Err(ConnectError::Retry(m)) => {
                        last = m;
                        continue;
                    }
                };
                match resync(&mut fresh, &tracker).await {
                    Ok(()) => {
                        eprintln!("reconnected");
                        break 'reconnect fresh;
                    }
                    Err(e) => last = e,
                }
            }
            return Err(format!(
                "giving up after {RECONNECT_MAX_ATTEMPTS} reconnect attempts: {last}"
            ));
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp_proxy::{start, Settings};
    use crate::agents::AgentConfig;

    #[test]
    fn urls_are_prepared_for_the_handshake() {
        assert_eq!(host_port("ws://10.0.0.2:8765").unwrap(), "10.0.0.2:8765");
        assert_eq!(host_port("ws://host/path?x=1").unwrap(), "host:80");
        assert!(host_port("wss://host:1").is_err());
        assert!(host_port("http://host").is_err());
        assert_eq!(
            with_query("ws://h:1", "agent", "Claude Code"),
            "ws://h:1/?agent=Claude%20Code"
        );
        assert_eq!(
            with_query("ws://h:1/?token=abc", "agent", "x"),
            "ws://h:1/?token=abc&agent=x"
        );
    }

    const ECHO_AGENT: &str = r#"
import sys, json
for line in sys.stdin:
    m = json.loads(line)
    sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":m["id"],"result":{"echo":m["method"]}}) + "\n")
    sys.stdout.flush()
"#;

    #[tokio::test(flavor = "multi_thread")]
    async fn carries_lines_to_the_proxy_and_back() {
        let dir = std::env::temp_dir().join(format!("v8-bridge-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("agent.py");
        std::fs::write(&script, ECHO_AGENT).unwrap();
        let mut agent = AgentConfig::new("Echo", script.to_str().unwrap(), &[]);
        agent.interpreter = "python3".into();
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let settings = Settings {
            enabled: true,
            port,
            token: "0123456789abcdef-token".into(),
            ..Settings::default()
        };
        let _service = start(&tokio::runtime::Handle::current(), &settings, vec![agent]).unwrap();
        let url = format!("ws://127.0.0.1:{port}");

        // 令牌错误：给出明确原因
        let (_keep, rx) = tokio::io::duplex(64);
        let (tx, _sink) = tokio::io::duplex(64);
        let error = bridge(&url, Some("wrong-token-wrong-token"), None, rx, tx)
            .await
            .unwrap_err();
        assert!(error.contains("token"), "{error}");

        // 正常转发：请求写进“标准输入”，回复从“标准输出”读出；关闭输入后正常结束
        let (mut stdin_writer, stdin_reader) = tokio::io::duplex(4096);
        let (stdout_writer, stdout_reader) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            bridge(
                &url,
                Some("0123456789abcdef-token"),
                Some("echo"),
                stdin_reader,
                stdout_writer,
            )
            .await
        });
        stdin_writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let mut reply = String::new();
        let mut reader = BufReader::new(stdout_reader);
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            reader.read_line(&mut reply),
        )
        .await
        .unwrap()
        .unwrap();
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["result"]["echo"], "ping");
        drop(stdin_writer);
        assert!(task.await.unwrap().is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    async fn send_line(w: &mut tokio::io::DuplexStream, line: &str) {
        w.write_all(line.as_bytes()).await.unwrap();
        w.write_all(b"\n").await.unwrap();
    }

    async fn read_json(r: &mut BufReader<tokio::io::DuplexStream>) -> Value {
        let mut s = String::new();
        tokio::time::timeout(Duration::from_secs(20), r.read_line(&mut s))
            .await
            .unwrap()
            .unwrap();
        serde_json::from_str(&s).unwrap()
    }

    /// 第一条连接在收到 `die` 时断开；第二条连接正常回复。返回各连接收到的方法名
    #[tokio::test(flavor = "multi_thread")]
    async fn reconnects_and_restores_the_session() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<std::sync::Mutex<Vec<(usize, String)>>> = Default::default();
        let log = seen.clone();
        tokio::spawn(async move {
            let mut n = 0;
            while let Ok((stream, _)) = listener.accept().await {
                n += 1;
                let log = log.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let m: Value = serde_json::from_str(text.as_str()).unwrap();
                        let method = m["method"].as_str().unwrap().to_string();
                        log.lock().unwrap().push((n, method.clone()));
                        if method == "die" {
                            return;
                        }
                        let result =
                            json!({"sessionId":"s1","agentCapabilities":{"loadSession":true}});
                        let reply = json!({"jsonrpc":"2.0","id":m["id"],"result":result});
                        ws.send(Message::text(reply.to_string())).await.unwrap();
                    }
                });
            }
        });
        let (mut stdin_writer, stdin_reader) = tokio::io::duplex(4096);
        let (stdout_writer, stdout_reader) = tokio::io::duplex(4096);
        let url = format!("ws://127.0.0.1:{port}");
        let task =
            tokio::spawn(
                async move { bridge(&url, None, None, stdin_reader, stdout_writer).await },
            );
        let mut reader = BufReader::new(stdout_reader);
        send_line(
            &mut stdin_writer,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
        )
        .await;
        assert_eq!(read_json(&mut reader).await["id"], 1);
        send_line(
            &mut stdin_writer,
            r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/"}}"#,
        )
        .await;
        assert_eq!(read_json(&mut reader).await["id"], 2);
        // 连接被断开：未完成的请求得到错误，而不是一直等待
        send_line(
            &mut stdin_writer,
            r#"{"jsonrpc":"2.0","id":3,"method":"die"}"#,
        )
        .await;
        let lost = read_json(&mut reader).await;
        assert_eq!(lost["id"], 3);
        assert!(lost["error"].is_object());
        // 重连后继续可用
        send_line(
            &mut stdin_writer,
            r#"{"jsonrpc":"2.0","id":4,"method":"session/prompt"}"#,
        )
        .await;
        assert_eq!(read_json(&mut reader).await["id"], 4);
        drop(stdin_writer);
        assert!(task.await.unwrap().is_ok());
        let methods: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| *n == 2)
            .map(|(_, m)| m.clone())
            .collect();
        assert_eq!(methods, ["initialize", "session/load", "session/prompt"]);
    }
}
