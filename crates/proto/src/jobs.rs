//! 任务调度（单机版，概念参照 XXL-JOB）。时间一律为 Unix 秒。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Schedule {
    /// 5 段（分 时 日 月 周）或 6 段（秒 分 时 日 月 周）cron 表达式，按服务器本地时间
    Cron(String),
    /// 固定间隔
    Interval { secs: u64 },
    /// 仅手动触发或作为子任务
    Manual,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    /// 用 bash 执行脚本
    #[default]
    Shell,
    /// 用 python3 执行脚本
    Python,
    /// 发起 HTTP 请求，2xx 视为成功
    Http,
    /// 备份 MySQL / MariaDB 数据库到服务器磁盘
    Backup,
}

/// 服务端支持备份数据库任务时在登录回复中声明
pub const FEATURE_BACKUP_JOB: &str = "backup-job";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSpec {
    /// 要备份的数据库；空字符串表示全部用户数据库
    pub database: String,
    /// 每个数据库保留本任务最新的几份
    pub keep: u16,
}

impl Default for BackupSpec {
    fn default() -> Self {
        BackupSpec {
            database: String::new(),
            keep: 3,
        }
    }
}

/// 上一次执行尚未结束时如何处理新的触发
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Blocking {
    /// 排队依次执行
    #[default]
    Serial,
    /// 丢弃本次触发
    DiscardLater,
    /// 终止正在执行的，改为执行本次
    CoverEarlier,
    /// 放到后台并发执行，互不影响
    Parallel,
}

/// 服务停机等原因错过触发时间时如何处理
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Misfire {
    #[default]
    Skip,
    /// 恢复后补执行一次
    FireOnce,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpCall {
    /// GET / POST / PUT / DELETE / HEAD
    pub method: String,
    pub url: String,
    /// 每项形如 `Name: value`
    pub headers: Vec<String>,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    /// 新建时留空，由服务端分配
    pub id: String,
    pub name: String,
    pub description: String,
    pub schedule: Schedule,
    pub kind: JobKind,
    /// 运行任务的系统用户
    pub user: String,
    /// Shell / Python 脚本内容
    pub script: String,
    /// `kind` 为 Http 时使用
    pub http: HttpCall,
    /// 默认参数。脚本中为 `$1` 和环境变量 `OPS_PARAM`；HTTP 中替换 `${param}`
    pub params: String,
    /// 0 表示不限时
    pub timeout_secs: u64,
    /// 失败或超时后的重试次数
    pub retries: u8,
    pub retry_interval_secs: u64,
    pub blocking: Blocking,
    /// 并发模式下同一任务最多同时运行的实例数
    #[serde(default = "default_max_parallel")]
    pub max_parallel: u16,
    pub misfire: Misfire,
    /// 本任务成功后依次触发的任务 id
    pub children: Vec<String>,
    /// 最终失败时通知的 Webhook（钉钉 / 企业微信 / 飞书 / 通用 JSON）
    pub alert_webhook: String,
    /// 成功时也向该 Webhook 发送通知
    #[serde(default)]
    pub notify_success: bool,
    /// `kind` 为 Backup 时使用
    #[serde(default)]
    pub backup: BackupSpec,
    /// 是否按调度自动触发
    pub enabled: bool,
}

fn default_max_parallel() -> u16 {
    20
}

impl Default for Job {
    fn default() -> Self {
        Job {
            id: String::new(),
            name: String::new(),
            description: String::new(),
            schedule: Schedule::Cron("0 0 3 * * *".into()),
            kind: JobKind::Shell,
            user: "root".into(),
            script: String::new(),
            http: HttpCall {
                method: "GET".into(),
                ..Default::default()
            },
            params: String::new(),
            timeout_secs: 3600,
            retries: 0,
            retry_interval_secs: 30,
            blocking: Blocking::Serial,
            max_parallel: default_max_parallel(),
            misfire: Misfire::Skip,
            children: Vec::new(),
            alert_webhook: String::new(),
            notify_success: false,
            backup: BackupSpec::default(),
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Trigger {
    Schedule,
    Manual,
    Retry,
    /// 父任务成功后触发
    Parent,
    /// 补执行错过的调度
    Misfire,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    Queued,
    Running,
    Success,
    Failed,
    Timeout,
    /// 被手动终止或被后续触发覆盖
    Killed,
    /// 按阻塞策略丢弃
    Discarded,
    /// 服务重启导致结果未知
    Lost,
}

impl RunStatus {
    pub fn finished(self) -> bool {
        !matches!(self, RunStatus::Queued | RunStatus::Running)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: i64,
    pub job_id: String,
    pub job_name: String,
    pub trigger: Trigger,
    pub params: String,
    pub status: RunStatus,
    pub exit_code: Option<i32>,
    /// 第几次尝试，从 1 开始
    pub attempt: u32,
    pub queued_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    /// 失败或丢弃的原因
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobView {
    pub job: Job,
    pub next_fire: Option<i64>,
    pub running: u32,
    pub queued: u32,
    pub last_run: Option<Run>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobList {
    pub jobs: Vec<JobView>,
    /// 服务器时区相对 UTC 的偏移秒数
    pub utc_offset: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunFilter {
    #[default]
    All,
    Active,
    Success,
    /// 失败、超时或结果未知
    Problem,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunPage {
    pub runs: Vec<Run>,
    pub total: u64,
    pub offset: u64,
    pub utc_offset: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogChunk {
    pub run: Run,
    pub data: String,
    /// 下次读取的起始位置
    pub next_offset: u64,
    /// 执行已结束且日志已读完
    pub complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DayCount {
    /// 服务器本地日期 `YYYY-MM-DD`
    pub date: String,
    pub success: u64,
    pub failed: u64,
    /// 终止、丢弃等
    pub other: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Report {
    pub jobs_total: u64,
    pub jobs_enabled: u64,
    pub running: u64,
    /// 按日期升序，包含没有执行记录的日期
    pub days: Vec<DayCount>,
}
