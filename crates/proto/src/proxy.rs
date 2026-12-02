//! 网络代理设置，客户端连接服务器时使用。

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyKind {
    #[default]
    Http,
    Socks5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyError {
    Host,
    Port,
    Credentials,
    NoProxy,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProxySettings {
    pub enabled: bool,
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    /// 不走代理的主机，逗号分隔
    #[serde(default)]
    pub no_proxy: String,
}

impl fmt::Debug for ProxySettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxySettings")
            .field("enabled", &self.enabled)
            .field("kind", &self.kind)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"…")
            .finish()
    }
}

fn plain_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_:".contains(c))
}

impl ProxySettings {
    /// 未启用时不校验其余字段，但仍保存，方便下次直接启用
    pub fn validate(&self) -> Result<(), ProxyError> {
        if !self.enabled && self.host.trim().is_empty() {
            return Ok(());
        }
        if !plain_host(self.host.trim()) {
            return Err(ProxyError::Host);
        }
        if self.port == 0 {
            return Err(ProxyError::Port);
        }
        let bad = |s: &str| s.len() > 256 || s.chars().any(char::is_control);
        if bad(&self.username) || bad(&self.password) {
            return Err(ProxyError::Credentials);
        }
        let plain = |c: char| c.is_ascii_alphanumeric() || ".,_*:-[] ".contains(c);
        if self.no_proxy.len() > 512 || !self.no_proxy.chars().all(plain) {
            return Err(ProxyError::NoProxy);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy(host: &str) -> ProxySettings {
        ProxySettings {
            enabled: true,
            host: host.into(),
            port: 7890,
            ..Default::default()
        }
    }

    #[test]
    fn validates() {
        assert!(proxy("10.0.0.2").validate().is_ok());
        assert!(proxy("::1").validate().is_ok());
        for bad in ["", "a b", "a/b", "a@b", "x;y", "a\nb"] {
            assert_eq!(proxy(bad).validate(), Err(ProxyError::Host), "{bad:?}");
        }
        let mut p = proxy("h");
        p.port = 0;
        assert_eq!(p.validate(), Err(ProxyError::Port));
        let mut p = proxy("h");
        p.username = "a\nb".into();
        assert_eq!(p.validate(), Err(ProxyError::Credentials));
        let mut p = proxy("h");
        p.no_proxy = "a.com;rm".into();
        assert_eq!(p.validate(), Err(ProxyError::NoProxy));
        // 未启用且未填写时允许保存
        assert!(ProxySettings::default().validate().is_ok());
    }

    #[test]
    fn debug_hides_password() {
        let mut p = proxy("h");
        p.password = "secret".into();
        assert!(!format!("{p:?}").contains("secret"));
    }
}
