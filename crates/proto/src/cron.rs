//! 把系统 crontab 中的计划任务迁移到任务调度。

use serde::{Deserialize, Serialize};

/// 系统 crontab 里的一条计划任务
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronEntry {
    /// 由文件与行内容得出，重新读取后保持不变
    pub id: String,
    pub file: String,
    pub line: u32,
    /// 运行任务的用户
    pub user: String,
    /// 5 段 cron 表达式
    pub schedule: String,
    pub command: String,
    /// 来源系统自己给的任务名称（宝塔面板的计划任务名）
    #[serde(default)]
    pub name: Option<String>,
    /// 该行之前文件里声明的环境变量（SHELL、PATH、自定义变量等）
    pub env: Vec<(String, String)>,
    /// 由系统软件包安装的文件（如 certbot、php），默认不迁移
    pub packaged: bool,
    /// 不能自动迁移的原因
    pub unsupported: Option<String>,
}
