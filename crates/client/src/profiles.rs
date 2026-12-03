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

/// 记住连接过的服务器：已有的原位更新（保留手动排好的顺序），新的排在最前
pub fn remember(list: &mut Vec<Profile>, profile: Profile) {
    match list
        .iter_mut()
        .find(|p| p.address == profile.address && p.username == profile.username)
    {
        Some(old) => *old = profile,
        None => {
            list.insert(0, profile);
            list.truncate(MAX_PROFILES);
        }
    }
}

/// 拖动排序：把 `from` 移到 `to` 的位置（向下拖放在目标之后，向上拖放在目标之前），
/// 并归入目标所在的分组
pub fn move_profile(list: &mut Vec<Profile>, from: usize, to: usize) {
    if from == to || from >= list.len() || to >= list.len() {
        return;
    }
    let group = list[to].group.clone();
    let mut moved = list.remove(from);
    moved.group = group;
    list.insert(to, moved);
}

#[derive(Serialize, Deserialize)]
struct Export {
    version: u32,
    servers: Vec<Profile>,
}

/// 导出服务器列表（地址、用户名、指纹、名称、分组、颜色），不含密码
pub fn export_to(list: &[Profile], path: &std::path::Path) -> Result<()> {
    let data = serde_json::to_vec_pretty(&Export {
        version: 1,
        servers: list.to_vec(),
    })?;
    std::fs::write(path, data)?;
    Ok(())
}

/// 导入服务器列表：已存在的（地址与用户名相同）跳过，其余追加到末尾。返回新增数量
pub fn import_from(list: &mut Vec<Profile>, path: &std::path::Path) -> Result<usize> {
    let data = std::fs::read(path)?;
    let incoming: Vec<Profile> = match serde_json::from_slice::<Export>(&data) {
        Ok(file) => file.servers,
        Err(_) => serde_json::from_slice(&data).context(tr("不是有效的服务器列表文件"))?,
    };
    let mut added = 0;
    for mut p in incoming {
        p.address = p.address.trim().to_string();
        p.username = p.username.trim().to_string();
        if p.address.is_empty() || p.username.is_empty() {
            continue;
        }
        if p.group.trim().is_empty() {
            p.group = DEFAULT_GROUP.into();
        }
        p.color = p.color.min(7);
        if list
            .iter()
            .any(|o| o.address == p.address && o.username == p.username)
        {
            continue;
        }
        if list.len() >= MAX_PROFILES {
            break;
        }
        list.push(p);
        added += 1;
    }
    Ok(added)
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

#[cfg(test)]
mod list_tests {
    use super::*;

    fn p(addr: &str, group: &str) -> Profile {
        Profile {
            address: addr.into(),
            username: "admin".into(),
            fingerprint: String::new(),
            name: String::new(),
            group: group.into(),
            color: 0,
        }
    }

    fn order(list: &[Profile]) -> Vec<&str> {
        list.iter().map(|p| p.address.as_str()).collect()
    }

    #[test]
    fn move_down_goes_after_target_and_up_goes_before() {
        let mut l = vec![p("a", "x"), p("b", "x"), p("c", "y")];
        move_profile(&mut l, 0, 1);
        assert_eq!(order(&l), ["b", "a", "c"]);
        move_profile(&mut l, 2, 0);
        assert_eq!(order(&l), ["c", "b", "a"]);
        // 拖到其他分组的行上，归入该分组
        assert_eq!(l[0].group, "x");
    }

    #[test]
    fn remember_keeps_position() {
        let mut l = vec![p("a", "x"), p("b", "x")];
        remember(&mut l, p("b", "y"));
        assert_eq!(order(&l), ["a", "b"]);
        assert_eq!(l[1].group, "y");
        remember(&mut l, p("c", "x"));
        assert_eq!(order(&l), ["c", "a", "b"]);
    }

    #[test]
    fn export_then_import_skips_existing() {
        let dir = std::env::temp_dir().join(format!("v8-profiles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("s.json");
        export_to(&[p("a", "x"), p("b", "x")], &file).unwrap();
        let mut l = vec![p("a", "z")];
        assert_eq!(import_from(&mut l, &file).unwrap(), 1);
        assert_eq!(order(&l), ["a", "b"]);
        assert_eq!(l[0].group, "z");
        std::fs::write(&file, b"not json").unwrap();
        assert!(import_from(&mut l, &file).is_err());
        std::fs::remove_dir_all(dir).ok();
    }
}
