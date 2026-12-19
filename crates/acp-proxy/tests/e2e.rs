//! 端到端：扮演 V8 客户端，经 WebSocket 连接真正的 acp-proxy 进程，后面接一个假 agent。

use std::process::{Child, Command, Stdio};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const TOKEN: &str = "test-token-0123456789";
type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Proxy(Child);
impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn fake_agent() -> String {
    format!("{}/tests/fake_agent.py", env!("CARGO_MANIFEST_DIR"))
}

async fn start(port: u16, extra: &[&str]) -> Proxy {
    let fake = fake_agent();
    let child = Command::new(env!("CARGO_BIN_EXE_acp-proxy"))
        .args(["--listen", &format!("127.0.0.1:{port}")])
        .args(["--agent", &format!("Fake=python3 {fake}")])
        .args(["--agent", &format!("NoHttp=python3 {fake} nohttp")])
        .args(extra)
        // 令牌经环境变量传入，顺带验证它不会泄漏给 agent
        .env("ACP_TOKEN", TOKEN)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Proxy(child)
}

async fn connect(port: u16, query: &str) -> Result<Ws, tungstenite::Error> {
    tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/{query}"))
        .await
        .map(|(ws, _)| ws)
}

fn status_of(e: tungstenite::Error) -> u16 {
    match e {
        tungstenite::Error::Http(r) => r.status().as_u16(),
        other => panic!("not an http error: {other:?}"),
    }
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::text(v.to_string())).await.unwrap();
}

/// 下一条 JSON 文本消息（跳过 ping/pong）
async fn next(ws: &mut Ws) -> Value {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match ws.next().await.expect("closed").expect("ws error") {
                Message::Text(t) => return serde_json::from_str(t.as_str()).unwrap(),
                Message::Ping(_) | Message::Pong(_) => continue,
                m => panic!("unexpected {m:?}"),
            }
        }
    })
    .await
    .expect("timed out")
}

async fn initialize(ws: &mut Ws, v8_tools: bool) -> Value {
    let mut params = json!({"protocolVersion": 1, "clientCapabilities": {}});
    if v8_tools {
        params["clientCapabilities"]["_meta"] = json!({"v8.tools": true});
    }
    send(
        ws,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":params}),
    )
    .await;
    next(ws).await
}

#[tokio::test]
async fn handshake_auth_agent_selection_and_token_isolation() {
    let _p = start(18781, &[]).await;

    // 任意路径都可以；V8 连的是 `/`
    assert_eq!(status_of(connect(18781, "").await.err().unwrap()), 401);
    assert_eq!(
        status_of(connect(18781, "?token=nope").await.err().unwrap()),
        401
    );
    assert_eq!(
        status_of(
            connect(18781, &format!("?token={TOKEN}&agent=ghost"))
                .await
                .err()
                .unwrap()
        ),
        404
    );

    // 令牌在查询串里；agent 名称不区分大小写；未指定时用第一个
    let mut ws = connect(18781, &format!("?token={TOKEN}&agent=fAkE"))
        .await
        .unwrap();
    let reply = initialize(&mut ws, false).await;
    assert_eq!(
        reply["result"]["agentCapabilities"]["mcpCapabilities"]["http"],
        true
    );
    assert_eq!(
        reply["result"]["_leaked_token"],
        Value::Null,
        "token must not reach the agent"
    );
    assert!(connect(18781, &format!("?token={TOKEN}")).await.is_ok());

    // 百分号编码的令牌（`-` 写成 %2D）
    let encoded = TOKEN.replace('-', "%2D");
    assert!(connect(18781, &format!("?token={encoded}")).await.is_ok());

    // Authorization: Bearer
    let mut req = "ws://127.0.0.1:18781/".into_client_request().unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
    assert!(tokio_tungstenite::connect_async(req).await.is_ok());
}

#[tokio::test]
async fn default_agent_option() {
    let _p = start(18782, &["--default-agent", "NoHttp"]).await;
    let mut ws = connect(18782, &format!("?token={TOKEN}")).await.unwrap();
    let reply = initialize(&mut ws, false).await;
    assert_eq!(
        reply["result"]["agentCapabilities"]["mcpCapabilities"]["http"],
        false
    );
}

#[tokio::test]
async fn missing_working_directory_is_replaced() {
    let _p = start(18783, &["--cwd", "/tmp"]).await;
    let mut ws = connect(18783, &format!("?token={TOKEN}")).await.unwrap();
    initialize(&mut ws, false).await;

    send(
        &mut ws,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new",
        "params":{"cwd":"/definitely/not/here","mcpServers":[]}}),
    )
    .await;
    let reply = next(&mut ws).await;
    let cwd = reply["result"]["received"]["cwd"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(std::path::Path::new(&cwd).is_dir());
    assert_ne!(cwd, "/definitely/not/here");
    // 没要 V8 工具时不动 mcpServers
    assert_eq!(reply["result"]["received"]["mcpServers"], json!([]));

    // 存在的目录原样保留
    send(
        &mut ws,
        json!({"jsonrpc":"2.0","id":3,"method":"session/new",
        "params":{"cwd":"/","mcpServers":[]}}),
    )
    .await;
    assert_eq!(next(&mut ws).await["result"]["received"]["cwd"], "/");
}

#[tokio::test]
async fn v8_server_tools_round_trip() {
    let _p = start(18784, &[]).await;
    let mut ws = connect(18784, &format!("?token={TOKEN}&agent=Fake"))
        .await
        .unwrap();
    initialize(&mut ws, true).await;

    send(&mut ws, json!({"jsonrpc":"2.0","id":2,"method":"session/new",
        "params":{"cwd":"/","mcpServers":[{"type":"http","name":"mine","url":"http://x","headers":[]}]}})).await;

    // agent 调用 mcp__v8__exec → 代理向客户端发 `_v8/tool` 请求
    let request = next(&mut ws).await;
    assert_eq!(request["method"], "_v8/tool");
    assert_eq!(request["params"]["name"], "exec");
    assert_eq!(request["params"]["args"]["command"], "uname");
    let id = request["id"].clone();
    assert!(id.as_str().unwrap().starts_with("v8-req-"));
    send(
        &mut ws,
        json!({"jsonrpc":"2.0","id":id,"result":{"text":"Linux from the V8 server"}}),
    )
    .await;

    let reply = next(&mut ws).await;
    assert_eq!(reply["id"], 2);
    let received = &reply["result"]["received"];
    assert_eq!(
        reply["result"]["tool"]["content"][0]["text"],
        "Linux from the V8 server"
    );
    assert_eq!(reply["result"]["tool"]["isError"], false);
    // 原有的 mcpServers 保留，再追加 v8 的；本机工具被关闭
    let names: Vec<&str> = received["mcpServers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["mine", "v8"]);
    let denied = received["_meta"]["claudeCode"]["options"]["disallowedTools"]
        .as_array()
        .unwrap();
    assert!(denied.iter().any(|t| t == "Bash") && denied.iter().any(|t| t == "Write"));
}

#[tokio::test]
async fn v8_tools_need_http_mcp_support() {
    let _p = start(18785, &[]).await;
    let mut ws = connect(18785, &format!("?token={TOKEN}&agent=NoHttp"))
        .await
        .unwrap();
    initialize(&mut ws, true).await;
    send(
        &mut ws,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/"}}),
    )
    .await;
    let reply = next(&mut ws).await;
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["error"]["code"], -32603);
}

#[tokio::test]
async fn closes_when_agent_exits() {
    let child = Command::new(env!("CARGO_BIN_EXE_acp-proxy"))
        .args(["--listen", "127.0.0.1:18786", "--agent", "Quit=true"])
        .env("ACP_TOKEN", TOKEN)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _p = Proxy(child);
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", 18786)).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut ws = connect(18786, &format!("?token={TOKEN}")).await.unwrap();
    let end = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                other => return other,
            }
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        end,
        None | Some(Ok(Message::Close(_))) | Some(Err(_))
    ));
}

#[tokio::test]
async fn idle_connections_do_not_use_up_session_slots() {
    let _p = start(18787, &["--max-conn", "2", "--handshake-timeout", "1"]).await;
    // 扫描器式的空连接：连上不说话
    let mut idle = Vec::new();
    for _ in 0..6 {
        idle.push(TcpStream::connect(("127.0.0.1", 18787)).await.unwrap());
    }
    // 真实客户端照常能连、能用
    let mut ws = connect(18787, &format!("?token={TOKEN}")).await.unwrap();
    let reply = initialize(&mut ws, false).await;
    assert_eq!(reply["id"], 1);
}

#[tokio::test]
async fn silent_connections_are_dropped_after_the_handshake_timeout() {
    use tokio::io::AsyncReadExt;
    let _p = start(18788, &["--handshake-timeout", "1"]).await;
    let mut silent = TcpStream::connect(("127.0.0.1", 18788)).await.unwrap();
    let mut buf = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(5), silent.read(&mut buf))
        .await
        .expect("connection should have been closed by the server")
        .unwrap_or(0);
    assert_eq!(n, 0, "server must close the idle connection");
}

#[tokio::test]
async fn full_server_answers_503_and_bad_tokens_do_not_take_slots() {
    let _p = start(18789, &["--max-conn", "1"]).await;
    // 带错令牌的连接不占名额
    for _ in 0..3 {
        assert_eq!(
            status_of(connect(18789, "?token=nope").await.err().unwrap()),
            401
        );
    }
    let mut first = connect(18789, &format!("?token={TOKEN}")).await.unwrap();
    initialize(&mut first, false).await;
    // 名额满：明确的 503，而不是卡住或静默断开
    assert_eq!(
        status_of(
            connect(18789, &format!("?token={TOKEN}"))
                .await
                .err()
                .unwrap()
        ),
        503
    );
    // 第一个会话结束后名额释放
    drop(first);
    for _ in 0..50 {
        if connect(18789, &format!("?token={TOKEN}")).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("slot was not released after the first session ended");
}
