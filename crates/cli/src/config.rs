//! 连接配置：服务器地址、用户名与已信任的证书指纹。**不保存密码**。
//!
//! 保存在 `<配置目录>/v8ctl/profiles.json`（可用环境变量 `V8_CONFIG` 指定文件）。

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Profile {
    pub addr: String,
    pub user: String,
    pub fingerprint: String,
    /// 代理地址，如 `socks5://127.0.0.1:1080`。不含用户名密码（需要时用 V8_PROXY 或 --proxy）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Profiles {
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
}

pub fn path() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("V8_CONFIG").filter(|p| !p.is_empty()) {
        return Ok(p.into());
    }
    Ok(dirs::config_dir()
        .context("找不到用户配置目录，请设置 V8_CONFIG")?
        .join("v8ctl")
        .join("profiles.json"))
}

impl Profiles {
    pub fn load() -> Result<Self> {
        let path = path()?;
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("配置文件格式错误: {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("无法读取 {}", path.display())),
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, serde_json::to_vec_pretty(self)?)
            .with_context(|| format!("无法写入 {}", path.display()))
    }

    /// 按名称取；名称为空时用默认配置，只有一个配置时也用它
    pub fn resolve(&self, name: Option<&str>) -> Result<Option<(&str, &Profile)>> {
        let name = match name {
            Some(n) => n,
            None => match (&self.default, self.profiles.len()) {
                (Some(d), _) => d.as_str(),
                (None, 1) => self.profiles.keys().next().unwrap().as_str(),
                _ => return Ok(None),
            },
        };
        match self.profiles.get_key_value(name) {
            Some((k, v)) => Ok(Some((k.as_str(), v))),
            None => bail!("没有名为 {name} 的配置（v8ctl profile list 查看）"),
        }
    }
}
