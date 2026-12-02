//! 记住服务器地址、用户名与已信任的指纹。绝不保存密码。

use crate::app::Notice;
use anyhow::{Context, Result};
use eframe::egui::ThemePreference;
use ops_client::i18n::tr;
use ops_client::i18n::Lang;
use ops_proto::ProxySettings;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize)]
pub struct Profile {
    pub address: String,
    pub username: String,
    pub fingerprint: String,
    /// 显示名称，空表示直接显示地址
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_group")]
    pub group: String,
    /// 标记颜色，`ui::login::COLORS` 的序号
    #[serde(default)]
    pub color: u8,
}

pub const DEFAULT_GROUP: &str = "default";

fn default_group() -> String {
    DEFAULT_GROUP.into()
}

/// 客户端配置目录
pub fn config_dir() -> Result<PathBuf> {
    Ok(path()?.parent().context(tr("路径无效"))?.to_path_buf())
}

fn path() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .context(tr("找不到配置目录"))?
        .join("ops-client")
        .join("profiles.json"))
}

/// 最近使用的排在最前
pub fn load() -> Vec<Profile> {
    path()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default()
}

pub fn save(list: &[Profile]) -> Result<()> {
    let p = path()?;
    std::fs::create_dir_all(p.parent().context(tr("路径无效"))?)?;
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(list)?)?;
    std::fs::rename(tmp, p)?;
    Ok(())
}

pub fn remember(list: &mut Vec<Profile>, profile: Profile) {
    list.retain(|p| !(p.address == profile.address && p.username == profile.username));
    list.insert(0, profile);
    list.truncate(MAX_PROFILES);
}

const MAX_PROFILES: usize = 200;

pub fn load_theme() -> ThemePreference {
    let text = path()
        .ok()
        .and_then(|p| std::fs::read_to_string(p.with_file_name("theme")).ok());
    match text.as_deref().map(str::trim) {
        Some("light") => ThemePreference::Light,
        Some("dark") => ThemePreference::Dark,
        _ => ThemePreference::System,
    }
}

pub fn save_theme(theme: ThemePreference) -> Result<()> {
    let p = path()?.with_file_name("theme");
    std::fs::create_dir_all(p.parent().context(tr("路径无效"))?)?;
    let value = match theme {
        ThemePreference::Light => "light",
        ThemePreference::Dark => "dark",
        ThemePreference::System => "system",
    };
    std::fs::write(p, value)?;
    Ok(())
}

pub fn load_language() -> Lang {
    path()
        .ok()
        .and_then(|p| std::fs::read_to_string(p.with_file_name("language")).ok())
        .and_then(|code| Lang::from_code(&code))
        .unwrap_or(Lang::Hans)
}

pub fn save_language(lang: Lang) -> Result<()> {
    let p = path()?.with_file_name("language");
    std::fs::create_dir_all(p.parent().context(tr("路径无效"))?)?;
    std::fs::write(p, lang.code())?;
    Ok(())
}

fn notices_path() -> Result<PathBuf> {
    Ok(path()?.with_file_name("notices.json"))
}

pub fn load_notices() -> Vec<Notice> {
    notices_path()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default()
}

pub fn save_notices(list: &[Notice]) -> Result<()> {
    let p = notices_path()?;
    std::fs::create_dir_all(p.parent().context(tr("路径无效"))?)?;
    let tmp = p.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    // 通知中可能带有服务器的错误输出，仅当前用户可读
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(&tmp)?, &serde_json::to_vec(list)?)?;
    std::fs::rename(tmp, p)?;
    Ok(())
}

fn proxy_path() -> Result<PathBuf> {
    Ok(path()?.with_file_name("proxy.json"))
}

pub fn load_proxy() -> ProxySettings {
    proxy_path()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default()
}

/// 代理密码以明文保存在本机，文件仅当前用户可读
pub fn save_proxy(proxy: &ProxySettings) -> Result<()> {
    let p = proxy_path()?;
    std::fs::create_dir_all(p.parent().context(tr("路径无效"))?)?;
    let tmp = p.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(&tmp)?, &serde_json::to_vec(proxy)?)?;
    std::fs::rename(tmp, p)?;
    Ok(())
}
