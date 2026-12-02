//! 软件清单与包管理器适配（apt / dnf / yum）。只使用系统已配置的软件源。

use crate::exec;
use anyhow::{bail, Result};
use ops_proto::{PackageAction, Software, SoftwarePlan};
use std::collections::HashMap;
use std::time::Duration;

const QUERY_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    Apt,
    Dnf,
    Yum,
}

impl Manager {
    pub fn detect() -> Result<Manager> {
        for (program, manager) in [
            ("apt-get", Manager::Apt),
            ("dnf", Manager::Dnf),
            ("yum", Manager::Yum),
        ] {
            if exec::which(program).is_some() {
                return Ok(manager);
            }
        }
        bail!("未找到受支持的包管理器（apt / dnf / yum）")
    }

    pub fn program(self) -> &'static str {
        match self {
            Manager::Apt => "apt-get",
            Manager::Dnf => "dnf",
            Manager::Yum => "yum",
        }
    }

    fn apt(self) -> bool {
        self == Manager::Apt
    }
}

/// 提供服务本体的候选包，按优先顺序，安装时取软件源中第一个可用的
pub fn server_packages(m: Manager, s: Software) -> &'static [&'static str] {
    let apt = m.apt();
    match s {
        Software::Nginx => &["nginx"],
        Software::Caddy => &["caddy"],
        Software::Mysql if apt => &["mysql-server"],
        Software::Mysql => &["mysql-server", "mysql-community-server"],
        Software::Mariadb if apt => &["mariadb-server"],
        Software::Mariadb => &["mariadb-server", "MariaDB-server"],
        Software::Php => &["php-fpm"],
        Software::Redis if apt => &["redis-server"],
        Software::Redis => &["redis"],
        Software::Docker if apt => &["docker-ce", "docker.io"],
        Software::Docker => &["docker-ce", "docker", "moby-engine", "moby"],
        Software::Certbot => &["certbot"],
    }
}

/// 随本体一起安装的常用包（软件源中没有时跳过）
pub fn extra_packages(m: Manager, s: Software) -> &'static [&'static str] {
    match s {
        Software::Php if m.apt() => &["php-cli", "php-mysql"],
        Software::Php => &["php-cli", "php-mysqlnd"],
        _ => &[],
    }
}

/// `php8.3-fpm` 这类带版本号的包名
fn php_versioned(name: &str, part: &str) -> bool {
    name.strip_prefix("php")
        .and_then(|r| r.strip_suffix(part)?.strip_suffix('-'))
        .is_some_and(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// 该已安装包是否是服务本体（决定“是否已安装”）
pub fn is_main(m: Manager, s: Software, name: &str) -> bool {
    match s {
        Software::Nginx => {
            matches!(
                name,
                "nginx" | "nginx-core" | "nginx-full" | "nginx-light" | "nginx-extras"
            )
        }
        Software::Mysql => {
            name == "mysql-community-server"
                || name == "mysql-server"
                || name.starts_with("mysql-server-")
        }
        Software::Mariadb => {
            name == "MariaDB-server"
                || name == "mariadb-server"
                || name.starts_with("mariadb-server-")
        }
        Software::Php => name == "php-fpm" || php_versioned(name, "fpm"),
        Software::Redis if m.apt() => matches!(name, "redis-server" | "redis"),
        _ => server_packages(m, s).contains(&name),
    }
}

/// 卸载与升级时需要一起处理的包
pub fn belongs(m: Manager, s: Software, name: &str) -> bool {
    is_main(m, s, name)
        || extra_packages(m, s).contains(&name)
        || (s == Software::Php
            && m.apt()
            && (php_versioned(name, "cli") || php_versioned(name, "mysql")))
}

/// 已安装的软件包：名称 → 版本
pub async fn installed(m: Manager) -> Result<HashMap<String, String>> {
    let out = if m.apt() {
        let format = "-f=${db:Status-Abbrev}\t${Package}\t${Version}\n";
        exec::check("dpkg-query", &["-W", format], QUERY_TIMEOUT).await?
    } else {
        let format = "ii \t%{NAME}\t%{VERSION}-%{RELEASE}\n";
        exec::check("rpm", &["-qa", "--qf", format], QUERY_TIMEOUT).await?
    };
    Ok(parse_installed(&out.stdout))
}

fn parse_installed(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|line| {
            let mut f = line.split('\t');
            let (status, name, version) = (f.next()?, f.next()?, f.next()?);
            // 第二个字符为 i 表示已安装（rc 为已卸载但保留配置）
            (status.chars().nth(1) == Some('i')).then(|| (name.to_string(), version.to_string()))
        })
        .collect()
}

/// 软件源中可安装或可升级到的版本：名称 → 版本
pub async fn candidates(m: Manager, names: &[String]) -> Result<HashMap<String, String>> {
    let mut args = if m.apt() {
        vec!["policy"]
    } else {
        vec!["-q", "list"]
    };
    args.extend(names.iter().map(String::as_str));
    if m.apt() {
        let out = exec::check("apt-cache", &args, QUERY_TIMEOUT).await?;
        Ok(parse_policy(&out.stdout))
    } else {
        let out = exec::run(m.program(), &args, QUERY_TIMEOUT).await?;
        // 一个包都匹配不到时以失败退出，这不是错误
        if !out.success
            && !out
                .combined()
                .to_lowercase()
                .contains("no matching packages")
        {
            exec::ensure_success(m.program(), &out)?;
        }
        Ok(parse_dnf_list(&out.stdout))
    }
}

/// `apt-cache policy`：只返回与已安装版本不同的候选版本，以及未安装包的候选版本
fn parse_policy(text: &str) -> HashMap<String, String> {
    let mut found = HashMap::new();
    let (mut name, mut current) = ("", "");
    for line in text.lines() {
        if !line.starts_with(' ') {
            name = line.trim_end_matches(':');
            current = "";
        } else if let Some(v) = line.trim().strip_prefix("Installed: ") {
            current = v;
        } else if let Some(v) = line.trim().strip_prefix("Candidate: ") {
            if v != "(none)" && v != current {
                found.insert(name.to_string(), v.to_string());
            }
        }
    }
    found
}

/// `dnf list` 的 “Available Packages” 段
fn parse_dnf_list(text: &str) -> HashMap<String, String> {
    let mut found = HashMap::new();
    let mut available = false;
    for line in text.lines() {
        let lower = line.to_lowercase();
        if lower.ends_with("packages") {
            available = lower.starts_with("available");
            continue;
        }
        let mut f = line.split_whitespace();
        let (Some(name_arch), Some(version)) = (f.next(), f.next()) else {
            continue;
        };
        if let Some((name, arch)) = name_arch.rsplit_once('.') {
            if available && arch != "src" {
                found.insert(name.to_string(), version.to_string());
            }
        }
    }
    found
}

/// 执行（`simulate` 为真时仅模拟）某个动作的命令行参数
pub fn arguments(
    m: Manager,
    action: PackageAction,
    packages: &[String],
    simulate: bool,
) -> Vec<String> {
    let mut args: Vec<&str> = Vec::new();
    if m.apt() {
        args.extend([
            "-o",
            "DPkg::Lock::Timeout=300",
            "-o",
            "Dpkg::Options::=--force-confdef",
            // 保留管理员改过的配置文件
            "-o",
            "Dpkg::Options::=--force-confold",
            if simulate { "-s" } else { "-y" },
        ]);
        match action {
            // 安装与升级绝不允许删除其他软件包
            PackageAction::Install => args.extend(["--no-remove", "install"]),
            PackageAction::Upgrade => args.extend(["--no-remove", "--only-upgrade", "install"]),
            PackageAction::Remove => args.push("remove"),
            PackageAction::Refresh => args.push("update"),
        }
    } else {
        args.push(if simulate { "--assumeno" } else { "-y" });
        match action {
            PackageAction::Install => args.push("install"),
            PackageAction::Upgrade => args.push("upgrade"),
            // 不顺带删除“不再需要”的依赖
            PackageAction::Remove => {
                args.extend(["--setopt=clean_requirements_on_remove=False", "remove"])
            }
            PackageAction::Refresh => args.push("makecache"),
        }
    }
    let mut args: Vec<String> = args.into_iter().map(str::to_string).collect();
    if action != PackageAction::Refresh {
        args.extend(packages.iter().cloned());
    }
    args
}

pub async fn simulate(
    m: Manager,
    action: PackageAction,
    packages: &[String],
) -> Result<SoftwarePlan> {
    let args = arguments(m, action, packages, true);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = exec::run(m.program(), &args, QUERY_TIMEOUT).await?;
    let plan = if m.apt() {
        if !out.success && out.stderr.contains("remove is disabled") {
            let remove = parse_removed_section(&out.stdout);
            bail!(
                "需要先删除现有软件包：{}。为避免误删已中止（常见于卸载另一种数据库后残留的组件），请在服务器上确认后手动处理",
                remove.join(" ")
            );
        }
        exec::ensure_success(m.program(), &out)?;
        parse_apt_plan(&out.stdout)
    } else {
        let plan = parse_dnf_plan(&out.stdout);
        // --assumeno 总是以非零退出；解析不出任何变化才是真的失败
        if plan.install.is_empty() && plan.upgrade.is_empty() && plan.remove.is_empty() {
            exec::ensure_success(m.program(), &out)?;
        }
        plan
    };
    Ok(plan)
}

/// apt 输出中 “will be REMOVED” 下缩进列出的包名
fn parse_removed_section(text: &str) -> Vec<String> {
    text.lines()
        .skip_while(|l| !l.contains("will be REMOVED"))
        .skip(1)
        .take_while(|l| l.starts_with(' '))
        .flat_map(|l| l.split_whitespace())
        .map(|n| n.trim_end_matches('*').to_string())
        .collect()
}

fn parse_apt_plan(text: &str) -> SoftwarePlan {
    let mut plan = SoftwarePlan::default();
    for line in text.lines() {
        let mut f = line.split_whitespace();
        let (Some(verb), Some(name)) = (f.next(), f.next()) else {
            continue;
        };
        match verb {
            // 带 [旧版本] 的是升级
            "Inst" if f.next().is_some_and(|v| v.starts_with('[')) => {
                plan.upgrade.push(name.into())
            }
            "Inst" => plan.install.push(name.into()),
            "Remv" | "Purg" => plan.remove.push(name.into()),
            _ => {}
        }
    }
    plan
}

/// 解析 dnf / yum 的事务表。包名过长时会单独占一行。
fn parse_dnf_plan(text: &str) -> SoftwarePlan {
    let mut plan = SoftwarePlan::default();
    let mut section: Option<u8> = None;
    for line in text.lines() {
        if line.starts_with("Transaction Summary") {
            break;
        }
        if !line.starts_with(' ') {
            let head = line.trim_end().to_lowercase();
            section = match head.split([' ', ':']).next().unwrap_or("") {
                "installing" => Some(0),
                "upgrading" | "updating" | "downgrading" => Some(1),
                "removing" | "erasing" => Some(2),
                _ => None,
            };
            continue;
        }
        // 条目缩进一个空格；折行与“replacing”说明缩进更深
        let (Some(kind), false) = (section, line.starts_with("  ")) else {
            continue;
        };
        if let Some(name) = line.split_whitespace().next() {
            let list = match kind {
                0 => &mut plan.install,
                1 => &mut plan.upgrade,
                _ => &mut plan.remove,
            };
            list.push(name.to_string());
        }
    }
    plan
}

/// 无论如何不允许删除的软件包
pub fn protected(name: &str) -> bool {
    matches!(
        name,
        "openssh-server"
            | "openssh"
            | "sudo"
            | "systemd"
            | "apt"
            | "dpkg"
            | "dnf"
            | "yum"
            | "rpm"
            | "libc6"
            | "glibc"
            | "bash"
            | "curl"
    ) || name.starts_with("kernel")
        || name.starts_with("linux-image")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_ownership() {
        let (apt, dnf) = (Manager::Apt, Manager::Dnf);
        assert!(is_main(apt, Software::Php, "php8.3-fpm"));
        assert!(!is_main(apt, Software::Php, "php8.3-cli"));
        assert!(belongs(apt, Software::Php, "php8.3-cli"));
        assert!(!belongs(apt, Software::Php, "php8.3-common"));
        assert!(!is_main(apt, Software::Php, "phpx-fpm"));
        assert!(is_main(apt, Software::Mysql, "mysql-server-8.0"));
        assert!(!is_main(apt, Software::Mariadb, "mariadb-client"));
        assert!(is_main(dnf, Software::Docker, "moby-engine"));
        assert!(!belongs(apt, Software::Nginx, "nginx-common"));
    }

    #[test]
    fn query_parsers() {
        let installed = parse_installed(
            "ii \tnginx\t1.24.0\nrc \tredis-server\t7.0\nhi \tcaddy\t2.6\nun \tphp-fpm\t\n",
        );
        assert_eq!(installed.len(), 2);
        assert_eq!(installed["caddy"], "2.6");

        let policy = parse_policy(
            "nginx:\n  Installed: 1.0\n  Candidate: 1.1\n  Version table:\n *** 1.0 500\n\
             caddy:\n  Installed: (none)\n  Candidate: (none)\n\
             redis-server:\n  Installed: 7.0\n  Candidate: 7.0\n\
             php-fpm:\n  Installed: (none)\n  Candidate: 2:8.3\n",
        );
        assert_eq!(policy.len(), 2);
        assert_eq!(policy["nginx"], "1.1");
        assert_eq!(policy["php-fpm"], "2:8.3");

        let list = parse_dnf_list(
            "Installed Packages\nnginx.x86_64  1:1.20.1-1  @appstream\n\
             Available Packages\nnginx.src  1:1.22  appstream\n\
             redis.aarch64  6.2.7-1  appstream\n",
        );
        assert_eq!(list.len(), 1);
        assert_eq!(list["redis"], "6.2.7-1");
    }

    #[test]
    fn plan_parsers() {
        let apt = parse_apt_plan(
            "Reading package lists...\nInst libx (1.0 Ubuntu [amd64])\n\
             Inst nginx [1.0] (1.1 Ubuntu [amd64])\nRemv old [2.0]\nConf nginx (1.1)\n",
        );
        assert_eq!(apt.install, ["libx"]);
        assert_eq!(apt.upgrade, ["nginx"]);
        assert_eq!(apt.remove, ["old"]);

        assert_eq!(
            parse_removed_section(
                "The following packages will be REMOVED:\n  mysql-client mysql-common\n  x*\nThe following NEW packages will be installed:\n  y\n"
            ),
            ["mysql-client", "mysql-common", "x"]
        );
        let dnf = parse_dnf_plan(
            "Dependencies resolved.\n\
             ======\n Package   Arch   Version   Repository   Size\n======\n\
             Installing:\n nginx   x86_64   1:1.20   appstream   36 k\n\
             Installing dependencies:\n a-very-long-package-name-here\n                 noarch  1.0  baseos  9 k\n\
             Upgrading:\n openssl  x86_64  3.0  baseos  1 M\n     replacing  old.x86_64 1.0\n\
             Removing dependent packages:\n php  x86_64  8.0  @appstream  0\n\
             \nTransaction Summary\n======\nInstall  2 Packages\n",
        );
        assert_eq!(dnf.install, ["nginx", "a-very-long-package-name-here"]);
        assert_eq!(dnf.upgrade, ["openssl"]);
        assert_eq!(dnf.remove, ["php"]);
    }

    #[test]
    fn commands() {
        let p = vec!["nginx".to_string()];
        let install = arguments(Manager::Apt, PackageAction::Install, &p, false);
        assert!(install.iter().any(|a| a == "--no-remove"));
        assert!(install.iter().any(|a| a == "-y"));
        let plan = arguments(Manager::Dnf, PackageAction::Remove, &p, true);
        assert!(plan.iter().any(|a| a == "--assumeno") && !plan.iter().any(|a| a == "-y"));
        assert_eq!(
            arguments(Manager::Dnf, PackageAction::Refresh, &p, false),
            ["-y", "makecache"]
        );
    }
}
