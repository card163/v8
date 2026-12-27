//! 经代理连接服务器：HTTP CONNECT 或 SOCKS5。
//!
//! 代理只转发字节，TLS 仍在本机与 opsd 之间建立并校验证书指纹，
//! 所以代理看不到账号与密码，也无法冒充服务器。

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::fmt;
use std::net::IpAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const STEP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyKind {
    Http,
    Socks5,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Proxy {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    /// 目标是本机地址时直连，不经代理（默认 true）
    pub direct_loopback: bool,
}

impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proxy")
            .field("kind", &self.kind)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"…")
            .finish()
    }
}

/// 显示用：不含密码
impl fmt::Display for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = match self.kind {
            ProxyKind::Http => "http",
            ProxyKind::Socks5 => "socks5",
        };
        let host = authority(&self.host, self.port);
        if self.username.is_empty() {
            write!(f, "{scheme}://{host}")
        } else {
            write!(f, "{scheme}://{}@{host}", self.username)
        }
    }
}

fn percent_decode(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3).context("代理地址中的 % 编码不完整")?;
            out.push(u8::from_str_radix(hex, 16).context("代理地址中的 % 编码无效")?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).context("代理用户名或密码不是有效的 UTF-8")
}

impl Proxy {
    /// 解析 `http://[用户:密码@]主机[:端口]` 或 `socks5://…`（`socks5h` 同样由代理解析域名）。
    /// 用户名和密码中的特殊字符用 `%XX` 编码。默认端口：HTTP 8080，SOCKS5 1080。
    pub fn parse(url: &str) -> Result<Self> {
        let url = url.trim();
        let (scheme, rest) = url
            .split_once("://")
            .context("代理地址应形如 http://主机:端口 或 socks5://主机:端口")?;
        let kind = match scheme.to_ascii_lowercase().as_str() {
            "http" => ProxyKind::Http,
            "socks5" | "socks5h" => ProxyKind::Socks5,
            other => bail!("不支持的代理类型 {other}（支持 http、socks5）"),
        };
        let rest = rest.trim_end_matches('/');
        let (userinfo, hostport) = match rest.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, rest),
        };
        let (username, password) = match userinfo {
            Some(u) => {
                let (n, p) = u.split_once(':').unwrap_or((u, ""));
                (percent_decode(n)?, percent_decode(p)?)
            }
            None => Default::default(),
        };
        let default_port = if kind == ProxyKind::Http { 8080 } else { 1080 };
        let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
            let (h, tail) = v6.split_once(']').context("代理地址格式错误")?;
            let port = match tail.strip_prefix(':') {
                Some(p) => p.parse().context("代理端口无效")?,
                None if tail.is_empty() => default_port,
                None => bail!("代理地址格式错误"),
            };
            (h.to_string(), port)
        } else {
            match hostport.split_once(':') {
                Some((h, p)) => (h.to_string(), p.parse().context("代理端口无效")?),
                None => (hostport.to_string(), default_port),
            }
        };
        if host.is_empty() || host.contains(['/', '?', '#', ' ']) || port == 0 {
            bail!("代理地址格式错误");
        }
        let bad = |s: &str| s.len() > 255 || s.chars().any(char::is_control);
        if bad(&username) || bad(&password) {
            bail!("代理用户名或密码过长或含控制字符");
        }
        Ok(Proxy {
            kind,
            host,
            port,
            username,
            password,
            direct_loopback: true,
        })
    }

    pub fn has_credentials(&self) -> bool {
        !self.username.is_empty() || !self.password.is_empty()
    }

    /// 本机地址始终直连
    pub fn bypassed(host: &str) -> bool {
        let host = host.trim().to_ascii_lowercase();
        host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }
}

/// 建立到 `host:port` 的 TCP 连接；`proxy` 为 `None` 或目标是本机时直连
pub async fn connect(proxy: Option<&Proxy>, host: &str, port: u16) -> Result<TcpStream> {
    let Some(proxy) = proxy.filter(|p| !(p.direct_loopback && Proxy::bypassed(host))) else {
        return timeout(STEP_TIMEOUT, TcpStream::connect((host, port)))
            .await
            .map_err(|_| anyhow!("连接超时"))?
            .with_context(|| format!("无法连接 {host}:{port}"));
    };
    let mut tcp = timeout(
        STEP_TIMEOUT,
        TcpStream::connect((proxy.host.as_str(), proxy.port)),
    )
    .await
    .map_err(|_| anyhow!("连接代理超时"))?
    .with_context(|| format!("无法连接代理 {}:{}", proxy.host, proxy.port))?;
    let _ = tcp.set_nodelay(true);
    timeout(STEP_TIMEOUT, async {
        match proxy.kind {
            ProxyKind::Http => http_connect(&mut tcp, proxy, host, port).await,
            ProxyKind::Socks5 => socks5(&mut tcp, proxy, host, port).await,
        }
    })
    .await
    .map_err(|_| anyhow!("代理握手超时"))??;
    Ok(tcp)
}

fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

async fn http_connect(tcp: &mut TcpStream, proxy: &Proxy, host: &str, port: u16) -> Result<()> {
    let target = authority(host, port);
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if proxy.has_credentials() {
        let token = STANDARD.encode(format!("{}:{}", proxy.username, proxy.password));
        request.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    request.push_str("\r\n");
    tcp.write_all(request.as_bytes()).await?;
    // 逐字节读到空行为止，避免读走隧道里的数据
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 {
            bail!("代理响应异常");
        }
        head.push(tcp.read_u8().await.context("代理在握手时断开了连接")?);
    }
    let text = String::from_utf8_lossy(&head);
    let line = text.lines().next().unwrap_or_default();
    let code: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .context("代理响应异常")?;
    match code {
        200..=299 => Ok(()),
        407 => bail!("代理要求认证，用户名或密码不正确"),
        _ => bail!("代理拒绝了连接: {}", line.trim()),
    }
}

async fn socks5(tcp: &mut TcpStream, proxy: &Proxy, host: &str, port: u16) -> Result<()> {
    let auth = proxy.has_credentials();
    let hello: &[u8] = if auth { &[5, 2, 0, 2] } else { &[5, 1, 0] };
    tcp.write_all(hello).await?;
    let mut choice = [0u8; 2];
    tcp.read_exact(&mut choice)
        .await
        .context("代理在握手时断开了连接")?;
    if choice[0] != 5 {
        bail!("该代理不是 SOCKS5 代理");
    }
    match choice[1] {
        0 => {}
        2 if auth => {
            let (user, pass) = (proxy.username.as_bytes(), proxy.password.as_bytes());
            let mut msg = vec![1, user.len() as u8];
            msg.extend(user);
            msg.push(pass.len() as u8);
            msg.extend(pass);
            tcp.write_all(&msg).await?;
            let mut reply = [0u8; 2];
            tcp.read_exact(&mut reply).await?;
            if reply[1] != 0 {
                bail!("代理要求认证，用户名或密码不正确");
            }
        }
        0xff => bail!("代理不接受当前的认证方式"),
        _ => bail!("代理要求认证，请在代理地址中填写用户名和密码"),
    }
    let mut request = vec![5, 1, 0];
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            request.push(1);
            request.extend(ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            request.push(4);
            request.extend(ip.octets());
        }
        Err(_) => {
            if host.len() > 255 {
                bail!("服务器地址无效");
            }
            // 由代理解析域名，不在本机泄露查询
            request.push(3);
            request.push(host.len() as u8);
            request.extend(host.as_bytes());
        }
    }
    request.extend(port.to_be_bytes());
    tcp.write_all(&request).await?;
    let mut head = [0u8; 4];
    tcp.read_exact(&mut head)
        .await
        .context("代理在握手时断开了连接")?;
    if head[1] != 0 {
        bail!(match head[1] {
            2 => "代理规则不允许该连接",
            3 | 4 => "代理无法到达服务器",
            5 => "服务器拒绝了连接",
            _ => "代理无法建立连接",
        });
    }
    let rest = match head[3] {
        1 => 4 + 2,
        4 => 16 + 2,
        3 => tcp.read_u8().await? as usize + 2,
        _ => bail!("代理响应异常"),
    };
    let mut skip = vec![0u8; rest];
    tcp.read_exact(&mut skip).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_urls() {
        let p = Proxy::parse("http://proxy.lan").unwrap();
        assert_eq!(
            (p.kind, p.host.as_str(), p.port),
            (ProxyKind::Http, "proxy.lan", 8080)
        );
        let p = Proxy::parse("socks5://bob:p%40ss%3Aw@[::1]:9050/").unwrap();
        assert_eq!(p.kind, ProxyKind::Socks5);
        assert_eq!((p.host.as_str(), p.port), ("::1", 9050));
        assert_eq!(
            (p.username.as_str(), p.password.as_str()),
            ("bob", "p@ss:w")
        );
        assert_eq!(Proxy::parse("socks5h://h").unwrap().port, 1080);
        assert!(Proxy::parse("ftp://h:1").is_err());
        assert!(Proxy::parse("h:1").is_err());
        assert!(Proxy::parse("http://h:0").is_err());
        assert!(Proxy::parse("http://:80").is_err());
        // 显示时不含密码
        assert_eq!(
            Proxy::parse("http://u:secret@h:1").unwrap().to_string(),
            "http://u@h:1"
        );
    }

    #[test]
    fn loopback_bypasses() {
        assert!(
            Proxy::bypassed("localhost") && Proxy::bypassed("127.0.0.1") && Proxy::bypassed("::1")
        );
        assert!(!Proxy::bypassed("10.0.0.1") && !Proxy::bypassed("example.com"));
    }
}
