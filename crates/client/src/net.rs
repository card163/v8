//! 到服务端的加密 TCP 连接。服务端身份通过证书指纹固定（类似 SSH 主机密钥）。

use crate::i18n::tr;
use crate::tf;
use anyhow::{anyhow, bail, Context, Result};
use ops_proto::{frame, ClientMessage, Request, Response, ServerMessage};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);
const DEAD_PEER_TIMEOUT: Duration = Duration::from_secs(ops_proto::PING_INTERVAL_SECS * 3);

/// 补全默认端口。支持 `host`、`host:port`、`[v6]:port` 和裸 IPv6。
pub fn normalize_address(input: &str) -> Result<(String, u16)> {
    let s = input.trim();
    if s.is_empty() {
        bail!(tr("请填写服务器地址"));
    }
    let port = |p: &str| -> Result<u16> { p.parse().context(tr("端口无效")) };
    if let Some(rest) = s.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').context(tr("地址格式错误"))?;
        let p = match tail.strip_prefix(':') {
            Some(p) => port(p)?,
            None if tail.is_empty() => ops_proto::DEFAULT_PORT,
            None => bail!(tr("地址格式错误")),
        };
        return Ok((host.to_string(), p));
    }
    match s.matches(':').count() {
        0 => Ok((s.to_string(), ops_proto::DEFAULT_PORT)),
        1 => {
            let (host, p) = s.split_once(':').context(tr("地址格式错误"))?;
            Ok((host.to_string(), port(p)?))
        }
        _ => Ok((s.to_string(), ops_proto::DEFAULT_PORT)),
    }
}

/// 统一为 `AA:BB:...` 格式
pub fn normalize_fingerprint(input: &str) -> Result<String> {
    let hex: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .collect();
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!(tr("证书指纹应为 SHA-256（64 个十六进制字符）"));
    }
    Ok(hex
        .to_ascii_uppercase()
        .as_bytes()
        .chunks(2)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join(":"))
}

fn fingerprint_of(cert: &[u8]) -> String {
    Sha256::digest(cert)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

#[derive(Debug)]
struct Pinned {
    /// `None` 仅用于获取指纹，此时不发送任何数据
    expected: Option<String>,
    seen: Mutex<Option<String>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual = fingerprint_of(end_entity.as_ref());
        let ok = self.expected.as_ref().is_none_or(|e| *e == actual);
        *self.seen.lock().unwrap() = Some(actual);
        if ok {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(tr("仅支持 TLS 1.3").into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        // 必须校验握手签名，证明对端确实持有私钥
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

async fn tls_connect(
    address: &str,
    expected: Option<String>,
) -> Result<(TlsStream<TcpStream>, String)> {
    let (host, port) = normalize_address(address)?;
    let provider = Arc::new(ring::default_provider());
    let verifier = Arc::new(Pinned {
        expected,
        seen: Mutex::new(None),
        provider: provider.clone(),
    });
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    config.alpn_protocols = vec![ops_proto::ALPN.to_vec()];
    // 每次连接都完整校验证书
    config.resumption = rustls::client::Resumption::disabled();

    // 启用代理时经代理转发；TLS 仍直接与服务器协商，指纹校验不受影响
    let tcp = crate::proxy::connect(&host, port).await?;
    let _ = tcp.set_nodelay(true);
    let name = ServerName::try_from(host).context(tr("服务器地址无效"))?;
    let result = timeout(
        CONNECT_TIMEOUT,
        TlsConnector::from(Arc::new(config)).connect(name, tcp),
    )
    .await
    .map_err(|_| anyhow!(tr("TLS 握手超时")))?;
    let seen = verifier.seen.lock().unwrap().clone();
    match result {
        Ok(stream) => Ok((stream, seen.context(tr("服务器未提供证书"))?)),
        Err(e) => match (&verifier.expected, seen) {
            (Some(expected), Some(actual)) if *expected != actual => bail!(tf!("服务器证书指纹不匹配！可能存在中间人攻击，或服务器重新生成了证书。\n期望: {}\n实际: {}", expected, actual)),
            _ => Err(e).context(tr("TLS 握手失败")),
        },
    }
}

/// 获取服务器证书指纹，供用户与服务器端输出核对。不发送账号信息。
pub async fn probe_fingerprint(address: &str) -> Result<String> {
    let (mut stream, fingerprint) = tls_connect(address, None).await?;
    let _ = stream.shutdown().await;
    Ok(fingerprint)
}

#[derive(Debug)]
pub enum Event {
    Reply {
        id: u64,
        result: Result<Response, String>,
    },
    /// 连接已断开，附原因
    Closed(String),
}

/// 已登录的连接。丢弃该对象即断开。
pub struct Client {
    tx: mpsc::UnboundedSender<(u64, Request)>,
    next_id: AtomicU64,
    reader: tokio::task::AbortHandle,
    pub idle_timeout_secs: u64,
    features: Vec<String>,
}

impl Client {
    /// 服务端是否支持某项可选功能
    pub fn supports(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }

    /// 发送请求并返回其编号；结果通过事件回调返回。
    pub fn call(&self, request: Request) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        // 发送失败意味着连接已断开，随后会收到 Closed 事件
        let _ = self.tx.send((id, request));
        id
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

pub async fn connect(
    address: &str,
    username: &str,
    password: &str,
    fingerprint: &str,
    on_event: impl Fn(Event) + Send + Sync + 'static,
) -> Result<Client> {
    let expected = normalize_fingerprint(fingerprint)?;
    let (stream, _) = tls_connect(address, Some(expected)).await?;
    let (mut reader, mut writer) = tokio::io::split(stream);

    let login = ClientMessage::Login {
        protocol: ops_proto::PROTOCOL_VERSION,
        username: username.to_string(),
        password: password.to_string(),
    };
    let reply: ServerMessage = timeout(LOGIN_TIMEOUT, async {
        frame::write(&mut writer, &login, frame::MAX_LOGIN_FRAME).await?;
        frame::read(&mut reader, frame::MAX_REPLY_FRAME).await
    })
    .await
    .map_err(|_| anyhow!(tr("登录超时")))?
    .context(tr("登录时连接中断（可能是服务端限制了连接来源或数量）"))?;
    let (idle_timeout_secs, features) = match reply {
        ServerMessage::LoggedIn {
            idle_timeout_secs,
            features,
        } => (idle_timeout_secs, features),
        ServerMessage::Fatal { error } => bail!(error),
        _ => bail!(tr("服务器响应异常")),
    };

    let on_event = Arc::new(on_event);
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(write_loop(writer, rx, on_event.clone()));
    let reader = tokio::spawn(read_loop(reader, on_event)).abort_handle();
    Ok(Client {
        tx,
        next_id: AtomicU64::new(1),
        reader,
        idle_timeout_secs,
        features,
    })
}

async fn write_loop(
    mut writer: WriteHalf<TlsStream<TcpStream>>,
    mut rx: mpsc::UnboundedReceiver<(u64, Request)>,
    on_event: Arc<impl Fn(Event) + Send + Sync>,
) {
    let mut ping = tokio::time::interval(Duration::from_secs(ops_proto::PING_INTERVAL_SECS));
    ping.tick().await;
    loop {
        let message = tokio::select! {
            item = rx.recv() => match item {
                Some((id, request)) => ClientMessage::Call { id, request },
                None => break,
            },
            _ = ping.tick() => ClientMessage::Ping,
        };
        match frame::write(&mut writer, &message, frame::MAX_REQUEST_FRAME).await {
            Ok(()) => {}
            // 超出大小限制时尚未写出任何数据，连接仍可用
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                if let ClientMessage::Call { id, .. } = message {
                    on_event(Event::Reply {
                        id,
                        result: Err(tr("请求内容过大").into()),
                    });
                }
            }
            Err(_) => break,
        }
    }
    let _ = writer.shutdown().await;
}

async fn read_loop(
    mut reader: ReadHalf<TlsStream<TcpStream>>,
    on_event: Arc<impl Fn(Event) + Send + Sync>,
) {
    let reason = loop {
        let read = frame::read(&mut reader, frame::MAX_REPLY_FRAME);
        match timeout(DEAD_PEER_TIMEOUT, read).await {
            Ok(Ok(ServerMessage::Reply { id, result })) => on_event(Event::Reply { id, result }),
            Ok(Ok(ServerMessage::Pong)) | Ok(Ok(ServerMessage::LoggedIn { .. })) => {}
            Ok(Ok(ServerMessage::Fatal { error })) => break error,
            Ok(Err(e)) => break tf!("与服务器的连接已断开: {}", e),
            Err(_) => break tr("服务器长时间无响应").to_string(),
        }
    };
    on_event(Event::Closed(reason));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let n = |s| normalize_address(s).unwrap();
        assert_eq!(n("example.com"), ("example.com".into(), 7810));
        assert_eq!(n("10.0.0.1:9000"), ("10.0.0.1".into(), 9000));
        assert_eq!(n("[::1]:9000"), ("::1".into(), 9000));
        assert_eq!(n("2001:db8::1"), ("2001:db8::1".into(), 7810));
        assert!(normalize_address("host:99999").is_err());
        assert!(normalize_address(" ").is_err());
    }

    #[test]
    fn fingerprints() {
        let plain = "ab".repeat(32);
        let out = normalize_fingerprint(&plain).unwrap();
        assert_eq!(out.len(), 95);
        assert_eq!(normalize_fingerprint(&out).unwrap(), out);
        assert!(normalize_fingerprint("abcd").is_err());
    }
}
