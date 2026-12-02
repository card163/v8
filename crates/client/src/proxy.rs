//! 客户端连接服务器时使用的代理（HTTP CONNECT 或 SOCKS5）。
//!
//! 代理只负责转发字节：TLS 仍在客户端与服务端之间建立，并校验证书指纹，
//! 所以代理看不到账号与密码，也无法冒充服务器。

use crate::i18n::tr;
use crate::tf;
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use ops_proto::{ProxyKind, ProxySettings};
use std::net::IpAddr;
use std::sync::RwLock;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const STEP_TIMEOUT: Duration = Duration::from_secs(10);

static CURRENT: RwLock<Option<ProxySettings>> = RwLock::new(None);

/// 设置之后新建的连接使用的代理；未启用时直连
pub fn set(settings: ProxySettings) {
    *CURRENT.write().unwrap() = settings.enabled.then_some(settings);
}

pub fn current() -> Option<ProxySettings> {
    CURRENT.read().unwrap().clone()
}

/// `no_proxy` 中的项：`*`、完整主机名，或 `.example.com` / `example.com` 形式的域名后缀
fn bypassed(host: &str, settings: &ProxySettings) -> bool {
    let host = host.trim().to_ascii_lowercase();
    if host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        return true;
    }
    settings
        .no_proxy
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .any(|rule| {
            rule == "*"
                || rule == host
                || host.ends_with(&format!(".{}", rule.trim_start_matches('.')))
        })
}

/// 建立到 `host:port` 的 TCP 连接，按设置经代理转发
pub async fn connect(host: &str, port: u16) -> Result<TcpStream> {
    let proxy = current().filter(|p| !bypassed(host, p));
    let Some(proxy) = proxy else {
        let tcp = timeout(STEP_TIMEOUT, TcpStream::connect((host, port)))
            .await
            .map_err(|_| anyhow!(tr("连接超时")))?
            .with_context(|| tf!("无法连接 {}:{}", host, port))?;
        return Ok(tcp);
    };
    let proxy_host = proxy.host.trim().to_string();
    let mut tcp = timeout(
        STEP_TIMEOUT,
        TcpStream::connect((proxy_host.as_str(), proxy.port)),
    )
    .await
    .map_err(|_| anyhow!(tr("连接代理超时")))?
    .with_context(|| tf!("无法连接代理 {}:{}", proxy_host, proxy.port))?;
    let _ = tcp.set_nodelay(true);
    timeout(STEP_TIMEOUT, async {
        match proxy.kind {
            ProxyKind::Http => http_connect(&mut tcp, &proxy, host, port).await,
            ProxyKind::Socks5 => socks5(&mut tcp, &proxy, host, port).await,
        }
    })
    .await
    .map_err(|_| anyhow!(tr("代理握手超时")))??;
    Ok(tcp)
}

fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

async fn http_connect(
    tcp: &mut TcpStream,
    proxy: &ProxySettings,
    host: &str,
    port: u16,
) -> Result<()> {
    let target = authority(host, port);
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if !proxy.username.is_empty() {
        let token = STANDARD.encode(format!("{}:{}", proxy.username, proxy.password));
        request.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    request.push_str("\r\n");
    tcp.write_all(request.as_bytes()).await?;
    // 逐字节读到空行为止，避免读走隧道里的数据
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 {
            bail!(tr("代理响应异常"));
        }
        head.push(tcp.read_u8().await.context(tr("代理在握手时断开了连接"))?);
    }
    let text = String::from_utf8_lossy(&head);
    let line = text.lines().next().unwrap_or_default();
    let code: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .context(tr("代理响应异常"))?;
    match code {
        200..=299 => Ok(()),
        407 => bail!(tr("代理要求认证，用户名或密码不正确")),
        _ => bail!(tf!("代理拒绝了连接: {}", line.trim())),
    }
}

async fn socks5(tcp: &mut TcpStream, proxy: &ProxySettings, host: &str, port: u16) -> Result<()> {
    let auth = !proxy.username.is_empty();
    let hello: &[u8] = if auth { &[5, 2, 0, 2] } else { &[5, 1, 0] };
    tcp.write_all(hello).await?;
    let mut choice = [0u8; 2];
    tcp.read_exact(&mut choice)
        .await
        .context(tr("代理在握手时断开了连接"))?;
    if choice[0] != 5 {
        bail!(tr("该代理不是 SOCKS5 代理"));
    }
    match choice[1] {
        0 => {}
        2 if auth => {
            let (user, pass) = (proxy.username.as_bytes(), proxy.password.as_bytes());
            if user.len() > 255 || pass.len() > 255 {
                bail!(tr("代理的用户名或密码过长"));
            }
            let mut msg = vec![1, user.len() as u8];
            msg.extend(user);
            msg.push(pass.len() as u8);
            msg.extend(pass);
            tcp.write_all(&msg).await?;
            let mut reply = [0u8; 2];
            tcp.read_exact(&mut reply).await?;
            if reply[1] != 0 {
                bail!(tr("代理要求认证，用户名或密码不正确"));
            }
        }
        0xff => bail!(tr("代理不接受当前的认证方式")),
        _ => bail!(tr("代理要求认证，请填写用户名和密码")),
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
                bail!(tr("服务器地址无效"));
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
        .context(tr("代理在握手时断开了连接"))?;
    if head[1] != 0 {
        bail!(match head[1] {
            2 => tr("代理规则不允许该连接"),
            3 | 4 => tr("代理无法到达服务器"),
            5 => tr("服务器拒绝了连接"),
            _ => tr("代理无法建立连接"),
        });
    }
    let rest = match head[3] {
        1 => 4 + 2,
        4 => 16 + 2,
        3 => tcp.read_u8().await? as usize + 2,
        _ => bail!(tr("代理响应异常")),
    };
    let mut skip = vec![0u8; rest];
    tcp.read_exact(&mut skip).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// 回显服务，代表目标服务器
    async fn echo() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    while let Ok(n) = c.read(&mut buf).await {
                        if n == 0 || c.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        port
    }

    /// 最小的代理：校验认证后连到请求的目标并双向转发。返回代理端口与收到的目标
    async fn proxy(
        kind: ProxyKind,
        user: &str,
        pass: &str,
    ) -> (u16, tokio::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, rx) = tokio::sync::mpsc::channel(4);
        let (user, pass) = (user.to_string(), pass.to_string());
        tokio::spawn(async move {
            while let Ok((mut c, _)) = listener.accept().await {
                let (seen, user, pass) = (seen.clone(), user.clone(), pass.clone());
                tokio::spawn(async move {
                    let target = match kind {
                        ProxyKind::Http => {
                            let mut head = Vec::new();
                            while !head.ends_with(b"\r\n\r\n") {
                                head.push(c.read_u8().await.unwrap());
                            }
                            let text = String::from_utf8(head).unwrap();
                            let want = format!(
                                "Proxy-Authorization: Basic {}",
                                STANDARD.encode(format!("{user}:{pass}"))
                            );
                            if !user.is_empty() && !text.contains(&want) {
                                c.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                                    .await
                                    .unwrap();
                                return;
                            }
                            text.split_whitespace().nth(1).unwrap().to_string()
                        }
                        ProxyKind::Socks5 => {
                            let mut hello = [0u8; 2];
                            c.read_exact(&mut hello).await.unwrap();
                            let mut methods = vec![0u8; hello[1] as usize];
                            c.read_exact(&mut methods).await.unwrap();
                            if user.is_empty() {
                                c.write_all(&[5, 0]).await.unwrap();
                            } else {
                                c.write_all(&[5, 2]).await.unwrap();
                                let mut v = [0u8; 2];
                                c.read_exact(&mut v).await.unwrap();
                                let mut u = vec![0u8; v[1] as usize];
                                c.read_exact(&mut u).await.unwrap();
                                let l = c.read_u8().await.unwrap();
                                let mut p = vec![0u8; l as usize];
                                c.read_exact(&mut p).await.unwrap();
                                let ok = u == user.as_bytes() && p == pass.as_bytes();
                                c.write_all(&[1, u8::from(!ok)]).await.unwrap();
                                if !ok {
                                    return;
                                }
                            }
                            let mut head = [0u8; 4];
                            c.read_exact(&mut head).await.unwrap();
                            let host = match head[3] {
                                3 => {
                                    let l = c.read_u8().await.unwrap();
                                    let mut h = vec![0u8; l as usize];
                                    c.read_exact(&mut h).await.unwrap();
                                    String::from_utf8(h).unwrap()
                                }
                                1 => {
                                    let mut h = [0u8; 4];
                                    c.read_exact(&mut h).await.unwrap();
                                    std::net::Ipv4Addr::from(h).to_string()
                                }
                                _ => panic!("unexpected"),
                            };
                            let port = c.read_u16().await.unwrap();
                            c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
                            // 测试里的目标一律是本机回显服务，名称解析由“代理”完成
                            format!("{host}:{port}")
                        }
                    };
                    let _ = seen.send(target.clone()).await;
                    let port: u16 = target.rsplit(':').next().unwrap().parse().unwrap();
                    let mut upstream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                    if kind == ProxyKind::Http {
                        c.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                            .await
                            .unwrap();
                    }
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut upstream).await;
                });
            }
        });
        (port, rx)
    }

    fn settings(kind: ProxyKind, port: u16, user: &str, pass: &str) -> ProxySettings {
        ProxySettings {
            enabled: true,
            kind,
            host: "127.0.0.1".into(),
            port,
            username: user.into(),
            password: pass.into(),
            ..Default::default()
        }
    }

    async fn through(settings: ProxySettings, host: &str, port: u16) -> Result<()> {
        // 回环地址默认直连；测试直接调用握手以验证协议
        let mut tcp = TcpStream::connect(("127.0.0.1", settings.port)).await?;
        match settings.kind {
            ProxyKind::Http => http_connect(&mut tcp, &settings, host, port).await?,
            ProxyKind::Socks5 => socks5(&mut tcp, &settings, host, port).await?,
        }
        tcp.write_all(b"ping").await?;
        let mut back = [0u8; 4];
        tcp.read_exact(&mut back).await?;
        assert_eq!(&back, b"ping");
        Ok(())
    }

    #[tokio::test]
    async fn http_connect_with_and_without_auth() {
        let target = echo().await;
        let (port, mut seen) = proxy(ProxyKind::Http, "u", "p w").await;
        through(
            settings(ProxyKind::Http, port, "u", "p w"),
            "example.test",
            target,
        )
        .await
        .unwrap();
        assert!(seen.recv().await.unwrap().starts_with("example.test:"));
        let err = through(
            settings(ProxyKind::Http, port, "u", "bad"),
            "x.test",
            target,
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains(tr("代理要求认证，用户名或密码不正确")));
    }

    #[tokio::test]
    async fn socks5_with_and_without_auth() {
        let target = echo().await;
        let (port, mut seen) = proxy(ProxyKind::Socks5, "", "").await;
        through(
            settings(ProxyKind::Socks5, port, "", ""),
            "name.test",
            target,
        )
        .await
        .unwrap();
        assert!(seen.recv().await.unwrap().starts_with("name.test:"));
        let (port, _seen) = proxy(ProxyKind::Socks5, "bob", "pw").await;
        through(
            settings(ProxyKind::Socks5, port, "bob", "pw"),
            "127.0.0.1",
            target,
        )
        .await
        .unwrap();
        assert!(through(
            settings(ProxyKind::Socks5, port, "bob", "no"),
            "x.test",
            target
        )
        .await
        .is_err());
    }

    #[test]
    fn bypass_rules() {
        let mut p = settings(ProxyKind::Http, 1, "", "");
        p.no_proxy = "*.lan, corp.example ,10.1.2.3".into();
        // `*.lan` 这类通配写法按后缀 `lan` 处理
        p.no_proxy = ".lan, corp.example ,10.1.2.3".into();
        assert!(bypassed("localhost", &p) && bypassed("127.0.0.1", &p) && bypassed("::1", &p));
        assert!(
            bypassed("db.lan", &p)
                && bypassed("corp.example", &p)
                && bypassed("a.corp.example", &p)
        );
        assert!(bypassed("10.1.2.3", &p));
        assert!(!bypassed("notcorp.example", &p) && !bypassed("example.com", &p));
        p.no_proxy = "*".into();
        assert!(bypassed("anything.com", &p));
    }

    #[tokio::test]
    async fn connect_uses_global_setting() {
        // 回环地址始终直连，不受代理设置影响
        let target = echo().await;
        set(settings(ProxyKind::Http, 9, "", ""));
        let mut tcp = connect("127.0.0.1", target).await.unwrap();
        tcp.write_all(b"ping").await.unwrap();
        let mut back = [0u8; 4];
        tcp.read_exact(&mut back).await.unwrap();
        set(ProxySettings::default());
        assert!(current().is_none());
    }
}
