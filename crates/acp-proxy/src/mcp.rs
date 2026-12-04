//! 每个连接一个的本机 MCP 服务（Streamable HTTP，仅监听 127.0.0.1，带随机令牌）。
//!
//! 对方在 `initialize` 里要求提供 V8 的服务器工具时，代理把这个服务交给 agent，并关掉 agent 自带的本机工具。
//! agent 调用工具 → 这里 → ACP 的 `_v8/tool` 请求 → 对方客户端在它的服务器上执行。
//! 工具名与参数必须与 V8 客户端保持一致。

use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

/// MCP 中的服务名；工具在 agent 里显示为 `mcp__v8__exec` 等
pub const SERVER_NAME: &str = "v8";

/// agent 调用了一个工具，结果经 `reply` 返回
pub struct ToolCall {
    pub name: String,
    pub args: Value,
    pub reply: oneshot::Sender<Result<String, String>>,
}

pub struct Bridge {
    pub port: u16,
    pub token: String,
    task: tokio::task::AbortHandle,
}

impl Bridge {
    /// 传给 `session/new` 的 `mcpServers` 条目
    pub fn server(&self) -> Value {
        json!({
            "type": "http",
            "name": SERVER_NAME,
            "url": format!("http://127.0.0.1:{}/mcp", self.port),
            "headers": [{"name": "Authorization", "value": format!("Bearer {}", self.token)}],
        })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn start(calls: mpsc::UnboundedSender<ToolCall>) -> std::io::Result<Bridge> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let token = crate::util::random_token();
    let secret = Arc::new(token.clone());
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let (calls, secret) = (calls.clone(), secret.clone());
            tokio::spawn(async move {
                let _ = serve(stream, &secret, calls).await;
            });
        }
    });
    Ok(Bridge {
        port,
        token,
        task: task.abort_handle(),
    })
}

fn tools() -> Value {
    json!([
        {
            "name": "exec",
            "description": "Run a shell command on the remote Linux server (as root) and return its combined output and exit code. This is the way to run anything on the server; commands never run on the local computer. Keep commands non-interactive.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command line (sh -c)"},
                    "cwd": {"type": "string", "description": "Absolute working directory on the server (optional)"},
                    "timeout_seconds": {"type": "integer", "description": "Seconds before the command is killed (default 120, max 600)"}
                },
                "required": ["command"]
            }
        },
        {
            "name": "read_file",
            "description": "Read a UTF-8 text file on the remote server (max 2 MB). Use absolute paths.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {"type": "integer", "description": "First line to return, starting at 1 (optional)"},
                    "limit": {"type": "integer", "description": "Maximum number of lines (optional)"}
                },
                "required": ["path"]
            }
        },
        {
            "name": "write_file",
            "description": "Create or overwrite a UTF-8 text file on the remote server (max 2 MB). Existing permissions are kept. Use absolute paths.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"]
            }
        }
    ])
}

struct Request {
    method: String,
    path: String,
    authorized: bool,
    body: Vec<u8>,
}

async fn read_request(
    reader: &mut BufReader<TcpStream>,
    secret: &str,
) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or_default().to_string(),
        parts.next().unwrap_or_default().to_string(),
    );
    let (mut length, mut authorized) = (0usize, false);
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).await? == 0 {
            return Ok(None);
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let value = value.trim();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.parse().unwrap_or(0),
                "authorization" => authorized = value == format!("Bearer {secret}"),
                _ => {}
            }
        }
    }
    if length > 8 * 1024 * 1024 {
        return Ok(None);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    Ok(Some(Request {
        method,
        path,
        authorized,
        body,
    }))
}

async fn respond(
    stream: &mut BufReader<TcpStream>,
    status: &str,
    body: Option<&Value>,
) -> std::io::Result<()> {
    let text = body.map(Value::to_string).unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
        text.len()
    );
    stream.get_mut().write_all(head.as_bytes()).await?;
    stream.get_mut().write_all(text.as_bytes()).await?;
    stream.get_mut().flush().await
}

async fn serve(
    stream: TcpStream,
    secret: &str,
    calls: mpsc::UnboundedSender<ToolCall>,
) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    while let Some(request) = read_request(&mut stream, secret).await? {
        if !request.authorized {
            respond(&mut stream, "401 Unauthorized", None).await?;
            continue;
        }
        if request.method != "POST" || request.path != "/mcp" {
            respond(&mut stream, "405 Method Not Allowed", None).await?;
            continue;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&request.body) else {
            respond(&mut stream, "400 Bad Request", None).await?;
            continue;
        };
        match handle(&message, &calls).await {
            Some(reply) => respond(&mut stream, "200 OK", Some(&reply)).await?,
            // 通知没有回复
            None => respond(&mut stream, "202 Accepted", None).await?,
        }
    }
    Ok(())
}

async fn handle(message: &Value, calls: &mpsc::UnboundedSender<ToolCall>) -> Option<Value> {
    let id = message.get("id")?.clone();
    let result = match message["method"].as_str().unwrap_or_default() {
        "initialize" => {
            let version = message["params"]["protocolVersion"]
                .as_str()
                .unwrap_or("2025-06-18");
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")},
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let name = message["params"]["name"].as_str().unwrap_or_default();
            let args = message["params"]["arguments"].clone();
            let (reply, rx) = oneshot::channel();
            let sent = calls.send(ToolCall {
                name: name.to_string(),
                args,
                reply,
            });
            let outcome = match (sent, rx.await) {
                (Ok(()), Ok(outcome)) => outcome,
                _ => Err("the V8 session has ended".to_string()),
            };
            match outcome {
                Ok(text) => json!({"content":[{"type":"text","text":text}],"isError":false}),
                Err(e) => json!({"content":[{"type":"text","text":e}],"isError":true}),
            }
        }
        other => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": format!("method not found: {other}")},
            }))
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}
