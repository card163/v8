//! 服务器软件管理：通过系统软件源安装、升级、卸载常用服务。

use serde::{Deserialize, Serialize};

/// 服务端支持软件管理时在登录回复中声明
pub const FEATURE_SOFTWARE: &str = "software";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Software {
    Nginx,
    Caddy,
    Mysql,
    Mariadb,
    Php,
    Redis,
    Docker,
    /// Let's Encrypt 证书客户端，没有常驻服务，通过定时器自动续期
    Certbot,
}

impl Software {
    pub const ALL: [Software; 8] = [
        Software::Nginx,
        Software::Caddy,
        Software::Mysql,
        Software::Mariadb,
        Software::Php,
        Software::Redis,
        Software::Docker,
        Software::Certbot,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Software::Nginx => "Nginx",
            Software::Caddy => "Caddy",
            Software::Mysql => "MySQL",
            Software::Mariadb => "MariaDB",
            Software::Php => "PHP-FPM",
            Software::Redis => "Redis",
            Software::Docker => "Docker",
            Software::Certbot => "Certbot",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackageAction {
    Install,
    Upgrade,
    /// 卸载软件包，保留数据与配置
    Remove,
    /// 更新软件源索引，不针对具体软件
    Refresh,
}

impl PackageAction {
    pub fn label(self) -> &'static str {
        match self {
            PackageAction::Install => "安装",
            PackageAction::Upgrade => "升级",
            PackageAction::Remove => "卸载",
            PackageAction::Refresh => "刷新软件源",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoftwareStatus {
    pub software: Software,
    /// 由系统包管理器安装
    pub installed: bool,
    /// 发现了不是由包管理器安装的程序（源码编译、面板等），值为其路径
    pub external: Option<String>,
    /// 已安装版本
    pub version: String,
    /// 软件源中可安装或可升级到的版本
    pub candidate: Option<String>,
    pub upgradable: bool,
    /// systemd 单元名
    pub unit: Option<String>,
    pub active: bool,
    pub enabled: bool,
    /// 不能安装时的原因
    pub blocked: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoftwareList {
    /// `apt` 或 `dnf` / `yum`
    pub manager: String,
    pub items: Vec<SoftwareStatus>,
}

/// 执行前模拟得到的软件包变化
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SoftwarePlan {
    pub install: Vec<String>,
    pub upgrade: Vec<String>,
    pub remove: Vec<String>,
    /// 队列中有任务时无法准确模拟，执行前再校验；此时只有 `remove` 有意义
    pub deferred: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskState {
    Queued,
    Running,
    Success,
    Failed,
    Cancelled,
    /// 执行中服务端重启，结果无法确认
    Lost,
}

impl TaskState {
    pub fn finished(self) -> bool {
        !matches!(self, TaskState::Queued | TaskState::Running)
    }
}

/// 队列中的一个安装类任务
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoftwareTask {
    pub id: u64,
    /// 刷新软件源时为 `None`
    pub software: Option<Software>,
    pub action: PackageAction,
    /// 提交时确认过可以删除的软件包
    pub confirmed_remove: Vec<String>,
    pub state: TaskState,
    pub queued_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub message: String,
}

impl SoftwareTask {
    pub fn title(&self) -> String {
        match self.software {
            Some(s) => format!("{} {}", self.action.label(), s.label()),
            None => self.action.label().to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoftwareLog {
    pub task: SoftwareTask,
    pub data: String,
    pub next_offset: u64,
}
