//! 服务器软件管理：状态查询、变更预览、提交到队列与执行、服务控制。

mod packages;
mod queue;

pub use queue::{Queue, Runner};

use super::system;
use crate::exec::{self, DEFAULT_TIMEOUT};
use anyhow::{bail, Context as _, Result};
use ops_proto::{
    PackageAction, ServiceAction, Software, SoftwareList, SoftwarePlan, SoftwareStatus,
    SoftwareTask,
};
use packages::Manager;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const REFRESH_TIMEOUT: Duration = Duration::from_secs(600);

type Versions = HashMap<String, String>;

/// 最近一次查到的软件源版本。队列执行时包管理器被占用，查询会长时间等待，改用缓存。
static CANDIDATES: Mutex<Option<Versions>> = Mutex::new(None);

struct Snapshot {
    manager: Manager,
    installed: Versions,
    candidates: Versions,
    /// 查找非软件包方式安装的程序
    find_program: fn(Software) -> Option<PathBuf>,
}

/// 非软件包安装的程序：(按命令名查找, 固定路径)
fn external_locations(s: Software) -> (&'static [&'static str], &'static [&'static str]) {
    match s {
        Software::Nginx => (
            &["nginx"],
            &[
                "/usr/local/nginx/sbin/nginx",
                "/www/server/nginx/sbin/nginx",
            ],
        ),
        Software::Caddy => (&["caddy"], &[]),
        Software::Mysql | Software::Mariadb => (
            &["mysqld", "mariadbd"],
            &[
                "/usr/local/mysql/bin/mysqld",
                "/www/server/mysql/bin/mysqld",
            ],
        ),
        // 不按 `php` 命令名查找：/usr/bin/php 可能只是软件包安装的命令行版本，
        // 不应因此阻止安装 php-fpm。/usr/local 下的程序不归包管理器管理。
        Software::Php => (
            &["php-fpm", "php.bin"],
            &[
                "/usr/local/bin/php",
                "/usr/local/php/bin/php",
                "/usr/local/php/sbin/php-fpm",
                "/www/server/php",
            ],
        ),
        Software::Redis => (&["redis-server"], &["/www/server/redis/src/redis-server"]),
        Software::Docker => (&["docker"], &[]),
        // snap 或 pip 安装的 certbot 不归包管理器管理
        Software::Certbot => (
            &["certbot"],
            &["/snap/bin/certbot", "/opt/certbot/bin/certbot"],
        ),
    }
}

fn find_program(s: Software) -> Option<PathBuf> {
    let (programs, paths) = external_locations(s);
    programs
        .iter()
        .find_map(|p| exec::which(p))
        .or_else(|| paths.iter().map(PathBuf::from).find(|p| p.exists()))
}

impl Snapshot {
    async fn take(use_cache: bool) -> Result<Snapshot> {
        let manager = Manager::detect()?;
        let installed = packages::installed(manager).await?;
        let cached = use_cache
            .then(|| CANDIDATES.lock().unwrap().clone())
            .flatten();
        let candidates = match cached {
            Some(c) => c,
            None => {
                let mut names: Vec<String> = Software::ALL
                    .into_iter()
                    .flat_map(|s| {
                        packages::server_packages(manager, s)
                            .iter()
                            .chain(packages::extra_packages(manager, s))
                    })
                    .map(|n| n.to_string())
                    .collect();
                names.extend(
                    installed
                        .keys()
                        .filter(|n| {
                            Software::ALL
                                .into_iter()
                                .any(|s| packages::belongs(manager, s, n))
                        })
                        .cloned(),
                );
                names.sort();
                names.dedup();
                let found = packages::candidates(manager, &names).await?;
                *CANDIDATES.lock().unwrap() = Some(found.clone());
                found
            }
        };
        Ok(Snapshot {
            manager,
            installed,
            candidates,
            find_program,
        })
    }

    /// 属于该软件的已安装包
    fn owned(&self, s: Software) -> Vec<String> {
        let mut list: Vec<String> = self
            .installed
            .keys()
            .filter(|n| packages::belongs(self.manager, s, n))
            .cloned()
            .collect();
        list.sort();
        list
    }

    /// 服务本体的 (包名, 版本)。带版本号的实际包优先于元包。
    fn main(&self, s: Software) -> Option<(&str, &str)> {
        self.installed
            .iter()
            .filter(|(n, _)| packages::is_main(self.manager, s, n))
            .max_by_key(|(n, _)| (n.chars().any(|c| c.is_ascii_digit()), n.len()))
            .map(|(n, v)| (n.as_str(), v.as_str()))
    }

    /// 安装时选用的包；软件源中没有时返回 `None`
    fn to_install(&self, s: Software) -> Option<Vec<String>> {
        let main = packages::server_packages(self.manager, s)
            .iter()
            .find(|n| self.candidates.contains_key(**n))?;
        let mut list = vec![main.to_string()];
        list.extend(
            packages::extra_packages(self.manager, s)
                .iter()
                .filter(|n| self.candidates.contains_key(**n))
                .map(|n| n.to_string()),
        );
        Some(list)
    }

    /// 两种数据库使用相同的目录和端口，不能共存
    fn conflict(&self, s: Software) -> Option<Software> {
        let other = match s {
            Software::Mysql => Software::Mariadb,
            Software::Mariadb => Software::Mysql,
            _ => return None,
        };
        self.main(other).map(|_| other)
    }

    fn external(&self, s: Software) -> Option<PathBuf> {
        if self.main(s).is_some() || self.conflict(s).is_some() {
            return None;
        }
        (self.find_program)(s)
    }

    /// 不能安装的原因
    fn blocked(&self, s: Software) -> Option<String> {
        if self.main(s).is_some() {
            None
        } else if let Some(other) = self.conflict(s) {
            Some(format!("已安装 {}，两者不能同时安装", other.label()))
        } else if let Some(path) = self.external(s) {
            Some(format!("已有其他方式安装的程序: {}", path.display()))
        } else if self.to_install(s).is_none() {
            Some("当前软件源中没有可安装的包，可先刷新软件源或添加软件源".into())
        } else {
            None
        }
    }

    /// 校验动作是否适用，返回交给包管理器的包名
    fn targets(&self, s: Software, action: PackageAction) -> Result<Vec<String>> {
        let installed = self.main(s).is_some();
        match action {
            PackageAction::Install => {
                if installed {
                    bail!("{} 已经安装", s.label());
                }
                if let Some(reason) = self.blocked(s) {
                    bail!("无法安装 {}：{reason}", s.label());
                }
                self.to_install(s).context("没有可安装的包")
            }
            PackageAction::Upgrade | PackageAction::Remove => {
                if !installed {
                    bail!("{} 未通过软件包安装", s.label());
                }
                Ok(self.owned(s))
            }
            PackageAction::Refresh => Ok(Vec::new()),
        }
    }
}

fn unit_names(s: Software, main: Option<&str>) -> Vec<String> {
    let names: &[&str] = match s {
        Software::Nginx => &["nginx"],
        Software::Caddy => &["caddy"],
        Software::Mysql => &["mysqld", "mysql"],
        Software::Mariadb => &["mariadb", "mysql", "mysqld"],
        Software::Php => &["php-fpm"],
        Software::Redis => &["redis-server", "redis"],
        Software::Docker => &["docker"],
        // 没有常驻服务，续期由定时器触发（Debian 系 certbot.timer，RHEL 系 EPEL 为 certbot-renew.timer）
        Software::Certbot => &["certbot.timer", "certbot-renew.timer"],
    };
    let mut list: Vec<String> = Vec::new();
    // Debian 系的单元名带版本号，如 php8.3-fpm
    if let (Software::Php, Some(package)) = (s, main) {
        list.push(package.to_string());
    }
    list.extend(names.iter().map(|n| n.to_string()));
    list
}

async fn status(snapshot: &Snapshot, s: Software) -> SoftwareStatus {
    let main = snapshot.main(s);
    let external = snapshot.external(s);
    let unit = if main.is_some() || external.is_some() {
        system::find_unit(&unit_names(s, main.map(|m| m.0))).await
    } else {
        None
    };
    // 元包的版本号可能与实际版本不同，取实际包
    let version = main.map_or_else(String::new, |m| m.1.to_string());
    let upgrade = snapshot
        .owned(s)
        .iter()
        .find_map(|n| snapshot.candidates.get(n))
        .cloned();
    let candidate = match main {
        Some(_) => upgrade.clone(),
        None => snapshot
            .to_install(s)
            .and_then(|p| snapshot.candidates.get(&p[0]).cloned()),
    };
    SoftwareStatus {
        software: s,
        installed: main.is_some(),
        upgradable: main.is_some() && upgrade.is_some(),
        version,
        candidate,
        external: external.map(|p| p.display().to_string()),
        active: unit.as_ref().is_some_and(|u| u.active),
        enabled: unit.as_ref().is_some_and(|u| u.enabled),
        unit: unit.map(|u| u.name),
        blocked: snapshot.blocked(s),
    }
}

pub async fn list(queue: &Queue) -> Result<SoftwareList> {
    let snapshot = Snapshot::take(queue.busy()).await?;
    let mut items = Vec::new();
    for s in Software::ALL {
        items.push(status(&snapshot, s).await);
    }
    Ok(SoftwareList {
        manager: snapshot.manager.program().to_string(),
        items,
    })
}

/// 预览变化。队列忙时无法准确模拟，只列出卸载涉及的包，执行前再校验。
pub async fn plan(queue: &Queue, s: Software, action: PackageAction) -> Result<SoftwarePlan> {
    let busy = queue.busy();
    let snapshot = Snapshot::take(busy).await?;
    let targets = snapshot.targets(s, action)?;
    if busy {
        return Ok(SoftwarePlan {
            remove: if action == PackageAction::Remove {
                targets
            } else {
                Vec::new()
            },
            deferred: true,
            ..SoftwarePlan::default()
        });
    }
    packages::simulate(snapshot.manager, action, &targets).await
}

pub async fn submit(
    queue: &Queue,
    software: Option<Software>,
    action: PackageAction,
    confirmed_remove: Vec<String>,
) -> Result<String> {
    if (action == PackageAction::Refresh) != software.is_none() {
        bail!("请求无效");
    }
    if let Some(s) = software {
        let snapshot = Snapshot::take(queue.busy()).await?;
        snapshot.targets(s, action)?;
        let rival = match s {
            Software::Mysql => Some(Software::Mariadb),
            Software::Mariadb => Some(Software::Mysql),
            _ => None,
        };
        if action == PackageAction::Install
            && queue.tasks().iter().any(|t| {
                !t.state.finished()
                    && t.software == rival
                    && rival.is_some()
                    && t.action == PackageAction::Install
            })
        {
            bail!("MySQL 与 MariaDB 不能同时安装");
        }
    }
    let id = queue.push(software, action, confirmed_remove)?;
    Ok(format!("已加入任务队列（任务 #{id}）"))
}

/// 删除列表必须在用户确认过的范围内
fn check_removal(plan: &SoftwarePlan, confirmed: &[String]) -> Result<()> {
    if let Some(name) = plan.remove.iter().find(|n| packages::protected(n)) {
        bail!("操作会删除系统关键软件包 {name}，已中止");
    }
    let unexpected: Vec<&str> = plan
        .remove
        .iter()
        .filter(|n| !confirmed.contains(n))
        .map(String::as_str)
        .collect();
    if !unexpected.is_empty() {
        bail!(
            "操作还会删除未经确认的软件包：{}。请在队列空闲时重新提交并核对清单",
            unexpected.join(" ")
        );
    }
    Ok(())
}

/// 运行包管理器，输出写入日志。
async fn run_manager(
    manager: Manager,
    args: &[String],
    log: &Path,
    limit: Option<Duration>,
) -> Result<()> {
    let program = manager.program();
    queue::append(log, &format!("$ {program} {}\n", args.join(" ")));
    let program_path = exec::which(program).context("找不到包管理器")?;
    // 放进独立的 systemd scope：安装过程中重启 opsd 不会杀掉包管理器
    let scoped = Path::new("/run/systemd/system").is_dir() && exec::which("systemd-run").is_some();
    let mut cmd = if scoped {
        let mut cmd = exec::command("systemd-run")?;
        cmd.args(["--scope", "--quiet", "--collect"])
            .arg(program_path);
        cmd
    } else {
        exec::command(program)?
    };
    // 直接写文件而不是管道，服务端退出后包管理器仍能正常输出
    let file = std::fs::OpenOptions::new().append(true).open(log)?;
    cmd.args(args)
        .env("DEBIAN_FRONTEND", "noninteractive")
        .env("APT_LISTCHANGES_FRONTEND", "none")
        // Ubuntu 的 needrestart 只列出、不自动重启其他服务
        .env("NEEDRESTART_MODE", "l")
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file)
        .process_group(0)
        // 超时只用于刷新软件源，中断它是安全的
        .kill_on_drop(limit.is_some());
    let mut child = cmd.spawn().with_context(|| format!("无法启动 {program}"))?;
    let status = match limit {
        Some(limit) => tokio::time::timeout(limit, child.wait())
            .await
            .context("刷新软件源超时")??,
        None => child.wait().await?,
    };
    if !status.success() {
        bail!(
            "{program} 执行失败（退出码 {}），详见任务日志",
            status
                .code()
                .map_or_else(|| "信号".to_string(), |c| c.to_string())
        );
    }
    Ok(())
}

/// 让 systemd 重新读取单元，并清除上次遗留的失败状态
async fn reset_units(s: Software, unit: &str) {
    let mut commands: Vec<Vec<&str>> = vec![vec!["daemon-reload"]];
    if s == Software::Docker {
        commands.push(vec!["stop", "docker.socket"]);
        commands.push(vec!["reset-failed", "docker.socket"]);
    }
    commands.push(vec!["reset-failed", unit]);
    for args in commands {
        // 单元不存在或没有失败状态时报错是正常的
        let _ = exec::run("systemctl", &args, DEFAULT_TIMEOUT).await;
    }
}

/// 安装后启动服务并设为开机启动
async fn activate(s: Software, log: &Path) -> Result<String> {
    let snapshot = Snapshot::take(true).await?;
    let main = snapshot
        .main(s)
        .with_context(|| format!("命令执行成功，但没有发现 {} 软件包", s.label()))?;
    let done = format!("已安装 {} {}", s.label(), main.1);
    let Some(unit) = system::find_unit(&unit_names(s, Some(main.0))).await else {
        return Ok(format!("{done}；未找到 systemd 服务，请手动启动"));
    };
    // 重装后可能残留卸载前的单元状态（如 docker.socket 触发启动次数限制）
    reset_units(s, &unit.name).await;
    queue::append(log, &format!("$ systemctl enable --now {}\n", unit.name));
    let args = ["enable", "--now", unit.name.as_str()];
    let out = exec::run("systemctl", &args, DEFAULT_TIMEOUT * 2).await?;
    queue::append(log, &format!("{}\n", out.combined()));
    // 部分服务启动失败要过一会儿才能看出来
    tokio::time::sleep(Duration::from_secs(2)).await;
    match system::find_unit(std::slice::from_ref(&unit.name)).await {
        Some(u) if u.active => Ok(format!("{done}，服务 {} 运行中", u.name)),
        _ => Ok(format!(
            "{done}，但服务 {} 未能启动，请查看服务日志（常见原因是端口已被占用）",
            unit.name
        )),
    }
}

async fn execute(task: SoftwareTask, log: PathBuf) -> Result<String> {
    queue::append(&log, &format!("任务 #{}：{}\n", task.id, task.title()));
    let manager = Manager::detect()?;
    let Some(s) = task.software else {
        let args = packages::arguments(manager, PackageAction::Refresh, &[], false);
        run_manager(manager, &args, &log, Some(REFRESH_TIMEOUT)).await?;
        *CANDIDATES.lock().unwrap() = None;
        return Ok("软件源已刷新".into());
    };
    // 排队期间状态可能已经改变，执行前重新检查
    let snapshot = Snapshot::take(false).await?;
    let targets = snapshot.targets(s, task.action)?;
    let plan = packages::simulate(manager, task.action, &targets).await?;
    check_removal(&plan, &task.confirmed_remove)?;
    let args = packages::arguments(manager, task.action, &targets, false);
    let result = run_manager(manager, &args, &log, None).await;
    *CANDIDATES.lock().unwrap() = None;
    result?;
    match task.action {
        PackageAction::Install => activate(s, &log).await,
        PackageAction::Upgrade => Ok(format!("{} 已是软件源中的最新版本", s.label())),
        _ => {
            if s == Software::Docker {
                // 卸载后套接字单元可能仍在监听
                let _ = exec::run("systemctl", &["stop", "docker.socket"], DEFAULT_TIMEOUT).await;
            }
            let _ = exec::run("systemctl", &["daemon-reload"], DEFAULT_TIMEOUT).await;
            Ok(format!("已卸载 {}，数据和配置文件予以保留", s.label()))
        }
    }
}

pub fn system_runner() -> Runner {
    Arc::new(|task, log| Box::pin(execute(task, log)))
}

async fn installed_unit(s: Software) -> Result<String> {
    let snapshot = Snapshot::take(true).await?;
    let main = snapshot.main(s).map(|m| m.0);
    Ok(system::find_unit(&unit_names(s, main))
        .await
        .with_context(|| format!("未找到 {} 的 systemd 服务", s.label()))?
        .name)
}

pub async fn control(s: Software, action: ServiceAction) -> Result<String> {
    let unit = installed_unit(s).await?;
    let message = system::control_unit(&unit, action).await?;
    // 定时器只有启动后才会计时：启用/停用自动续期时同时启动/停止
    if s == Software::Certbot {
        match action {
            ServiceAction::Enable => {
                system::control_unit(&unit, ServiceAction::Start).await?;
            }
            ServiceAction::Disable => {
                system::control_unit(&unit, ServiceAction::Stop).await?;
            }
            _ => {}
        }
    }
    Ok(message)
}

const CERTBOT_LOG: &str = "/var/log/letsencrypt/letsencrypt.log";

pub async fn logs(s: Software, lines: u32) -> Result<String> {
    if s != Software::Certbot {
        // 宝塔管理的服务没有 systemd 日志
        if let Some(unit) = system::find_unit(&unit_names(s, None)).await {
            if unit.name.starts_with("init:") {
                bail!(
                    "{} 由宝塔面板管理，日志请在宝塔面板或 /www/wwwlogs 中查看",
                    s.label()
                );
            }
        }
    }
    if s == Software::Certbot {
        // 定时器本身的日志没有意义，续期结果记录在 certbot 自己的日志里
        let text = std::fs::read_to_string(CERTBOT_LOG)
            .with_context(|| format!("无法读取 {CERTBOT_LOG}（还没有运行过 certbot？）"))?;
        return Ok(crate::util::last_lines(&text, lines));
    }
    let unit = installed_unit(s).await?;
    let n = lines.clamp(1, 5000).to_string();
    let args = ["-u", unit.as_str(), "-n", n.as_str(), "--no-pager"];
    Ok(exec::check("journalctl", &args, DEFAULT_TIMEOUT)
        .await?
        .combined())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(installed: &[&str], candidates: &[&str]) -> Snapshot {
        let map = |names: &[&str]| {
            names
                .iter()
                .map(|n| (n.to_string(), "1.0".to_string()))
                .collect()
        };
        Snapshot {
            manager: Manager::Apt,
            installed: map(installed),
            candidates: map(candidates),
            find_program: |s| (s == Software::Caddy).then(|| "/opt/caddy".into()),
        }
    }

    #[test]
    fn targets_and_conflicts() {
        let s = snapshot(
            &[
                "mariadb-server",
                "php8.3-fpm",
                "php-fpm",
                "php8.3-cli",
                "php8.3-common",
            ],
            &["mysql-server", "docker.io", "nginx"],
        );
        let install = PackageAction::Install;
        assert!(s.targets(Software::Mysql, install).is_err());
        assert!(s.targets(Software::Mariadb, install).is_err());
        assert!(s.targets(Software::Redis, install).is_err());
        // 面板或源码安装的程序不允许再装软件包
        assert!(s.blocked(Software::Caddy).unwrap().contains("/opt/caddy"));
        assert_eq!(s.targets(Software::Docker, install).unwrap(), ["docker.io"]);
        assert_eq!(s.main(Software::Php).unwrap().0, "php8.3-fpm");
        assert_eq!(
            s.targets(Software::Php, PackageAction::Remove).unwrap(),
            ["php-fpm", "php8.3-cli", "php8.3-fpm"]
        );
        assert!(s.targets(Software::Nginx, PackageAction::Remove).is_err());
        assert_eq!(
            unit_names(Software::Php, Some("php8.3-fpm"))[0],
            "php8.3-fpm"
        );
    }

    #[test]
    fn certbot_is_a_package_with_a_timer() {
        let s = snapshot(&["certbot"], &["certbot"]);
        assert_eq!(s.main(Software::Certbot).unwrap().0, "certbot");
        assert_eq!(
            s.targets(Software::Certbot, PackageAction::Remove).unwrap(),
            ["certbot"]
        );
        assert_eq!(unit_names(Software::Certbot, None)[0], "certbot.timer");
        let s = snapshot(&[], &["certbot"]);
        assert_eq!(
            s.targets(Software::Certbot, PackageAction::Install)
                .unwrap(),
            ["certbot"]
        );
    }

    #[test]
    fn php_outside_the_package_manager() {
        let (programs, paths) = external_locations(Software::Php);
        // 自带运行时的 PHP 应用（如 /usr/local/bin/php.bin）
        assert!(programs.contains(&"php.bin"));
        assert!(paths.contains(&"/usr/local/bin/php"));
        assert!(!programs.contains(&"php"));
        assert!(paths.iter().all(|p| !p.starts_with("/usr/bin")));
    }

    #[test]
    fn removal_must_be_confirmed() {
        let plan = SoftwarePlan {
            remove: vec!["nginx".into(), "extra".into()],
            ..SoftwarePlan::default()
        };
        assert!(check_removal(&plan, &["nginx".into()]).is_err());
        assert!(check_removal(&plan, &["nginx".into(), "extra".into()]).is_ok());
        let ssh = SoftwarePlan {
            remove: vec!["openssh-server".into()],
            ..SoftwarePlan::default()
        };
        assert!(check_removal(&ssh, &["openssh-server".into()]).is_err());
    }
}
