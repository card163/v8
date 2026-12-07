//! 可在界面上修改的目录设置，保存在数据目录中。
//!
//! 每次使用时读取文件，修改后立即对新的操作（含计划任务）生效。

use super::Context;
use crate::config::Paths;
use crate::util;
use anyhow::{bail, Context as _, Result};
use ops_proto::ServerSettings;
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

pub const DEFAULT_SITE_DIR: &str = "/www/wwwroot";

/// 这些目录及其子目录不能用作建站或备份目录
const SYSTEM: [&str; 11] = [
    "/bin", "/boot", "/dev", "/etc", "/lib", "/lib64", "/proc", "/run", "/sbin", "/sys", "/usr",
];

/// 未设置的项保留默认值
#[derive(Default, Serialize, Deserialize)]
struct Stored {
    #[serde(skip_serializing_if = "Option::is_none")]
    site_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup_dir: Option<PathBuf>,
}

fn file(paths: &Paths) -> PathBuf {
    paths.data_dir.join("settings.json")
}

fn load(paths: &Paths) -> Result<Stored> {
    match fs::read(file(paths)) {
        Ok(data) => serde_json::from_slice(&data).context("设置文件已损坏"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Stored::default()),
        Err(e) => Err(e).context("读取设置失败"),
    }
}

/// 设置里的备份目录，不检查它是否可用
pub(super) fn configured_backup_dir(paths: &Paths) -> Result<PathBuf> {
    Ok(load(paths)?
        .backup_dir
        .unwrap_or_else(|| paths.backup_dir.clone()))
}

/// 当前生效的备份目录。设置文件损坏时报错，避免把备份写到意料之外的位置；
/// 备份目录是对象存储挂载点却没有挂上时也报错，否则备份会悄悄写进本地磁盘。
pub fn backup_dir(paths: &Paths) -> Result<PathBuf> {
    let dir = configured_backup_dir(paths)?;
    super::storage::ensure_mounted(paths, &dir)?;
    Ok(dir)
}

pub fn site_dir(paths: &Paths) -> Result<PathBuf> {
    Ok(load(paths)?
        .site_dir
        .unwrap_or_else(|| DEFAULT_SITE_DIR.into()))
}

pub fn get(ctx: &Context) -> Result<ServerSettings> {
    Ok(ServerSettings {
        site_dir: site_dir(&ctx.paths)?.display().to_string(),
        backup_dir: configured_backup_dir(&ctx.paths)?.display().to_string(),
    })
}

/// 解析路径中已经存在部分的符号链接
pub(super) fn resolve(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(real) = fs::canonicalize(ancestor) {
            let rest = path.strip_prefix(ancestor).unwrap_or(Path::new(""));
            return real.components().chain(rest.components()).collect();
        }
    }
    path.to_path_buf()
}

pub(super) fn check(ctx: &Context, what: &str, value: &str) -> Result<PathBuf> {
    let path = Path::new(value.trim());
    if !path.is_absolute()
        || value.contains('\0')
        || value.len() > 1024
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        bail!("{what}需为绝对路径且不能包含 ..");
    }
    let clean: PathBuf = path.components().collect();
    // 配置文件与脚本中使用该路径，限制字符范围
    let plain = clean
        .to_str()
        .is_some_and(|s| s.chars().all(|c| c.is_alphanumeric() || "/._-".contains(c)));
    if !plain {
        bail!("{what}只能包含文字、数字和 / . _ -");
    }
    let real = resolve(&clean);
    for candidate in [&clean, &real] {
        if candidate.parent().is_none() || SYSTEM.iter().any(|s| candidate.starts_with(s)) {
            bail!("{what}不能使用系统目录 {}", candidate.display());
        }
        let private = ctx
            .private_paths()
            .iter()
            .any(|p| candidate.starts_with(p) || p.starts_with(candidate));
        if private {
            bail!("{what}不能与 opsd 自身的目录重叠");
        }
    }
    if clean.exists() && !clean.is_dir() {
        bail!("{} 不是目录", clean.display());
    }
    Ok(clean)
}

/// 备份会以 root 身份写入并用于恢复数据库，目录不能被其他用户改动
pub(super) fn trusted_backup_dir(path: &Path) -> Result<()> {
    let meta = fs::metadata(path)?;
    // SAFETY: geteuid 无副作用
    let me = unsafe { libc::geteuid() };
    if meta.uid() != me || meta.mode() & 0o022 != 0 {
        bail!(
            "备份目录 {} 需归 root 所有且不允许其他用户写入",
            path.display()
        );
    }
    Ok(())
}

pub fn set(ctx: &Context, settings: &ServerSettings) -> Result<String> {
    let site = check(ctx, "建站目录", &settings.site_dir)?;
    let backup = check(ctx, "备份目录", &settings.backup_dir)?;
    let (real_site, real_backup) = (resolve(&site), resolve(&backup));
    // 备份放在网站目录里可能被直接下载
    if real_backup.starts_with(&real_site) || real_site.starts_with(&real_backup) {
        bail!("备份目录与建站目录不能互相包含");
    }
    let old_backup = configured_backup_dir(&ctx.paths)?;
    if !site.exists() {
        fs::create_dir_all(&site).with_context(|| format!("创建 {} 失败", site.display()))?;
        fs::set_permissions(&site, fs::Permissions::from_mode(0o755))?;
    }
    if backup.exists() {
        trusted_backup_dir(&backup)?;
    } else {
        util::ensure_dir(&backup, 0o700)?;
    }
    // 现有的设置文件损坏时先报错，而不是悄悄覆盖
    load(&ctx.paths)?;
    let stored = Stored {
        site_dir: Some(site),
        backup_dir: Some(backup.clone()),
    };
    util::write_atomic(
        &file(&ctx.paths),
        &serde_json::to_vec_pretty(&stored)?,
        0o600,
    )?;
    if old_backup != backup {
        return Ok(format!(
            "设置已保存。原有备份仍在 {}，不会自动搬移",
            old_backup.display()
        ));
    }
    Ok("设置已保存".into())
}

/// 只修改备份目录，建站目录保持不变
pub fn set_backup_dir(ctx: &Context, dir: &Path) -> Result<()> {
    let backup = check(ctx, "备份目录", &dir.display().to_string())?;
    let stored = load(&ctx.paths)?;
    let real_site = resolve(
        &stored
            .site_dir
            .clone()
            .unwrap_or_else(|| DEFAULT_SITE_DIR.into()),
    );
    let real_backup = resolve(&backup);
    if real_backup.starts_with(&real_site) || real_site.starts_with(&real_backup) {
        bail!("备份目录与建站目录不能互相包含");
    }
    if backup.exists() {
        trusted_backup_dir(&backup)?;
    } else {
        util::ensure_dir(&backup, 0o700)?;
    }
    let stored = Stored {
        backup_dir: Some(backup),
        ..stored
    };
    util::write_atomic(
        &file(&ctx.paths),
        &serde_json::to_vec_pretty(&stored)?,
        0o600,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_are_validated_and_applied() {
        let root = std::env::temp_dir().join(format!("opsd-set-{}", util::random_hex(6).unwrap()));
        fs::create_dir_all(root.join("data")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let ctx = Context::new(Paths {
            data_dir: root.join("data"),
            backup_dir: root.join("default-backup"),
            ..Paths::default()
        });
        let p = |s: &str| root.join(s).display().to_string();
        let current = get(&ctx).unwrap();
        assert_eq!(current.site_dir, DEFAULT_SITE_DIR);
        assert_eq!(current.backup_dir, p("default-backup"));
        let with = |site: String, backup: String| ServerSettings {
            site_dir: site,
            backup_dir: backup,
        };
        for bad in [
            "relative",
            "/",
            "/etc/x",
            "/usr",
            "/a/../etc",
            "/a b",
            "/a;b",
        ] {
            assert!(set(&ctx, &with(bad.into(), p("b"))).is_err(), "{bad}");
            assert!(set(&ctx, &with(p("s"), bad.into())).is_err(), "{bad}");
        }
        assert!(set(&ctx, &with(p("data/x"), p("b"))).is_err());
        assert!(set(&ctx, &with(p("s"), p("s/backup"))).is_err());
        assert!(set(&ctx, &with(p("b/sites"), p("b"))).is_err());
        // 经链接指向系统目录
        std::os::unix::fs::symlink("/etc", root.join("sneak")).unwrap();
        assert!(set(&ctx, &with(p("sneak/x"), p("b"))).is_err());
        // 其他用户可写的备份目录
        fs::create_dir_all(root.join("shared")).unwrap();
        fs::set_permissions(root.join("shared"), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(set(&ctx, &with(p("s"), p("shared"))).is_err());

        let message = set(&ctx, &with(p("sites/"), p("bk"))).unwrap();
        assert!(message.contains("原有备份仍在"));
        assert_eq!(backup_dir(&ctx.paths).unwrap(), root.join("bk"));
        assert_eq!(site_dir(&ctx.paths).unwrap(), root.join("sites"));
        assert_eq!(fs::metadata(root.join("bk")).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(file(&ctx.paths)).unwrap().mode() & 0o777,
            0o600
        );
        fs::write(file(&ctx.paths), "{").unwrap();
        assert!(backup_dir(&ctx.paths).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
