use crate::baota;
use crate::exec::{self, DEFAULT_TIMEOUT};
use anyhow::{bail, Result};
use ops_proto::{DiskUsage, Service, ServiceAction, ServiceStatus, SystemInfo};
use std::time::Duration;

const QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// 各发行版上可能的单元名与可执行文件
fn candidates(s: Service) -> (&'static [&'static str], &'static [&'static str]) {
    match s {
        Service::Nginx => (&["nginx"], &["nginx"]),
        Service::Caddy => (&["caddy"], &["caddy"]),
        Service::Mysql => (&["mysqld", "mysql", "mariadb"], &["mysqld", "mariadbd"]),
        Service::Docker => (&["docker"], &["docker"]),
        Service::Cron => (&["crond", "cron"], &["crond", "cron"]),
    }
}

pub struct Unit {
    pub name: String,
    pub active: bool,
    pub enabled: bool,
}

/// 名称前缀：不是 systemd 单元而是宝塔的 init.d 脚本
const INIT_PREFIX: &str = "init:";

/// 宝塔管理的服务：没有 systemd 单元，用 `/etc/init.d/<名称>` 控制
async fn init_unit(name: &str) -> Option<Unit> {
    baota::init_script(name)?;
    Some(Unit {
        name: format!("{INIT_PREFIX}{name}"),
        active: baota::active(name).await,
        enabled: baota::enabled(name),
    })
}

/// 该用 init.d 脚本而不是 systemd 单元吗。
/// 没有单元，或者单元只是 systemd 从 init.d 脚本自动生成的包装
/// （`/run/systemd/generator*`）时——宝塔用脚本直接启动服务，systemd 并不知道它在运行，
/// 包装单元永远显示“未运行”，按它启停还会再起一个进程。
fn prefer_init(load_state: &str, fragment_path: &str) -> bool {
    load_state != "loaded" || fragment_path.starts_with("/run/systemd/generator")
}

/// 按顺序查找第一个存在的 systemd 服务（宝塔上回退到 init.d 脚本）
pub async fn find_unit<S: AsRef<str>>(names: &[S]) -> Option<Unit> {
    for candidate in names {
        // 允许传入带或不带后缀的单元名
        let candidate = candidate.as_ref();
        let service = if candidate.ends_with(".timer") {
            candidate.to_string()
        } else {
            format!("{}.service", candidate.trim_end_matches(".service"))
        };
        let args = [
            "show",
            "--property=Id,LoadState,ActiveState,UnitFileState,FragmentPath",
            service.as_str(),
        ];
        let out = exec::run("systemctl", &args, QUERY_TIMEOUT).await.ok();
        let Some(out) = out else {
            // 没有 systemd：宝塔的 init.d 脚本
            if let Some(unit) = init_unit(candidate).await {
                return Some(unit);
            }
            continue;
        };
        let get = |key: &str| {
            out.stdout
                .lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                .unwrap_or("")
                .to_string()
        };
        if prefer_init(&get("LoadState"), &get("FragmentPath")) {
            if let Some(unit) = init_unit(candidate).await {
                return Some(unit);
            }
        }
        if get("LoadState") == "loaded" {
            // Id 是真实单元名（别名无法 enable/disable）
            return Some(Unit {
                name: get("Id"),
                active: matches!(get("ActiveState").as_str(), "active" | "reloading"),
                enabled: get("UnitFileState") == "enabled",
            });
        }
    }
    None
}

async fn version(s: Service) -> String {
    let (program, arg) = match s {
        Service::Nginx => ("nginx", "-v"),
        Service::Caddy => ("caddy", "version"),
        Service::Mysql if exec::which("mariadb").is_some() => ("mariadb", "--version"),
        Service::Mysql => ("mysql", "--version"),
        Service::Docker => ("docker", "--version"),
        Service::Cron => return String::new(),
    };
    match exec::run(program, &[arg], QUERY_TIMEOUT).await {
        Ok(o) if o.success => o.combined().lines().next().unwrap_or("").to_string(),
        _ => String::new(),
    }
}

pub async fn status(s: Service) -> ServiceStatus {
    let unit = find_unit(candidates(s).0).await;
    let installed = unit.is_some() || candidates(s).1.iter().any(|b| exec::which(b).is_some());
    ServiceStatus {
        service: s,
        installed,
        active: unit.as_ref().is_some_and(|u| u.active),
        enabled: unit.as_ref().is_some_and(|u| u.enabled),
        unit: unit.map(|u| u.name),
        version: if installed {
            version(s).await
        } else {
            String::new()
        },
    }
}

pub async fn control(service: Service, action: ServiceAction) -> Result<String> {
    let Some(unit) = find_unit(candidates(service).0).await else {
        bail!("未找到 {} 的 systemd 服务", service.label());
    };
    control_unit(&unit.name, action).await
}

pub async fn control_unit(unit: &str, action: ServiceAction) -> Result<String> {
    if let Some(name) = unit.strip_prefix(INIT_PREFIX) {
        return baota::control(name, action).await;
    }
    let verb = match action {
        ServiceAction::Start => "start",
        ServiceAction::Stop => "stop",
        ServiceAction::Restart => "restart",
        ServiceAction::Reload => "reload",
        ServiceAction::Enable => "enable",
        ServiceAction::Disable => "disable",
    };
    exec::check("systemctl", &[verb, unit], DEFAULT_TIMEOUT * 2).await?;
    Ok(format!("已执行 systemctl {verb} {unit}"))
}

fn read_trim(path: &str) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn meminfo_value(text: &str, key: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

fn parse_df(text: &str) -> Vec<DiskUsage> {
    let mut seen = std::collections::HashSet::new();
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 6 || !(f[0].starts_with("/dev/") || f[5] == "/") || !seen.insert(f[0]) {
                return None;
            }
            Some(DiskUsage {
                mount: f[5..].join(" "),
                total_kb: f[1].parse().ok()?,
                used_kb: f[2].parse().ok()?,
            })
        })
        .collect()
}

pub async fn info() -> Result<SystemInfo> {
    let os = std::fs::read_to_string("/etc/os-release")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| v.trim_matches('"').to_string())
        .unwrap_or_else(|| std::env::consts::OS.to_string());
    let uptime = read_trim("/proc/uptime")
        .split_whitespace()
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0) as u64;
    let loadavg = read_trim("/proc/loadavg");
    let mut load = [0.0; 3];
    for (slot, v) in load.iter_mut().zip(loadavg.split_whitespace()) {
        *slot = v.parse().unwrap_or(0.0);
    }
    let mem = read_trim("/proc/meminfo");
    let disks = match exec::run("df", &["-kP"], QUERY_TIMEOUT).await {
        Ok(o) => parse_df(&o.stdout),
        Err(_) => Vec::new(),
    };
    let mut tasks = tokio::task::JoinSet::new();
    for (i, s) in Service::ALL.into_iter().enumerate() {
        tasks.spawn(async move { (i, status(s).await) });
    }
    let mut services = tasks.join_all().await;
    services.sort_by_key(|(i, _)| *i);
    Ok(SystemInfo {
        hostname: read_trim("/proc/sys/kernel/hostname"),
        os,
        kernel: read_trim("/proc/sys/kernel/osrelease"),
        uptime_secs: uptime,
        cpus: std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1),
        load,
        mem_total_kb: meminfo_value(&mem, "MemTotal"),
        mem_available_kb: meminfo_value(&mem, "MemAvailable"),
        disks,
        services: services.into_iter().map(|(_, s)| s).collect(),
        server_version: env!("CARGO_PKG_VERSION").into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_sysv_wrappers_defer_to_the_init_script() {
        // 宝塔服务器上实测：nginx.service 是 systemd 从 /etc/init.d/nginx 生成的，永远是 inactive
        assert!(prefer_init(
            "loaded",
            "/run/systemd/generator.late/nginx.service"
        ));
        assert!(prefer_init("not-found", ""));
        // 真正的 systemd 单元不受影响
        assert!(!prefer_init(
            "loaded",
            "/usr/lib/systemd/system/nginx.service"
        ));
        assert!(!prefer_init("loaded", "/etc/systemd/system/docker.service"));
    }

    #[test]
    fn parsers() {
        assert_eq!(
            meminfo_value("MemTotal:  100 kB\nMemAvailable: 7 kB", "MemAvailable"),
            7
        );
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                  /dev/vda1 100 40 60 40% /\ntmpfs 10 0 10 0% /run\n/dev/vda1 100 40 60 40% /bind";
        let d = parse_df(df);
        assert_eq!(d.len(), 1);
        assert_eq!((d[0].total_kb, d[0].used_kb), (100, 40));
    }
}
