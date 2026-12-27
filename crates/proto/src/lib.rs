//! 客户端与服务端共享的通信协议。
//!
//! 传输层为原生 TCP + TLS 1.3（ALPN `opsd/1`），不使用 HTTP。
//! 应用层为 [`frame`] 定义的长度前缀帧，载荷是 JSON：
//!
//! 1. 客户端发送 [`ClientMessage::Login`]，服务端回复 [`ServerMessage::LoggedIn`]，
//!    失败则回复 [`ServerMessage::Fatal`] 并断开。认证状态绑定在这条连接上。
//! 2. 之后客户端发送 [`ClientMessage::Call`]，服务端按 `id` 回复 [`ServerMessage::Reply`]，
//!    多个请求可以并发，回复顺序不固定。

use serde::{Deserialize, Serialize};

mod agent;
mod bridge;
mod cron;
mod files;
pub mod frame;
mod jobs;
mod proxy;
mod settings;
mod sites;
mod software;
mod storage;
pub use agent::*;
pub use bridge::*;
pub use cron::*;
pub use files::*;
pub use jobs::*;
pub use proxy::*;
pub use settings::*;
pub use sites::*;
pub use software::*;
pub use storage::*;

pub const PROTOCOL_VERSION: u32 = 2;
pub const DEFAULT_PORT: u16 = 7810;
pub const ALPN: &[u8] = b"opsd/1";

/// 客户端发送心跳的间隔
pub const PING_INTERVAL_SECS: u64 = 45;

#[derive(Clone, Serialize, Deserialize)]
pub enum ClientMessage {
    Login {
        protocol: u32,
        username: String,
        password: String,
    },
    Call {
        id: u64,
        request: Request,
    },
    Ping,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerMessage {
    LoggedIn {
        /// 会话空闲超时（秒）
        idle_timeout_secs: u64,
        /// 服务端支持的可选功能。旧版服务端没有该字段，客户端据此避免发送它不认识的请求
        #[serde(default)]
        features: Vec<String>,
    },
    Reply {
        id: u64,
        result: Result<Response, String>,
    },
    Pong,
    /// 致命错误，服务端随后关闭连接
    Fatal {
        error: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Service {
    Nginx,
    Caddy,
    Mysql,
    Docker,
    Cron,
}

impl Service {
    pub const ALL: [Service; 5] = [
        Service::Nginx,
        Service::Caddy,
        Service::Mysql,
        Service::Docker,
        Service::Cron,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Service::Nginx => "Nginx",
            Service::Caddy => "Caddy",
            Service::Mysql => "MySQL/MariaDB",
            Service::Docker => "Docker",
            Service::Cron => "Cron",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceAction {
    Start,
    Stop,
    Restart,
    Reload,
    Enable,
    Disable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WebServer {
    Nginx,
    Caddy,
}

impl WebServer {
    pub fn service(self) -> Service {
        match self {
            WebServer::Nginx => Service::Nginx,
            WebServer::Caddy => Service::Caddy,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SiteKind {
    /// 静态站点，值为网站根目录
    Static { root: String },
    /// 反向代理，值为上游地址，如 `http://127.0.0.1:3000`
    Proxy { upstream: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteSpec {
    /// 配置文件名（不含扩展名）
    pub name: String,
    /// 域名，空格分隔
    pub domains: String,
    pub kind: SiteKind,
    /// 仅 Nginx：证书与私钥路径，二者都填写时启用 HTTPS。Caddy 自动管理证书。
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ContainerAction {
    Start,
    Stop,
    Restart,
    Remove,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunContainer {
    pub image: String,
    pub name: String,
    /// 形如 `8080:80`、`127.0.0.1:8080:80/tcp`
    pub ports: Vec<String>,
    /// 形如 `KEY=VALUE`
    pub env: Vec<String>,
    /// 形如 `/host/path:/container/path[:ro]`
    pub volumes: Vec<String>,
    /// no / always / unless-stopped / on-failure
    pub restart: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    ChangePassword {
        old: String,
        new: String,
    },
    SystemInfo,
    ServiceControl {
        service: Service,
        action: ServiceAction,
    },

    // Web 服务器
    WebFiles {
        server: WebServer,
    },
    WebRead {
        server: WebServer,
        path: String,
    },
    WebWrite {
        server: WebServer,
        path: String,
        content: String,
        reload: bool,
    },
    WebDelete {
        server: WebServer,
        path: String,
    },
    /// 仅 Debian 系 Nginx 的 sites-available / sites-enabled
    WebSetEnabled {
        path: String,
        enabled: bool,
    },
    WebCreateSite {
        server: WebServer,
        site: SiteSpec,
    },
    WebTest {
        server: WebServer,
    },
    WebLogs {
        server: WebServer,
        lines: u32,
    },

    // 服务端设置
    SettingsGet,
    SettingsSet(ServerSettings),

    // 文件管理
    FileList {
        path: String,
    },
    FileSearch {
        path: String,
        query: String,
    },
    FileRead {
        path: String,
    },
    FileDownload {
        path: String,
        offset: u64,
    },
    /// `id` 区分同一次上传的各个数据块
    FileUpload {
        path: String,
        id: String,
        offset: u64,
        /// Base64
        data: String,
        done: bool,
        overwrite: bool,
    },
    FileOperate(FileOp),
    /// 目录占用的字节数
    FileSize {
        path: String,
    },
    TrashList,

    // 站点管理
    SiteList {
        server: WebServer,
    },
    SiteGet {
        server: WebServer,
        path: String,
    },
    /// 修改一个 Nginx 站点的分项设置；`revision` 来自读取时的结果
    SiteUpdate {
        path: String,
        revision: String,
        change: SiteChange,
    },
    /// 启用或停用站点并重载服务
    SiteSetEnabled {
        path: String,
        enabled: bool,
    },
    SiteLogs {
        path: String,
        error: bool,
        lines: u32,
    },

    // MySQL / MariaDB
    DbList,
    DbCreate {
        name: String,
    },
    DbDrop {
        name: String,
    },
    DbUsers,
    DbUserCreate {
        user: String,
        host: String,
        password: String,
    },
    DbUserDrop {
        user: String,
        host: String,
    },
    DbUserPassword {
        user: String,
        host: String,
        password: String,
    },
    DbGrant {
        user: String,
        host: String,
        database: String,
        readonly: bool,
    },
    DbRevoke {
        user: String,
        host: String,
        database: String,
    },
    DbProcesses,
    DbBackup {
        name: String,
    },
    DbBackups,
    DbRestore {
        file: String,
    },
    DbBackupDelete {
        file: String,
    },

    // Docker
    DockerContainers,
    DockerContainerAction {
        id: String,
        action: ContainerAction,
    },
    DockerLogs {
        id: String,
        lines: u32,
    },
    DockerInspect {
        id: String,
    },
    DockerStats,
    DockerImages,
    DockerPull {
        image: String,
    },
    DockerImageRemove {
        id: String,
    },
    DockerRun(RunContainer),
    DockerVolumes,
    DockerNetworks,

    // SSL 证书
    CertList,
    CertSelfSigned {
        name: String,
        domains: Vec<String>,
        days: u32,
    },
    CertUpload {
        name: String,
        cert_pem: String,
        key_pem: String,
    },
    CertDelete {
        name: String,
        source: CertSource,
    },
    /// 通过 certbot 申请 Let's Encrypt 证书；`webroot` 为空时使用 standalone 模式（需占用 80 端口）
    CertIssue {
        domains: Vec<String>,
        email: String,
        webroot: Option<String>,
        staging: bool,
    },
    CertRenew,

    // 计划任务
    // 任务调度。`follow` 为界面自动轮询，不算作用户操作（不延长会话空闲时间）
    JobList {
        follow: bool,
    },
    JobSave(Box<Job>),
    JobDelete {
        id: String,
    },
    JobSetEnabled {
        id: String,
        enabled: bool,
    },
    /// 立即执行一次；`params` 为 `None` 时使用任务默认参数
    JobTrigger {
        id: String,
        params: Option<String>,
    },
    /// 预览接下来几次触发时间
    JobPreview {
        schedule: Schedule,
    },
    RunList {
        job_id: Option<String>,
        filter: RunFilter,
        offset: u64,
        limit: u32,
        follow: bool,
    },
    RunLog {
        run_id: i64,
        offset: u64,
        follow: bool,
    },
    RunKill {
        run_id: i64,
    },
    /// 清理结束时间早于 `before_days` 天的记录；0 表示全部已结束记录
    RunClear {
        job_id: Option<String>,
        before_days: u32,
    },
    JobReport {
        days: u32,
    },
    /// 只读查看系统 crontab
    CronSystem,
    /// 列出系统 crontab 中可迁移的计划任务
    CronEntries,
    /// 把所选计划任务迁移为任务调度中的任务；`comment_out` 时注释掉原来的行
    CronImport {
        ids: Vec<String>,
        comment_out: bool,
    },

    // 软件管理
    SoftwareList,
    /// 模拟执行，返回将要变化的软件包
    SoftwarePlan {
        software: Software,
        action: PackageAction,
    },
    /// 加入任务队列，后台按顺序执行；`confirmed_remove` 是用户确认过可以删除的软件包
    SoftwareApply {
        software: Option<Software>,
        action: PackageAction,
        confirmed_remove: Vec<String>,
    },
    SoftwareQueue {
        follow: bool,
    },
    SoftwareTaskLog {
        id: u64,
        offset: u64,
        follow: bool,
    },
    /// 取消排队中的任务
    SoftwareTaskCancel {
        id: u64,
    },
    /// 清理已结束的任务记录
    SoftwareTaskClear,
    SoftwareService {
        software: Software,
        action: ServiceAction,
    },
    SoftwareLogs {
        software: Software,
        lines: u32,
    },

    // 对象存储挂载
    StorageList,
    /// 新建（`id` 为空）或修改一个存储配置
    StorageSave(Box<StorageSpec>),
    StorageDelete {
        id: String,
    },
    /// 用保存的凭证列一下桶，验证配置可用
    StorageTest {
        id: String,
    },
    StorageMount {
        id: String,
    },
    StorageUnmount {
        id: String,
    },
    /// 安装 rclone 与 FUSE
    StorageInstall,
    /// 把已挂载的存储设为数据库备份目录
    StorageUseAsBackup {
        id: String,
    },

    // AI 助手：以 root 在服务器上执行命令、读写文本文件
    ExecRun {
        command: String,
        cwd: Option<String>,
        timeout_secs: u32,
    },
    /// 后台开始执行命令，返回编号（`Response::Ok`）。需服务端声明 `exec-stream`
    ExecStart {
        command: String,
        cwd: Option<String>,
        timeout_secs: u32,
    },
    /// 读取 `offset` 之后的输出；没有新输出时最多等待 `wait_ms` 毫秒（上限 25000）
    ExecPoll {
        id: String,
        offset: u64,
        wait_ms: u32,
    },
    /// 终止正在执行的命令
    ExecKill {
        id: String,
    },
    ExecReadFile {
        path: String,
    },
    ExecWriteFile {
        path: String,
        content: String,
    },
}

impl Request {
    /// 是否会修改服务器状态（用于审计日志与客户端超时设置）
    pub fn is_mutation(&self) -> bool {
        use Request::*;
        !matches!(
            self,
            SystemInfo
                | WebFiles { .. }
                | WebRead { .. }
                | WebTest { .. }
                | WebLogs { .. }
                | DbList
                | DbUsers
                | DbProcesses
                | DbBackups
                | DockerContainers
                | DockerLogs { .. }
                | DockerInspect { .. }
                | DockerStats
                | DockerImages
                | DockerVolumes
                | DockerNetworks
                | CertList
                | JobList { .. }
                | JobPreview { .. }
                | RunList { .. }
                | RunLog { .. }
                | JobReport { .. }
                | CronSystem
                | CronEntries
                | SoftwareList
                | SettingsGet
                | StorageList
                | StorageTest { .. }
                | FileList { .. }
                | FileSearch { .. }
                | FileRead { .. }
                | ExecReadFile { .. }
                | ExecPoll { .. }
                | FileDownload { .. }
                | FileSize { .. }
                | TrashList
                | SiteList { .. }
                | SiteGet { .. }
                | SiteLogs { .. }
                | SoftwarePlan { .. }
                | SoftwareQueue { .. }
                | SoftwareTaskLog { .. }
                | SoftwareLogs { .. }
        )
    }

    /// 是否记入审计日志：所有修改操作，以及读取文件内容
    pub fn audited(&self) -> bool {
        use Request::*;
        match self {
            FileRead { .. } | ExecReadFile { .. } => true,
            // 分块传输只记开始与结束
            FileDownload { offset, .. } => *offset == 0,
            FileUpload { offset, done, .. } => *offset == 0 || *done,
            other => other.is_mutation(),
        }
    }

    /// 界面自动轮询产生的请求
    pub fn is_passive(&self) -> bool {
        use Request::*;
        matches!(
            self,
            JobList { follow: true }
                | RunList { follow: true, .. }
                | RunLog { follow: true, .. }
                | SoftwareTaskLog { follow: true, .. }
                | SoftwareQueue { follow: true }
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub service: Service,
    pub installed: bool,
    /// systemd 单元名
    pub unit: Option<String>,
    pub active: bool,
    pub enabled: bool,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskUsage {
    pub mount: String,
    pub total_kb: u64,
    pub used_kb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemInfo {
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub uptime_secs: u64,
    pub cpus: u32,
    pub load: [f64; 3],
    pub mem_total_kb: u64,
    pub mem_available_kb: u64,
    pub disks: Vec<DiskUsage>,
    pub services: Vec<ServiceStatus>,
    pub server_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigFile {
    pub path: String,
    pub size: u64,
    /// `None` 表示该文件不适用启用/禁用
    pub enabled: Option<bool>,
}

/// 通用表格结果（数据库、容器、镜像等列表）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CertSource {
    /// 本工具管理（自签或上传）
    Local,
    /// certbot / Let's Encrypt
    LetsEncrypt,
    /// Caddy 自动签发（只读）
    Caddy,
    /// 宝塔面板管理的证书（只读，请在面板中管理）
    Panel,
    /// 站点配置里引用的证书文件（不在 opsd 管理的目录里，只读）
    Site,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CertInfo {
    pub name: String,
    pub source: CertSource,
    pub cert_path: String,
    pub key_path: String,
    pub domains: Vec<String>,
    pub issuer: String,
    pub not_after: String,
    pub days_left: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    /// 操作成功，附带可读的说明或命令输出
    Ok(String),
    System(SystemInfo),
    Files(Vec<ConfigFile>),
    Text(String),
    Table(Table),
    Certs(Vec<CertInfo>),
    Jobs(JobList),
    Runs(RunPage),
    Log(Box<LogChunk>),
    Times {
        times: Vec<i64>,
        utc_offset: i32,
    },
    Report(Report),
    Settings(ServerSettings),
    Listing(FileListing),
    TextFile(TextFile),
    Chunk(FileChunk),
    Trash(Vec<TrashItem>),
    Sites(Vec<SiteSummary>),
    Site(Box<SiteDetail>),
    Software(SoftwareList),
    Plan(SoftwarePlan),
    TaskLog(Box<SoftwareLog>),
    TaskQueue(Vec<SoftwareTask>),
    Exec(ExecResult),
    ExecChunk(ExecChunk),
    CronEntries(Vec<CronEntry>),
    Storage(StorageStatus),
}
