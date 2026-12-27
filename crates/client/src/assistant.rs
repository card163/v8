//! AI 助手的会话状态：对话记录、待确认的操作，以及 agent 与服务器连接之间的衔接。
//!
//! agent 的 `terminal/*`、`fs/*` 请求（[`acp::Event::Remote`]）都经这里转成对 opsd 的调用。
//! 修改服务器的操作默认逐条确认；用户可以选择“本次会话内都允许”。

use crate::acp::{
    self, AuthMethod, Choice, Command, ConfigOption, Event, Image, Part, PermOption, SlashCommand,
};
use crate::agents::{self, AgentConfig};
use crate::app::{Session, Tag, ToastKind};
use crate::history::{self, Saved};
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
    /// 用户消息带的附件：名称与图片预览
    Attachments(Vec<(String, Option<Preview>)>),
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
    /// 在另一台服务器上执行时，目标服务器（拓扑标识）
    pub peer: Option<String>,
}

/// agent 自己发起的权限请求
pub struct Permission {
    pub ticket: u64,
    pub title: String,
    pub options: Vec<PermOption>,
}

/// 图片附件的预览：缩略图和大图共用这张纹理（长边不超过 1280 像素）
#[derive(Clone, PartialEq)]
pub struct Preview {
    pub texture: eframe::egui::TextureHandle,
    pub size: [usize; 2],
}

impl std::fmt::Debug for Preview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Preview({}x{})", self.size[0], self.size[1])
    }
}

/// 待发送的附件
#[derive(Debug, Clone)]
pub struct Attachment {
    pub name: String,
    pub part: Part,
    /// 图片附件才有
    pub preview: Option<Preview>,
}

const PREVIEW_SIDE: u32 = 1280;

/// 生成预览纹理；没有界面上下文时（测试）不生成
fn make_preview(
    ctx: Option<&eframe::egui::Context>,
    name: &str,
    image: &image::RgbaImage,
) -> Option<Preview> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let ctx = ctx?;
    let (w, h) = image.dimensions();
    let small;
    let image = if w.max(h) > PREVIEW_SIDE {
        let scale = PREVIEW_SIDE as f32 / w.max(h) as f32;
        small = image::imageops::resize(
            image,
            ((w as f32 * scale) as u32).max(1),
            ((h as f32 * scale) as u32).max(1),
            image::imageops::FilterType::Triangle,
        );
        &small
    } else {
        image
    };
    let size = [image.width() as usize, image.height() as usize];
    let color = eframe::egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw());
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let texture = ctx.load_texture(
        format!("attachment-{id}-{name}"),
        color,
        eframe::egui::TextureOptions::LINEAR,
    );
    Some(Preview { texture, size })
}

const MAX_IMAGE: u64 = 5 * 1024 * 1024;
const MAX_TEXT_FILE: u64 = 200 * 1024;
const MAX_SIDE: usize = 2048;

/// 读取一个本地文件作为附件
fn read_attachment(
    path: &std::path::Path,
    ctx: Option<&eframe::egui::Context>,
) -> Result<Attachment, String> {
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
        let decoded = image::load_from_memory(&bytes)
            .map_err(|_| tr("无法识别图片格式").to_string())?
            .to_rgba8();
        let preview = make_preview(ctx, &name, &decoded);
        return Ok(Attachment {
            name,
            part: Part::Image(Image {
                mime: mime.into(),
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
            }),
            preview,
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
            preview: None,
        }),
        _ => Err(tr("只支持图片和 UTF-8 文本文件").into()),
    }
}

/// egui 给出的粘贴图片（预乘 alpha）转成 PNG 附件
fn color_image_attachment(
    image: &eframe::egui::ColorImage,
    ctx: Option<&eframe::egui::Context>,
) -> Result<Attachment, String> {
    let rgba: Vec<u8> = image
        .pixels
        .iter()
        .flat_map(|p| p.to_srgba_unmultiplied())
        .collect();
    png_attachment(image.size[0], image.size[1], &rgba, ctx)
}

/// 剪贴板里的原始像素（RGBA）编码成 PNG 附件
fn png_attachment(
    width: usize,
    height: usize,
    rgba: &[u8],
    ctx: Option<&eframe::egui::Context>,
) -> Result<Attachment, String> {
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
    let name = format!("{}.png", tr("剪贴板图片"));
    let preview = make_preview(ctx, &name, &image);
    Ok(Attachment {
        name,
        part: Part::Image(Image {
            mime: "image/png".into(),
            data: base64::engine::general_purpose::STANDARD.encode(png),
        }),
        preview,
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
    /// 对话轮次：每次重置加一，跨服务器调用的迟到结果据此丢弃
    pub(crate) epoch: u64,
    /// 当前对话在历史记录里的编号与创建时间；还没有用户消息时为空
    conv_id: Option<String>,
    conv_created: u64,
    /// 从历史恢复的对话：随下一条消息交给 agent 的前情
    resume: Option<String>,
    /// 记录有改动，等 agent 不忙时写入磁盘
    dirty: bool,
    /// agent 起的会话标题；没有时用第一条消息
    title: Option<String>,
    /// 正在让 agent 给对话起标题：已收到的回复；这一轮不显示在对话里
    title_turn: Option<String>,
    title_tried: bool,
    /// 右侧历史面板：是否展开、会话列表、等待二次确认删除的会话
    pub history_open: bool,
    pub records: Vec<history::Meta>,
    pub records_loaded: bool,
    pub confirm_delete: Option<String>,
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
    /// 正在查看的大图：名称与预览
    pub viewing: Option<(String, Preview)>,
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
            epoch: 0,
            conv_id: None,
            conv_created: 0,
            resume: None,
            dirty: false,
            title: None,
            title_turn: None,
            title_tried: false,
            history_open: true,
            records: Vec::new(),
            records_loaded: false,
            confirm_delete: None,
            auth: None,
            last_prompt: None,
            modes: Vec::new(),
            mode: String::new(),
            config: Vec::new(),
            commands: Vec::new(),
            usage: None,
            suggestion: None,
            attachments: Vec::new(),
            viewing: None,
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

    /// 当前对话在历史里的编号
    pub fn current_conversation(&self) -> Option<&str> {
        self.conv_id.as_deref()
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
        self.epoch += 1;
        self.handle = None;
        self.status = Status::Idle;
        self.items.clear();
        self.conv_id = None;
        self.resume = None;
        self.dirty = false;
        self.title = None;
        self.title_turn = None;
        self.title_tried = false;
        self.confirm_delete = None;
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

/// 告诉 agent 它操作的是哪台服务器，以及所有已添加服务器的角色与关系
fn context(s: &Session) -> String {
    let current = format!("{}@{}", s.username, s.address);
    let mut text = format!(
        "You are assisting a system administrator through the V8 ops client. \
         This conversation is connected to the server {user}@{address} (Linux), the default target. \
         Work ONLY on servers managed by V8, never on the local computer. Use the tools of the \
         \"v8\" MCP server (exec, read_file, write_file) for every command and every file read or \
         write: they run on the remote server as root. Each tool takes an optional `server` \
         argument to act on another server; call list_servers to see all servers and how they \
         relate. When you learn something durable about a server or how servers relate (role, \
         services, upstreams, replication), save it with update_topology (never secrets). Do not use any local shell or file tool even if one is available, and ignore the \
         local working directory; use absolute remote paths. Inspect before changing things, \
         explain destructive or irreversible actions before running them, and keep commands \
         non-interactive. When a task spans several servers, plan the order using the \
         relationships below (for example check dependencies before restarting a service, and \
         touch production servers last and with extra care). Always say which server each command \
         ran on. Reply in the same language the administrator writes in.\n\n",
        user = s.username,
        address = s.address
    );
    text.push_str(&s.topology.render(&s.known, &current));
    text
}

/// 取回复的第一行，去掉引号、编号和结尾标点
fn clean_title(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line
        .trim_start_matches(|c: char| c == '#' || c == '*' || c.is_whitespace())
        .trim_start_matches(['"', '\'', '“', '‘', '「', '《'])
        .trim_end_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '”' | '’' | '」' | '》' | '*' | '。' | '.' | '，' | ','
                )
        });
    let line = line
        .strip_prefix("标题：")
        .or_else(|| line.strip_prefix("Title:"))
        .unwrap_or(line)
        .trim();
    if line.is_empty() {
        return None;
    }
    let mut title: String = line.chars().take(40).collect();
    if line.chars().count() > 40 {
        title.push('…');
    }
    Some(title)
}

fn saved_item(item: &Item) -> Saved {
    match item {
        Item::User(t) => Saved::User(t.clone()),
        Item::Agent(t) => Saved::Agent(t.clone()),
        Item::Thought(t) => Saved::Thought(t.clone()),
        Item::Tool {
            id,
            title,
            kind,
            status,
        } => Saved::Tool {
            id: id.clone(),
            title: title.clone(),
            kind: kind.clone(),
            status: status.clone(),
        },
        Item::Plan(p) => Saved::Plan(p.clone()),
        Item::Operation { summary, outcome } => Saved::Operation {
            summary: summary.clone(),
            outcome: outcome.clone(),
        },
        Item::Note(t) => Saved::Note(t.clone()),
        Item::Attachments(list) => {
            Saved::Attachments(list.iter().map(|(n, _)| n.clone()).collect())
        }
    }
}

fn restored_item(item: Saved) -> Item {
    match item {
        Saved::User(t) => Item::User(t),
        Saved::Agent(t) => Item::Agent(t),
        Saved::Thought(t) => Item::Thought(t),
        Saved::Tool {
            id,
            title,
            kind,
            status,
        } => Item::Tool {
            id,
            title,
            kind,
            // 上次没有结束的工具调用不会再有进展
            status: if status == "in_progress" || status == "pending" {
                "failed".into()
            } else {
                status
            },
        },
        Saved::Plan(p) => Item::Plan(p),
        Saved::Operation { summary, outcome } => Item::Operation {
            summary,
            outcome: if outcome.is_empty() {
                tr("已停止").into()
            } else {
                outcome
            },
        },
        Saved::Note(t) => Item::Note(t),
        Saved::Attachments(names) => {
            Item::Attachments(names.into_iter().map(|n| (n, None)).collect())
        }
    }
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
        if !text.is_empty() {
            a.items.push(Item::User(text.clone()));
        }
        if !attachments.is_empty() {
            a.items.push(Item::Attachments(
                attachments
                    .iter()
                    .map(|att| (att.name.clone(), att.preview.clone()))
                    .collect(),
            ));
        }
        if !text.is_empty() {
            a.history.push(text.clone());
        }
        a.history_pos = None;
        // 从历史恢复的对话：第一条消息带上前情，agent 才知道之前聊过什么
        let sent = match a.resume.take() {
            Some(prev) => format!(
                "Below is the earlier conversation with this administrator, restored from saved \
                 history. Use it as context.\n<history>\n{prev}\n</history>\n\n{text}"
            ),
            None => text,
        };
        let message: Outgoing = (sent, attachments.into_iter().map(|att| att.part).collect());
        a.last_prompt = Some(message.clone());
        a.dirty = true;
        self.assistant_persist();
        let a = &mut self.assistant;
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
        let ctx = self.assistant.repaint.clone();
        match read_attachment(path, ctx.as_ref()) {
            Ok(att) => self.assistant.attachments.push(att),
            Err(e) => self.toast(ToastKind::Error, e),
        }
    }

    /// 剪贴板里是复制的文件（如在 Finder 里复制）时把它们加为附件。
    /// 不是文件时返回 `false`。
    pub fn assistant_paste_files(&mut self) -> bool {
        let Ok(mut clipboard) = arboard::Clipboard::new() else {
            return false;
        };
        match clipboard.get().file_list() {
            Ok(files) if !files.is_empty() => {
                for file in files {
                    self.assistant_attach(&file);
                }
                true
            }
            _ => false,
        }
    }

    /// 粘贴的图片（截图等）加为附件
    pub fn assistant_attach_image(&mut self, image: &eframe::egui::ColorImage) {
        let ctx = self.assistant.repaint.clone();
        match color_image_attachment(image, ctx.as_ref()) {
            Ok(att) => self.assistant.attachments.push(att),
            Err(e) => self.toast(ToastKind::Error, e),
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
            self.assistant_run(
                approval.ticket,
                approval.summary,
                approval.request,
                approval.peer,
            );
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

    fn assistant_run(
        &mut self,
        ticket: u64,
        summary: String,
        request: Request,
        peer: Option<String>,
    ) {
        if peer.is_none() && !self.client.supports(FEATURE_EXEC) {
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
        match peer {
            None => self.send(request, Tag::Assistant(ticket)),
            Some(key) => self.peer_calls.push(crate::peers::Call {
                key,
                epoch: self.assistant.epoch,
                ticket,
                request,
            }),
        }
    }

    /// 解析 agent 指定的服务器：当前连接的返回 `Ok(None)`，其他的返回其拓扑标识与显示名
    fn assistant_target(&self, server: &str) -> Result<Option<(String, String)>, String> {
        let p = crate::topology::resolve(&self.known, server)?;
        let key = crate::topology::key(p);
        if key == format!("{}@{}", self.username, self.address) {
            return Ok(None);
        }
        Ok(Some((key, crate::topology::label(p).to_string())))
    }

    /// 另一台服务器上的操作完成
    pub fn assistant_peer_done(&mut self, done: crate::peers::Done) {
        if done.epoch == self.assistant.epoch {
            self.assistant_reply(done.ticket, done.result);
        }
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
        if self.assistant.dirty && self.assistant.status != Status::Busy {
            self.assistant_persist();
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
            Event::Title(title) => {
                a.title = Some(title);
                a.dirty = true;
            }
            Event::Usage { used, size } => a.usage = Some((used, size)),
            // 处理中产生的预测已经过时
            Event::Suggestion(text) => {
                a.suggestion = text.filter(|_| a.status != Status::Busy);
            }
            Event::Text(t) if a.title_turn.is_some() => {
                if let Some(buf) = &mut a.title_turn {
                    buf.push_str(&t);
                }
            }
            Event::Thought(_) | Event::Tool { .. } if a.title_turn.is_some() => {}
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
            Event::Query { ticket, name, args } => {
                let current = format!("{}@{}", self.username, self.address);
                let result = match name.as_str() {
                    "list_servers" => {
                        Ok(Response::Text(self.topology.render(&self.known, &current)))
                    }
                    "update_topology" => {
                        let known = self.known.clone();
                        let outcome = self.topology.apply_update(&known, &args);
                        if outcome.is_ok() {
                            let mut saved = self.topology.clone();
                            saved.prune(&known);
                            if let Err(e) = crate::topology::save(&saved) {
                                self.toast(
                                    ToastKind::Error,
                                    format!("{}: {e}", tr("无法保存拓扑")),
                                );
                            }
                            self.assistant
                                .items
                                .push(Item::Note(tr("拓扑知识库已更新").into()));
                        }
                        outcome.map(Response::Text)
                    }
                    other => Err(format!("unknown tool: {other}")),
                };
                if let Some(h) = &self.assistant.handle {
                    h.send(Command::Remote { ticket, result });
                }
            }
            Event::Remote {
                ticket,
                request,
                summary,
                approval,
                server,
            } => {
                let (peer, summary) = match server.as_deref().map(|q| self.assistant_target(q)) {
                    None | Some(Ok(None)) => (None, summary),
                    Some(Ok(Some((key, name)))) => (Some(key), format!("[{name}] {summary}")),
                    Some(Err(e)) => {
                        if let Some(h) = &self.assistant.handle {
                            h.send(Command::Remote {
                                ticket,
                                result: Err(e),
                            });
                        }
                        return;
                    }
                };
                let a = &mut self.assistant;
                if !approval || a.allow_session || a.credits > 0 {
                    if approval && !a.allow_session {
                        a.credits -= 1;
                    }
                    self.assistant_run(ticket, summary, request, peer);
                } else {
                    a.approvals.push_back(Approval {
                        ticket,
                        summary,
                        request,
                        peer,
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
                a.dirty = true;
                a.status = Status::Ready;
                if let Some(raw) = a.title_turn.take() {
                    if let Some(title) = clean_title(&raw) {
                        a.title = Some(title);
                    }
                } else if reason == "cancelled" {
                    a.items.push(Item::Note(tr("已停止").into()));
                } else {
                    self.assistant_name_conversation();
                }
            }
            Event::Error(e) => {
                if a.title_turn.take().is_some() {
                    a.status = Status::Ready;
                    return;
                }
                a.items.push(Item::Note(e));
                if a.status == Status::Starting {
                    a.handle = None;
                    a.status = Status::Idle;
                    a.queued = None;
                }
            }
            Event::Exited(detail) => {
                a.title_turn = None;
                a.dirty = true;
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

    /// 第一轮回复结束后，让 agent 用一句话概括对话作标题（只问一次；agent 自己给了标题就不问）
    fn assistant_name_conversation(&mut self) {
        let a = &mut self.assistant;
        let has_reply = a.items.iter().any(|i| matches!(i, Item::Agent(_)));
        if a.title.is_some() || a.title_tried || !has_reply || a.status != Status::Ready {
            return;
        }
        let Some(h) = &a.handle else {
            return;
        };
        a.title_tried = true;
        a.title_turn = Some(String::new());
        a.status = Status::Busy;
        h.send(Command::Prompt {
            text: "Write a short title for this conversation so the administrator can find it \
                   later: at most 20 characters, in the language the administrator used, no \
                   quotes, no trailing punctuation. Do not use any tools. Reply with the title \
                   only."
                .into(),
            parts: Vec::new(),
        });
    }

    /// 记录用的服务器标识
    fn history_key(&self) -> String {
        format!("{}@{}", self.username, self.address)
    }

    /// 把当前对话写入历史；没有用户消息的对话不保存
    pub fn assistant_persist(&mut self) {
        let key = self.history_key();
        let a = &mut self.assistant;
        a.dirty = false;
        let items: Vec<Saved> = a.items.iter().map(saved_item).collect();
        if !items.iter().any(|i| matches!(i, Saved::User(_))) {
            return;
        }
        let now = history::now();
        if a.conv_id.is_none() {
            a.conv_id = Some(history::new_id());
            a.conv_created = now;
        }
        let record = history::Record {
            id: a.conv_id.clone().unwrap_or_default(),
            title: a.title.clone().unwrap_or_else(|| history::title_of(&items)),
            agent: a.selected.clone(),
            created: a.conv_created,
            updated: now,
            items,
        };
        let result = history::save(&key, &record);
        a.records_loaded = false;
        if let Err(e) = result {
            self.toast(ToastKind::Error, format!("{}: {e}", tr("无法保存会话记录")));
        }
    }

    /// 刷新右侧的会话列表
    pub fn assistant_refresh_records(&mut self) {
        let key = self.history_key();
        self.assistant.records = history::list(&key);
        self.assistant.records_loaded = true;
    }

    /// 开始新对话：先保存当前的，再结束会话
    pub fn assistant_new_chat(&mut self) {
        self.assistant_cancel();
        if self.assistant.dirty || self.assistant.conv_id.is_some() {
            self.assistant_persist();
        }
        self.assistant.reset();
    }

    /// 打开历史里的一段对话：显示原来的记录，下一条消息会把前情交给 agent
    pub fn assistant_open(&mut self, id: &str) {
        let key = self.history_key();
        let Some(record) = history::load(&key, id) else {
            self.toast(ToastKind::Error, tr("无法读取这段会话记录").to_string());
            self.assistant_refresh_records();
            return;
        };
        self.assistant_new_chat();
        let a = &mut self.assistant;
        a.resume = Some(history::transcript(&record.items)).filter(|t| !t.is_empty());
        a.history = record
            .items
            .iter()
            .filter_map(|i| match i {
                Saved::User(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        a.items = record.items.into_iter().map(restored_item).collect();
        a.title = Some(record.title).filter(|t| !t.is_empty());
        a.conv_id = Some(record.id);
        a.conv_created = record.created;
        if let Some(agent) = record.agent {
            if a.agents.iter().any(|x| x.id == agent) {
                a.selected = Some(agent);
            }
        }
    }

    pub fn assistant_delete_record(&mut self, id: &str) {
        let key = self.history_key();
        history::delete(&key, id);
        // 删掉的是正在进行的对话：之后不再写回
        if self.assistant.conv_id.as_deref() == Some(id) {
            self.assistant_cancel();
            self.assistant.reset();
        }
        self.assistant.confirm_delete = None;
        self.assistant_refresh_records();
    }

    pub fn save_agents(&mut self, list: Vec<AgentConfig>) {
        match agents::save(&list) {
            Ok(()) => {
                // 代理服务用的是启动时的 agent 列表
                self.acp_proxy.lock().unwrap().agents_changed(&list);
                if let Some(bridge) = &self.cli_bridge {
                    bridge.set_agents(&list);
                }
                self.assistant.set_agents(list);
            }
            Err(e) => self.toast(ToastKind::Error, format!("{e:#}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_are_cleaned_up() {
        assert_eq!(
            clean_title("\n“排查 nginx 502”。\n其他").as_deref(),
            Some("排查 nginx 502")
        );
        assert_eq!(
            clean_title("## Title: Fix disk").as_deref(),
            Some("Fix disk")
        );
        assert_eq!(clean_title("  \n "), None);
    }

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
        let att = read_attachment(&png, None).unwrap();
        assert_eq!(att.name, "shot.PNG");
        assert!(matches!(att.part, Part::Image(i) if i.mime == "image/png" && !i.data.is_empty()));

        let log = dir.join("error.log");
        std::fs::write(&log, "line 1\n行 2\n").unwrap();
        let att = read_attachment(&log, None).unwrap();
        assert!(
            matches!(&att.part, Part::File { name, text } if name == "error.log" && text.contains("行 2"))
        );

        // 二进制、过大的文本和文件夹都不接受
        let bin = dir.join("data.bin");
        std::fs::write(&bin, [0u8, 159, 146, 150]).unwrap();
        assert!(read_attachment(&bin, None).is_err());
        let big = dir.join("big.txt");
        std::fs::write(&big, vec![b'a'; 300 * 1024]).unwrap();
        assert!(read_attachment(&big, None).is_err());
        assert!(read_attachment(&dir, None).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn image_attachments_get_a_downscaled_preview() {
        let ctx = eframe::egui::Context::default();
        let none = png_attachment(2, 2, &[255u8; 16], None).unwrap();
        assert!(none.preview.is_none());
        let small = png_attachment(2, 2, &[255u8; 16], Some(&ctx)).unwrap();
        assert_eq!(small.preview.unwrap().size, [2, 2]);
        // 大图的预览长边缩到 1280，附件本身（发给模型的）仍按 2048 上限处理
        let big = vec![120u8; 3000 * 1500 * 4];
        let att = png_attachment(3000, 1500, &big, Some(&ctx)).unwrap();
        assert_eq!(att.preview.unwrap().size, [1280, 640]);
        // 文本文件没有预览
        let dir = temp_dir();
        let log = dir.join("a.log");
        std::fs::write(&log, "x").unwrap();
        assert!(read_attachment(&log, Some(&ctx)).unwrap().preview.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pasted_color_images_become_png_attachments() {
        let image = eframe::egui::ColorImage::new(
            [3, 2],
            vec![eframe::egui::Color32::from_rgb(10, 20, 30); 6],
        );
        let att = color_image_attachment(&image, None).unwrap();
        let Part::Image(img) = att.part else { panic!() };
        use base64::Engine as _;
        let png = base64::engine::general_purpose::STANDARD
            .decode(img.data)
            .unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (3, 2));
        assert_eq!(decoded.get_pixel(0, 0).0, [10, 20, 30, 255]);
    }

    #[test]
    fn clipboard_pixels_are_encoded_as_png() {
        let rgba: Vec<u8> = (0..4 * 3 * 4).map(|i| i as u8).collect();
        let att = png_attachment(4, 3, &rgba, None).unwrap();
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
        let att = png_attachment(3126, 1786, &big, None).unwrap();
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
        assert!(png_attachment(10, 10, &rgba, None).is_err());
    }
}
