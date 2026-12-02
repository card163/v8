use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG: &str = "/etc/opsd/config.toml";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    /// 允许访问的来源 IP 或 CIDR，空表示不限制
    pub allow: Vec<String>,
    pub idle_timeout_mins: u64,
    pub max_session_hours: u64,
    /// 任务执行记录与日志保留天数
    pub job_retention_days: u32,
    /// 允许 AI 助手在服务器上执行命令、写文件（等同于 root shell），可关闭
    pub allow_exec: bool,
    pub tls_cert: PathBuf,
    pub tls_key: PathBuf,
    pub users_file: PathBuf,
    pub paths: Paths,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Paths {
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub backup_dir: PathBuf,
    pub cert_dir: PathBuf,
    pub nginx_dir: PathBuf,
    /// Nginx 配置目录之外的站点配置目录（宝塔的 vhost 目录）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub nginx_extra_dirs: Vec<PathBuf>,
    pub nginx_log_dir: PathBuf,
    pub caddy_dir: PathBuf,
    pub letsencrypt_dir: PathBuf,
    pub caddy_data_dir: PathBuf,
    pub cron_file: PathBuf,
    /// 宝塔面板管理的证书目录（只读）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panel_cert_dir: Option<PathBuf>,
    /// MySQL 客户端凭据文件（--defaults-extra-file）；为空时使用 root 的 unix socket 认证
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mysql_defaults_file: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            listen: SocketAddr::from(([0, 0, 0, 0], ops_proto::DEFAULT_PORT)),
            allow: Vec::new(),
            idle_timeout_mins: 30,
            max_session_hours: 12,
            job_retention_days: 30,
            allow_exec: true,
            tls_cert: "/etc/opsd/tls/server.crt".into(),
            tls_key: "/etc/opsd/tls/server.key".into(),
            users_file: "/etc/opsd/users.json".into(),
            paths: Paths::default(),
        }
    }
}

impl Default for Paths {
    fn default() -> Self {
        Paths {
            data_dir: "/var/lib/opsd".into(),
            log_dir: "/var/log/opsd".into(),
            backup_dir: "/var/backups/opsd".into(),
            cert_dir: "/etc/ssl/opsd".into(),
            nginx_dir: "/etc/nginx".into(),
            nginx_extra_dirs: Vec::new(),
            nginx_log_dir: "/var/log/nginx".into(),
            caddy_dir: "/etc/caddy".into(),
            letsencrypt_dir: "/etc/letsencrypt".into(),
            caddy_data_dir: "/var/lib/caddy/.local/share/caddy".into(),
            cron_file: "/etc/cron.d/opsd-tasks".into(),
            panel_cert_dir: None,
            mysql_defaults_file: None,
        }
    }
}

impl Paths {
    /// 服务器装了宝塔面板时，把默认路径换成宝塔的目录结构。
    /// 只替换不存在的目录，所以手工写进配置文件的有效路径不会被改动。
    pub fn adapt_to_baota(&mut self) {
        self.adapt_to_baota_at(Path::new("/"));
    }

    pub fn adapt_to_baota_at(&mut self, base: &Path) {
        if !crate::baota::panel_dir(base).is_dir() {
            return;
        }
        let at = |p: &str| base.join(p.trim_start_matches('/'));
        let (conf, vhost) = (
            at("www/server/nginx/conf"),
            at("www/server/panel/vhost/nginx"),
        );
        if !self.nginx_dir.is_dir() && conf.is_dir() {
            self.nginx_dir = conf.clone();
        }
        // 站点配置不在 nginx.conf 同一目录下：作为额外的配置目录
        if self.nginx_dir == conf && vhost.is_dir() && !self.nginx_extra_dirs.contains(&vhost) {
            self.nginx_extra_dirs.push(vhost);
        }
        let logs = at("www/wwwlogs");
        if !self.nginx_log_dir.is_dir() && logs.is_dir() {
            self.nginx_log_dir = logs;
        }
        let certs = at("www/server/panel/vhost/cert");
        if self.panel_cert_dir.is_none() && certs.is_dir() {
            self.panel_cert_dir = Some(certs);
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| {
            format!("无法读取配置文件 {}（请先执行 opsd init）", path.display())
        })?;
        let mut cfg: Config = toml::from_str(&text).context("配置文件格式错误")?;
        cfg.allow_list()?;
        cfg.paths.adapt_to_baota();
        Ok(cfg)
    }

    pub fn allow_list(&self) -> Result<Vec<Cidr>> {
        self.allow.iter().map(|s| s.parse()).collect()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

impl std::str::FromStr for Cidr {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let (a, p) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let addr: IpAddr = a
            .trim()
            .parse()
            .with_context(|| format!("allow 中的地址无效: {s}"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match p {
            Some(p) => p.trim().parse::<u8>().context("CIDR 前缀无效")?,
            None => max,
        };
        if prefix > max {
            bail!("CIDR 前缀超出范围: {s}");
        }
        Ok(Cidr { addr, prefix })
    }
}

impl Cidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        fn matches(a: u128, b: u128, prefix: u8, bits: u8) -> bool {
            prefix == 0 || (a >> (bits - prefix)) == (b >> (bits - prefix))
        }
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                matches(u32::from(a).into(), u32::from(b).into(), self.prefix, 32)
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => matches(a.into(), b.into(), self.prefix, 128),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn baota_tree() -> PathBuf {
        let base =
            std::env::temp_dir().join(format!("opsd-bt-{}", crate::util::random_hex(6).unwrap()));
        for d in [
            "www/server/panel",
            "www/server/nginx/conf",
            "www/server/panel/vhost/nginx",
            "www/server/panel/vhost/cert",
            "www/wwwlogs",
        ] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        base
    }

    #[test]
    fn baota_layout_replaces_missing_default_paths() {
        let base = baota_tree();
        let mut p = Paths {
            nginx_dir: base.join("etc/nginx"),
            nginx_log_dir: base.join("var/log/nginx"),
            ..Paths::default()
        };
        p.adapt_to_baota_at(&base);
        assert_eq!(p.nginx_dir, base.join("www/server/nginx/conf"));
        assert_eq!(
            p.nginx_extra_dirs,
            [base.join("www/server/panel/vhost/nginx")]
        );
        assert_eq!(p.nginx_log_dir, base.join("www/wwwlogs"));
        assert_eq!(
            p.panel_cert_dir,
            Some(base.join("www/server/panel/vhost/cert"))
        );
        // 再次适配不会重复添加
        p.adapt_to_baota_at(&base);
        assert_eq!(p.nginx_extra_dirs.len(), 1);

        // 已经存在的目录（手工配置的有效路径）保持不变
        let own = base.join("custom-nginx");
        std::fs::create_dir_all(&own).unwrap();
        let mut q = Paths {
            nginx_dir: own.clone(),
            ..Paths::default()
        };
        q.adapt_to_baota_at(&base);
        assert_eq!(q.nginx_dir, own);
        assert!(q.nginx_extra_dirs.is_empty());

        // 没有宝塔时不做任何事
        let empty =
            std::env::temp_dir().join(format!("opsd-nobt-{}", crate::util::random_hex(6).unwrap()));
        std::fs::create_dir_all(&empty).unwrap();
        let mut r = Paths::default();
        r.adapt_to_baota_at(&empty);
        assert_eq!(r.nginx_dir, PathBuf::from("/etc/nginx"));
        let _ = std::fs::remove_dir_all(base);
        let _ = std::fs::remove_dir_all(empty);
    }

    #[test]
    fn cidr() {
        let c: Cidr = "10.1.0.0/16".parse().unwrap();
        assert!(c.contains("10.1.200.3".parse().unwrap()));
        assert!(c.contains("::ffff:10.1.2.3".parse().unwrap()));
        assert!(!c.contains("10.2.0.1".parse().unwrap()));
        let one: Cidr = "192.168.1.5".parse().unwrap();
        assert!(!one.contains("192.168.1.6".parse().unwrap()));
        assert!("10.0.0.0/33".parse::<Cidr>().is_err());
    }

    #[test]
    fn default_roundtrip() {
        let text = toml::to_string(&Config::default()).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.listen.port(), ops_proto::DEFAULT_PORT);
    }
}
