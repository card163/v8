//! AI 助手（ACP agent）使用的服务器操作：执行命令、读写文本文件。

use serde::{Deserialize, Serialize};

/// 服务端允许执行命令时在登录回复中声明（可在服务端配置中关闭）
pub const FEATURE_EXEC: &str = "exec";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    /// 被信号终止或超时时为 `None`
    pub exit_code: Option<i32>,
    /// 标准输出与标准错误，超长时只保留末尾
    pub output: String,
    pub truncated: bool,
    pub timed_out: bool,
}
