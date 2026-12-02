//! 服务端可在界面上修改的设置。

use serde::{Deserialize, Serialize};

/// 服务端支持目录设置时在登录回复中声明
pub const FEATURE_SETTINGS: &str = "settings";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerSettings {
    /// 新建静态站点时默认放在该目录下
    pub site_dir: String,
    /// 数据库备份保存目录
    pub backup_dir: String,
}
