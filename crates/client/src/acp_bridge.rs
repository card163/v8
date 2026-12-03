//! stdio ⇄ WebSocket 转换，让只会启动命令的 ACP 客户端也能使用远程 ACP 代理服务。
//!
//! ```text
//! ops-client --acp-bridge ws://IP:端口 [--agent 名称] [--token 令牌]
//! ```
//!
//! 令牌也可以放在环境变量 `V8_ACP_TOKEN` 里（避免出现在进程参数中），或直接写在地址的 `?token=` 里。
//! 标准输入的每一行 JSON-RPC 消息发给代理，代理发来的消息逐行写到标准输出；日志写到标准错误。

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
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

/// 在标准输入输出与代理之间转发消息，任一端关闭时返回
pub async fn bridge<R, W>(
    url: &str,
    token: Option<&str>,
    agent: Option<&str>,
    input: R,
    mut output: W,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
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
    let stream = tokio::net::TcpStream::connect(&target)
        .await
        .map_err(|e| format!("{target}: {e}"))?;
    let (socket, _) = tokio_tungstenite::client_async(request, stream)
        .await
        .map_err(|e| match e {
            tokio_tungstenite::tungstenite::Error::Http(response) => {
                match response.status().as_u16() {
                    401 => "the ACP proxy rejected the token".to_string(),
                    404 => "the ACP proxy has no such agent".to_string(),
                    code => format!("the ACP proxy answered HTTP {code}"),
                }
            }
            other => other.to_string(),
        })?;
    let (mut sink, mut incoming) = socket.split();
    let mut lines = BufReader::new(input).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    sink.send(Message::text(line)).await.map_err(|e| e.to_string())?;
                }
                // 标准输入关闭：客户端不再使用，正常结束
                _ => {
                    let _ = sink.close().await;
                    return Ok(());
                }
            },
            frame = incoming.next() => match frame {
                Some(Ok(Message::Text(text))) => {
                    output.write_all(text.as_str().as_bytes()).await.map_err(|e| e.to_string())?;
                    output.write_all(b"\n").await.map_err(|e| e.to_string())?;
                    output.flush().await.map_err(|e| e.to_string())?;
                }
                Some(Ok(Message::Close(_))) | None => return Err("the ACP proxy closed the connection".into()),
                Some(Err(e)) => return Err(e.to_string()),
                Some(Ok(_)) => {}
            },
        }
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
}
