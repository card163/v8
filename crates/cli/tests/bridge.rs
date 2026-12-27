//! 用一个假的桌面客户端授权服务，验证 v8ctl 的注册、经授权管理服务器、以及 `ask`（ACP 客户端）。

use futures_util::{SinkExt, StreamExt};
use ops_proto::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::server::{Request as Req, Response as Resp};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "test-token";

fn server_info() -> ServerInfo {
    ServerInfo {
        id: "root@10.0.0.1".into(),
        name: "web1".into(),
        address: "10.0.0.1".into(),
        username: "root".into(),
    }
}

fn grant(ai: bool) -> GrantInfo {
    GrantInfo {
        name: "V9CODE".into(),
        servers: vec![server_info()],
        ai,
        read_only: false,
    }
}

/// 假的授权服务收到的内容
#[derive(Default)]
struct Seen {
    ops: Vec<OpsOp>,
    tool_reply: Option<String>,
    permission_reply: Option<Value>,
    auth_failures: u32,
}

async fn handle(stream: TcpStream, seen: Arc<Mutex<Seen>>) {
    let (mut path, mut auth) = (String::new(), String::new());
    let ws = tokio_tungstenite::accept_hdr_async(stream, |r: &Req, resp: Resp| {
        path = r.uri().path().to_string();
        auth = r
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        if path != "/register" && auth != format!("Bearer {TOKEN}") {
            seen.lock().unwrap().auth_failures += 1;
            return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                .status(401)
                .body(Some("unauthorized".to_string()))
                .unwrap());
        }
        Ok(resp)
    })
    .await;
    let Ok(mut ws) = ws else { return };
    match path.as_str() {
        "/register" => {
            let Some(Ok(Message::Text(_))) = ws.next().await else {
                return;
            };
            for e in [
                RegisterEvent::Pending {
                    code: "123456".into(),
                },
                RegisterEvent::Granted {
                    token: TOKEN.into(),
                    grant: grant(true),
                },
            ] {
                ws.send(Message::text(serde_json::to_string(&e).unwrap()))
                    .await
                    .unwrap();
            }
        }
        "/ops" => {
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let call: OpsCall = serde_json::from_str(t.as_str()).unwrap();
                seen.lock().unwrap().ops.push(call.op.clone());
                let result = match call.op {
                    OpsOp::Info => Ok(OpsResult::Info(grant(true))),
                    OpsOp::Connect { .. } => Ok(OpsResult::Connected {
                        server: server_info(),
                        features: vec![FEATURE_EXEC.into()],
                        idle_timeout_secs: 1800,
                    }),
                    OpsOp::Call { request, .. } => match request {
                        Request::ExecRun { command, .. } => {
                            Ok(OpsResult::Response(Response::Exec(ExecResult {
                                exit_code: Some(0),
                                output: format!("ran: {command}\n"),
                                truncated: false,
                                timed_out: false,
                            })))
                        }
                        Request::ExecReadFile { .. } => {
                            Ok(OpsResult::Response(Response::Text("l1\nl2\nl3\n".into())))
                        }
                        _ => Err("这个授权是只读的".to_string()),
                    },
                    OpsOp::Revoke => Ok(OpsResult::Revoked),
                };
                let reply = OpsReply {
                    id: call.id,
                    result,
                };
                ws.send(Message::text(serde_json::to_string(&reply).unwrap()))
                    .await
                    .unwrap();
            }
        }
        "/acp" => acp(ws, seen).await,
        _ => {}
    }
}

/// 按脚本扮演 ACP 代理 + agent
async fn acp(mut ws: tokio_tungstenite::WebSocketStream<TcpStream>, seen: Arc<Mutex<Seen>>) {
    let next = async |ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>| -> Value {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => return serde_json::from_str(t.as_str()).unwrap(),
                Some(Ok(_)) => continue,
                other => panic!("closed: {other:?}"),
            }
        }
    };
    let send = async |ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>, v: Value| {
        ws.send(Message::text(v.to_string())).await.unwrap();
    };
    let init = next(&mut ws).await;
    assert_eq!(init["method"], "initialize");
    // 必须声明 v8.tools，agent 才会改用 V8 的服务器工具
    assert_eq!(
        init["params"]["clientCapabilities"]["_meta"]["v8.tools"],
        true
    );
    send(
        &mut ws,
        json!({"jsonrpc":"2.0","id":init["id"],"result":{"protocolVersion":1}}),
    )
    .await;
    let new = next(&mut ws).await;
    assert_eq!(new["method"], "session/new");
    send(
        &mut ws,
        json!({"jsonrpc":"2.0","id":new["id"],"result":{"sessionId":"s1"}}),
    )
    .await;
    let prompt = next(&mut ws).await;
    assert_eq!(prompt["method"], "session/prompt");
    assert_eq!(prompt["params"]["prompt"][0]["text"], "check disk usage");
    send(&mut ws, json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1",
        "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Checking…"}}}})).await;
    // agent 要在服务器上执行命令：回到 CLI，由 CLI 经授权执行
    send(&mut ws, json!({"jsonrpc":"2.0","id":"t1","method":"_v8/tool","params":{"name":"exec","args":{"command":"df -h","server":"web1"}}})).await;
    let tool = next(&mut ws).await;
    seen.lock().unwrap().tool_reply = tool["result"]["text"].as_str().map(str::to_string);
    send(&mut ws, json!({"jsonrpc":"2.0","id":"t2","method":"_v8/tool","params":{"name":"write_file","args":{"path":"/etc/x","content":"y"}}})).await;
    let denied = next(&mut ws).await;
    assert!(denied["error"]["message"]
        .as_str()
        .unwrap()
        .contains("只读"));
    send(&mut ws, json!({"jsonrpc":"2.0","id":"p1","method":"session/request_permission","params":{
        "toolCall":{"title":"run df"},"options":[{"optionId":"no","kind":"reject_once"},{"optionId":"ok","kind":"allow_once"}]}})).await;
    let perm = next(&mut ws).await;
    seen.lock().unwrap().permission_reply = Some(perm["result"].clone());
    send(
        &mut ws,
        json!({"jsonrpc":"2.0","id":prompt["id"],"result":{"stopReason":"end_turn"}}),
    )
    .await;
}

#[tokio::test]
async fn register_manage_and_ask() {
    let dir = std::env::temp_dir().join(format!("v8ctl-bridge-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    std::fs::write(
        dir.join(BRIDGE_FILE),
        serde_json::to_vec(&BridgeInfo { port, pid: 1 }).unwrap(),
    )
    .unwrap();
    std::env::set_var("V8_CLIENT_DIR", &dir);
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s = seen.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(handle(stream, s.clone()));
        }
    });

    // 注册：显示验证码，拿到令牌与授权内容
    let mut shown = None;
    let saved = v8ctl::bridge::register("V9CODE", Duration::from_secs(10), |c| {
        shown = Some(c.to_string())
    })
    .await
    .unwrap();
    assert_eq!(shown.as_deref(), Some("123456"));
    assert_eq!(saved.token, TOKEN);
    assert_eq!(saved.grant.servers, vec![server_info()]);

    // 令牌错误被拒绝，且给出可操作的提示
    let err = v8ctl::bridge::Ops::connect("wrong")
        .await
        .err()
        .expect("should fail");
    assert!(format!("{err:#}").contains("授权无效"), "{err:#}");
    assert_eq!(seen.lock().unwrap().auth_failures, 1);

    // 经授权使用 Session：服务器的拒绝保持为 ServerError
    let mut session = v8ctl::bridge::session(TOKEN, "").await.unwrap();
    assert!(session.supports(FEATURE_EXEC));
    let reply = session
        .call(Request::ExecRun {
            command: "uptime".into(),
            cwd: None,
            timeout_secs: 5,
        })
        .await
        .unwrap();
    assert!(matches!(reply, Response::Exec(r) if r.output == "ran: uptime\n"));
    let err = session.call(Request::SystemInfo).await.unwrap_err();
    assert!(err.downcast_ref::<v8ctl::ServerError>().is_some());

    // ask：agent 的服务器工具经授权执行，权限请求按 --yes 批准
    let code = v8ctl::ask::run(
        TOKEN,
        vec![server_info()],
        v8ctl::ask::Options {
            prompt: "check disk usage".into(),
            server: String::new(),
            agent: None,
            yes: true,
            json: false,
            verbose: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(code, 0);
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.tool_reply.as_deref(),
        Some("ran: df -h\n[exit code 0]")
    );
    assert_eq!(
        seen.permission_reply.as_ref().unwrap()["outcome"]["optionId"],
        "ok"
    );
    // 工具调用带着 agent 指定的服务器名
    assert!(seen.ops.iter().any(|o| matches!(o, OpsOp::Call { server, request: Request::ExecRun { command, .. } } if server == "web1" && command == "df -h")));
    let _ = std::fs::remove_dir_all(dir);
}
