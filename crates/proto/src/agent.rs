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

/// 服务端支持流式执行命令（`ExecStart` / `ExecPoll` / `ExecKill`）时在登录回复中声明
pub const FEATURE_EXEC_STREAM: &str = "exec-stream";

/// 流式执行的一次读取结果。偏移量都是输出流（标准输出与标准错误按到达顺序合并）中的字节位置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecChunk {
    /// 自 `offset` 起新产生的输出，只在 UTF-8 字符边界处截断
    pub data: String,
    /// 下一次读取应传入的偏移量
    pub next: u64,
    /// 请求的偏移量之前已被服务端丢弃（只保留最近 4 MB）的字节数
    pub skipped: u64,
    /// 命令已结束且输出已全部返回
    pub done: bool,
    /// 被信号终止或超时时为 `None`；仅 `done` 时有意义
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    /// 被 `ExecKill` 终止
    pub killed: bool,
}
