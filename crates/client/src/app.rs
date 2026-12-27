//! 应用状态：连接生命周期与请求/响应分发。界面绘制在 `ui` 模块。

use crate::panes::{Content, Dock};
use crate::profiles::{self, Profile};
use crate::transfer::Transfers;
use crate::ui::files::FileEditor;
use crate::ui::sites::SiteEditor;
use crate::ui::{self, Modal, Views};
use anyhow::Result;
use eframe::egui;
use ops_client::i18n::tr;
use ops_client::i18n::{self, Lang};
use ops_client::net::{self, Client, Event};
use ops_client::tf;
use ops_proto::{
    CertInfo, JobList, LogChunk, PackageAction, ProxySettings, Request, Response, Run, Schedule,
    Service, ServiceStatus, SiteSummary, Software, SoftwareList, SoftwareLog, SoftwareTask,
    SystemInfo, TaskState, WebServer,
};
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

const MAX_TOASTS: usize = 4;
pub const SUCCESS_TOAST: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Overview,
    Web,
    Database,
    Docker,
    Certs,
    Cron,
    Software,
    Files,
    Assistant,
    Cloud,
}

/// 可加载的数据区
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot {
    System,
    WebFiles,
    Databases,
    DbUsers,
    DbBackups,
    DbProcesses,
    Containers,
    Images,
    Stats,
    Volumes,
    Networks,
    Certs,
    CronEntries,
    Jobs,
    Runs,
    Report,
    Software,
    Sites,
    Files,
    Trash,
    Settings,
    Storage,
}

/// 收到响应后的处理方式
pub enum Tag {
    Load(Slot),
    /// AI 助手请求的服务器操作，值为 agent 一侧的票据
    Assistant(u64),
    /// 修改类操作：提示结果并刷新相关数据。`target` 用于禁用对应的按钮。
    Action {
        target: String,
        label: String,
        refresh: Vec<Slot>,
    },
    /// 对话框提交：成功才关闭，失败在对话框内显示原因
    Submit {
        pane: u64,
        label: String,
        refresh: Vec<Slot>,
    },
    /// 在查看器中展示文本
    Output {
        title: String,
        request: Request,
    },
    /// 任务日志的下一段
    Log(i64),
    /// 任务编辑框中的触发时间预览
    Preview {
        pane: u64,
        schedule: Schedule,
    },
    /// 软件变更预览，返回后请用户确认
    Plan {
        software: Software,
        action: PackageAction,
    },
    /// 软件任务队列
    Queue,
    /// 软件任务日志的下一段
    TaskLog,
    /// 上传或下载的一个数据块
    Transfer(u64),
    /// 在线升级服务端的某一步
    Upgrade(crate::upgrade::Step),
    /// 不关心结果
    Ignore,
    /// 读取待编辑的文本文件
    FileText(String),
    /// 图片预览的下一块数据
    Image(String),
    FileSave(String),
    /// 目录大小
    FileSize(String),
    /// 文件夹选择栏的目录列表
    Picker(String),
    /// 选择栏中新建文件或文件夹
    PickerCreate(String),
    /// 读取站点设置
    Site(String),
    /// 保存站点设置
    SiteSave(String),
    SiteLog {
        path: String,
        error: bool,
    },
    Editor(WebServer, String),
    Saved {
        path: String,
        content: String,
    },
}

pub enum Intent {
    Send {
        request: Request,
        target: String,
        refresh: Vec<Slot>,
    },
    /// 放弃编辑器中未保存的修改，随后打开另一个文件
    Discard(Option<String>),
    /// 放弃未保存的修改并切换 Web 服务器
    SwitchServer(WebServer),
    Logout,
    Quit,
    /// 覆盖同名文件上传：(本地路径, 远端路径, 大小)
    Upload(Vec<(std::path::PathBuf, String, u64)>),
    /// 放弃面板中已填写的内容并关闭
    ClosePane(u64),
    /// 关闭除指定面板外的全部面板
    CloseOthers(Option<u64>),
}

pub struct Confirm {
    pub title: String,
    pub body: String,
    /// 确认按钮文字，应说明具体动作
    pub verb: String,
    /// 高风险操作需要输入该内容才能确认
    pub require: Option<String>,
    pub typed: String,
    pub intent: Intent,
}

impl Confirm {
    pub fn new(
        title: impl Into<String>,
        body: impl Into<String>,
        verb: impl Into<String>,
        intent: Intent,
    ) -> Self {
        Confirm {
            title: title.into(),
            body: body.into(),
            verb: verb.into(),
            require: None,
            typed: String::new(),
            intent,
        }
    }

    pub fn require(mut self, text: impl Into<String>) -> Self {
        self.require = Some(text.into());
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ToastKind {
    Success,
    Warning,
    Error,
}

/// 保存在本机的历史通知
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Notice {
    pub at: i64,
    pub kind: ToastKind,
    pub server: String,
    pub message: String,
    pub detail: Option<String>,
}

const MAX_NOTICES: usize = 100;
const MAX_NOTICE_DETAIL: usize = 4 * 1024;

/// 从命令输出中取通知标题和详情。certbot 等命令的输出常以空行或分隔线开头，需要跳过。
fn headline(full: &str) -> (String, Option<String>) {
    let mut lines = full
        .lines()
        .map(str::trim)
        .filter(|l| l.chars().any(char::is_alphanumeric));
    let mut first = lines.next().unwrap_or(tr("操作完成")).to_string();
    // 首行只是引导语时带上下一行，否则看不出原因
    if first.ends_with([':', '：']) {
        first.push_str(lines.next().unwrap_or(""));
    }
    let body = full.trim_matches(['\r', '\n']);
    let detail = (body.lines().count() > 1).then(|| body.to_string());
    (first, detail)
}

/// 旧版本保存过标题为空的通知，读取时用详情补上
fn repair(mut notices: Vec<Notice>) -> Vec<Notice> {
    for n in &mut notices {
        if n.message.trim().is_empty() {
            n.message = headline(n.detail.as_deref().unwrap_or("")).0;
        }
    }
    notices
}

pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub message: String,
    pub detail: Option<String>,
    pub since: Instant,
}

/// 文本查看器
pub struct Output {
    pub title: String,
    pub text: String,
    /// 可重新执行以刷新内容的只读请求
    pub refresh: Option<Request>,
    pub filter: String,
}

/// 正在查看的任务日志
pub struct LogView {
    pub run_id: i64,
    pub run: Option<Run>,
    pub text: String,
    pub offset: u64,
    pub complete: bool,
    pub utc_offset: i32,
    pub filter: String,
    /// 下一次读取的时间
    pub due: Instant,
}

impl LogView {
    pub fn title(&self) -> String {
        match &self.run {
            Some(run) => format!("{} #{}", run.job_name, run.id),
            None => tf!("记录 #{}", self.run_id),
        }
    }
}

/// 软件任务队列面板
#[derive(Default)]
pub struct TaskPanel {
    /// 用户点选的任务；未点选时跟随正在执行的任务
    pub selected: Option<u64>,
    /// `text` 属于哪个任务
    pub loaded: Option<u64>,
    pub text: String,
    offset: u64,
    complete: bool,
    due: Option<Instant>,
}

impl TaskPanel {
    /// 应当显示哪个任务的日志
    pub fn target(&self, tasks: &[SoftwareTask]) -> Option<u64> {
        let exists = |id: &u64| tasks.iter().any(|t| t.id == *id);
        self.selected.filter(exists).or_else(|| {
            tasks
                .iter()
                .find(|t| t.state == TaskState::Running)
                .or_else(|| tasks.iter().max_by_key(|t| t.id))
                .map(|t| t.id)
        })
    }

    fn show_task(&mut self, id: u64) {
        if self.loaded != Some(id) {
            *self = TaskPanel {
                selected: self.selected,
                loaded: Some(id),
                ..TaskPanel::default()
            };
        }
    }

    fn append(&mut self, chunk: SoftwareLog) {
        if self.loaded != Some(chunk.task.id) {
            return;
        }
        let idle = chunk.data.is_empty();
        self.text.push_str(&chunk.data);
        trim_log(&mut self.text);
        self.offset = chunk.next_offset;
        self.complete = idle && chunk.task.state.finished();
        let delay = if idle { 1000 } else { 200 };
        self.due = Some(Instant::now() + Duration::from_millis(delay));
    }
}

fn trim_log(text: &mut String) {
    if text.len() > LOG_VIEW_CAP {
        let mut cut = text.len() - LOG_VIEW_CAP;
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        text.drain(..cut);
    }
}

/// 软件队列有未完成任务时的刷新间隔
const QUEUE_EVERY: Duration = Duration::from_secs(2);

/// 与上次相比新结束的任务。`known` 为 `None` 表示首次读取，不提示历史任务。
fn newly_finished<'a>(
    known: Option<&[SoftwareTask]>,
    tasks: &'a [SoftwareTask],
) -> Vec<&'a SoftwareTask> {
    let Some(known) = known else {
        return Vec::new();
    };
    let newest = known.iter().map(|t| t.id).max().unwrap_or(0);
    tasks
        .iter()
        .filter(|t| t.state.finished() && t.state != TaskState::Cancelled)
        .filter(|t| match known.iter().find(|k| k.id == t.id) {
            Some(before) => !before.state.finished(),
            // 两次读取之间提交并完成
            None => t.id > newest,
        })
        .collect()
}

/// 日志视图保留的最大字节数
const LOG_VIEW_CAP: usize = 2 * 1024 * 1024;
/// 有任务在执行时列表的刷新间隔
const FOLLOW_EVERY: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct Editor {
    pub path: String,
    pub content: String,
    pub original: String,
}

impl Editor {
    pub fn dirty(&self) -> bool {
        self.content != self.original
    }
}

/// 一次成功登录后的全部状态，断开时整体丢弃
pub struct Session {
    pub client: Client,
    pub address: String,
    pub username: String,
    /// 服务器名称与色标，用于没有头像时的图标
    pub name: String,
    /// 服务器所属分组（可为空）
    pub group: String,
    pub color: u8,
    /// 账户头像（裁剪后的图片）与它的纹理
    pub assistant: crate::assistant::Assistant,
    /// 在线升级服务端
    pub upgrade: crate::upgrade::Upgrade,
    /// 客户端在线更新
    pub client_update: crate::client_update::ClientUpdate,
    /// ACP 代理服务：把本机 agent 提供给其他客户端
    pub acp_proxy: crate::acp_proxy::Shared,
    /// 命令行工具的授权服务（启动失败时为空）
    pub cli_bridge: Option<crate::cli_bridge::Handle>,
    pub avatar: Option<egui::ColorImage>,
    avatar_texture: Option<egui::TextureHandle>,
    pub fingerprint: String,
    pub page: Page,
    pub pending: HashMap<u64, Tag>,
    pub data: HashMap<Slot, Response>,
    /// 最近一次读取失败的原因
    pub errors: HashMap<Slot, String>,
    pub web_server: WebServer,
    pub editor: Option<Editor>,
    pub views: Views,
    /// 正在选择文件夹
    pub picker: Option<ui::picker::Picker>,
    /// 选好、尚未被表单取走的目录
    pub picked: Option<(ui::picker::Target, String)>,
    /// 上传与下载
    pub transfers: Transfers,
    /// 软件任务队列与历史
    pub tasks: Vec<SoftwareTask>,
    tasks_loaded: bool,
    queue_due: Instant,
    /// 右侧面板
    pub dock: Dock,
    /// 正在绘制的面板编号与它的提交错误
    pub pane_id: u64,
    pub pane_error: Option<String>,
    pub toasts: Vec<Toast>,
    next_toast: u64,
    /// 按时间先后
    pub notices: Vec<Notice>,
    pub unread: usize,
    notices_changed: bool,
    followed: Instant,
    pub confirm: Option<Confirm>,
    /// 用户请求退出登录或关闭窗口
    pub logout: bool,
    /// 右侧的账号切换面板是否展开
    pub switcher_open: bool,
    /// 退出登录后要切换到的已保存服务器（`profiles` 序号）
    pub switch_to: Option<usize>,
    /// 切换后停在登录页（编辑服务器信息），不自动登录
    pub switch_edit: bool,
    pub quit: bool,
    /// 已添加的全部服务器（登录时的快照），助手据此解析 `server` 参数
    pub known: Vec<Profile>,
    /// 服务器拓扑：角色与相互关系，随对话交给 AI 助手
    pub topology: crate::topology::Topology,
    pub topology_view: ui::topology::State,
    /// 助手要在其他服务器上执行的调用，由 `App` 取走并经 `peers::Hub` 发出
    pub peer_calls: Vec<crate::peers::Call>,
}

impl Session {
    fn new(
        client: Client,
        profile: &Profile,
        known: Vec<Profile>,
        acp_proxy: crate::acp_proxy::Shared,
        cli_bridge: Option<crate::cli_bridge::Handle>,
    ) -> Self {
        let mut topology = crate::topology::load();
        topology.prune(&known);
        Session {
            known,
            topology,
            topology_view: ui::topology::State::default(),
            peer_calls: Vec::new(),
            client,
            address: profile.address.clone(),
            username: profile.username.clone(),
            name: profile.name.clone(),
            group: profile.group.clone(),
            color: profile.color,
            assistant: crate::assistant::Assistant::new(),
            upgrade: crate::upgrade::Upgrade::new(),
            client_update: crate::client_update::ClientUpdate::new(),
            acp_proxy,
            cli_bridge,
            avatar: crate::avatar::load(&profile.address, &profile.username),
            avatar_texture: None,
            fingerprint: profile.fingerprint.clone(),
            page: Page::Overview,
            pending: HashMap::new(),
            data: HashMap::new(),
            errors: HashMap::new(),
            web_server: WebServer::Nginx,
            editor: None,
            views: Views::default(),
            picker: None,
            picked: None,
            transfers: Transfers::default(),
            tasks: Vec::new(),
            tasks_loaded: false,
            queue_due: Instant::now(),
            dock: Dock::default(),
            pane_id: 0,
            pane_error: None,
            toasts: Vec::new(),
            next_toast: 0,
            notices: repair(profiles::load_notices()),
            unread: 0,
            notices_changed: false,
            followed: Instant::now(),
            confirm: None,
            logout: false,
            switcher_open: false,
            switch_to: None,
            switch_edit: false,
            quit: false,
        }
    }

    pub fn send(&mut self, request: Request, tag: Tag) {
        let id = self.client.call(request);
        self.pending.insert(id, tag);
    }

    /// 执行一个修改操作
    pub fn act(&mut self, request: Request, target: impl Into<String>, refresh: Vec<Slot>) {
        let tag = Tag::Action {
            target: target.into(),
            label: ui::format::describe(&request),
            refresh,
        };
        self.send(request, tag);
    }

    pub fn busy(&self, target: &str) -> bool {
        self.pending
            .values()
            .any(|t| matches!(t, Tag::Action { target: x, .. } if x == target))
    }

    /// 正在进行的修改操作
    pub fn running(&self) -> Vec<&str> {
        let mut list: Vec<(&u64, &str)> = self
            .pending
            .iter()
            .filter_map(|(id, t)| match t {
                Tag::Action { label, .. } | Tag::Submit { label, .. } => Some((id, label.as_str())),
                Tag::Saved { .. } => Some((id, tr("保存配置"))),
                Tag::Output { title, .. } => Some((id, title.as_str())),
                _ => None,
            })
            .collect();
        list.sort();
        list.into_iter().map(|(_, l)| l).collect()
    }

    pub fn output(&mut self, title: impl Into<String>, request: Request) {
        let tag = Tag::Output {
            title: title.into(),
            request: request.clone(),
        };
        self.send(request, tag);
    }

    pub fn open_modal(&mut self, modal: Modal) {
        self.dock.open(modal.key(), Content::Form(Box::new(modal)));
    }

    /// 提交当前面板中的表单
    pub fn submit(&mut self, request: Request, refresh: Vec<Slot>) {
        self.pane_error = None;
        let tag = Tag::Submit {
            pane: self.pane_id,
            label: ui::format::describe(&request),
            refresh,
        };
        self.send(request, tag);
    }

    pub fn submitting(&self) -> bool {
        self.pending
            .values()
            .any(|t| matches!(t, Tag::Submit { pane, .. } if *pane == self.pane_id))
    }

    /// 关闭面板；表单修改过时先确认
    pub fn close_pane(&mut self, id: u64) {
        match self.dock.get_mut(id) {
            Some(pane) if pane.dirty() => {
                let body = tf!("“{}”中已填写的内容将丢失。", pane.title());
                self.dock.active = id;
                self.confirm = Some(Confirm::new(
                    tr("关闭标签？"),
                    body,
                    tr("放弃并关闭"),
                    Intent::ClosePane(id),
                ));
            }
            _ => self.dock.close(id),
        }
    }

    /// 关闭除 `keep` 外的全部面板
    pub fn close_panes(&mut self, keep: Option<u64>) {
        let drafts = self
            .dock
            .panes
            .iter()
            .filter(|p| Some(p.id) != keep && p.dirty())
            .count();
        if drafts > 0 {
            self.confirm = Some(Confirm::new(
                tr("关闭多个标签？"),
                tf!("其中 {} 个标签有尚未提交的内容，关闭后将丢失。", drafts),
                tr("放弃并关闭"),
                Intent::CloseOthers(keep),
            ));
        } else {
            self.discard_panes(keep);
        }
    }

    pub fn discard_panes(&mut self, keep: Option<u64>) {
        let ids: Vec<u64> = self.dock.panes.iter().map(|p| p.id).collect();
        for id in ids {
            if Some(id) != keep {
                self.dock.close(id);
            }
        }
    }

    pub fn open_notices(&mut self) {
        self.dock.open(Some("notices".into()), Content::Notices);
        self.unread = 0;
    }

    /// 有尚未保存或提交的内容
    pub fn unsaved(&self) -> bool {
        self.dirty() || self.dock.has_drafts() || self.transfers.pending() > 0
    }

    pub fn load(&mut self, slot: Slot) {
        // 同一数据区正在加载时不重复请求
        if self.loading(slot) {
            return;
        }
        let request = self.request_for(slot, false);
        self.errors.remove(&slot);
        self.send(request, Tag::Load(slot));
    }

    /// `follow` 表示自动轮询
    fn request_for(&self, slot: Slot, follow: bool) -> Request {
        match slot {
            Slot::System => Request::SystemInfo,
            Slot::WebFiles => Request::WebFiles {
                server: self.web_server,
            },
            Slot::Databases => Request::DbList,
            Slot::DbUsers => Request::DbUsers,
            Slot::DbBackups => Request::DbBackups,
            Slot::DbProcesses => Request::DbProcesses,
            Slot::Containers => Request::DockerContainers,
            Slot::Images => Request::DockerImages,
            Slot::Stats => Request::DockerStats,
            Slot::Volumes => Request::DockerVolumes,
            Slot::Networks => Request::DockerNetworks,
            Slot::Certs => Request::CertList,
            Slot::CronEntries => Request::CronEntries,
            Slot::Jobs => Request::JobList { follow },
            Slot::Runs => Request::RunList {
                job_id: self.views.jobs.run_job.clone(),
                filter: self.views.jobs.run_filter,
                offset: self.views.jobs.run_offset,
                limit: ui::jobs::PAGE_SIZE,
                follow,
            },
            Slot::Report => Request::JobReport {
                days: self.views.jobs.report_days,
            },
            Slot::Software => Request::SoftwareList,
            Slot::Files => self.views.files.request(),
            Slot::Trash => Request::TrashList,
            Slot::Settings => Request::SettingsGet,
            Slot::Storage => Request::StorageList,
            Slot::Sites => Request::SiteList {
                server: self.web_server,
            },
        }
    }

    /// 服务器上设置的默认建站目录
    pub fn site_dir(&self) -> Option<&str> {
        match self.data.get(&Slot::Settings) {
            Some(Response::Settings(s)) => Some(&s.site_dir),
            _ => None,
        }
    }

    pub fn open_transfers(&mut self) {
        self.dock
            .open(Some("files:transfers".into()), Content::Transfers);
    }

    pub fn open_storage(&mut self) {
        self.dock
            .open(Some("files:storage".into()), Content::Storage);
        self.reload(Slot::Storage);
    }

    pub fn open_trash(&mut self) {
        self.dock.open(Some("files:trash".into()), Content::Trash);
        self.reload(Slot::Trash);
    }

    /// 打开文本编辑面板；已打开时只切换过去
    pub fn open_editor(&mut self, path: String) {
        let key = format!("file:{path}");
        let new = self.dock.file_mut(&path).is_none();
        let editor = FileEditor::new(path.clone());
        self.dock.open(Some(key), Content::File(Box::new(editor)));
        if new {
            self.fetch_text(path);
        }
    }

    /// 打开图片预览面板；已打开时只切换过去
    pub fn open_image(&mut self, path: String) {
        let key = format!("image:{path}");
        let new = self.dock.image_mut(&path).is_none();
        let view = crate::ui::files::ImageView::new(path.clone());
        self.dock.open(Some(key), Content::Image(Box::new(view)));
        if new {
            self.fetch_image(path, 0);
        }
    }

    fn fetch_image(&mut self, path: String, offset: u64) {
        let request = Request::FileDownload {
            path: path.clone(),
            offset,
        };
        self.send(request, Tag::Image(path));
    }

    pub fn fetch_text(&mut self, path: String) {
        self.pending
            .retain(|_, t| !matches!(t, Tag::FileText(p) if *p == path));
        let request = Request::FileRead { path: path.clone() };
        self.send(request, Tag::FileText(path));
    }

    pub fn sites(&self) -> &[SiteSummary] {
        match self.data.get(&Slot::Sites) {
            Some(Response::Sites(list)) => list,
            _ => &[],
        }
    }

    /// 打开站点设置面板；已打开时只切换过去
    pub fn open_site(&mut self, path: String) {
        let key = format!("site:{path}");
        let new = self.dock.site_mut(&path).is_none();
        let editor = SiteEditor::new(path.clone());
        self.dock.open(Some(key), Content::Site(Box::new(editor)));
        // 站点设置的分项多、内容宽，默认占满内容区；用面板右上角的按钮可以收回到右侧
        self.dock.maximized = true;
        if new {
            self.fetch_site(path);
        }
        self.load(Slot::Certs);
    }

    pub fn fetch_site(&mut self, path: String) {
        self.pending
            .retain(|_, t| !matches!(t, Tag::Site(p) if *p == path));
        let request = Request::SiteGet {
            server: WebServer::Nginx,
            path: path.clone(),
        };
        self.send(request, Tag::Site(path));
    }

    pub fn software(&self) -> Option<&SoftwareList> {
        match self.data.get(&Slot::Software) {
            Some(Response::Software(list)) => Some(list),
            _ => None,
        }
    }

    pub fn pending_tasks(&self) -> usize {
        self.tasks.iter().filter(|t| !t.state.finished()).count()
    }

    /// 立即重新读取任务队列
    pub fn fetch_queue(&mut self) {
        self.pending.retain(|_, t| !matches!(t, Tag::Queue));
        self.send(Request::SoftwareQueue { follow: false }, Tag::Queue);
    }

    pub fn planning(&self, software: Software) -> bool {
        self.pending
            .values()
            .any(|t| matches!(t, Tag::Plan { software: s, .. } if *s == software))
    }

    pub fn plan(&mut self, software: Software, action: PackageAction) {
        if !self.planning(software) {
            let request = Request::SoftwarePlan { software, action };
            self.send(request, Tag::Plan { software, action });
        }
    }

    pub fn open_tasks(&mut self, select: Option<u64>) {
        self.dock.open(
            Some("software:tasks".into()),
            Content::Tasks(Box::default()),
        );
        if let Some(panel) = self.dock.tasks_mut() {
            panel.selected = select;
        }
        self.fetch_queue();
    }

    fn update_tasks(&mut self, tasks: Vec<SoftwareTask>) {
        let known = self.tasks_loaded.then_some(self.tasks.as_slice());
        let finished: Vec<(ToastKind, String)> = newly_finished(known, &tasks)
            .into_iter()
            .map(|t| {
                let kind = match t.state {
                    TaskState::Success if t.message.contains("未能启动") => ToastKind::Warning,
                    TaskState::Success => ToastKind::Success,
                    _ => ToastKind::Error,
                };
                let outcome = ui::software::state_label(t.state).1;
                (
                    kind,
                    tf!("{}{}：{}", ui::software::task_title(t), outcome, t.message),
                )
            })
            .collect();
        self.tasks = tasks;
        self.tasks_loaded = true;
        if finished.is_empty() {
            return;
        }
        for (kind, message) in finished {
            self.toast(kind, message);
        }
        // 软件和服务状态已经改变
        self.reload(Slot::System);
        if self.data.contains_key(&Slot::Software) || self.page == Page::Software {
            self.reload(Slot::Software);
        }
    }

    /// 轮询任务队列和可见的任务日志，返回下一次需要唤醒界面的间隔
    pub fn poll_software(&mut self) -> Option<Duration> {
        if !self.client.supports(ops_proto::FEATURE_SOFTWARE) {
            return None;
        }
        let waiting = |s: &Session| s.pending.values().any(|t| matches!(t, Tag::Queue));
        if !self.tasks_loaded && !waiting(self) && Instant::now() >= self.queue_due {
            self.fetch_queue();
        }
        let mut wake: Option<Duration> = None;
        if self.pending_tasks() > 0 {
            if !waiting(self) && Instant::now() >= self.queue_due {
                self.queue_due = Instant::now() + QUEUE_EVERY;
                self.send(Request::SoftwareQueue { follow: true }, Tag::Queue);
            }
            let next = self.queue_due.saturating_duration_since(Instant::now());
            wake = Some(next.max(Duration::from_millis(500)));
        }
        if !matches!(
            self.dock.visible().map(|p| &p.content),
            Some(Content::Tasks(_))
        ) {
            return wake;
        }
        let reading = self.pending.values().any(|t| matches!(t, Tag::TaskLog));
        let tasks = std::mem::take(&mut self.tasks);
        let mut request = None;
        if let Some(panel) = self.dock.tasks_mut() {
            if let Some(id) = panel.target(&tasks) {
                panel.show_task(id);
                if !panel.complete {
                    let now = Instant::now();
                    match panel.due {
                        Some(due) if due > now => {
                            wake = Some(wake.map_or(due - now, |w| w.min(due - now)));
                        }
                        _ if !reading => request = Some((id, panel.offset, panel.due.is_some())),
                        _ => {}
                    }
                }
            }
        }
        self.tasks = tasks;
        if let Some((id, offset, follow)) = request {
            self.send(
                Request::SoftwareTaskLog { id, offset, follow },
                Tag::TaskLog,
            );
        }
        wake
    }

    pub fn job_list(&self) -> Option<&JobList> {
        match self.data.get(&Slot::Jobs) {
            Some(Response::Jobs(list)) => Some(list),
            _ => None,
        }
    }

    pub fn open_log(&mut self, run_id: i64) {
        let key = format!("log:{run_id}");
        if self.dock.log_mut(run_id).is_some() {
            // 已打开时只切换过去
            self.dock.open(Some(key), Content::Notices);
            return;
        }
        let view = LogView {
            run_id,
            run: None,
            text: String::new(),
            offset: 0,
            complete: false,
            utc_offset: self.job_list().map_or(0, |l| l.utc_offset),
            filter: String::new(),
            due: Instant::now(),
        };
        self.dock.open(Some(key), Content::Log(Box::new(view)));
        self.send(
            Request::RunLog {
                run_id,
                offset: 0,
                follow: false,
            },
            Tag::Log(run_id),
        );
    }

    pub fn preview(&mut self, schedule: Schedule) {
        let tag = Tag::Preview {
            pane: self.pane_id,
            schedule: schedule.clone(),
        };
        self.send(Request::JobPreview { schedule }, tag);
    }

    /// 自动轮询：执行中的日志，以及页面上尚未结束的任务。
    /// 返回下一次需要唤醒界面的间隔。
    pub fn poll_jobs(&mut self) -> Option<Duration> {
        let mut wake = None;
        // 只轮询当前可见的日志标签
        let visible = self.dock.visible().and_then(|p| match &p.content {
            Content::Log(v) if !v.complete => Some((v.run_id, v.offset, v.due)),
            _ => None,
        });
        if let Some((run_id, offset, due)) = visible {
            let waiting = self
                .pending
                .values()
                .any(|t| matches!(t, Tag::Log(id) if *id == run_id));
            if !waiting {
                if Instant::now() >= due {
                    let request = Request::RunLog {
                        run_id,
                        offset,
                        follow: true,
                    };
                    self.send(request, Tag::Log(run_id));
                } else {
                    wake = Some(due - Instant::now());
                }
            }
        }
        if self.page != Page::Cron {
            return wake;
        }
        let jobs_active = self
            .job_list()
            .is_some_and(|l| l.jobs.iter().any(|j| j.running + j.queued > 0));
        let runs_active = matches!(
            self.data.get(&Slot::Runs),
            Some(Response::Runs(p)) if p.runs.iter().any(|r| !r.status.finished())
        );
        if jobs_active || runs_active {
            if self.followed.elapsed() >= FOLLOW_EVERY {
                self.followed = Instant::now();
                for slot in [Slot::Jobs, Slot::Runs] {
                    let wanted = slot == Slot::Jobs || ui::jobs::shows_runs(&self.views.jobs);
                    if wanted && !self.loading(slot) {
                        let request = self.request_for(slot, true);
                        self.send(request, Tag::Load(slot));
                    }
                }
            }
            let next = FOLLOW_EVERY.saturating_sub(self.followed.elapsed());
            let next = next.max(Duration::from_millis(500));
            wake = Some(wake.map_or(next, |w: Duration| w.min(next)));
        }
        wake
    }

    fn append_log(&mut self, run_id: i64, chunk: LogChunk) {
        let Some(view) = self.dock.log_mut(run_id) else {
            return;
        };
        let idle = chunk.data.is_empty();
        view.text.push_str(&chunk.data);
        trim_log(&mut view.text);
        let ended = chunk.complete && !view.complete;
        view.offset = chunk.next_offset;
        view.complete = chunk.complete;
        view.run = Some(chunk.run);
        // 还有积压时立即继续读
        let delay = if idle { 1000 } else { 200 };
        view.due = Instant::now() + Duration::from_millis(delay);
        if ended && self.page == Page::Cron {
            self.reload(Slot::Jobs);
            if ui::jobs::shows_runs(&self.views.jobs) {
                self.reload(Slot::Runs);
            }
        }
    }

    /// 丢弃尚未返回的旧请求结果后重新加载
    pub fn reload(&mut self, slot: Slot) {
        self.pending
            .retain(|_, t| !matches!(t, Tag::Load(s) if *s == slot));
        self.load(slot);
    }

    pub fn loading(&self, slot: Slot) -> bool {
        self.pending
            .values()
            .any(|t| matches!(t, Tag::Load(s) if *s == slot))
    }

    pub fn system(&self) -> Option<&SystemInfo> {
        match self.data.get(&Slot::System) {
            Some(Response::System(info)) => Some(info),
            _ => None,
        }
    }

    pub fn service(&self, service: Service) -> Option<&ServiceStatus> {
        self.system()?
            .services
            .iter()
            .find(|s| s.service == service)
    }

    pub fn certs(&self) -> &[CertInfo] {
        match self.data.get(&Slot::Certs) {
            Some(Response::Certs(list)) => list,
            _ => &[],
        }
    }

    pub fn cron_entries(&self) -> &[ops_proto::CronEntry] {
        match self.data.get(&Slot::CronEntries) {
            Some(Response::CronEntries(list)) => list,
            _ => &[],
        }
    }

    pub fn dirty(&self) -> bool {
        self.editor.as_ref().is_some_and(Editor::dirty)
    }

    pub fn open_file(&mut self, path: String) {
        let server = self.web_server;
        self.pending.retain(|_, t| !matches!(t, Tag::Editor(..)));
        self.send(
            Request::WebRead {
                server,
                path: path.clone(),
            },
            Tag::Editor(server, path),
        );
    }

    pub fn save_file(&mut self, reload: bool) {
        let server = self.web_server;
        let saving = self
            .pending
            .values()
            .any(|t| matches!(t, Tag::Saved { .. }));
        let Some(ed) = self.editor.as_ref().filter(|_| !saving) else {
            return;
        };
        let (path, content) = (ed.path.clone(), ed.content.clone());
        self.send(
            Request::WebWrite {
                server,
                path: path.clone(),
                content: content.clone(),
                reload,
            },
            Tag::Saved { path, content },
        );
    }

    pub fn switch_server(&mut self, server: WebServer) {
        self.web_server = server;
        self.editor = None;
        self.pending.retain(|_, t| !matches!(t, Tag::Editor(..)));
        self.data.remove(&Slot::WebFiles);
        self.reload(Slot::WebFiles);
        self.data.remove(&Slot::Sites);
        if self.client.supports(ops_proto::FEATURE_SITES) {
            self.reload(Slot::Sites);
        }
    }

    /// 头像纹理，图片变化后重新生成
    pub fn avatar_texture(&mut self, ctx: &egui::Context) -> Option<&egui::TextureHandle> {
        if self.avatar_texture.is_none() {
            let image = self.avatar.clone()?;
            self.avatar_texture = Some(ctx.load_texture("avatar", image, Default::default()));
        }
        self.avatar_texture.as_ref()
    }

    pub fn set_avatar(&mut self, source: &std::path::Path) {
        match crate::avatar::save(&self.address, &self.username, source) {
            Ok(image) => {
                self.avatar = Some(image);
                self.avatar_texture = None;
                self.toast(ToastKind::Success, tr("头像已更新"));
            }
            Err(e) => self.toast(ToastKind::Error, format!("{e:#}")),
        }
    }

    pub fn clear_avatar(&mut self) {
        crate::avatar::remove(&self.address, &self.username);
        self.avatar = None;
        self.avatar_texture = None;
    }

    pub fn toast(&mut self, kind: ToastKind, message: impl Into<String>) {
        let full: String = message.into();
        let (first, detail) = headline(&full);
        self.next_toast += 1;
        self.record(kind, &first, detail.as_deref());
        self.toasts.push(Toast {
            id: self.next_toast,
            kind,
            message: first,
            detail,
            since: Instant::now(),
        });
        if self.toasts.len() > MAX_TOASTS {
            // 优先丢弃成功提示，保留错误
            let i = self
                .toasts
                .iter()
                .position(|t| t.kind == ToastKind::Success)
                .unwrap_or(0);
            self.toasts.remove(i);
        }
    }

    fn record(&mut self, kind: ToastKind, message: &str, detail: Option<&str>) {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        self.notices.push(Notice {
            at,
            kind,
            server: self.address.clone(),
            message: message.to_string(),
            detail: detail.map(|d| {
                let mut end = d.len().min(MAX_NOTICE_DETAIL);
                while !d.is_char_boundary(end) {
                    end -= 1;
                }
                d[..end].to_string()
            }),
        });
        let excess = self.notices.len().saturating_sub(MAX_NOTICES);
        self.notices.drain(..excess);
        self.unread = (self.unread + 1).min(self.notices.len());
        self.notices_changed = true;
    }

    pub fn clear_notices(&mut self) {
        self.notices.clear();
        self.unread = 0;
        self.notices_changed = true;
    }

    pub fn save_notices(&mut self) {
        if std::mem::take(&mut self.notices_changed) {
            // 保存失败不影响操作，也不再产生新的通知
            if let Err(e) = profiles::save_notices(&self.notices) {
                eprintln!("无法保存历史通知: {e}");
            }
        }
    }

    pub fn show_detail(&mut self, title: String, text: String) {
        self.show_output(Output {
            title,
            text,
            refresh: None,
            filter: String::new(),
        });
    }

    /// 同标题的输出标签原地更新
    fn show_output(&mut self, mut out: Output) {
        let key = format!("output:{}", out.title);
        for pane in &mut self.dock.panes {
            if let Content::Output(old) = &mut pane.content {
                if pane.key.as_deref() == Some(key.as_str()) {
                    out.filter = std::mem::take(&mut old.filter);
                    **old = out;
                    self.dock.active = pane.id;
                    self.dock.open = true;
                    return;
                }
            }
        }
        self.dock.open(Some(key), Content::Output(Box::new(out)));
    }

    fn succeeded(&mut self, response: Response, refresh: Vec<Slot>) {
        if let Response::Ok(msg) | Response::Text(msg) = response {
            let kind = if msg.contains("仍未通过") {
                ToastKind::Warning
            } else {
                ToastKind::Success
            };
            self.toast(kind, msg);
        }
        for slot in refresh {
            self.reload(slot);
        }
    }

    fn previewed(
        &mut self,
        pane: u64,
        schedule: Schedule,
        result: Result<(Vec<i64>, i32), String>,
    ) {
        if let Some(Content::Form(form)) = self.dock.get_mut(pane).map(|p| &mut p.content) {
            if let Modal::Job(job) = form.as_mut() {
                job.previewed(schedule, result);
            }
        }
    }

    pub fn handle(&mut self, id: u64, result: Result<Response, String>) {
        let Some(tag) = self.pending.remove(&id) else {
            return;
        };
        if let Tag::Assistant(ticket) = tag {
            self.assistant_reply(ticket, result);
            return;
        }
        if let Tag::Upgrade(step) = tag {
            self.upgrade_replied(step, result);
            return;
        }
        let response = match result {
            Ok(r) => r,
            Err(e) => {
                match tag {
                    Tag::Load(slot) => {
                        // 避免展示过期数据
                        self.data.remove(&slot);
                        self.errors.insert(slot, e);
                    }
                    Tag::Submit { pane, .. } if self.dock.get_mut(pane).is_some() => {
                        if let Some(p) = self.dock.get_mut(pane) {
                            p.error = Some(e);
                        }
                    }
                    Tag::Action {
                        target, refresh, ..
                    } => {
                        if [ui::settings::PASSWORD, ui::settings::DIRECTORIES]
                            .contains(&target.as_str())
                        {
                            self.views.settings.result = Some(Err(e.clone()));
                            self.views.settings.result_local = false;
                        }
                        self.toast(ToastKind::Error, e);
                        // 操作可能部分生效
                        for slot in refresh {
                            self.reload(slot);
                        }
                    }
                    Tag::Preview { pane, schedule } => self.previewed(pane, schedule, Err(e)),
                    Tag::Log(run_id) => {
                        // 停止轮询，避免反复报错
                        if let Some(v) = self.dock.log_mut(run_id) {
                            v.complete = true;
                        }
                        self.toast(ToastKind::Error, e);
                    }
                    Tag::Transfer(id) => self.fail_transfer(id, e),
                    Tag::Ignore => {}
                    Tag::Picker(path) => self.picker_listed(&path, Err(e)),
                    Tag::PickerCreate(path) => self.picker_created(&path, Err(e)),
                    Tag::FileText(path) => {
                        if let Some(editor) = self.dock.file_mut(&path) {
                            editor.failed(e);
                        } else {
                            self.toast(ToastKind::Error, e);
                        }
                    }
                    Tag::Image(path) => {
                        if let Some(view) = self.dock.image_mut(&path) {
                            view.failed(e);
                        } else {
                            self.toast(ToastKind::Error, e);
                        }
                    }
                    Tag::FileSave(path) => {
                        if let Some(editor) = self.dock.file_mut(&path) {
                            editor.failed(e.clone());
                        }
                        self.toast(ToastKind::Error, e);
                    }
                    Tag::Site(path) => {
                        if let Some(editor) = self.dock.site_mut(&path) {
                            editor.error = Some(e);
                        } else {
                            self.toast(ToastKind::Error, e);
                        }
                    }
                    Tag::SiteSave(path) => {
                        if let Some(editor) = self.dock.site_mut(&path) {
                            editor.save_finished(Err(e.clone()));
                        }
                        self.toast(ToastKind::Error, e);
                    }
                    Tag::SiteLog { path, error } => {
                        if let Some(editor) = self.dock.site_mut(&path) {
                            editor.set_log(error, e);
                        }
                    }
                    // 自动重试，不反复提示
                    Tag::Queue => self.queue_due = Instant::now() + QUEUE_EVERY * 5,
                    Tag::TaskLog => {
                        if let Some(panel) = self.dock.tasks_mut() {
                            panel.complete = true;
                        }
                        self.toast(ToastKind::Error, e);
                    }
                    _ => self.toast(ToastKind::Error, e),
                }
                return;
            }
        };
        match tag {
            Tag::Assistant(_) => {}
            Tag::Load(slot) => {
                self.errors.remove(&slot);
                if let Response::Settings(value) = &response {
                    self.views.settings.directories.loaded(value.clone());
                }
                self.data.insert(slot, response);
            }
            Tag::Action {
                target, refresh, ..
            } => {
                if [ui::settings::PASSWORD, ui::settings::DIRECTORIES].contains(&target.as_str()) {
                    if let Response::Ok(message) = &response {
                        self.views.settings.result = Some(Ok(message.clone()));
                        self.views.settings.result_local = false;
                    }
                }
                self.succeeded(ui::summarize(&target, response), refresh);
                if target == ui::software::SUBMIT {
                    self.open_tasks(None);
                } else if target == "software:queue" {
                    self.fetch_queue();
                }
            }
            Tag::Submit { pane, refresh, .. } => {
                self.dock.close(pane);
                self.succeeded(response, refresh);
            }
            Tag::Output { title, request } => {
                if let Response::Ok(text) | Response::Text(text) = response {
                    self.show_output(Output {
                        title,
                        text,
                        refresh: (!request.is_mutation()).then_some(request),
                        filter: String::new(),
                    });
                }
            }
            Tag::Log(run_id) => {
                if let Response::Log(chunk) = response {
                    self.append_log(run_id, *chunk);
                }
            }
            Tag::Transfer(id) => {
                let chunk = match response {
                    Response::Chunk(c) => Some(c),
                    _ => None,
                };
                self.transfer_replied(id, chunk);
            }
            Tag::Ignore | Tag::Upgrade(_) => {}
            Tag::FileText(path) => {
                if let (Response::TextFile(file), Some(editor)) =
                    (response, self.dock.file_mut(&path))
                {
                    editor.loaded(file);
                }
            }
            Tag::Image(path) => {
                if let Response::Chunk(chunk) = response {
                    let next = self
                        .dock
                        .image_mut(&path)
                        .and_then(|view| view.push(&chunk).then(|| view.received()));
                    if let Some(offset) = next {
                        self.fetch_image(path, offset);
                    }
                }
            }
            Tag::FileSave(path) => {
                self.succeeded(response, Vec::new());
                ui::files::saved(self, path);
            }
            Tag::Picker(path) => {
                if let Response::Listing(listing) = response {
                    self.picker_listed(&path, Ok(listing));
                }
            }
            Tag::PickerCreate(path) => {
                self.picker_created(&path, Ok(()));
                if self.data.contains_key(&Slot::Files) {
                    self.reload(Slot::Files);
                }
            }
            Tag::FileSize(path) => {
                if let Response::Text(text) = response {
                    if let Ok(bytes) = text.trim().parse() {
                        self.views.files.sizes.insert(path, bytes);
                    }
                }
            }
            Tag::Site(path) => {
                if let (Response::Site(detail), Some(editor)) =
                    (response, self.dock.site_mut(&path))
                {
                    editor.loaded(detail);
                }
            }
            Tag::SiteSave(path) => {
                if let Some(editor) = self.dock.site_mut(&path) {
                    editor.save_finished(Ok(()));
                    self.fetch_site(path);
                }
                // 编辑器中打开的同一文件已过期
                if self.editor.as_ref().is_some_and(|e| !e.dirty()) {
                    self.editor = None;
                }
                self.succeeded(response, vec![Slot::Sites, Slot::WebFiles, Slot::Certs]);
            }
            Tag::SiteLog { path, error } => {
                if let (Response::Text(text), Some(editor)) = (response, self.dock.site_mut(&path))
                {
                    editor.set_log(error, text);
                }
            }
            Tag::Plan { software, action } => {
                if let Response::Plan(plan) = response {
                    ui::software::confirm_plan(self, software, action, plan);
                }
            }
            Tag::Queue => {
                if let Response::TaskQueue(tasks) = response {
                    self.update_tasks(tasks);
                }
            }
            Tag::TaskLog => {
                if let (Response::TaskLog(chunk), Some(panel)) = (response, self.dock.tasks_mut()) {
                    panel.append(*chunk);
                }
            }
            Tag::Preview { pane, schedule } => {
                if let Response::Times { times, utc_offset } = response {
                    self.previewed(pane, schedule, Ok((times, utc_offset)));
                }
            }
            Tag::Editor(server, path) => {
                if let Response::Text(text) = response {
                    if server == self.web_server {
                        self.editor = Some(Editor {
                            path,
                            content: text.clone(),
                            original: text,
                        });
                    }
                }
            }
            Tag::Saved { path, content } => {
                if let Some(ed) = self.editor.as_mut().filter(|e| e.path == path) {
                    ed.original = content;
                }
                self.succeeded(response, Vec::new());
            }
        }
    }
}

#[derive(Default)]
pub struct LoginForm {
    pub address: String,
    pub username: String,
    pub password: String,
    pub fingerprint: String,
    /// 手动输入中的指纹
    pub pasted: String,
    /// 刚从服务器获取、等待用户确认的指纹
    pub candidate: Option<String>,
    pub busy: bool,
    pub error: Option<String>,
    /// 下一帧将焦点放到密码框
    pub focus_password: bool,
    /// 服务器标签：名称、分组与颜色
    pub name: String,
    pub group: String,
    pub color: u8,
    /// 加密保存密码（需要先在启动蒙层里解锁总密码）
    pub remember: bool,
}

/// 启动时的总密码蒙层：首次使用时设置，之后每次启动输入一次
#[derive(Default)]
pub struct VaultGate {
    pub master: String,
    pub master2: String,
    pub error: Option<String>,
    /// 本次启动暂不设置总密码
    pub skipped: bool,
    /// 忘记总密码，正在确认重置
    pub confirm_reset: bool,
    pub focus: bool,
}

impl LoginForm {
    /// 分组名，未填写时归入默认分组
    pub fn group_name(&self) -> String {
        match self.group.trim() {
            "" => profiles::DEFAULT_GROUP.to_string(),
            g => g.to_string(),
        }
    }
}

pub enum Message {
    Probed {
        address: String,
        result: Result<String, String>,
    },
    Connected(Result<Box<Client>, String>),
    /// `generation` 用于忽略旧连接的事件
    Net {
        generation: u64,
        event: Event,
    },
}

pub struct App {
    runtime: tokio::runtime::Runtime,
    ctx: egui::Context,
    tx: Sender<Message>,
    rx: Receiver<Message>,
    generation: u64,
    pub profiles: Vec<Profile>,
    pub vault: crate::vault::Vault,
    pub gate: VaultGate,
    /// 云安全组：云账号、IP 守护与后台任务，不依赖某个服务器连接
    pub cloud: crate::cloud::Hub,
    pub cloud_view: ui::cloud::State,
    /// 在登录页打开云安全组（连接服务器前先放行端口）
    pub cloud_screen: bool,
    /// 登录页服务器列表下方的提示（导入导出结果）：是否成功与文字
    pub list_note: Option<(bool, String)>,
    /// 服务器列表里的头像纹理
    pub profile_icons: HashMap<String, Option<egui::TextureHandle>>,
    pub theme: egui::ThemePreference,
    pub login: LoginForm,
    /// 连接服务器时使用的代理
    pub proxy: ProxySettings,
    pub session: Option<Session>,
    /// 助手对其他服务器的连接
    pub peers: crate::peers::Hub,
    /// ACP 代理服务：全局设置，退出登录或服务器断开后照常运行
    acp_proxy: crate::acp_proxy::Shared,
    /// 命令行工具的授权服务：全局运行，与是否登录无关
    cli_bridge: Option<crate::cli_bridge::Bridge>,
    /// 等待用户批准的命令行授权请求
    pub cli_pending: Vec<ui::cli_auth::Pending>,
    /// 登录完成前就到达的事件
    early: Vec<Event>,
    /// 窗口当前处于登录（固定大小）还是主界面（可缩放）模式
    window_login: Option<bool>,
    /// 登录窗口当前高度
    login_height: f32,
    /// 上次看到的窗口内容尺寸与变化时刻，用于缩放后补画几帧
    last_size: egui::Vec2,
    resized_at: f64,
}

impl App {
    pub fn new(ctx: egui::Context) -> Result<App> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let (tx, rx) = channel();
        let theme = profiles::load_theme();
        ctx.set_theme(theme);
        let proxy = profiles::load_proxy();
        ops_client::proxy::set(proxy.clone());
        let handle = runtime.handle().clone();
        let runtime_handle = handle.clone();
        let ctx_for_peers = ctx.clone();
        let acp_proxy = std::sync::Arc::new(std::sync::Mutex::new(crate::acp_proxy::Host::new(
            runtime.handle().clone(),
        )));
        let cloud = crate::cloud::Hub::new(handle, ctx.clone());
        let cli_bridge = {
            let repaint = ctx.clone();
            let started = profiles::config_dir().and_then(|dir| {
                crate::cli_bridge::Bridge::start(
                    runtime.handle(),
                    &dir,
                    crate::agents::load(),
                    move || repaint.request_repaint(),
                )
                .map_err(Into::into)
            });
            match started {
                Ok(b) => Some(b),
                Err(e) => {
                    eprintln!("cli bridge: {e:#}");
                    None
                }
            }
        };
        let mut app = App {
            runtime,
            ctx,
            tx,
            rx,
            generation: 0,
            profiles: profiles::load(),
            vault: crate::vault::Vault::load(),
            gate: VaultGate {
                focus: true,
                ..Default::default()
            },
            cloud,
            cloud_view: ui::cloud::State::default(),
            cloud_screen: false,
            list_note: None,
            profile_icons: HashMap::new(),
            theme,
            login: LoginForm::default(),
            proxy,
            session: None,
            peers: crate::peers::Hub::new(runtime_handle, ctx_for_peers),
            acp_proxy,
            cli_bridge,
            cli_pending: Vec::new(),
            early: Vec::new(),
            window_login: None,
            login_height: ui::login::HEIGHT,
            last_size: egui::Vec2::ZERO,
            resized_at: f64::NEG_INFINITY,
        };
        if !app.profiles.is_empty() {
            app.select_profile(0);
        }
        Ok(app)
    }

    /// 已保存服务器的名称、分组或颜色被修改时立即保存
    pub fn save_profile_labels(&mut self) {
        let (name, group, color) = (
            self.login.name.trim().to_string(),
            self.login.group_name(),
            self.login.color,
        );
        let address = self.login.address.trim();
        let username = self.login.username.trim();
        let Some(p) = self
            .profiles
            .iter_mut()
            .find(|p| p.address == address && p.username == username)
        else {
            return;
        };
        if (&p.name, &p.group, p.color) == (&name, &group, color) {
            return;
        }
        (p.name, p.group, p.color) = (name, group, color);
        if let Err(e) = profiles::save(&self.profiles) {
            self.login.error = Some(e.to_string());
        }
    }

    /// 登录窗口高度跟随内容，限制在最小与最大高度之间
    pub fn fit_login_height(&mut self, content: f32) {
        if self.window_login != Some(true) {
            return;
        }
        // 不超过屏幕可用高度（留出菜单栏与任务栏），超出的内容在窗口内滚动
        let screen = self
            .ctx
            .input(|i| i.viewport().monitor_size)
            .map_or(ui::login::MAX_HEIGHT, |m| m.y - 100.0);
        let most = screen.clamp(ui::login::MIN_HEIGHT, ui::login::MAX_HEIGHT);
        let wanted = content.clamp(ui::login::MIN_HEIGHT, most).ceil();
        if (wanted - self.login_height).abs() < 1.0 {
            return;
        }
        self.login_height = wanted;
        self.ctx.send_viewport_cmd_to(
            egui::ViewportId::ROOT,
            egui::ViewportCommand::InnerSize(egui::vec2(ui::login::WIDTH, wanted)),
        );
        self.ctx.request_repaint();
    }

    /// 登录页窗口宽度固定、高度自适应；进入主界面后恢复为可缩放
    fn fit_window(&mut self, login: bool) {
        if self.window_login == Some(login) {
            return;
        }
        self.window_login = Some(login);
        use egui::{vec2, ViewportCommand as V};
        let id = egui::ViewportId::ROOT;
        let send = |c| self.ctx.send_viewport_cmd_to(id, c);
        if login {
            send(V::MinInnerSize(vec2(
                ui::login::WIDTH,
                ui::login::MIN_HEIGHT,
            )));
            send(V::MaxInnerSize(vec2(
                ui::login::WIDTH,
                ui::login::MAX_HEIGHT,
            )));
            send(V::InnerSize(vec2(ui::login::WIDTH, self.login_height)));
            send(V::Resizable(false));
            send(V::EnableButtons {
                close: true,
                minimized: true,
                maximize: false,
            });
        } else {
            send(V::MaxInnerSize(vec2(10_000.0, 10_000.0)));
            send(V::MinInnerSize(vec2(980.0, 620.0)));
            send(V::Resizable(true));
            send(V::EnableButtons {
                close: true,
                minimized: true,
                maximize: true,
            });
            send(V::InnerSize(vec2(1240.0, 800.0)));
        }
    }

    /// 用蒙层里的总密码解锁（首次则设置）。失败时把原因写入 `gate.error`
    pub fn unlock_vault(&mut self) -> bool {
        if self.vault.unlocked() {
            return true;
        }
        let master = self.gate.master.clone();
        if master.is_empty() {
            self.gate.error = Some(tr("请输入总密码").into());
            return false;
        }
        let result = if self.vault.exists() {
            self.vault.unlock(&master)
        } else if master != self.gate.master2 {
            Err(anyhow::anyhow!(tr("两次输入的总密码不一致")))
        } else {
            self.vault.create(&master)
        };
        match result {
            Ok(()) => {
                self.gate.master.clear();
                self.gate.master2.clear();
                self.gate.error = None;
                self.gate.confirm_reset = false;
                self.login.remember = self
                    .vault
                    .has(self.login.address.trim(), self.login.username.trim());
                self.fill_saved_password();
                true
            }
            Err(e) => {
                self.gate.error = Some(format!("{e:#}"));
                false
            }
        }
    }

    /// 忘记总密码：清除已保存的全部密码，回到首次设置
    pub fn reset_vault(&mut self) {
        match self.vault.reset() {
            Ok(()) => {
                self.cloud.forget();
                self.gate = VaultGate {
                    focus: true,
                    ..Default::default()
                };
                self.login.remember = false;
            }
            Err(e) => self.gate.error = Some(format!("{e:#}")),
        }
    }

    /// 已解锁且保存过密码时，把密码填进表单
    pub fn fill_saved_password(&mut self) {
        if let Some(pw) = self
            .vault
            .get(self.login.address.trim(), self.login.username.trim())
        {
            self.login.password = pw;
        }
    }

    /// 拖动排序后保存
    pub fn reorder_profile(&mut self, from: usize, to: usize) {
        profiles::move_profile(&mut self.profiles, from, to);
        if let Err(e) = profiles::save(&self.profiles) {
            self.login.error = Some(tf!("无法保存连接记录: {}", e));
        }
    }

    pub fn select_profile(&mut self, index: usize) {
        if let Some(p) = self.profiles.get(index) {
            let remember = self.vault.has(p.address.trim(), p.username.trim());
            self.login = LoginForm {
                remember,
                address: p.address.clone(),
                username: p.username.clone(),
                fingerprint: p.fingerprint.clone(),
                focus_password: true,
                name: p.name.clone(),
                group: p.group.clone(),
                color: p.color,
                ..Default::default()
            };
            self.fill_saved_password();
        }
    }

    pub fn set_language(&mut self, language: Lang) {
        i18n::set(language);
        crate::fonts::install(&self.ctx, language);
        self.ctx.send_viewport_cmd_to(
            egui::ViewportId::ROOT,
            egui::ViewportCommand::Title(tr("V8 运维客户端").into()),
        );
        if let Err(e) = profiles::save_language(language) {
            if let Some(s) = &mut self.session {
                s.toast(ToastKind::Error, tf!("无法保存语言设置: {}", e));
            }
        }
        self.ctx.request_repaint();
    }

    pub fn set_theme(&mut self, theme: egui::ThemePreference) {
        self.theme = theme;
        self.ctx.set_theme(theme);
        if let Err(e) = profiles::save_theme(theme) {
            if let Some(s) = &mut self.session {
                s.toast(ToastKind::Error, tf!("无法保存外观设置: {}", e));
            }
        }
    }

    pub fn probe(&mut self) {
        if let Err(e) = self.commit_proxy() {
            self.login.error = Some(e);
            return;
        }
        self.login.busy = true;
        self.login.error = None;
        self.login.candidate = None;
        let address = self.login.address.trim().to_string();
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.runtime.spawn(async move {
            let result = net::probe_fingerprint(&address)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Message::Probed { address, result });
            ctx.request_repaint();
        });
    }

    /// 使连接使用当前的代理设置并保存；设置无效时返回原因
    pub fn commit_proxy(&mut self) -> Result<(), String> {
        if let Some(problem) = ui::proxy::problem(&self.proxy) {
            return Err(problem.to_string());
        }
        self.proxy.host = self.proxy.host.trim().to_string();
        ops_client::proxy::set(self.proxy.clone());
        profiles::save_proxy(&self.proxy).map_err(|e| tf!("无法保存代理设置: {}", e))
    }

    pub fn connect(&mut self) {
        if let Err(e) = self.commit_proxy() {
            self.login.error = Some(e);
            return;
        }
        self.login.busy = true;
        self.login.error = None;
        self.generation += 1;
        self.early.clear();
        let generation = self.generation;
        let address = self.login.address.trim().to_string();
        let username = self.login.username.trim().to_string();
        let password = self.login.password.clone();
        let fingerprint = self.login.fingerprint.clone();
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        let events = (self.tx.clone(), self.ctx.clone());
        self.runtime.spawn(async move {
            let on_event = move |event| {
                let sender = events.0.clone();
                let _ = sender.send(Message::Net { generation, event });
                events.1.request_repaint();
            };
            let result = net::connect(&address, &username, &password, &fingerprint, on_event)
                .await
                .map(Box::new)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Message::Connected(result));
            ctx.request_repaint();
        });
    }

    pub fn disconnect(&mut self, reason: Option<String>) {
        self.session = None;
        self.peers.close_all();
        self.generation += 1;
        self.login.error = reason;
        self.login.focus_password = true;
        self.login.remember = self
            .vault
            .has(self.login.address.trim(), self.login.username.trim());
        self.fill_saved_password();
    }

    fn started(&mut self, client: Client) {
        let profile = Profile {
            address: self.login.address.trim().to_string(),
            username: self.login.username.trim().to_string(),
            fingerprint: self.login.fingerprint.clone(),
            name: self.login.name.trim().to_string(),
            group: self.login.group_name(),
            color: self.login.color,
        };
        let saved = if self.login.remember && self.vault.unlocked() {
            self.vault
                .set(&profile.address, &profile.username, &self.login.password)
        } else {
            self.vault.remove(&profile.address, &profile.username);
            Ok(())
        };
        self.login.password.clear();
        profiles::remember(&mut self.profiles, profile.clone());
        let mut session = Session::new(
            client,
            &profile,
            self.profiles.clone(),
            self.acp_proxy.clone(),
            self.cli_bridge.as_ref().map(|b| b.handle.clone()),
        );
        session
            .assistant
            .attach(self.runtime.handle().clone(), self.ctx.clone());
        session
            .upgrade
            .attach(self.runtime.handle().clone(), self.ctx.clone());
        session
            .client_update
            .attach(self.runtime.handle().clone(), self.ctx.clone());
        if let Err(e) = profiles::save(&self.profiles) {
            session.toast(ToastKind::Error, tf!("无法保存连接记录: {}", e));
        }
        if let Err(e) = saved {
            session.toast(ToastKind::Error, tf!("无法保存密码: {}", e));
        }
        session.load(Slot::System);
        // 概览页和侧边栏需要证书到期情况
        session.load(Slot::Certs);
        session.load(Slot::Jobs);
        self.session = Some(session);
        for event in std::mem::take(&mut self.early) {
            self.network(event);
        }
    }

    fn network(&mut self, event: Event) {
        match (&mut self.session, event) {
            (Some(s), Event::Reply { id, result }) => s.handle(id, result),
            (Some(s), Event::Closed(reason)) => {
                let lost = s.unsaved();
                let reason = s.upgrade_closed_message().unwrap_or(reason);
                let note = if lost {
                    tr("\n未保存或未提交的内容已丢失。")
                } else {
                    ""
                };
                self.disconnect(Some(format!("{reason}{note}")));
            }
            (None, event) => self.early.push(event),
        }
    }

    /// 取回云安全组后台任务的结果，把需要提醒的转成通知
    fn poll_cloud(&mut self) {
        self.cloud.poll();
        self.cloud.flush(&mut self.vault);
        let notes = std::mem::take(&mut self.cloud.notes);
        let Some(s) = self.session.as_mut() else {
            // 还没有连接服务器：先留着，登录后再提示
            self.cloud.notes = notes;
            return;
        };
        for note in notes {
            let kind = match note.level {
                crate::cloud::Level::Success => ToastKind::Success,
                crate::cloud::Level::Warning => ToastKind::Warning,
                crate::cloud::Level::Error => ToastKind::Error,
            };
            s.toast(kind, note.text);
            if let Some(n) = s.notices.last_mut() {
                n.server = tr("云安全组").into();
            }
        }
    }

    /// 把助手对其他服务器的调用发出去，并取回已完成的结果
    fn poll_peers(&mut self) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let mut done = Vec::new();
        for call in std::mem::take(&mut s.peer_calls) {
            let Some(profile) = self
                .profiles
                .iter()
                .find(|p| crate::topology::key(p) == call.key)
                .cloned()
            else {
                done.push(crate::peers::Done {
                    epoch: call.epoch,
                    ticket: call.ticket,
                    result: Err("unknown server".into()),
                });
                continue;
            };
            let password = self.vault.get(&profile.address, &profile.username);
            self.peers.submit(call, &profile, password, &mut done);
        }
        done.extend(self.peers.poll());
        for d in done {
            s.assistant_peer_done(d);
        }
    }

    /// 命令行授权服务的请求：弹出批准窗口，或从密码库取服务器登录信息
    fn poll_cli_bridge(&mut self) {
        use crate::cli_bridge::{Credentials, UiEvent};
        let Some(bridge) = &self.cli_bridge else {
            return;
        };
        let events: Vec<UiEvent> = bridge.events.try_iter().collect();
        for event in events {
            match event {
                UiEvent::Register(registration) => {
                    self.cli_pending.push(ui::cli_auth::Pending::new(
                        registration,
                        self.profiles.len(),
                    ));
                    // 请求来自终端：把 V8 窗口带到前面
                    self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                UiEvent::Credentials { key, reply } => {
                    let found = self
                        .profiles
                        .iter()
                        .find(|p| crate::topology::key(p) == key);
                    let result = match found {
                        None => Err("this server was removed from V8".to_string()),
                        Some(p) => match self.vault.get(&p.address, &p.username) {
                            Some(password) => Ok(Credentials {
                                address: p.address.clone(),
                                username: p.username.clone(),
                                fingerprint: p.fingerprint.clone(),
                                password,
                            }),
                            None => Err("V8's password vault is locked or has no saved password for this server: unlock the vault in V8 and tick \"remember password\" for it, then retry".to_string()),
                        },
                    };
                    let _ = reply.send(result);
                }
            }
        }
        // 命令行一端已放弃的请求不再显示
        self.cli_pending
            .retain(|p| !p.registration.reply.is_closed());
    }

    fn poll(&mut self) {
        self.poll_cloud();
        self.poll_peers();
        self.poll_cli_bridge();
        while let Ok(message) = self.rx.try_recv() {
            match message {
                Message::Probed { address, result } => {
                    self.login.busy = false;
                    // 地址已被修改时，旧结果作废
                    if address != self.login.address.trim() {
                        continue;
                    }
                    match result {
                        Ok(f) => self.login.candidate = Some(f),
                        Err(e) => self.login.error = Some(e),
                    }
                }
                Message::Connected(result) => {
                    self.login.busy = false;
                    match result {
                        Ok(client) => self.started(*client),
                        Err(e) => self.login.error = Some(e),
                    }
                }
                Message::Net { generation, event } => {
                    if generation == self.generation {
                        self.network(event);
                    }
                }
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.fit_window(self.session.is_none() && !self.cloud_screen);
        // macOS 最大化动画结束后，渲染表面偶尔还停在旧尺寸，画面被拉伸；
        // 尺寸变化后的一小段时间内低频补绘（动画期间的帧由系统的缩放事件驱动，不额外加帧），让表面追上窗口
        let (size, now) = ui.ctx().input(|i| (i.content_rect().size(), i.time));
        if (size - self.last_size).abs().max_elem() > 0.5 {
            self.last_size = size;
            self.resized_at = now;
        }
        if now - self.resized_at < 0.8 {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
        if self.session.is_some() {
            ui::main_screen(self, ui);
        } else if self.cloud_screen {
            ui::cloud::standalone(self, ui);
            ui::login::vault_gate(self, ui.ctx());
        } else {
            ui::login::show(self, ui);
            ui::login::vault_gate(self, ui.ctx());
        }
        ui::cli_auth::show(self, ui.ctx());
        crate::ime::sync(ui.ctx());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_notifications_and_log_target() {
        let task = |id, state| SoftwareTask {
            id,
            software: Some(Software::Redis),
            action: PackageAction::Install,
            confirmed_remove: Vec::new(),
            state,
            queued_at: 0,
            started_at: None,
            finished_at: None,
            message: String::new(),
        };
        let before = [task(1, TaskState::Success), task(2, TaskState::Running)];
        let after = [
            task(1, TaskState::Success),
            task(2, TaskState::Failed),
            task(3, TaskState::Success),
            task(4, TaskState::Cancelled),
        ];
        assert!(newly_finished(None, &after).is_empty());
        let ids: Vec<u64> = newly_finished(Some(&before), &after)
            .iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, [2, 3]);

        let mut panel = TaskPanel::default();
        assert_eq!(panel.target(&before), Some(2));
        panel.selected = Some(1);
        assert_eq!(panel.target(&before), Some(1));
        // 选中的记录被清理后回到默认
        assert_eq!(panel.target(&after[2..]), Some(4));
    }

    #[test]
    fn headline_skips_blank_and_separator_lines() {
        let (title, detail) = headline("\n- - - - -\nProcessing a.conf\n- - - - -\ndone\n");
        assert_eq!(title, "Processing a.conf");
        assert!(detail.unwrap().starts_with("- - -"));
        assert_eq!(headline("\n已保存\n"), ("已保存".to_string(), None));
        assert_eq!(headline("失败：\n\n端口被占用").0, "失败：端口被占用");
        assert_eq!(headline("  \n").0, "操作完成");
    }
}
