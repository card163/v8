//! `v8ctl ask`：调用 V8 桌面客户端里配置的 AI 助手（ACP agent）。
//!
//! 本程序是 ACP 客户端，连接桌面客户端的 `/acp`（凭授权令牌）。agent 在 V8 所在的电脑上运行；
//! 初始化时声明 `v8.tools`，agent 就改用 V8 的服务器工具（exec / read_file / write_file /
//! list_servers），这些调用以 `_v8/tool` 请求回到这里，经授权连接在**被授权的服务器**上执行，
//! 受授权范围（服务器、只读）约束，也会写入桌面客户端的审计日志。

use crate::bridge::{self, Ops, Socket};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use ops_proto::{OpsOp, OpsResult, Request, Response, ServerInfo};
use serde_json::{json, Value};
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

pub struct Options {
    pub prompt: String,
    /// 默认操作的服务器（工具调用没有指定 `server` 时使用）；空表示由授权范围决定
    pub server: String,
    pub agent: Option<String>,
    /// 自动批准 agent 的权限请求（否则在终端里询问，非终端则拒绝）
    pub yes: bool,
    pub json: bool,
    /// 同时显示 agent 的思考过程与工具调用
    pub verbose: bool,
}

fn line_slice(text: &str, offset: Option<u64>, limit: Option<u64>) -> String {
    if offset.is_none() && limit.is_none() {
        return text.to_string();
    }
    let skip = offset.map_or(0, |o| o.saturating_sub(1)) as usize;
    let take = limit.map_or(usize::MAX, |l| l as usize);
    text.lines()
        .skip(skip)
        .take(take)
        .collect::<Vec<_>>()
        .join("\n")
}

struct Tools {
    ops: Ops,
    /// 授权范围内的服务器
    servers: Vec<ServerInfo>,
    default_server: String,
    verbose: bool,
}

impl Tools {
    async fn run(&mut self, name: &str, args: &Value) -> Result<String, String> {
        let text = |k: &str| args[k].as_str().map(str::to_string);
        if name == "list_servers" {
            return Ok(self
                .servers
                .iter()
                .map(|s| format!("- {} ({}@{})", s.name, s.username, s.address))
                .collect::<Vec<_>>()
                .join("\n"));
        }
        let server = text("server")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.default_server.clone());
        let request = match name {
            "exec" => {
                let command = text("command")
                    .filter(|c| !c.trim().is_empty())
                    .ok_or("command is required")?;
                if self.verbose {
                    eprintln!("[exec @{server}] {command}");
                }
                Request::ExecRun {
                    command,
                    cwd: text("cwd").filter(|c| !c.is_empty()),
                    timeout_secs: args["timeout_seconds"]
                        .as_u64()
                        .map_or(120, |t| t.clamp(1, 600)) as u32,
                }
            }
            "read_file" => {
                let path = text("path").ok_or("path is required")?;
                if self.verbose {
                    eprintln!("[read_file @{server}] {path}");
                }
                Request::ExecReadFile { path }
            }
            "write_file" => {
                let (Some(path), Some(content)) = (text("path"), text("content")) else {
                    return Err("path and content are required".into());
                };
                if self.verbose {
                    eprintln!("[write_file @{server}] {path} ({} bytes)", content.len());
                }
                Request::ExecWriteFile { path, content }
            }
            "update_topology" => {
                return Err("update_topology is not available from the command line".into())
            }
            other => return Err(format!("unknown tool: {other}")),
        };
        let reply = self
            .ops
            .call(OpsOp::Call { server, request })
            .await
            .map_err(|e| format!("{e:#}"))??;
        let OpsResult::Response(response) = reply else {
            return Err("unexpected reply".into());
        };
        match (name, response) {
            ("exec", Response::Exec(r)) => {
                let mut lines = Vec::new();
                let output = r.output.trim_end();
                if !output.is_empty() {
                    lines.push(output.to_string());
                }
                if r.truncated {
                    lines.push("[output truncated: only the end is shown]".into());
                }
                lines.push(match (r.timed_out, r.exit_code) {
                    (true, _) => "[command timed out and was killed]".to_string(),
                    (_, Some(code)) => format!("[exit code {code}]"),
                    _ => "[terminated by a signal]".to_string(),
                });
                Ok(lines.join("\n"))
            }
            ("read_file", Response::Text(t)) => Ok(line_slice(
                &t,
                args["offset"].as_u64(),
                args["limit"].as_u64(),
            )),
            ("write_file", Response::Ok(m)) => Ok(m),
            _ => Err("unexpected reply from the server".into()),
        }
    }
}

fn rpc_ok(id: &Value, result: Value) -> Message {
    Message::text(json!({"jsonrpc":"2.0","id":id,"result":result}).to_string())
}

fn rpc_err(id: &Value, message: &str) -> Message {
    Message::text(
        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":message}}).to_string(),
    )
}

/// 选一个“允许”选项；`yes` 为假时在终端里询问
fn choose_permission(params: &Value, yes: bool) -> Option<String> {
    let options = params["options"].as_array()?;
    let pick = |kinds: &[&str]| {
        options
            .iter()
            .find(|o| kinds.contains(&o["kind"].as_str().unwrap_or_default()))
            .and_then(|o| o["optionId"].as_str())
            .map(str::to_string)
    };
    let allow = pick(&["allow_once"]).or_else(|| pick(&["allow_always"]));
    if yes {
        return allow;
    }
    if !std::io::stdin().is_terminal() {
        return None;
    }
    let title = params["toolCall"]["title"].as_str().unwrap_or("tool call");
    eprint!("\nagent 请求执行：{title}\n允许？[y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).ok()?;
    matches!(answer.trim(), "y" | "Y" | "yes")
        .then_some(allow)
        .flatten()
}

async fn acp_socket(token: &str, agent: Option<&str>) -> Result<Socket> {
    let port = bridge::discover().await?;
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    let mut url = format!("ws://127.0.0.1:{port}/acp");
    if let Some(a) = agent {
        // 简单的百分号编码，名称里可能有空格
        let enc: String = a
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect();
        url.push_str(&format!("?agent={enc}"));
    }
    let mut request = url.into_client_request()?;
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse()?);
    let (socket, _) = tokio_tungstenite::client_async(request, stream)
        .await
        .map_err(|e| match e {
            tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == 401 => anyhow!(
                "授权无效，或这个授权没有允许使用 AI 助手：请重新注册并在批准时勾选“允许使用 AI 助手”"
            ),
            tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == 404 => {
                anyhow!("V8 里没有可用的 AI 助手（或找不到指定名称）：请先在 V8 的 设置 → AI 助手 中添加")
            }
            other => anyhow!("连接 AI 助手失败: {other}"),
        })?;
    Ok(socket)
}

/// 运行一次对话，返回退出码
pub async fn run(token: &str, servers: Vec<ServerInfo>, opts: Options) -> Result<i32> {
    let mut socket = acp_socket(token, opts.agent.as_deref()).await?;
    let mut tools = Tools {
        ops: Ops::connect(token).await?,
        servers,
        default_server: opts.server.clone(),
        verbose: opts.verbose,
    };
    let interrupts = Arc::new(AtomicU32::new(0));
    {
        let n = interrupts.clone();
        tokio::spawn(async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                n.fetch_add(1, Ordering::SeqCst);
            }
        });
    }

    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".into());
    let mut session_id = String::new();
    // 依次发出的三个请求；回复到达后推进
    let mut stage = 0;
    let mut cancel_sent = false;
    let send = |id: u64, method: &str, params: Value| {
        Message::text(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string())
    };
    socket
        .send(send(
            1,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"_meta": {"v8.tools": true}},
                "clientInfo": {"name": "v8ctl", "version": env!("CARGO_PKG_VERSION")},
            }),
        ))
        .await?;
    let stop_reason;
    let mut wrote_text = false;
    loop {
        // 周期性检查 Ctrl-C：第一次请求取消，第二次直接退出
        let message = tokio::select! {
            m = socket.next() => m,
            _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {
                let n = interrupts.load(Ordering::SeqCst);
                if n >= 2 {
                    return Ok(130);
                }
                if n == 1 && !cancel_sent && !session_id.is_empty() {
                    cancel_sent = true;
                    let note = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session_id}});
                    socket.send(Message::text(note.to_string())).await?;
                }
                continue;
            }
        };
        let text = match message {
            Some(Ok(Message::Text(t))) => t.as_str().to_string(),
            Some(Ok(Message::Close(_))) | None => bail!("AI 助手连接已关闭"),
            Some(Ok(_)) => continue,
            Some(Err(e)) => bail!("与 AI 助手的连接出错: {e}"),
        };
        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(method) = msg["method"].as_str() {
            let id = &msg["id"];
            let params = &msg["params"];
            match method {
                "session/update" => {
                    if opts.json {
                        println!("{}", params["update"]);
                        continue;
                    }
                    let update = &params["update"];
                    match update["sessionUpdate"].as_str() {
                        Some("agent_message_chunk") => {
                            if let Some(t) = update["content"]["text"].as_str() {
                                print!("{t}");
                                let _ = std::io::stdout().flush();
                                wrote_text = true;
                            }
                        }
                        Some("agent_thought_chunk") if opts.verbose => {
                            if let Some(t) = update["content"]["text"].as_str() {
                                eprint!("{t}");
                            }
                        }
                        Some("tool_call") if opts.verbose => {
                            eprintln!("\n[tool] {}", update["title"].as_str().unwrap_or(""));
                        }
                        _ => {}
                    }
                }
                "session/request_permission" => {
                    let reply = match choose_permission(params, opts.yes) {
                        Some(option) => {
                            json!({"outcome": {"outcome": "selected", "optionId": option}})
                        }
                        None => json!({"outcome": {"outcome": "cancelled"}}),
                    };
                    socket.send(rpc_ok(id, reply)).await?;
                }
                "_v8/tool" => {
                    let name = params["name"].as_str().unwrap_or_default();
                    let reply = match tools.run(name, &params["args"]).await {
                        Ok(text) => rpc_ok(id, json!({"text": text})),
                        Err(e) => rpc_err(id, &e),
                    };
                    socket.send(reply).await?;
                }
                _ if !id.is_null() => {
                    socket
                        .send(rpc_err(id, &format!("method not supported: {method}")))
                        .await?;
                }
                _ => {}
            }
            continue;
        }
        // 回复
        if let Some(error) = msg.get("error") {
            bail!(
                "AI 助手返回错误: {}",
                error["message"].as_str().unwrap_or("unknown")
            );
        }
        let result = &msg["result"];
        match (stage, msg["id"].as_u64()) {
            (0, Some(1)) => {
                stage = 1;
                socket
                    .send(send(
                        2,
                        "session/new",
                        json!({"cwd": cwd, "mcpServers": []}),
                    ))
                    .await?;
            }
            (1, Some(2)) => {
                session_id = result["sessionId"]
                    .as_str()
                    .context("agent 没有返回 sessionId")?
                    .to_string();
                stage = 2;
                socket
                    .send(send(
                        3,
                        "session/prompt",
                        json!({
                            "sessionId": session_id,
                            "prompt": [{"type": "text", "text": opts.prompt}],
                        }),
                    ))
                    .await?;
            }
            (2, Some(3)) => {
                stop_reason = result["stopReason"]
                    .as_str()
                    .unwrap_or("end_turn")
                    .to_string();
                break;
            }
            _ => {}
        }
    }
    let _ = socket.close(None).await;
    if wrote_text && !opts.json {
        println!();
    }
    Ok(match stop_reason.as_str() {
        "end_turn" => 0,
        "cancelled" => 130,
        _ => 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_lines() {
        let t = "a\nb\nc\nd";
        assert_eq!(line_slice(t, None, None), t);
        assert_eq!(line_slice(t, Some(2), Some(2)), "b\nc");
        assert_eq!(line_slice(t, Some(3), None), "c\nd");
    }

    #[test]
    fn permission_prefers_allow_once() {
        let params = json!({"options":[
            {"optionId":"r","kind":"reject_once"},
            {"optionId":"a","kind":"allow_always"},
            {"optionId":"o","kind":"allow_once"}]});
        assert_eq!(choose_permission(&params, true).as_deref(), Some("o"));
        let none = json!({"options":[{"optionId":"r","kind":"reject_once"}]});
        assert_eq!(choose_permission(&none, true), None);
    }
}
