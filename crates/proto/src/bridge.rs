//! 命令行工具（v8ctl）与 V8 桌面客户端之间的授权与转发协议。
//!
//! 桌面客户端启动后在本机回环地址监听一个 WebSocket 服务（端口与进程号写在配置目录的
//! `bridge.json`，见 [`BridgeInfo`]），文本消息均为 JSON：
//!
//! - `/register`：CLI 发送 [`RegisterRequest`]，客户端弹窗让用户批准并选择可管理的服务器，
//!   期间依次回复 [`RegisterEvent::Pending`] 与 [`RegisterEvent::Granted`] / [`RegisterEvent::Denied`]；
//! - `/ops`：带令牌（`Authorization: Bearer`）；CLI 发 [`OpsCall`]，客户端回 [`OpsReply`]，
//!   服务器的密码和证书指纹始终留在客户端的密码库里；
//! - `/acp`：带令牌，ACP 代理（调用客户端里配置的 AI 助手），见桌面客户端的 ACP 代理服务。

use crate::{Request, Response};
use serde::{Deserialize, Serialize};

/// 配置目录里的发现文件名
pub const BRIDGE_FILE: &str = "bridge.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeInfo {
    pub port: u16,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRequest {
    /// 应用名称，显示在批准弹窗里，如 `V9CODE`
    pub name: String,
}

/// 授权范围内的一台服务器
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    /// 稳定标识（`用户名@地址`）
    pub id: String,
    /// 显示名称，没有设置时为地址
    pub name: String,
    pub address: String,
    pub username: String,
}

/// 一次授权的内容
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantInfo {
    pub name: String,
    pub servers: Vec<ServerInfo>,
    /// 允许调用客户端里配置的 AI 助手
    pub ai: bool,
    /// 只读：拒绝所有会修改服务器的请求
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RegisterEvent {
    /// 等待用户批准。`code` 同时显示在批准弹窗里，供用户核对是哪次请求
    Pending {
        code: String,
    },
    Granted {
        token: String,
        grant: GrantInfo,
    },
    Denied {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpsCall {
    pub id: u64,
    pub op: OpsOp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum OpsOp {
    /// 当前授权的内容（可用来确认令牌仍有效）
    Info,
    /// 连接某台服务器（名称、地址或 `用户名@地址`），返回它的功能声明
    Connect { server: String },
    /// 在某台服务器上执行请求
    Call { server: String, request: Request },
    /// 撤销自己的授权
    Revoke,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpsReply {
    pub id: u64,
    pub result: Result<OpsResult, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum OpsResult {
    Info(GrantInfo),
    Connected {
        server: ServerInfo,
        features: Vec<String>,
        idle_timeout_secs: u64,
    },
    Response(Response),
    Revoked,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_roundtrip() {
        let call = OpsCall {
            id: 7,
            op: OpsOp::Call {
                server: "web1".into(),
                request: Request::SystemInfo,
            },
        };
        let text = serde_json::to_string(&call).unwrap();
        let back: OpsCall = serde_json::from_str(&text).unwrap();
        assert!(matches!(back.op, OpsOp::Call { ref server, .. } if server == "web1"));
    }
}
