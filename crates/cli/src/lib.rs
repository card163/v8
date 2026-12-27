//! V8 命令行客户端的连接库：到 `opsd` 的 TLS 1.3 连接（证书指纹固定）、登录与请求调用。
//!
//! 与桌面客户端（ops-client）使用同一套协议，但不依赖图形界面，可嵌入脚本、CI
//! 或 V9CODE 这类项目。连接是顺序的：一次 [`Session::call`] 发出请求并等待对应回复。
//!
//! ```no_run
//! # async fn demo() -> anyhow::Result<()> {
//! let mut s = v8ctl::connect("10.0.0.5:7810", "admin", "密码", "AA:BB:…").await?;
//! let reply = s.call(ops_proto::Request::SystemInfo).await?;
//! # Ok(()) }
//! ```

use anyhow::{anyhow, bail, Context, Result};
use ops_proto::{frame, ClientMessage, Request, Response, ServerMessage};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

pub mod ask;
pub mod bridge;
pub mod client;
pub mod config;
#[cfg(unix)]
pub mod daemon;
pub mod execstream;
pub mod proxy;
pub use client::{Client, ConnectOptions};
pub use execstream::{ExecStream, Transport};
pub use proxy::Proxy;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);
/// 单个请求默认的等待时间（备份、拉镜像等可能较久）
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(600);

/// 补全默认端口。支持 `host`、`host:port`、`[v6]:port` 和裸 IPv6。
pub fn normalize_address(input: &str) -> Result<(String, u16)> {
    let s = input.trim();
    if s.is_empty() {
        bail!("请填写服务器地址");
    }
    let port = |p: &str| -> Result<u16> { p.parse().context("端口无效") };
    if let Some(rest) = s.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').context("地址格式错误")?;
        let p = match tail.strip_prefix(':') {
            Some(p) => port(p)?,
            None if tail.is_empty() => ops_proto::DEFAULT_PORT,
            None => bail!("地址格式错误"),
        };
        return Ok((host.to_string(), p));
    }
    match s.matches(':').count() {
        0 => Ok((s.to_string(), ops_proto::DEFAULT_PORT)),
        1 => {
            let (host, p) = s.split_once(':').context("地址格式错误")?;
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
        bail!("证书指纹应为 SHA-256（64 个十六进制字符）");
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
        Err(rustls::Error::General("仅支持 TLS 1.3".into()))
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
    proxy: Option<&Proxy>,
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
    config.resumption = rustls::client::Resumption::disabled();

    let tcp = proxy::connect(proxy, &host, port).await?;
    let _ = tcp.set_nodelay(true);
    let name = ServerName::try_from(host).context("服务器地址无效")?;
    let result = timeout(
        CONNECT_TIMEOUT,
        TlsConnector::from(Arc::new(config)).connect(name, tcp),
    )
    .await
    .map_err(|_| anyhow!("TLS 握手超时"))?;
    let seen = verifier.seen.lock().unwrap().clone();
    match result {
        Ok(stream) => Ok((stream, seen.context("服务器未提供证书")?)),
        Err(e) => match (&verifier.expected, seen) {
            (Some(expected), Some(actual)) if *expected != actual => bail!(
                "服务器证书指纹不匹配！可能存在中间人攻击，或服务器重新生成了证书。\n期望: {expected}\n实际: {actual}"
            ),
            _ => Err(e).context("TLS 握手失败"),
        },
    }
}

/// 获取服务器证书指纹，供与服务器上 `opsd fingerprint` 的输出核对。不发送账号信息。
pub async fn probe_fingerprint(address: &str) -> Result<String> {
    probe_fingerprint_with(address, None).await
}

/// 同 [`probe_fingerprint`]，可经代理
pub async fn probe_fingerprint_with(address: &str, proxy: Option<&Proxy>) -> Result<String> {
    let (mut stream, fingerprint) = tls_connect(address, None, proxy).await?;
    let _ = stream.shutdown().await;
    Ok(fingerprint)
}

/// 任意双向字节流（TLS 连接或本机 daemon 的 Unix socket）
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// 已登录的连接。丢弃即断开。
pub struct Session {
    stream: Box<dyn Stream>,
    next_id: u64,
    /// 会话空闲超时（秒）
    pub idle_timeout_secs: u64,
    features: Vec<String>,
}

/// 服务端对请求的拒绝或执行错误（连接仍可继续使用）
#[derive(Debug)]
pub struct ServerError(pub String);

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ServerError {}

pub async fn connect(
    address: &str,
    username: &str,
    password: &str,
    fingerprint: &str,
) -> Result<Session> {
    connect_with(address, username, password, fingerprint, None).await
}

/// 同 [`connect`]，可经代理（HTTP CONNECT 或 SOCKS5；目标是本机时直连）
pub async fn connect_with(
    address: &str,
    username: &str,
    password: &str,
    fingerprint: &str,
    proxy: Option<&Proxy>,
) -> Result<Session> {
    let (stream, idle_timeout_secs, features) =
        login(address, username, password, fingerprint, proxy).await?;
    Ok(Session::from_stream(
        Box::new(stream),
        idle_timeout_secs,
        features,
    ))
}

/// 建立 TLS 连接并登录
pub(crate) async fn login(
    address: &str,
    username: &str,
    password: &str,
    fingerprint: &str,
    proxy: Option<&Proxy>,
) -> Result<(TlsStream<TcpStream>, u64, Vec<String>)> {
    let expected = normalize_fingerprint(fingerprint)?;
    let (mut stream, _) = tls_connect(address, Some(expected), proxy).await?;
    let login = ClientMessage::Login {
        protocol: ops_proto::PROTOCOL_VERSION,
        username: username.to_string(),
        password: password.to_string(),
    };
    let reply: ServerMessage = timeout(LOGIN_TIMEOUT, async {
        frame::write(&mut stream, &login, frame::MAX_LOGIN_FRAME).await?;
        frame::read(&mut stream, frame::MAX_REPLY_FRAME).await
    })
    .await
    .map_err(|_| anyhow!("登录超时"))?
    .context("登录时连接中断（可能是服务端限制了连接来源或数量）")?;
    match reply {
        ServerMessage::LoggedIn {
            idle_timeout_secs,
            features,
        } => Ok((stream, idle_timeout_secs, features)),
        ServerMessage::Fatal { error } => bail!(error),
        _ => bail!("服务器响应异常"),
    }
}

impl Session {
    /// 用已完成握手的字节流构造会话（调用方负责登录或认证）
    pub fn from_stream(
        stream: Box<dyn Stream>,
        idle_timeout_secs: u64,
        features: Vec<String>,
    ) -> Self {
        Session {
            stream,
            next_id: 1,
            idle_timeout_secs,
            features,
        }
    }

    /// 服务端是否支持某项可选功能（如 `exec`、`files`）
    pub fn supports(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }

    pub fn features(&self) -> &[String] {
        &self.features
    }

    /// 发送请求并等待回复，最长 [`DEFAULT_CALL_TIMEOUT`]。
    /// 服务端返回的错误以 [`ServerError`] 形式给出，可用 `downcast_ref` 区分。
    pub async fn call(&mut self, request: Request) -> Result<Response> {
        self.call_timeout(request, DEFAULT_CALL_TIMEOUT).await
    }

    pub async fn call_timeout(&mut self, request: Request, limit: Duration) -> Result<Response> {
        let id = self.next_id;
        self.next_id += 1;
        let stream = &mut self.stream;
        // 超时会中断帧读取，连接此后不可再用；调用方应丢弃 Session
        timeout(limit, async {
            frame::write(
                stream,
                &ClientMessage::Call { id, request },
                frame::MAX_REQUEST_FRAME,
            )
            .await
            .map_err(|e| anyhow!("发送请求失败: {e}"))?;
            loop {
                match frame::read::<ServerMessage>(stream, frame::MAX_REPLY_FRAME)
                    .await
                    .context("与服务器的连接已断开")?
                {
                    ServerMessage::Reply { id: rid, result } if rid == id => {
                        return result.map_err(|e| ServerError(e).into())
                    }
                    ServerMessage::Fatal { error } => bail!(error),
                    _ => {}
                }
            }
        })
        .await
        .map_err(|_| anyhow!("等待服务器响应超时"))?
    }
}
