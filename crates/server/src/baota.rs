//! 宝塔面板（BT Panel）兼容。
//!
//! 装了宝塔的服务器上，软件在 `/www/server` 下，由 `/etc/init.d/<名称>` 脚本管理而不是 systemd，
//! Nginx 的站点配置在 `/www/server/panel/vhost/nginx`，证书在 `/www/server/panel/vhost/cert`。
//! 这里识别这套结构，并提供服务控制、命令查找所需的辅助函数。

use crate::exec::{self, DEFAULT_TIMEOUT};
use anyhow::{bail, Result};
use ops_proto::ServiceAction;
use std::path::{Path, PathBuf};

/// 面板所在的根目录
const BASE: &str = "/";

/// 面板自身的目录（存在即认为装了宝塔）
pub fn panel_dir(base: &Path) -> PathBuf {
    base.join("www/server/panel")
}

pub fn present() -> bool {
    panel_dir(Path::new(BASE)).is_dir()
}

/// 宝塔自带软件的可执行文件目录；没有宝塔时为空
pub fn bin_dirs() -> Vec<PathBuf> {
    if !present() {
        return Vec::new();
    }
    let mut dirs: Vec<PathBuf> = [
        "/www/server/nginx/sbin",
        "/www/server/mysql/bin",
        "/www/server/redis/src",
        "/www/server/php/bin",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    // PHP 按版本分目录：/www/server/php/74/{bin,sbin}
    if let Ok(entries) = std::fs::read_dir("/www/server/php") {
        for e in entries.flatten() {
            dirs.push(e.path().join("bin"));
            dirs.push(e.path().join("sbin"));
        }
    }
    dirs
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// 宝塔为软件创建的 SysV 启动脚本
pub fn init_script(name: &str) -> Option<PathBuf> {
    if !present() || !safe_name(name) {
        return None;
    }
    let path = Path::new("/etc/init.d").join(name);
    path.is_file().then_some(path)
}

/// 服务对应的进程名，用来判断是否在运行
fn process_name(name: &str) -> &str {
    match name {
        "mysqld" | "mysql" | "mariadb" => "mysqld",
        "redis" => "redis-server",
        n if n.starts_with("php-fpm") => "php-fpm",
        n => n,
    }
}

pub async fn active(name: &str) -> bool {
    exec::run("pgrep", &["-x", process_name(name)], DEFAULT_TIMEOUT)
        .await
        .is_ok_and(|o| o.success)
}

/// 是否设置了开机启动：运行级别目录里有 S??<名称> 链接
pub fn enabled(name: &str) -> bool {
    ["/etc/rc.d/rc3.d", "/etc/rc3.d"].iter().any(|dir| {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                let file = e.file_name().to_string_lossy().into_owned();
                file.starts_with('S')
                    && file[1..].trim_start_matches(|c: char| c.is_ascii_digit()) == name
            })
        })
    })
}

pub async fn control(name: &str, action: ServiceAction) -> Result<String> {
    let Some(script) = init_script(name) else {
        bail!("未找到 {name} 的启动脚本");
    };
    let script = script.to_string_lossy().into_owned();
    let verb = match action {
        ServiceAction::Start => "start",
        ServiceAction::Stop => "stop",
        ServiceAction::Restart => "restart",
        ServiceAction::Reload => "reload",
        ServiceAction::Enable | ServiceAction::Disable => {
            let state = if action == ServiceAction::Enable {
                "on"
            } else {
                "off"
            };
            if exec::which("chkconfig").is_none() {
                bail!("这台服务器的开机启动由宝塔管理，请在宝塔面板中修改");
            }
            exec::check("chkconfig", &[name, state], DEFAULT_TIMEOUT).await?;
            return Ok(format!("已执行 chkconfig {name} {state}"));
        }
    };
    exec::check(&script, &[verb], DEFAULT_TIMEOUT * 2).await?;
    Ok(format!("已执行 {script} {verb}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_names_and_safe_names() {
        assert_eq!(process_name("mysqld"), "mysqld");
        assert_eq!(process_name("redis"), "redis-server");
        assert_eq!(process_name("php-fpm-74"), "php-fpm");
        assert_eq!(process_name("nginx"), "nginx");
        assert!(safe_name("php-fpm-74") && !safe_name("../x") && !safe_name(""));
    }
}
