//! AI 助手的会话状态：对话记录、待确认的操作，以及 agent 与服务器连接之间的衔接。
//!
//! agent 的 `terminal/*`、`fs/*` 请求（[`acp::Event::Remote`]）都经这里转成对 opsd 的调用。
//! 修改服务器的操作默认逐条确认；用户可以选择“本次会话内都允许”。

use crate::acp::{
    self, AuthMethod, Choice, Command, ConfigOption, Event, Image, Part, PermOption, SlashCommand,
};
use crate::agents::{self, AgentConfig};
use crate::app::{Session, Tag, ToastKind};
use ops_client::i18n::tr;
use ops_proto::{Request, Response, FEATURE_EXEC};
use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, Sender};

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    User(String),
    Agent(String),
    Thought(String),
    Tool {
        id: String,
        title: String,
        kind: String,
        status: String,
    },
    Plan(Vec<(String, String)>),
    /// 服务器上执行的操作及结果
    Operation {
        summary: String,
        outcome: String,
    },
    Note(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    Idle,
    Starting,
    Ready,
    /// 正在处理一条消息
    Busy,
}

/// 等待用户确认的服务器操作
pub struct Approval {
    pub ticket: u64,
    pub summary: String,
    pub request: Request,
}

/// agent 自己发起的权限请求
pub struct Permission {
    pub ticket: u64,
    pub title: String,
    pub options: Vec<PermOption>,
}

/// 待发送的图片附件
#[derive(Debug, Clone)]
pub struct Attachment {
    pub name: String,
    pub part: Part,
}

const MAX_IMAGE: u64 = 5 * 1024 * 1024;
const MAX_TEXT_FILE: u64 = 200 * 1024;
const MAX_SIDE: usize = 2048;

/// 读取一个本地文件作为附件
fn read_attachment(path: &std::path::Path) -> Result<Attachment, String> {
    use base64::Engine as _;
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    let mime = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase)
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    };
    if let Some(mime) = mime {
        if size > MAX_IMAGE {
            return Err(tr("图片不能超过 5 MB").into());
        }
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        return Ok(Attachment {
            name,
            part: Part::Image(Image {
                mime: mime.into(),
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
            }),
        });
    }
    if path.is_dir() {
        return Err(tr("不能添加文件夹").into());
    }
    if size > MAX_TEXT_FILE {
        return Err(tr("文本文件不能超过 200 KB").into());
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Ok(Attachment {
            part: Part::File {
                name: name.clone(),
                text,
            },
            name,
        }),
        _ => Err(tr("只支持图片和 UTF-8 文本文件").into()),
    }
}

/// 剪贴板里的原始像素（RGBA）编码成 PNG 附件
fn png_attachment(width: usize, height: usize, rgba: &[u8]) -> Result<Attachment, String> {
    use base64::Engine as _;
    let image = image::RgbaImage::from_raw(width as u32, height as u32, rgba.to_vec())
        .ok_or_else(|| tr("无法读取剪贴板里的图片").to_string())?;
    // 视网膜截图很大：缩到长边 2048 像素以内，模型本来也会缩小
    let image = if width.max(height) > MAX_SIDE {
        let scale = MAX_SIDE as f32 / width.max(height) as f32;
        let (w, h) = (
            ((width as f32 * scale) as u32).max(1),
            ((height as f32 * scale) as u32).max(1),
        );
        image::imageops::resize(&image, w, h, image::imageops::FilterType::Triangle)
    } else {
        image
    };
    let mut png = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    let png = png.into_inner();
    if png.len() as u64 > MAX_IMAGE {
        return Err(tr("图片不能超过 5 MB").into());
    }
    Ok(Attachment {
        name: format!("{}.png", tr("剪贴板图片")),
        part: Part::Image(Image {
            mime: "image/png".into(),
            data: base64::engine::general_purpose::STANDARD.encode(png),
        }),
    })
}

/// 一条要发给 agent 的消息
type Outgoing = (String, Vec<Part>);

/// agent 要求先登录
pub struct AuthPrompt {
    pub methods: Vec<AuthMethod>,
    pub running: bool,
    /// 登录命令的最近输出
    pub log: Vec<String>,
    pub error: Option<String>,
}

pub struct Assistant {
    pub auth: Option<AuthPrompt>,
    last_prompt: Option<Outgoing>,
    /// 权限模式（如 Manual、Auto）与当前模式
    pub modes: Vec<Choice>,
    pub mode: String,
    /// 模型、思考强度等会话选项
    pub config: Vec<ConfigOption>,
    pub commands: Vec<SlashCommand>,
    /// 上下文窗口：已用 / 总量（token）
    pub usage: Option<(u64, u64)>,
    /// agent 预测的下一条提示词，输入框为空时按 Tab 填入
    pub suggestion: Option<String>,
    pub attachments: Vec<Attachment>,
    /// 发过的消息，输入框为空时按 ↑ 取回
    pub history: Vec<String>,
    pub history_pos: Option<usize>,
    /// 已经自动启动过（出错后不再反复启动）
    pub tried_start: bool,
    pub agents: Vec<AgentConfig>,
    /// 当前选择的 agent
    pub selected: Option<String>,
    pub items: Vec<Item>,
    pub input: String,
    pub status: Status,
    pub approvals: VecDeque<Approval>,
    pub permissions: VecDeque<Permission>,
    /// 本次会话内不再逐条确认
    pub allow_session: bool,
    /// 用户在 agent 的权限请求里允许过一次，抵扣下一条确认
    credits: u8,
    handle: Option<acp::Handle>,
    queued: Option<Outgoing>,
    events: Receiver<Event>,
    sender: Sender<Event>,
    runtime: Option<tokio::runtime::Handle>,
    repaint: Option<eframe::egui::Context>,
}

impl Assistant {
    pub fn new() -> Assistant {
        let (sender, events) = channel();
        let agents = agents::load();
        Assistant {
            auth: None,
            last_prompt: None,
            modes: Vec::new(),
            mode: String::new(),
            config: Vec::new(),
            commands: Vec::new(),
            usage: None,
            suggestion: None,
            attachments: Vec::new(),
            history: Vec::new(),
            history_pos: None,
            tried_start: false,
            selected: agents.first().map(|a| a.id.clone()),
            agents,
            items: Vec::new(),
            input: String::new(),
            status: Status::Idle,
            approvals: VecDeque::new(),
            permissions: VecDeque::new(),
            allow_session: false,
            credits: 0,
            handle: None,
            queued: None,
            events,
            sender,
            runtime: None,
            repaint: None,
        }
    }

    pub fn attach(&mut self, runtime: tokio::runtime::Handle, ctx: eframe::egui::Context) {
        self.runtime = Some(runtime);
        self.repaint = Some(ctx);
    }

    pub fn current(&self) -> Option<&AgentConfig> {
        let id = self.selected.as_ref()?;
        self.agents.iter().find(|a| &a.id == id)
    }

    /// 配置被修改后：选择失效时回到第一个；正在运行的会话保持不变
    pub fn set_agents(&mut self, list: Vec<AgentConfig>) {
        self.agents = list;
        if self.current().is_none() {
            self.selected = self.agents.first().map(|a| a.id.clone());
        }
    }

    /// 结束当前会话并清空记录
    pub fn reset(&mut self) {
        self.handle = None;
        self.status = Status::Idle;
        self.items.clear();
        self.approvals.clear();
        self.permissions.clear();
        self.queued = None;
        self.credits = 0;
        self.allow_session = false;
        self.auth = None;
        self.last_prompt = None;
        self.modes.clear();
        self.mode.clear();
        self.config.clear();
        self.commands.clear();
        self.usage = None;
        self.suggestion = None;
        self.tried_start = false;
        while self.events.try_recv().is_ok() {}
    }

    fn start(&mut self, context: String) -> Result<(), String> {
        let config = self
            .current()
            .cloned()
            .ok_or(tr("请先在设置中添加 AI 助手"))?;
        let runtime = self.runtime.clone().ok_or("no runtime")?;
        let cwd = crate::profiles::config_dir()
            .map_err(|e| e.to_string())?
            .join("agent");
        std::fs::create_dir_all(&cwd).map_err(|e| e.to_string())?;
        let (sender, ctx) = (self.sender.clone(), self.repaint.clone());
        self.handle = Some(acp::spawn(&runtime, config, cwd, context, move |event| {
            let _ = sender.send(event);
            if let Some(ctx) = &ctx {
                ctx.request_repaint();
            }
        }));
        self.status = Status::Starting;
        Ok(())
    }
}

/// 告诉 agent 它操作的是哪台服务器
fn context(s: &Session) -> String {
    format!(
        "You are assisting a system administrator through the V8 ops client. \
         The server you manage is {user}@{address} (Linux). Work ONLY on that server, never on the \
         local computer. Use the tools of the \"v8\" MCP server (exec, read_file, write_file) for \
         every command and every file read or write: they run on the remote server as root. \
         Do not use any local shell or file tool even if one is available, and ignore the local \
         working directory; use absolute remote paths. Inspect before changing things, explain \
         destructive or irreversible actions before running them, and keep commands \
         non-interactive. Reply in the same language the administrator writes in.",
        user = s.username,
        address = s.address
    )
}

impl Session {
    /// agent 还没启动时自动启动，让模型、模式和斜杠命令在输入前就可用
    pub fn assistant_ensure_started(&mut self) {
        let a = &self.assistant;
        if a.handle.is_some() || a.tried_start || a.current().is_none() || a.runtime.is_none() {
            return;
        }
        let ctx = context(self);
        let a = &mut self.assistant;
        a.tried_start = true;
        if let Err(e) = a.start(ctx) {
            a.items.push(Item::Note(e));
            a.status = Status::Idle;
        }
    }

    /// 发送输入框中的消息（含图片附件）；agent 尚未就绪时排队，就绪后发出
    pub fn assistant_send(&mut self, text: String) {
        let text = text.trim().to_string();
        let a = &mut self.assistant;
        if (text.is_empty() && a.attachments.is_empty()) || a.status == Status::Busy {
            return;
        }
        a.suggestion = None;
        let attachments = std::mem::take(&mut a.attachments);
        let mut shown = text.clone();
        for att in &attachments {
            let icon = if matches!(att.part, Part::Image(_)) {
                "🖼"
            } else {
                "📄"
            };
            shown.push_str(&format!("\n{icon} {}", att.name));
        }
        a.items.push(Item::User(shown.trim().to_string()));
        if !text.is_empty() {
            a.history.push(text.clone());
        }
        a.history_pos = None;
        let message: Outgoing = (text, attachments.into_iter().map(|att| att.part).collect());
        a.last_prompt = Some(message.clone());
        if a.handle.is_none() {
            let ctx = context(self);
            let a = &mut self.assistant;
            a.tried_start = true;
            if let Err(e) = a.start(ctx) {
                a.items.push(Item::Note(e));
                a.status = Status::Idle;
                return;
            }
            a.queued = Some(message);
            return;
        }
        let a = &mut self.assistant;
        if a.status == Status::Starting {
            a.queued = Some(message);
        } else if let Some(h) = &a.handle {
            let (text, parts) = message;
            h.send(Command::Prompt { text, parts });
            a.status = Status::Busy;
        }
    }

    pub fn assistant_set_mode(&mut self, id: &str) {
        let a = &mut self.assistant;
        if let Some(h) = &a.handle {
            h.send(Command::SetMode(id.to_string()));
            a.mode = id.to_string();
        }
    }

    pub fn assistant_set_config(&mut self, id: &str, value: &str) {
        let a = &mut self.assistant;
        if let Some(h) = &a.handle {
            h.send(Command::SetConfig {
                id: id.to_string(),
                value: value.to_string(),
            });
            if let Some(o) = a.config.iter_mut().find(|o| o.id == id) {
                o.current = value.to_string();
            }
        }
    }

    /// 添加附件：图片，或 UTF-8 文本文件
    pub fn assistant_attach(&mut self, path: &std::path::Path) {
        match read_attachment(path) {
            Ok(att) => self.assistant.attachments.push(att),
            Err(e) => self.toast(ToastKind::Error, e),
        }
    }

    /// 把剪贴板里的内容放进附件：优先是复制的文件，其次是图片。
    /// 剪贴板里只有文字时返回 `false`，由输入框按普通文字粘贴。
    pub fn assistant_paste_clipboard(&mut self) -> bool {
        let Ok(mut clipboard) = arboard::Clipboard::new() else {
            return false;
        };
        if let Ok(files) = clipboard.get().file_list() {
            if !files.is_empty() {
                for file in files {
                    self.assistant_attach(&file);
                }
                return true;
            }
        }
        match clipboard.get_image() {
            Ok(image) => {
                match png_attachment(image.width, image.height, &image.bytes) {
                    Ok(att) => self.assistant.attachments.push(att),
                    Err(e) => self.toast(ToastKind::Error, e),
                }
                true
            }
            Err(_) => false,
        }
    }

    /// 运行 agent 提供的登录方式
    pub fn assistant_login(&mut self, method: &str) {
        let a = &mut self.assistant;
        if let (Some(auth), Some(h)) = (&mut a.auth, &a.handle) {
            auth.running = true;
            auth.error = None;
            auth.log.clear();
            h.send(Command::Login(method.to_string()));
        }
    }

    /// 重新启动 agent，并重发上一条消息（登录完成后）
    pub fn assistant_retry(&mut self) {
        let a = &mut self.assistant;
        let Some(text) = a.last_prompt.clone() else {
            a.auth = None;
            return;
        };
        a.handle = None;
        a.status = Status::Idle;
        a.auth = None;
        a.approvals.clear();
        a.permissions.clear();
        a.tried_start = true;
        // 上一条消息已经在记录里，只需要重新发出
        let ctx = context(self);
        let a = &mut self.assistant;
        match a.start(ctx) {
            Ok(()) => a.queued = Some(text),
            Err(e) => a.items.push(Item::Note(e)),
        }
    }

    pub fn assistant_cancel(&mut self) {
        let a = &mut self.assistant;
        if let Some(h) = &a.handle {
            h.send(Command::Cancel);
        }
        // 取消后不再执行尚未确认的操作
        let denied: Vec<u64> = a.approvals.drain(..).map(|p| p.ticket).collect();
        for ticket in denied {
            if let Some(h) = &a.handle {
                h.send(Command::Remote {
                    ticket,
                    result: Err(tr("操作已取消").into()),
                });
            }
        }
        a.permissions.clear();
    }

    /// 用户对待确认操作的回答
    pub fn assistant_decide(&mut self, ticket: u64, allow: bool, session_wide: bool) {
        let a = &mut self.assistant;
        let Some(pos) = a.approvals.iter().position(|p| p.ticket == ticket) else {
            return;
        };
        let Some(approval) = a.approvals.remove(pos) else {
            return;
        };
        if allow {
            if session_wide {
                a.allow_session = true;
            }
            self.assistant_run(approval.ticket, approval.summary, approval.request);
        } else {
            a.items.push(Item::Operation {
                summary: approval.summary,
                outcome: tr("已拒绝").into(),
            });
            if let Some(h) = &a.handle {
                h.send(Command::Remote {
                    ticket,
                    result: Err(tr("用户拒绝了这次操作").into()),
                });
            }
        }
    }

    /// 回答 agent 自己的权限请求
    pub fn assistant_permission(&mut self, ticket: u64, option: Option<PermOption>) {
        let a = &mut self.assistant;
        a.permissions.retain(|p| p.ticket != ticket);
        if option.as_ref().is_some_and(|o| o.kind.starts_with("allow")) {
            a.credits = 1;
        }
        if let Some(h) = &a.handle {
            h.send(Command::Decide {
                ticket,
                option: option.map(|o| o.id),
            });
        }
    }

    fn assistant_run(&mut self, ticket: u64, summary: String, request: Request) {
        if !self.client.supports(FEATURE_EXEC) {
            let a = &mut self.assistant;
            let error = tr("服务器不支持或已关闭命令执行").to_string();
            a.items.push(Item::Operation {
                summary,
                outcome: error.clone(),
            });
            if let Some(h) = &a.handle {
                h.send(Command::Remote {
                    ticket,
                    result: Err(error),
                });
            }
            return;
        }
        if matches!(
            request,
            Request::ExecRun { .. } | Request::ExecWriteFile { .. }
        ) {
            self.assistant.items.push(Item::Operation {
                summary,
                outcome: String::new(),
            });
        }
        self.send(request, Tag::Assistant(ticket));
    }

    /// 服务器操作的结果交还给 agent
    pub fn assistant_reply(&mut self, ticket: u64, result: Result<Response, String>) {
        let a = &mut self.assistant;
        if let Some(Item::Operation { outcome, .. }) = a
            .items
            .iter_mut()
            .rev()
            .find(|i| matches!(i, Item::Operation { outcome, .. } if outcome.is_empty()))
        {
            *outcome = match &result {
                Ok(Response::Exec(r)) => match (r.timed_out, r.exit_code) {
                    (true, _) => tr("超时").to_string(),
                    (_, Some(0)) => tr("完成").to_string(),
                    (_, Some(code)) => format!("{} {code}", tr("退出码")),
                    _ => tr("已终止").to_string(),
                },
                Ok(_) => tr("完成").to_string(),
                Err(e) => e.clone(),
            };
        }
        if let Some(h) = &a.handle {
            h.send(Command::Remote { ticket, result });
        }
    }

    /// 每帧处理 agent 发来的事件
    pub fn poll_assistant(&mut self) -> Option<std::time::Duration> {
        while let Ok(event) = self.assistant.events.try_recv() {
            self.assistant_event(event);
        }
        None
    }

    fn assistant_event(&mut self, event: Event) {
        let a = &mut self.assistant;
        match event {
            Event::Ready => {
                a.status = Status::Ready;
                if let (Some((text, parts)), Some(h)) = (a.queued.take(), &a.handle) {
                    h.send(Command::Prompt { text, parts });
                    a.status = Status::Busy;
                }
            }
            Event::Options {
                modes,
                mode,
                config,
            } => {
                a.modes = modes;
                a.mode = mode;
                a.config = config;
            }
            Event::Mode(mode) => a.mode = mode,
            Event::Config(config) => a.config = config,
            Event::Commands(commands) => a.commands = commands,
            Event::Usage { used, size } => a.usage = Some((used, size)),
            // 处理中产生的预测已经过时
            Event::Suggestion(text) => {
                a.suggestion = text.filter(|_| a.status != Status::Busy);
            }
            Event::Text(t) => match a.items.last_mut() {
                Some(Item::Agent(s)) => s.push_str(&t),
                _ => a.items.push(Item::Agent(t)),
            },
            Event::Thought(t) => match a.items.last_mut() {
                Some(Item::Thought(s)) => s.push_str(&t),
                _ => a.items.push(Item::Thought(t)),
            },
            Event::Tool {
                id,
                title,
                kind,
                status,
            } => {
                let existing = a
                    .items
                    .iter_mut()
                    .find(|i| matches!(i, Item::Tool { id: x, .. } if *x == id));
                match existing {
                    Some(Item::Tool {
                        title: t,
                        kind: k,
                        status: s,
                        ..
                    }) => {
                        for (slot, new) in [(t, title), (k, kind), (s, status)] {
                            if !new.is_empty() {
                                *slot = new;
                            }
                        }
                    }
                    _ => a.items.push(Item::Tool {
                        id,
                        title,
                        kind,
                        status,
                    }),
                }
            }
            Event::Plan(entries) => match a.items.iter_mut().find(|i| matches!(i, Item::Plan(_))) {
                Some(Item::Plan(p)) => *p = entries,
                _ => a.items.push(Item::Plan(entries)),
            },
            Event::Permission {
                ticket,
                title,
                options,
            } => a.permissions.push_back(Permission {
                ticket,
                title,
                options,
            }),
            Event::Remote {
                ticket,
                request,
                summary,
                approval,
            } => {
                if !approval || a.allow_session || a.credits > 0 {
                    if approval && !a.allow_session {
                        a.credits -= 1;
                    }
                    self.assistant_run(ticket, summary, request);
                } else {
                    a.approvals.push_back(Approval {
                        ticket,
                        summary,
                        request,
                    });
                }
            }
            Event::AuthRequired(methods) => {
                a.status = Status::Ready;
                a.auth = Some(AuthPrompt {
                    methods,
                    running: false,
                    log: Vec::new(),
                    error: None,
                });
            }
            Event::LoginOutput(line) => {
                if let Some(auth) = &mut a.auth {
                    auth.log.push(line);
                    let extra = auth.log.len().saturating_sub(8);
                    auth.log.drain(..extra);
                }
            }
            Event::LoginDone(result) => match result {
                Ok(()) => self.assistant_retry(),
                Err(e) => {
                    if let Some(auth) = &mut a.auth {
                        auth.running = false;
                        auth.error = Some(e);
                    }
                }
            },
            Event::Done(reason) => {
                a.status = Status::Ready;
                if reason == "cancelled" {
                    a.items.push(Item::Note(tr("已停止").into()));
                }
            }
            Event::Error(e) => {
                a.items.push(Item::Note(e));
                if a.status == Status::Starting {
                    a.handle = None;
                    a.status = Status::Idle;
                    a.queued = None;
                }
            }
            Event::Exited(detail) => {
                a.handle = None;
                a.status = Status::Idle;
                a.queued = None;
                let note = if detail.is_empty() {
                    tr("AI 助手已退出").to_string()
                } else {
                    format!("{}\n{detail}", tr("AI 助手已退出"))
                };
                a.items.push(Item::Note(note));
            }
        }
    }

    pub fn save_agents(&mut self, list: Vec<AgentConfig>) {
        match agents::save(&list) {
            Ok(()) => self.assistant.set_agents(list),
            Err(e) => self.toast(ToastKind::Error, format!("{e:#}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("v8-attach-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn files_become_image_or_text_attachments() {
        let dir = temp_dir();
        let png = dir.join("shot.PNG");
        let image = image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]));
        image
            .save_with_format(&png, image::ImageFormat::Png)
            .unwrap();
        let att = read_attachment(&png).unwrap();
        assert_eq!(att.name, "shot.PNG");
        assert!(matches!(att.part, Part::Image(i) if i.mime == "image/png" && !i.data.is_empty()));

        let log = dir.join("error.log");
        std::fs::write(&log, "line 1\n行 2\n").unwrap();
        let att = read_attachment(&log).unwrap();
        assert!(
            matches!(&att.part, Part::File { name, text } if name == "error.log" && text.contains("行 2"))
        );

        // 二进制、过大的文本和文件夹都不接受
        let bin = dir.join("data.bin");
        std::fs::write(&bin, [0u8, 159, 146, 150]).unwrap();
        assert!(read_attachment(&bin).is_err());
        let big = dir.join("big.txt");
        std::fs::write(&big, vec![b'a'; 300 * 1024]).unwrap();
        assert!(read_attachment(&big).is_err());
        assert!(read_attachment(&dir).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clipboard_pixels_are_encoded_as_png() {
        let rgba: Vec<u8> = (0..4 * 3 * 4).map(|i| i as u8).collect();
        let att = png_attachment(4, 3, &rgba).unwrap();
        let Part::Image(image) = att.part else {
            panic!()
        };
        assert_eq!(image.mime, "image/png");
        use base64::Engine as _;
        let png = base64::engine::general_purpose::STANDARD
            .decode(image.data)
            .unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (4, 3));
        assert_eq!(decoded.as_raw(), &rgba);
        // 超大的截图缩小后再发送
        let big = vec![200u8; 3126 * 1786 * 4];
        let att = png_attachment(3126, 1786, &big).unwrap();
        let Part::Image(image) = att.part else {
            panic!()
        };
        let png = base64::engine::general_purpose::STANDARD
            .decode(image.data)
            .unwrap();
        let (w, h) = image::load_from_memory(&png)
            .unwrap()
            .to_rgba8()
            .dimensions();
        assert_eq!((w, h), (2048, 1170));
        // 像素数据与尺寸对不上时报错，不 panic
        assert!(png_attachment(10, 10, &rgba).is_err());
    }
}
