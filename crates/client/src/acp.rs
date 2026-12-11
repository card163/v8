//! Agent Client Protocol（ACP）客户端：启动 agent 子进程，经标准输入输出交换按行分隔的 JSON-RPC。
//!
//! agent 在本机运行，但它的 `terminal/*` 与 `fs/*` 请求都转成对当前服务器的操作：
//! 本模块只产生 [`Event::Remote`]，由界面层确认、经 opsd 连接执行后用 [`Command::Remote`] 回复。

use crate::agents::AgentConfig;
use crate::mcp;
use ops_client::i18n::tr;
use ops_proto::{ExecResult, Request, Response};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as Process;
use tokio::sync::mpsc;

const EXEC_TIMEOUT_SECS: u32 = 300;
/// Claude Code 自带的、会在本机执行的工具；有 V8 的服务器工具时全部关闭
pub(crate) const LOCAL_TOOLS: [&str; 12] = [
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
const STDERR_LINES: usize = 12;

/// 界面发给 agent 任务的指令
#[derive(Debug)]
pub enum Command {
    Prompt {
        text: String,
        parts: Vec<Part>,
    },
    /// 切换权限模式（`modes` 里的 id）
    SetMode(String),
    /// 修改会话选项，如模型、思考强度
    SetConfig {
        id: String,
        value: String,
    },
    Cancel,
    /// 对 agent 权限请求的回答；`None` 表示取消
    Decide {
        ticket: u64,
        option: Option<String>,
    },
    /// 服务器操作的结果
    Remote {
        ticket: u64,
        result: Result<Response, String>,
    },
    /// 运行 agent 提供的登录方式（`AuthMethod::id`）
    Login(String),
}

/// 随消息发送的图片
#[derive(Debug, Clone)]
pub struct Image {
    pub mime: String,
    /// Base64
    pub data: String,
}

/// 随消息发送的附件
#[derive(Debug, Clone)]
pub enum Part {
    Image(Image),
    /// 文本文件：作为内嵌资源交给 agent
    File {
        name: String,
        text: String,
    },
}

fn percent_encode(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'.' | b'-' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// 附件在 `session/prompt` 里的内容块
fn part_block(part: &Part) -> Value {
    match part {
        Part::Image(image) => json!({"type":"image","mimeType":image.mime,"data":image.data}),
        Part::File { name, text } => json!({
            "type": "resource",
            "resource": {
                "uri": format!("file:///attachments/{}", percent_encode(name)),
                "mimeType": "text/plain",
                "text": text,
            },
        }),
    }
}

/// 下拉选项中的一项
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// 会话选项（模型、思考强度等）：从若干项里选一个
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    /// `model`、`thought_level` 等，没有时为空
    pub category: String,
    pub current: String,
    pub options: Vec<Choice>,
}

/// agent 提供的斜杠命令
#[derive(Debug, Clone, PartialEq)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
}

/// agent 声明的终端登录方式：用 agent 自己的命令加上 `args` 运行
#[derive(Debug, Clone)]
pub struct AuthMethod {
    pub id: String,
    pub name: String,
    pub description: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PermOption {
    pub id: String,
    pub name: String,
    /// `allow_once`、`allow_always`、`reject_once`、`reject_always`
    pub kind: String,
}

#[derive(Debug)]
pub enum Event {
    Ready,
    Text(String),
    Thought(String),
    /// 工具调用；更新时只有变化的字段非空
    Tool {
        id: String,
        title: String,
        kind: String,
        status: String,
    },
    Plan(Vec<(String, String)>),
    /// 会话建立后的权限模式与选项
    Options {
        modes: Vec<Choice>,
        mode: String,
        config: Vec<ConfigOption>,
    },
    Mode(String),
    Config(Vec<ConfigOption>),
    Commands(Vec<SlashCommand>),
    /// agent 根据对话内容为会话起的标题
    Title(String),
    /// agent 预测的下一条提示词；`None` 表示撤回
    Suggestion(Option<String>),
    /// 上下文窗口占用
    Usage {
        used: u64,
        size: u64,
    },
    Permission {
        ticket: u64,
        title: String,
        options: Vec<PermOption>,
    },
    /// 需要在服务器上执行的操作
    Remote {
        ticket: u64,
        request: Request,
        summary: String,
        /// 修改服务器的操作需要用户确认
        approval: bool,
        /// 目标服务器（名称或地址）；空表示当前连接的服务器
        server: Option<String>,
    },
    /// agent 查询本机信息（如服务器拓扑），不涉及任何服务器；用 `Command::Remote` 回复文本
    Query {
        ticket: u64,
        name: String,
        args: Value,
    },
    /// agent 需要先登录
    AuthRequired(Vec<AuthMethod>),
    /// 登录命令的输出
    LoginOutput(String),
    LoginDone(Result<(), String>),
    /// 一轮对话结束，附原因
    Done(String),
    Error(String),
    /// agent 进程已退出
    Exited(String),
}

pub struct Handle {
    tx: mpsc::UnboundedSender<Command>,
    task: tokio::task::AbortHandle,
}

impl Handle {
    pub fn send(&self, command: Command) {
        let _ = self.tx.send(command);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // 任务结束时子进程随之终止（kill_on_drop）
        self.task.abort();
    }
}

/// 启动 agent。`context` 会放在第一条消息的前面，说明它操作的是哪台服务器。
pub fn spawn(
    rt: &tokio::runtime::Handle,
    config: AgentConfig,
    cwd: PathBuf,
    context: String,
    on_event: impl Fn(Event) + Send + Sync + 'static,
) -> Handle {
    let (tx, rx) = mpsc::unbounded_channel();
    let on_event = Arc::new(on_event);
    let report = on_event.clone();
    let task = rt.spawn(async move {
        if let Err(e) = run(config, cwd, context, rx, on_event).await {
            report(Event::Error(format!("{e:#}")));
        }
    });
    Handle {
        tx,
        task: task.abort_handle(),
    }
}

pub fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./=:@%+,".contains(c));
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// `terminal/create` 的参数转成 shell 命令行。没有参数时 `command` 本身就是一条命令行。
pub fn terminal_command(params: &Value) -> String {
    let command = params["command"].as_str().unwrap_or_default();
    let args: Vec<&str> = params["args"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut line = String::new();
    for e in params["env"].as_array().into_iter().flatten() {
        let name = e["name"].as_str().unwrap_or_default();
        let valid = !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if valid {
            let value = e["value"].as_str().unwrap_or_default();
            line.push_str(&format!("{name}={} ", shell_quote(value)));
        }
    }
    if args.is_empty() {
        line.push_str(command);
    } else {
        line.push_str(&shell_quote(command));
        for a in args {
            line.push(' ');
            line.push_str(&shell_quote(a));
        }
    }
    line
}

/// `fs/read_text_file` 的 `line`（从 1 开始）与 `limit`
pub fn slice_lines(content: &str, line: Option<u64>, limit: Option<u64>) -> String {
    if line.is_none() && limit.is_none() {
        return content.to_string();
    }
    let start = line.unwrap_or(1).saturating_sub(1) as usize;
    let lines = content.split_inclusive('\n').skip(start);
    match limit {
        Some(n) => lines.take(n as usize).collect(),
        None => lines.collect(),
    }
}

/// 把一条 `session/update` 通知转成界面事件
pub fn parse_update(params: &Value) -> Option<Event> {
    let update = &params["update"];
    let text = |v: &Value| v["content"]["text"].as_str().map(str::to_string);
    let field = |k: &str| update[k].as_str().unwrap_or_default().to_string();
    match update["sessionUpdate"].as_str()? {
        "agent_message_chunk" => text(update).map(Event::Text),
        "agent_thought_chunk" => text(update).map(Event::Thought),
        "tool_call" | "tool_call_update" => Some(Event::Tool {
            id: field("toolCallId"),
            title: field("title"),
            kind: field("kind"),
            status: field("status"),
        }),
        "session_info_update" => {
            let title = update["title"].as_str()?.trim();
            (!title.is_empty()).then(|| Event::Title(title.chars().take(80).collect()))
        }
        "current_mode_update" => Some(Event::Mode(field("currentModeId"))),
        "config_option_update" => Some(Event::Config(parse_config(&update["configOptions"]))),
        "available_commands_update" => Some(Event::Commands(
            update["availableCommands"]
                .as_array()?
                .iter()
                .filter_map(|c| {
                    Some(SlashCommand {
                        name: c["name"].as_str()?.to_string(),
                        description: c["description"].as_str().unwrap_or_default().to_string(),
                    })
                })
                .collect(),
        )),
        "prompt_suggestions_update" => {
            let text = update["suggestions"]
                .as_array()?
                .first()
                .map(|s| {
                    s["prompt"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|b| b["text"].as_str())
                        .collect::<String>()
                })
                .filter(|t| !t.trim().is_empty());
            Some(Event::Suggestion(text))
        }
        "usage_update" => Some(Event::Usage {
            used: update["used"].as_u64()?,
            size: update["size"].as_u64()?,
        }),
        "plan" => Some(Event::Plan(
            update["entries"]
                .as_array()?
                .iter()
                .map(|e| {
                    (
                        e["content"].as_str().unwrap_or_default().to_string(),
                        e["status"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect(),
        )),
        _ => None,
    }
}

fn parse_choices(value: &Value) -> Vec<Choice> {
    let mut list = Vec::new();
    for o in value.as_array().into_iter().flatten() {
        // 分组选项：{"group", "name", "options": [...]}
        if o.get("options").is_some() {
            list.extend(parse_choices(&o["options"]));
        } else if let Some(id) = o["value"].as_str().or_else(|| o["id"].as_str()) {
            list.push(Choice {
                id: id.to_string(),
                name: o["name"].as_str().unwrap_or(id).to_string(),
                description: o["description"].as_str().unwrap_or_default().to_string(),
            });
        }
    }
    list
}

/// `configOptions`：只取“从若干项里选一个”的选项
pub fn parse_config(value: &Value) -> Vec<ConfigOption> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| o["type"].as_str() == Some("select"))
        .filter_map(|o| {
            Some(ConfigOption {
                id: o["id"].as_str()?.to_string(),
                name: o["name"].as_str().unwrap_or_default().to_string(),
                category: o["category"].as_str().unwrap_or_default().to_string(),
                current: o["currentValue"].as_str().unwrap_or_default().to_string(),
                options: parse_choices(&o["options"]),
            })
        })
        .collect()
}

enum Pending {
    Initialize,
    NewSession,
    Prompt,
    SetMode,
    SetConfig,
    /// 查询 agent 的模型提供商槽位（`providers/list`）
    ListProviders,
    /// 应用自定义模型提供商（`providers/set`），完成后才创建会话
    SetProvider,
}

/// MCP 工具调用等待的服务器操作
pub(crate) enum Tool {
    /// 直接返回文本（本机查询）
    Text,
    Exec,
    Read {
        line: Option<u64>,
        limit: Option<u64>,
    },
    Write,
}

enum Remote {
    Tool {
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
        kind: Tool,
    },
    /// 远程 agent 经 ACP 的 `_v8/tool` 请求调用服务器工具
    ToolRpc {
        rpc: Value,
        kind: Tool,
    },
    Read {
        rpc: Value,
        line: Option<u64>,
        limit: Option<u64>,
    },
    Write {
        rpc: Value,
    },
    Terminal {
        id: String,
    },
}

#[derive(Default)]
pub(crate) struct Terminal {
    pub(crate) result: Option<Result<ExecResult, String>>,
    /// 正在等待结束的 `terminal/wait_for_exit` 请求
    pub(crate) waiters: Vec<Value>,
}

struct Conn<W> {
    stdin: W,
    on_event: Arc<dyn Fn(Event) + Send + Sync>,
    next_id: u64,
    next_ticket: u64,
    next_terminal: u64,
    pending: HashMap<u64, Pending>,
    session: Option<String>,
    /// 第一条消息前的服务器说明
    context: Option<String>,
    local_cwd: String,
    auth_methods: Vec<AuthMethod>,
    /// 提供给 agent 的 MCP 服务（agent 支持 HTTP MCP 时才使用）
    mcp_server: Option<Value>,
    mcp_http: bool,
    /// 用户配置的自定义模型提供商
    provider: Option<crate::agents::ProviderConfig>,
    /// agent 不在本机运行：不提供 MCP 服务器工具，也不使用 agent 给出的终端工作目录
    no_mcp: bool,
    /// 登录用的命令：程序、agent 自己的参数、环境变量、工作目录
    launch: (PathBuf, Vec<String>, Vec<(String, String)>, PathBuf),
    login: Option<tokio::task::JoinHandle<()>>,
    perms: HashMap<u64, Value>,
    remotes: HashMap<u64, Remote>,
    terminals: HashMap<String, Terminal>,
}

impl<W> Drop for Conn<W> {
    fn drop(&mut self) {
        if let Some(task) = &self.login {
            task.abort();
        }
    }
}

impl<W: AsyncWriteExt + Unpin> Conn<W> {
    async fn write(&mut self, value: Value) -> anyhow::Result<()> {
        let mut line = value.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value, kind: Pending) -> anyhow::Result<()> {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, kind);
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await
    }

    async fn notify(&mut self, method: &str, params: Value) -> anyhow::Result<()> {
        self.write(json!({"jsonrpc":"2.0","method":method,"params":params}))
            .await
    }

    async fn respond(&mut self, id: Value, result: Value) -> anyhow::Result<()> {
        self.write(json!({"jsonrpc":"2.0","id":id,"result":result}))
            .await
    }

    async fn fail(&mut self, id: Value, code: i64, message: &str) -> anyhow::Result<()> {
        let error = json!({"code":code,"message":message});
        self.write(json!({"jsonrpc":"2.0","id":id,"error":error}))
            .await
    }

    fn emit(&self, event: Event) {
        (self.on_event)(event);
    }

    fn ticket(&mut self) -> u64 {
        self.next_ticket += 1;
        self.next_ticket
    }

    async fn handle_line(&mut self, line: &str) -> anyhow::Result<()> {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            // 非 JSON 的输出（例如程序的启动提示）忽略
            return Ok(());
        };
        match (message.get("id"), message["method"].as_str()) {
            (Some(id), Some(method)) => {
                let params = message["params"].clone();
                self.on_request(id.clone(), method, params).await
            }
            (None, Some(method)) => {
                if method == "session/update" {
                    if let Some(event) = parse_update(&message["params"]) {
                        self.emit(event);
                    }
                }
                Ok(())
            }
            (Some(id), None) => self.on_response(id, &message).await,
            _ => Ok(()),
        }
    }

    /// 创建会话；agent 支持 HTTP MCP 时挂上 V8 的服务器工具
    async fn new_session(&mut self) -> anyhow::Result<()> {
        let cwd = self.local_cwd.clone();
        let params = match (&self.mcp_server, self.mcp_http && !self.no_mcp) {
            // agent 自带的本机工具会操作这台电脑：改用 V8 的服务器工具
            (Some(server), true) => json!({
                "cwd": cwd,
                "mcpServers": [server],
                "_meta": {"claudeCode": {"options": {"disallowedTools": LOCAL_TOOLS}}},
            }),
            _ => json!({"cwd": cwd, "mcpServers": []}),
        };
        self.request("session/new", params, Pending::NewSession)
            .await
    }

    async fn on_response(&mut self, id: &Value, message: &Value) -> anyhow::Result<()> {
        let Some(kind) = id.as_u64().and_then(|n| self.pending.remove(&n)) else {
            return Ok(());
        };
        if let Some(error) = message.get("error") {
            let text = error["message"].as_str().unwrap_or("agent error");
            if is_auth_error(error) {
                self.emit(Event::AuthRequired(self.auth_methods.clone()));
                if matches!(kind, Pending::Prompt) {
                    self.emit(Event::Done("auth".into()));
                }
                return Ok(());
            }
            let detail = error["data"]["details"]
                .as_str()
                .or_else(|| error["data"].as_str())
                .map(|d| format!(": {d}"))
                .unwrap_or_default();
            self.emit(Event::Error(format!("{text}{detail}")));
            if matches!(kind, Pending::Prompt) {
                self.emit(Event::Done("error".into()));
            }
            return Ok(());
        }
        let result = &message["result"];
        match kind {
            Pending::Initialize => {
                self.auth_methods = parse_auth_methods(&result["authMethods"]);
                self.mcp_http = result["agentCapabilities"]["mcpCapabilities"]["http"]
                    .as_bool()
                    .unwrap_or(false);
                let has_providers = result["agentCapabilities"]["providers"].is_object();
                if self.provider.is_some() {
                    if !has_providers {
                        self.emit(Event::Error(tr("这个 agent 不支持自定义模型提供商").into()));
                        return Ok(());
                    }
                    self.request("providers/list", json!({}), Pending::ListProviders)
                        .await?;
                } else {
                    self.new_session().await?;
                }
            }
            Pending::ListProviders => {
                let Some(provider) = self.provider.clone() else {
                    return Ok(());
                };
                // 取 agent 的第一个提供商槽位，协议优先用常见的 anthropic / openai
                let slot = result["providers"].as_array().and_then(|list| list.first());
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
                    self.emit(Event::Error(tr("这个 agent 没有可配置的模型提供商").into()));
                    return Ok(());
                };
                let params = json!({
                    "providerId": id,
                    "apiType": api,
                    "baseUrl": provider.url.trim(),
                    "headers": provider.headers(),
                });
                self.request("providers/set", params, Pending::SetProvider)
                    .await?;
            }
            Pending::SetProvider => self.new_session().await?,
            Pending::NewSession => {
                self.session = result["sessionId"].as_str().map(str::to_string);
                if self.session.is_none() {
                    self.emit(Event::Error("agent did not return a session id".into()));
                } else {
                    // 模式的编号字段是 `id`，与选项的 `value` 都能解析
                    let modes = parse_choices(&result["modes"]["availableModes"]);
                    self.emit(Event::Options {
                        modes,
                        mode: result["modes"]["currentModeId"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                        config: parse_config(&result["configOptions"]),
                    });
                    self.emit(Event::Ready);
                }
            }
            Pending::Prompt => {
                let reason = result["stopReason"].as_str().unwrap_or("end_turn");
                self.emit(Event::Done(reason.to_string()));
            }
            Pending::SetMode => {}
            Pending::SetConfig => {
                if result.get("configOptions").is_some() {
                    self.emit(Event::Config(parse_config(&result["configOptions"])));
                }
            }
        }
        Ok(())
    }

    async fn on_request(&mut self, id: Value, method: &str, params: Value) -> anyhow::Result<()> {
        match method {
            "session/request_permission" => {
                let ticket = self.ticket();
                let title = params["toolCall"]["title"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let options = params["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|o| PermOption {
                        id: o["optionId"].as_str().unwrap_or_default().to_string(),
                        name: o["name"].as_str().unwrap_or_default().to_string(),
                        kind: o["kind"].as_str().unwrap_or_default().to_string(),
                    })
                    .collect();
                self.perms.insert(ticket, id);
                self.emit(Event::Permission {
                    ticket,
                    title,
                    options,
                });
            }
            "_v8/tool" => {
                let name = params["name"].as_str().unwrap_or_default().to_string();
                if is_local_tool(&name) {
                    let ticket = self.ticket();
                    self.remotes.insert(
                        ticket,
                        Remote::ToolRpc {
                            rpc: id,
                            kind: Tool::Text,
                        },
                    );
                    let args = params["args"].clone();
                    self.emit(Event::Query { ticket, name, args });
                    return Ok(());
                }
                let server = tool_server(&params["args"]);
                let (request, summary, approval, kind) = match tool_request(&name, &params["args"])
                {
                    Ok(parts) => parts,
                    Err(e) => return self.fail(id, -32602, &e).await,
                };
                let ticket = self.ticket();
                self.remotes
                    .insert(ticket, Remote::ToolRpc { rpc: id, kind });
                self.emit(Event::Remote {
                    ticket,
                    request,
                    summary,
                    approval,
                    server,
                });
            }
            "fs/read_text_file" => {
                let Some(path) = params["path"].as_str() else {
                    return self.fail(id, -32602, "path required").await;
                };
                let ticket = self.ticket();
                self.remotes.insert(
                    ticket,
                    Remote::Read {
                        rpc: id,
                        line: params["line"].as_u64(),
                        limit: params["limit"].as_u64(),
                    },
                );
                self.emit(Event::Remote {
                    ticket,
                    request: Request::ExecReadFile { path: path.into() },
                    summary: path.into(),
                    approval: false,
                    server: None,
                });
            }
            "fs/write_text_file" => {
                let (Some(path), Some(content)) =
                    (params["path"].as_str(), params["content"].as_str())
                else {
                    return self.fail(id, -32602, "path and content required").await;
                };
                let ticket = self.ticket();
                self.remotes.insert(ticket, Remote::Write { rpc: id });
                self.emit(Event::Remote {
                    ticket,
                    request: Request::ExecWriteFile {
                        path: path.into(),
                        content: content.into(),
                    },
                    summary: format!("{path} ({} bytes)", content.len()),
                    approval: true,
                    server: None,
                });
            }
            "terminal/create" => {
                let command = terminal_command(&params);
                if command.trim().is_empty() {
                    return self.fail(id, -32602, "command required").await;
                }
                // agent 的工作目录是本机路径，不属于服务器
                let cwd = params["cwd"]
                    .as_str()
                    .filter(|c| !self.no_mcp && !c.is_empty() && !c.starts_with(&self.local_cwd))
                    .map(str::to_string);
                self.next_terminal += 1;
                let terminal = format!("term-{}", self.next_terminal);
                let ticket = self.ticket();
                self.terminals.insert(terminal.clone(), Terminal::default());
                self.remotes.insert(
                    ticket,
                    Remote::Terminal {
                        id: terminal.clone(),
                    },
                );
                self.emit(Event::Remote {
                    ticket,
                    request: Request::ExecRun {
                        command: command.clone(),
                        cwd,
                        timeout_secs: EXEC_TIMEOUT_SECS,
                    },
                    summary: command,
                    approval: true,
                    server: None,
                });
                self.respond(id, json!({"terminalId": terminal})).await?;
            }
            "terminal/output" => {
                let terminal = params["terminalId"].as_str().unwrap_or_default();
                let result = match self.terminals.get(terminal) {
                    Some(t) => terminal_output(t),
                    None => return self.fail(id, -32602, "unknown terminal").await,
                };
                self.respond(id, result).await?;
            }
            "terminal/wait_for_exit" => {
                let terminal = params["terminalId"].as_str().unwrap_or_default();
                match self.terminals.get_mut(terminal) {
                    None => return self.fail(id, -32602, "unknown terminal").await,
                    Some(t) if t.result.is_some() => {
                        let status = exit_status(t);
                        self.respond(id, status).await?;
                    }
                    Some(t) => t.waiters.push(id),
                }
            }
            // 服务器上的命令无法中途终止：结果到达前 agent 看到的是仍在运行
            "terminal/kill" => self.respond(id, json!({})).await?,
            "terminal/release" => {
                let terminal = params["terminalId"].as_str().unwrap_or_default();
                self.terminals.remove(terminal);
                self.respond(id, json!({})).await?;
            }
            _ => self.fail(id, -32601, "method not found").await?,
        }
        Ok(())
    }

    async fn on_command(&mut self, command: Command) -> anyhow::Result<()> {
        match command {
            Command::SetMode(mode) => {
                if let Some(session) = self.session.clone() {
                    self.request(
                        "session/set_mode",
                        json!({"sessionId": session, "modeId": mode}),
                        Pending::SetMode,
                    )
                    .await?;
                }
            }
            Command::SetConfig { id, value } => {
                if let Some(session) = self.session.clone() {
                    self.request(
                        "session/set_config_option",
                        json!({"sessionId": session, "configId": id, "value": value}),
                        Pending::SetConfig,
                    )
                    .await?;
                }
            }
            Command::Prompt { text, parts } => {
                let Some(session) = self.session.clone() else {
                    self.emit(Event::Error("session is not ready".into()));
                    return Ok(());
                };
                let mut prompt = Vec::new();
                if let Some(context) = self.context.take() {
                    prompt.push(json!({"type":"text","text":context}));
                }
                prompt.push(json!({"type":"text","text":text}));
                prompt.extend(parts.iter().map(part_block));
                self.request(
                    "session/prompt",
                    json!({"sessionId": session, "prompt": prompt}),
                    Pending::Prompt,
                )
                .await?;
            }
            Command::Cancel => {
                // 未回答的权限请求视为取消
                let waiting: Vec<Value> = self.perms.drain().map(|(_, id)| id).collect();
                for id in waiting {
                    self.respond(id, json!({"outcome":{"outcome":"cancelled"}}))
                        .await?;
                }
                if let Some(session) = self.session.clone() {
                    self.notify("session/cancel", json!({"sessionId": session}))
                        .await?;
                }
            }
            Command::Decide { ticket, option } => {
                if let Some(id) = self.perms.remove(&ticket) {
                    let outcome = match option {
                        Some(option) => json!({"outcome":"selected","optionId":option}),
                        None => json!({"outcome":"cancelled"}),
                    };
                    self.respond(id, json!({"outcome": outcome})).await?;
                }
            }
            Command::Remote { ticket, result } => self.on_remote(ticket, result).await?,
            Command::Login(id) => self.start_login(&id),
        }
        Ok(())
    }

    /// agent 通过 MCP 调用了服务器工具
    fn on_tool(&mut self, call: mcp::ToolCall) {
        let mcp::ToolCall { name, args, reply } = call;
        if is_local_tool(&name) {
            let ticket = self.ticket();
            self.remotes.insert(
                ticket,
                Remote::Tool {
                    reply,
                    kind: Tool::Text,
                },
            );
            self.emit(Event::Query { ticket, name, args });
            return;
        }
        let server = tool_server(&args);
        let (request, summary, approval, kind) = match tool_request(&name, &args) {
            Ok(parts) => parts,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        let ticket = self.ticket();
        self.remotes.insert(ticket, Remote::Tool { reply, kind });
        self.emit(Event::Remote {
            ticket,
            request,
            summary,
            approval,
            server,
        });
    }

    /// 运行登录命令，输出逐行回报，结束后回报结果
    fn start_login(&mut self, id: &str) {
        if self.login.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        let Some(method) = self.auth_methods.iter().find(|m| m.id == id).cloned() else {
            self.emit(Event::LoginDone(Err("unknown login method".into())));
            return;
        };
        let (program, base, env, cwd) = self.launch.clone();
        let on_event = self.on_event.clone();
        self.login = Some(tokio::spawn(async move {
            let result = run_login(program, base, method.args, env, cwd, &on_event).await;
            on_event(Event::LoginDone(result.map_err(|e| format!("{e:#}"))));
        }));
    }

    async fn on_remote(
        &mut self,
        ticket: u64,
        result: Result<Response, String>,
    ) -> anyhow::Result<()> {
        let Some(remote) = self.remotes.remove(&ticket) else {
            return Ok(());
        };
        match remote {
            Remote::Tool { reply, kind } => {
                let outcome = tool_result(kind, result);
                let _ = reply.send(outcome);
                Ok(())
            }
            Remote::ToolRpc { rpc, kind } => match tool_result(kind, result) {
                Ok(text) => self.respond(rpc, json!({"text": text})).await,
                Err(e) => self.fail(rpc, -32603, &e).await,
            },
            Remote::Read { rpc, line, limit } => match result {
                Ok(Response::Text(text)) => {
                    let content = slice_lines(&text, line, limit);
                    self.respond(rpc, json!({"content": content})).await
                }
                Ok(_) => self.fail(rpc, -32603, "unexpected reply").await,
                Err(e) => self.fail(rpc, -32603, &e).await,
            },
            Remote::Write { rpc } => match result {
                Ok(_) => self.respond(rpc, Value::Null).await,
                Err(e) => self.fail(rpc, -32603, &e).await,
            },
            Remote::Terminal { id } => {
                let outcome = match result {
                    Ok(Response::Exec(r)) => Ok(r),
                    Ok(_) => Err("unexpected reply".to_string()),
                    Err(e) => Err(e),
                };
                let waiters = match self.terminals.get_mut(&id) {
                    Some(t) => {
                        t.result = Some(outcome);
                        std::mem::take(&mut t.waiters)
                    }
                    None => return Ok(()),
                };
                for rpc in waiters {
                    let status = self.terminals.get(&id).map_or(Value::Null, exit_status);
                    self.respond(rpc, status).await?;
                }
                Ok(())
            }
        }
    }
}

fn parse_auth_methods(value: &Value) -> Vec<AuthMethod> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["type"].as_str() == Some("terminal"))
        .filter_map(|m| {
            Some(AuthMethod {
                id: m["id"].as_str()?.to_string(),
                name: m["name"].as_str().unwrap_or_default().to_string(),
                description: m["description"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                args: m["args"]
                    .as_array()?
                    .iter()
                    .filter_map(|a| a.as_str().map(str::to_string))
                    .collect(),
            })
        })
        .collect()
}

/// ACP 的“需要认证”：错误码 -32000，或 agent 用文字说明
fn is_auth_error(error: &Value) -> bool {
    error["code"].as_i64() == Some(-32000)
        || error["message"]
            .as_str()
            .is_some_and(|m| m.to_lowercase().contains("authentication required"))
}

async fn run_login(
    program: PathBuf,
    base: Vec<String>,
    method_args: Vec<String>,
    env: Vec<(String, String)>,
    cwd: PathBuf,
    on_event: &Arc<dyn Fn(Event) + Send + Sync>,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let mut process = Process::new(&program);
    process
        .args(base)
        .args(method_args)
        .envs(env)
        .env("PATH", crate::agents::search_path())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = process.spawn().context("login")?;
    let stdout = child.stdout.take().context("stdout")?;
    let stderr = child.stderr.take().context("stderr")?;
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    for stream in [
        Box::new(stdout) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        Box::new(stderr),
    ] {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx.send(line);
            }
        });
    }
    drop(tx);
    let wait = async {
        while let Some(line) = rx.recv().await {
            on_event(Event::LoginOutput(line));
        }
        child.wait().await
    };
    let status = tokio::time::timeout(std::time::Duration::from_secs(300), wait)
        .await
        .map_err(|_| anyhow::anyhow!("{}", ops_client::i18n::tr("登录超时")))??;
    anyhow::ensure!(
        status.success(),
        ops_client::tf!(
            "登录命令失败{}",
            status.code().map_or(String::new(), |c| format!(" ({c})"))
        )
    );
    Ok(())
}

pub(crate) fn terminal_output(t: &Terminal) -> Value {
    match &t.result {
        None => json!({"output":"","truncated":false,"exitStatus":null}),
        Some(Ok(r)) => json!({
            "output": r.output,
            "truncated": r.truncated,
            "exitStatus": {"exitCode": r.exit_code, "signal": null},
        }),
        Some(Err(e)) => json!({
            "output": e,
            "truncated": false,
            "exitStatus": {"exitCode": 1, "signal": null},
        }),
    }
}

pub(crate) fn exit_status(t: &Terminal) -> Value {
    match &t.result {
        Some(Ok(r)) => json!({"exitCode": r.exit_code, "signal": null}),
        _ => json!({"exitCode": 1, "signal": null}),
    }
}

/// 本机 MCP 服务在 127.0.0.1 上：系统设了 HTTP(S)_PROXY 却没排除回环地址时，
/// Codex 会把它也交给代理，导致 `mcp__v8__startup` 失败。所以始终把回环地址加进 NO_PROXY。
fn no_proxy_with_loopback() -> String {
    let mut hosts: Vec<String> = ["NO_PROXY", "no_proxy"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .flat_map(|v| {
            v.split(',')
                .map(|h| h.trim().to_string())
                .collect::<Vec<_>>()
        })
        .filter(|h| !h.is_empty())
        .collect();
    for h in ["127.0.0.1", "localhost", "::1"] {
        if !hosts.iter().any(|x| x == h) {
            hosts.push(h.to_string());
        }
    }
    hosts.join(",")
}

/// 启动 agent 子进程（标准输入输出为管道）
pub(crate) fn spawn_agent(
    config: &AgentConfig,
    cwd: &std::path::Path,
) -> anyhow::Result<tokio::process::Child> {
    use anyhow::Context as _;
    let (program, args) = config.command();
    let path = crate::agents::search_path();
    let mut process = Process::new(crate::agents::resolve(&program, &path));
    process
        .args(args)
        .env("NO_PROXY", no_proxy_with_loopback())
        .env("no_proxy", no_proxy_with_loopback())
        .envs(config.env.iter().cloned())
        .env("PATH", &path)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // 用户在环境变量里指定了 PATH 时以用户的为准
    if let Some((_, value)) = config.env.iter().find(|(k, _)| k == "PATH") {
        process.env("PATH", value);
    }
    process
        .spawn()
        .with_context(|| ops_client::tf!("无法启动 {}", program))
}

/// MCP 工具调用对应的服务器请求：请求、摘要、是否需要确认、结果的解读方式
/// 不需要连接服务器、由本机直接回答的工具
pub(crate) fn is_local_tool(name: &str) -> bool {
    matches!(name, "list_servers" | "update_topology")
}

/// 工具参数里指定的目标服务器
pub(crate) fn tool_server(args: &Value) -> Option<String> {
    args["server"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn tool_request(
    name: &str,
    args: &Value,
) -> Result<(Request, String, bool, Tool), String> {
    let text = |k: &str| args[k].as_str().map(str::to_string);
    Ok(match name {
        "exec" => {
            let Some(command) = text("command").filter(|c| !c.trim().is_empty()) else {
                return Err("command is required".into());
            };
            let timeout = args["timeout_seconds"]
                .as_u64()
                .map_or(120, |t| t.clamp(1, 600)) as u32;
            (
                Request::ExecRun {
                    command: command.clone(),
                    cwd: text("cwd").filter(|c| !c.is_empty()),
                    timeout_secs: timeout,
                },
                command,
                true,
                Tool::Exec,
            )
        }
        "read_file" => {
            let Some(path) = text("path") else {
                return Err("path is required".into());
            };
            (
                Request::ExecReadFile { path: path.clone() },
                path,
                false,
                Tool::Read {
                    line: args["offset"].as_u64(),
                    limit: args["limit"].as_u64(),
                },
            )
        }
        "write_file" => {
            let (Some(path), Some(content)) = (text("path"), text("content")) else {
                return Err("path and content are required".into());
            };
            let summary = format!("write {path} ({} bytes)", content.len());
            (
                Request::ExecWriteFile { path, content },
                summary,
                true,
                Tool::Write,
            )
        }
        other => {
            return Err(format!("unknown tool: {other}"));
        }
    })
}

/// 服务器返回结果 → 交给 agent 的文本
pub(crate) fn tool_result(kind: Tool, result: Result<Response, String>) -> Result<String, String> {
    match (kind, result) {
        (_, Err(e)) => Err(e),
        (Tool::Text, Ok(Response::Text(text))) => Ok(text),
        (Tool::Exec, Ok(Response::Exec(r))) => {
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
        (Tool::Read { line, limit }, Ok(Response::Text(text))) => {
            Ok(slice_lines(&text, line, limit))
        }
        (Tool::Write, Ok(Response::Ok(message))) => Ok(message),
        _ => Err("unexpected reply from the server".into()),
    }
}

async fn run(
    config: AgentConfig,
    cwd: PathBuf,
    context: String,
    mut rx: mpsc::UnboundedReceiver<Command>,
    on_event: Arc<dyn Fn(Event) + Send + Sync>,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let (program, args) = config.command();
    let args_for_login = args.clone();
    let path = crate::agents::search_path();
    let mut child = spawn_agent(&config, &cwd)?;
    let stdin = child.stdin.take().context("stdin")?;
    let stdout = child.stdout.take().context("stdout")?;
    let stderr = child.stderr.take().context("stderr")?;
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::default();
    {
        let tail = tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut t = tail.lock().unwrap();
                if t.len() == STDERR_LINES {
                    t.pop_front();
                }
                t.push_back(line);
            }
        });
    }

    let (tool_tx, mut tool_rx) = mpsc::unbounded_channel();
    let bridge = mcp::start(tool_tx).await.ok();
    let mut conn = Conn {
        stdin,
        on_event: on_event.clone(),
        next_id: 1,
        next_ticket: 0,
        next_terminal: 0,
        pending: HashMap::new(),
        session: None,
        context: Some(context).filter(|c| !c.is_empty()),
        local_cwd: cwd.to_string_lossy().into_owned(),
        auth_methods: Vec::new(),
        mcp_server: bridge.as_ref().map(mcp::Bridge::server),
        mcp_http: false,
        provider: config.provider.clone(),
        no_mcp: config.no_mcp,
        launch: (
            crate::agents::resolve(&program, &path),
            args_for_login,
            config.env.clone(),
            cwd.clone(),
        ),
        login: None,
        perms: HashMap::new(),
        remotes: HashMap::new(),
        terminals: HashMap::new(),
    };
    let mut init = json!({
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": {"readTextFile": true, "writeTextFile": true},
            "terminal": true,
            // 让 agent 给出终端登录方式（由 V8 运行）
            "auth": {"terminal": true},
            // 接收 agent 预测的下一条提示词
            "session": {"promptSuggestions": {}},
        },
        "clientInfo": {"name": "v8", "title": "V8", "version": env!("CARGO_PKG_VERSION")},
    });
    if config.no_mcp {
        // 远程 agent（ACP 代理）连不上本机的 MCP 服务：请代理在它那一侧提供 V8 的服务器工具，
        // 调用经 ACP 的 `_v8/tool` 请求回到这里，再由 V8 在当前服务器上执行
        init["clientCapabilities"]["_meta"] = json!({ crate::acp_bridge::TOOLS_CAPABILITY: true });
    }
    conn.request("initialize", init, Pending::Initialize)
        .await?;

    let mut lines = BufReader::new(stdout).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => conn.handle_line(&line).await?,
                _ => break,
            },
            command = rx.recv() => match command {
                Some(command) => conn.on_command(command).await?,
                None => return Ok(()),
            },
            Some(call) = tool_rx.recv() => conn.on_tool(call),
        }
    }
    let status = child.wait().await.ok();
    let errors = tail
        .lock()
        .unwrap()
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let code = status
        .and_then(|s| s.code())
        .map_or(String::new(), |c| ops_client::tf!("（退出码 {}）", c));
    // 没有任何错误输出时，至少带上实际启动的命令，便于定位
    let errors = if errors.trim().is_empty() {
        crate::agents::resolve(&program, &path)
            .display()
            .to_string()
    } else {
        errors
    };
    on_event(Event::Exited(format!("{}{code}", errors.trim())));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{channel, RecvTimeoutError};
    use std::time::Duration;

    #[test]
    fn quoting_and_terminal_commands() {
        assert_eq!(shell_quote("abc-1.2/x"), "abc-1.2/x");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
        let p = json!({"command":"ls -la /etc"});
        assert_eq!(terminal_command(&p), "ls -la /etc");
        let p = json!({"command":"grep","args":["-r","a b","/etc"],"env":[
            {"name":"LANG","value":"C"},{"name":"1BAD","value":"x"},{"name":"A;B","value":"y"}]});
        assert_eq!(terminal_command(&p), "LANG=C grep -r 'a b' /etc");
    }

    #[test]
    fn attachments_become_prompt_blocks() {
        let image = part_block(&Part::Image(Image {
            mime: "image/png".into(),
            data: "AAA".into(),
        }));
        assert_eq!(image["type"], "image");
        assert_eq!(image["mimeType"], "image/png");
        let file = part_block(&Part::File {
            name: "我的 notes.txt".into(),
            text: "hello".into(),
        });
        assert_eq!(file["type"], "resource");
        assert_eq!(file["resource"]["text"], "hello");
        let uri = file["resource"]["uri"].as_str().unwrap();
        assert!(uri.starts_with("file:///attachments/") && uri.ends_with("notes.txt"));
        assert!(!uri.contains(' ') && uri.is_ascii());
    }

    #[test]
    fn line_slicing() {
        let text = "a\nb\nc\nd\n";
        assert_eq!(slice_lines(text, None, None), text);
        assert_eq!(slice_lines(text, Some(2), Some(2)), "b\nc\n");
        assert_eq!(slice_lines(text, Some(3), None), "c\nd\n");
        assert_eq!(slice_lines(text, None, Some(1)), "a\n");
    }

    #[test]
    fn auth_methods_and_errors() {
        let methods = parse_auth_methods(&json!([
            {"id":"a","name":"A","description":" d ","type":"terminal","args":["--cli","login"]},
            {"id":"b","name":"B","type":"agent"},
        ]));
        assert_eq!(methods.len(), 1);
        assert_eq!(methods[0].args, ["--cli", "login"]);
        assert_eq!(methods[0].description, "d");
        assert!(is_auth_error(&json!({"code":-32000,"message":"x"})));
        assert!(is_auth_error(
            &json!({"code":1,"message":"Authentication required"})
        ));
        assert!(!is_auth_error(&json!({"code":-32603,"message":"boom"})));
    }

    #[test]
    fn session_options_and_updates() {
        let config = parse_config(&json!([
            {"id":"model","name":"Model","category":"model","type":"select","currentValue":"opus",
             "options":[{"value":"default","name":"Default","description":"d"},{"value":"opus","name":"Opus"}]},
            {"id":"effort","name":"Effort","type":"select","currentValue":"high",
             "options":[{"group":"g","name":"G","options":[{"value":"high","name":"High"},{"value":"low","name":"Low"}]}]},
            {"id":"flag","name":"Flag","type":"boolean","currentValue":true},
        ]));
        assert_eq!(config.len(), 2);
        assert_eq!(config[0].category, "model");
        assert_eq!(config[0].options[0].description, "d");
        assert_eq!(
            config[1]
                .options
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            ["high", "low"]
        );
        let modes = parse_choices(&json!([{"id":"auto","name":"Auto","description":"x"}]));
        assert_eq!(modes[0].id, "auto");

        let mode = json!({"update":{"sessionUpdate":"current_mode_update","currentModeId":"plan"}});
        assert!(matches!(parse_update(&mode), Some(Event::Mode(m)) if m == "plan"));
        let info =
            json!({"update":{"sessionUpdate":"session_info_update","title":" 排查 nginx 502 "}});
        assert!(matches!(parse_update(&info), Some(Event::Title(t)) if t == "排查 nginx 502"));
        let blank = json!({"update":{"sessionUpdate":"session_info_update","title":" "}});
        assert!(parse_update(&blank).is_none());
        let cmds = json!({"update":{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"compact","description":"c"},{"description":"no name"}]}});
        assert!(
            matches!(parse_update(&cmds), Some(Event::Commands(c)) if c.len() == 1 && c[0].name == "compact")
        );
        let tip = json!({"update":{"sessionUpdate":"prompt_suggestions_update","suggestions":[{"prompt":[{"type":"text","text":"run the tests"}]}]}});
        assert!(
            matches!(parse_update(&tip), Some(Event::Suggestion(Some(t))) if t == "run the tests")
        );
        let cleared =
            json!({"update":{"sessionUpdate":"prompt_suggestions_update","suggestions":[]}});
        assert!(matches!(
            parse_update(&cleared),
            Some(Event::Suggestion(None))
        ));
        let usage = json!({"update":{"sessionUpdate":"usage_update","used":10,"size":100}});
        assert!(matches!(
            parse_update(&usage),
            Some(Event::Usage {
                used: 10,
                size: 100
            })
        ));
    }

    #[test]
    fn updates() {
        let chunk = json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}});
        assert!(matches!(parse_update(&chunk), Some(Event::Text(t)) if t == "hi"));
        let tool = json!({"update":{"sessionUpdate":"tool_call","toolCallId":"c1","title":"Run","kind":"execute","status":"pending"}});
        assert!(
            matches!(parse_update(&tool), Some(Event::Tool { id, status, .. }) if id == "c1" && status == "pending")
        );
        let plan = json!({"update":{"sessionUpdate":"plan","entries":[{"content":"a","status":"pending"}]}});
        assert!(matches!(parse_update(&plan), Some(Event::Plan(p)) if p.len() == 1));
        assert!(parse_update(&json!({"update":{"sessionUpdate":"other"}})).is_none());
    }

    const FAKE_AGENT: &str = r#"
import json, sys
def send(o): sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def read(): return json.loads(sys.stdin.readline())
def call(i, method, params):
    send({"jsonrpc":"2.0","id":i,"method":method,"params":params})
    while True:
        m = read()
        if m.get("id") == i and "method" not in m: return m
while True:
    line = sys.stdin.readline()
    if not line: break
    m = json.loads(line)
    if m.get("method") == "initialize":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":True}}}})
    elif m.get("method") == "session/new":
        mcp = m["params"]["mcpServers"][0]
        assert m["params"]["_meta"]["claudeCode"]["options"]["disallowedTools"][0] == "Bash"
        send({"jsonrpc":"2.0","id":m["id"],"result":{"sessionId":"s1"}})
    elif m.get("method") == "session/prompt":
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}}}})
        t = call(100, "terminal/create", {"sessionId":"s1","command":"echo","args":["hi there"]})["result"]["terminalId"]
        w = call(101, "terminal/wait_for_exit", {"sessionId":"s1","terminalId":t})["result"]
        o = call(102, "terminal/output", {"sessionId":"s1","terminalId":t})["result"]
        r = call(103, "fs/read_text_file", {"sessionId":"s1","path":"/etc/x","line":2,"limit":1})["result"]
        p = call(104, "session/request_permission", {"sessionId":"s1","toolCall":{"toolCallId":"c","title":"Edit"},"options":[{"optionId":"yes","name":"Allow","kind":"allow_once"}]})["result"]
        import urllib.request
        req = urllib.request.Request(mcp["url"], data=json.dumps({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"exec","arguments":{"command":"uname"}}}).encode(), headers={"Authorization": mcp["headers"][0]["value"], "Content-Type": "application/json"})
        tool = json.load(urllib.request.urlopen(req))["result"]["content"][0]["text"]
        summary = "%s|%s|%s|%s|%s" % (w["exitCode"], o["output"], r["content"].strip(), p["outcome"]["optionId"], tool.strip())
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":summary}}}})
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"prompt_suggestions_update","suggestions":[{"prompt":[{"type":"text","text":"now restart nginx"}]}]}}})
        send({"jsonrpc":"2.0","id":m["id"],"result":{"stopReason":"end_turn"}})
"#;

    #[test]
    fn talks_to_an_agent_end_to_end() {
        if std::process::Command::new("python3")
            .arg("-V")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("v8-acp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("agent.py");
        std::fs::write(&script, FAKE_AGENT).unwrap();
        let mut config = AgentConfig::new("fake", script.to_str().unwrap(), &[]);
        config.interpreter = "python3".into();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (tx, rx) = channel();
        let handle = spawn(rt.handle(), config, dir.clone(), "ctx".into(), move |e| {
            let _ = tx.send(e);
        });
        let next = |rx: &std::sync::mpsc::Receiver<Event>| match rx
            .recv_timeout(Duration::from_secs(20))
        {
            Ok(e) => e,
            Err(RecvTimeoutError::Timeout) => panic!("timed out"),
            Err(e) => panic!("{e}"),
        };
        // 会话选项先于就绪事件到达
        loop {
            match next(&rx) {
                Event::Options { .. } => {}
                Event::Ready => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        handle.send(Command::Prompt {
            text: "go".into(),
            parts: Vec::new(),
        });
        let mut text = String::new();
        let mut suggestion = None;
        loop {
            match next(&rx) {
                Event::Text(t) => text.push_str(&t),
                Event::Suggestion(s) => suggestion = s,
                Event::Remote {
                    ticket,
                    request,
                    approval,
                    ..
                } => {
                    let result = match request {
                        Request::ExecRun { command, .. } => {
                            assert!(approval);
                            let output = match command.as_str() {
                                "echo 'hi there'" => "hi there\n",
                                "uname" => "Linux\n",
                                other => panic!("unexpected command {other}"),
                            };
                            Response::Exec(ExecResult {
                                exit_code: Some(0),
                                output: output.into(),
                                truncated: false,
                                timed_out: false,
                            })
                        }
                        Request::ExecReadFile { .. } => {
                            assert!(!approval);
                            Response::Text("l1\nl2\nl3\n".into())
                        }
                        other => panic!("unexpected {other:?}"),
                    };
                    handle.send(Command::Remote {
                        ticket,
                        result: Ok(result),
                    });
                }
                Event::Permission {
                    ticket, options, ..
                } => {
                    assert_eq!(options[0].kind, "allow_once");
                    handle.send(Command::Decide {
                        ticket,
                        option: Some("yes".into()),
                    });
                }
                Event::Done(reason) => {
                    assert_eq!(reason, "end_turn");
                    break;
                }
                Event::Error(e) => panic!("{e}"),
                _ => {}
            }
        }
        assert!(
            text.ends_with("0|hi there\n|l2|yes|Linux\n[exit code 0]"),
            "{text}"
        );
        // 建议在这一轮结束前已经到达（Done 之后才到的会在界面里被保留）
        assert_eq!(suggestion.as_deref(), Some("now restart nginx"));
        drop(handle);
        let _ = std::fs::remove_dir_all(dir);
    }

    const REMOTE_AGENT: &str = r#"
import json, sys
def send(o): sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def read(): return json.loads(sys.stdin.readline())
flag = None
while True:
    line = sys.stdin.readline()
    if not line: break
    m = json.loads(line)
    if m.get("method") == "initialize":
        flag = m["params"]["clientCapabilities"].get("_meta", {}).get("v8.tools")
        send({"jsonrpc":"2.0","id":m["id"],"result":{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":True}}}})
    elif m.get("method") == "session/new":
        # 远程 agent：不挂本机的 MCP 服务，也不禁用工具（由代理在它那一侧处理）
        assert m["params"]["mcpServers"] == [], m["params"]
        send({"jsonrpc":"2.0","id":m["id"],"result":{"sessionId":"s1"}})
    elif m.get("method") == "session/prompt":
        send({"jsonrpc":"2.0","id":50,"method":"_v8/tool","params":{"name":"exec","args":{"command":"uname"}}})
        r = read()
        text = r["result"]["text"] if "result" in r else "ERR " + r["error"]["message"]
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"flag=%s|%s" % (flag, text.strip())}}}})
        send({"jsonrpc":"2.0","id":m["id"],"result":{"stopReason":"end_turn"}})
"#;

    #[test]
    fn a_remote_agent_reaches_the_server_through_the_tool_request() {
        if std::process::Command::new("python3")
            .arg("-V")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("v8-acp-remote-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("agent.py");
        std::fs::write(&script, REMOTE_AGENT).unwrap();
        let mut config = AgentConfig::new("remote", script.to_str().unwrap(), &[]);
        config.interpreter = "python3".into();
        config.no_mcp = true;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (tx, rx) = channel();
        let handle = spawn(rt.handle(), config, dir.clone(), "ctx".into(), move |e| {
            let _ = tx.send(e);
        });
        let next = |rx: &std::sync::mpsc::Receiver<Event>| match rx
            .recv_timeout(Duration::from_secs(20))
        {
            Ok(e) => e,
            Err(RecvTimeoutError::Timeout) => panic!("timed out"),
            Err(e) => panic!("{e}"),
        };
        loop {
            match next(&rx) {
                Event::Options { .. } => {}
                Event::Ready => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        handle.send(Command::Prompt {
            text: "go".into(),
            parts: Vec::new(),
        });
        let mut text = String::new();
        loop {
            match next(&rx) {
                Event::Text(t) => text.push_str(&t),
                Event::Remote {
                    ticket,
                    request,
                    approval,
                    ..
                } => {
                    assert!(approval);
                    assert!(
                        matches!(request, Request::ExecRun { ref command, .. } if command == "uname")
                    );
                    handle.send(Command::Remote {
                        ticket,
                        result: Ok(Response::Exec(ExecResult {
                            exit_code: Some(0),
                            output: "Linux\n".into(),
                            truncated: false,
                            timed_out: false,
                        })),
                    });
                }
                Event::Done(reason) => {
                    assert_eq!(reason, "end_turn");
                    break;
                }
                Event::Error(e) => panic!("{e}"),
                _ => {}
            }
        }
        assert_eq!(text, "flag=True|Linux\n[exit code 0]");
        drop(handle);
        let _ = std::fs::remove_dir_all(dir);
    }
}
