//! 本机 MCP 服务（Streamable HTTP，仅监听 127.0.0.1，带随机令牌）。
//!
//! 现在的 agent（如 Claude Code 的适配器）自带的 Bash、读写文件工具都在本机运行，不会走 ACP 的
//! `terminal/*`、`fs/*`。所以 V8 把“在当前服务器上执行命令、读写文件”做成 MCP 工具交给 agent，
//! 并关闭它的本机工具，保证它操作的是服务器而不是这台电脑。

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

pub(crate) fn token() -> String {
    use sha2::{Digest, Sha256};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seed = format!("{nanos}-{}-{:p}", std::process::id(), &nanos);
    Sha256::digest(seed.as_bytes())
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub async fn start(calls: mpsc::UnboundedSender<ToolCall>) -> std::io::Result<Bridge> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let token = token();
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
            "name": "list_servers",
            "description": "List every server the administrator has added to V8, with its role, environment, description and the relationships between servers (topology). Call it first when a task may involve more than one server, or when you are unsure which server holds a service. The other tools act on one server at a time, selected with their `server` argument.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "update_topology",
            "description": "Save what you learned about the servers into V8's topology knowledge base, so it is remembered for later conversations. Everything is optional except that `server` is needed for the per-server fields. `facts` REPLACES the stored facts of that server, so include still-valid existing facts. Never store passwords, keys or tokens. Only record things you verified.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server name or address, as in list_servers"},
                    "role": {"type": "string", "enum": ["gateway", "web", "app", "db", "cache", "storage", "bastion", "monitor", "other"]},
                    "environment": {"type": "string", "enum": ["prod", "staging", "test", "dev"]},
                    "description": {"type": "string", "description": "One line: what this server is for"},
                    "facts": {"type": "string", "description": "Concise Markdown bullet list: OS, key services and ports, containers, paths, upstreams, caveats"},
                    "links": {
                        "type": "array",
                        "description": "Relationships to add (duplicates are ignored)",
                        "items": {
                            "type": "object",
                            "properties": {
                                "from": {"type": "string"},
                                "to": {"type": "string"},
                                "kind": {"type": "string", "enum": ["proxy", "depends", "replicate", "backup", "monitor", "access", "other"]},
                                "note": {"type": "string", "description": "Port, protocol, purpose"}
                            },
                            "required": ["from", "to", "kind"]
                        }
                    }
                }
            }
        },
        {
            "name": "exec",
            "description": "Run a shell command on a remote Linux server (as root; the current server unless `server` is given) and return its combined output and exit code. This is the way to run anything on the server; commands never run on the local computer. Keep commands non-interactive.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Name or address of the server to act on, as listed by list_servers. Omit to use the server this conversation is connected to."},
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
                    "server": {"type": "string", "description": "Name or address of the server to act on, as listed by list_servers. Omit to use the server this conversation is connected to."},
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
                    "server": {"type": "string", "description": "Name or address of the server to act on, as listed by list_servers. Omit to use the server this conversation is connected to."},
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn post(port: u16, token: &str, body: Value) -> (String, Option<Value>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let text = body.to_string();
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
            text.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status).await.unwrap();
        let mut length = 0;
        loop {
            let mut h = String::new();
            reader.read_line(&mut h).await.unwrap();
            if h.trim().is_empty() {
                break;
            }
            if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                length = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await.unwrap();
        (
            status.trim().to_string(),
            serde_json::from_slice(&body).ok(),
        )
    }

    #[tokio::test]
    async fn serves_tools_and_requires_the_token() {
        let (tx, mut rx) = mpsc::unbounded_channel::<ToolCall>();
        let bridge = start(tx).await.unwrap();
        tokio::spawn(async move {
            while let Some(call) = rx.recv().await {
                let _ = call.reply.send(if call.name == "exec" {
                    Ok(format!("ran {}", call.args["command"].as_str().unwrap()))
                } else {
                    Err("nope".into())
                });
            }
        });
        let port = bridge.port;
        let t = bridge.token.clone();

        let (status, _) = post(
            port,
            "wrong",
            json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
        )
        .await;
        assert!(status.contains("401"));

        let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}});
        let (_, reply) = post(port, &t, init).await;
        assert_eq!(reply.unwrap()["result"]["serverInfo"]["name"], "v8");

        let (status, reply) = post(
            port,
            &t,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        assert!(status.contains("202") && reply.is_none());

        let (_, reply) = post(
            port,
            &t,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .await;
        let names: Vec<String> = reply.unwrap()["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "list_servers",
                "update_topology",
                "exec",
                "read_file",
                "write_file"
            ]
        );

        let call = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"exec","arguments":{"command":"uname"}}});
        let (_, reply) = post(port, &t, call).await;
        let result = reply.unwrap()["result"].clone();
        assert_eq!(result["content"][0]["text"], "ran uname");
        assert_eq!(result["isError"], false);
        let call = json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"bogus","arguments":{}}});
        let (_, reply) = post(port, &t, call).await;
        assert_eq!(reply.unwrap()["result"]["isError"], true);
        assert_eq!(bridge.server()["type"], "http");
    }
}
