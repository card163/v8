//! 站点管理：先列出站点，再对单个站点做分项设置。

use serde::{Deserialize, Serialize};

/// 服务端支持站点管理时在登录回复中声明
pub const FEATURE_SITES: &str = "sites";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SiteCert {
    pub cert_path: String,
    pub key_path: String,
    /// 证书无法读取时为 `None`
    pub days_left: Option<i64>,
}

/// 列表中的一行。一个配置文件对应一个站点。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SiteSummary {
    pub path: String,
    pub domains: Vec<String>,
    /// 监听端口
    pub ports: Vec<String>,
    /// `None` 表示该文件不支持启用 / 停用
    pub enabled: Option<bool>,
    pub root: Option<String>,
    /// `location /` 的反向代理目标
    pub proxy: Option<String>,
    /// PHP-FPM 地址
    pub php: Option<String>,
    pub ssl: Option<SiteCert>,
    /// 不能分项设置的原因（仍可直接编辑配置文件）
    pub readonly: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Redirect {
    /// 来源路径，如 `/old`
    pub path: String,
    pub target: String,
    /// 301 或 302
    pub code: u16,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum AccessMode {
    #[default]
    Off,
    /// 拒绝列表中的地址
    Deny,
    /// 只允许列表中的地址
    Allow,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AccessRule {
    pub mode: AccessMode,
    /// IP 或 CIDR
    pub addresses: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateLimit {
    /// 每个连接的速度上限（KB/s）
    pub rate_kb: u32,
    /// 前多少 KB 不限速
    pub after_kb: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hotlink {
    /// 受保护的扩展名
    pub extensions: Vec<String>,
    /// 除本站域名外允许引用的域名
    pub allowed: Vec<String>,
    /// 是否允许没有 Referer 的请求
    pub allow_empty: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SiteDetail {
    pub summary: SiteSummary,
    /// 配置文件内容摘要，保存时用于发现他人修改
    pub revision: String,
    /// 配置文件原文
    pub content: String,
    pub index: String,
    /// `location /` 中的 try_files 参数
    pub try_files: Option<String>,
    pub force_https: bool,
    pub redirects: Vec<Redirect>,
    pub access: AccessRule,
    pub rate_limit: Option<RateLimit>,
    pub hotlink: Option<Hotlink>,
    /// 服务器上发现的 PHP-FPM 套接字
    pub php_sockets: Vec<String>,
    pub access_log: String,
    pub error_log: String,
}

/// 一次保存只修改一个分项
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SiteChange {
    Domains(Vec<String>),
    Directory {
        root: String,
        index: String,
    },
    /// `None` 关闭 HTTPS
    Ssl(Option<SslSetting>),
    /// 粘贴自备证书：服务端校验后保存为本站专用证书并启用 HTTPS
    SslCustom {
        cert_pem: String,
        key_pem: String,
        force_https: bool,
    },
    Php(Option<String>),
    Proxy(Option<String>),
    /// 伪静态：`location /` 的 try_files 参数
    Rewrite(String),
    Redirects(Vec<Redirect>),
    Access(AccessRule),
    RateLimit(Option<RateLimit>),
    Hotlink(Option<Hotlink>),
    /// 直接保存配置文件内容
    Raw(String),
}

impl SiteChange {
    pub fn label(&self) -> &'static str {
        match self {
            SiteChange::Domains(_) => "域名",
            SiteChange::Directory { .. } => "网站目录",
            SiteChange::Ssl(_) | SiteChange::SslCustom { .. } => "SSL",
            SiteChange::Php(_) => "PHP",
            SiteChange::Proxy(_) => "反向代理",
            SiteChange::Rewrite(_) => "伪静态",
            SiteChange::Redirects(_) => "重定向",
            SiteChange::Access(_) => "访问限制",
            SiteChange::RateLimit(_) => "流量限制",
            SiteChange::Hotlink(_) => "防盗链",
            SiteChange::Raw(_) => "配置文件",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SslSetting {
    pub cert_path: String,
    pub key_path: String,
    pub force_https: bool,
}
