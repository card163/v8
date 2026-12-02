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
    pub nginx_log_dir: PathBuf,
    pub caddy_dir: PathBuf,
    pub letsencrypt_dir: PathBuf,
    pub caddy_data_dir: PathBuf,
    pub cron_file: PathBuf,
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
            nginx_log_dir: "/var/log/nginx".into(),
            caddy_dir: "/etc/caddy".into(),
            letsencrypt_dir: "/etc/letsencrypt".into(),
            caddy_data_dir: "/var/lib/caddy/.local/share/caddy".into(),
            cron_file: "/etc/cron.d/opsd-tasks".into(),
            mysql_defaults_file: None,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| {
            format!("无法读取配置文件 {}（请先执行 opsd init）", path.display())
        })?;
        let cfg: Config = toml::from_str(&text).context("配置文件格式错误")?;
        cfg.allow_list()?;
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
