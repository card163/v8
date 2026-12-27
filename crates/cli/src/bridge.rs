//! 与 V8 桌面客户端的授权连接：注册、保存令牌，之后经客户端管理被授权的服务器。
//!
//! 服务器的密码和证书指纹只在桌面客户端里，这里拿到的只是一个可撤销的令牌。
//! 协议见 `ops_proto::bridge`。

use crate::{Session, Stream};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use ops_proto::{
    frame, BridgeInfo, ClientMessage, GrantInfo, OpsCall, OpsOp, OpsReply, OpsResult,
    RegisterEvent, RegisterRequest, ServerInfo, ServerMessage, BRIDGE_FILE,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

pub type Socket = WebSocketStream<TcpStream>;

/// 桌面客户端的配置目录（里面有 `bridge.json`）。可用 `V8_CLIENT_DIR` 指定
pub fn client_dir() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("V8_CLIENT_DIR").filter(|p| !p.is_empty()) {
        return Ok(p.into());
    }
    Ok(dirs::config_dir()
        .context("找不到用户配置目录，请设置 V8_CLIENT_DIR")?
        .join("ops-client"))
}

/// 本工具保存授权令牌的文件
pub fn grant_path() -> Result<PathBuf> {
    Ok(crate::config::path()?.with_file_name("grant.json"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedGrant {
    pub token: String,
    pub grant: GrantInfo,
}

impl SavedGrant {
    /// 环境变量 `V8_TOKEN` 优先（无需落盘，适合 CI 与其他程序）
    pub fn load() -> Result<Option<SavedGrant>> {
        if let Ok(token) = std::env::var("V8_TOKEN") {
            if !token.is_empty() {
                return Ok(Some(SavedGrant {
                    token,
                    grant: GrantInfo {
                        name: String::new(),
                        servers: Vec::new(),
                        ai: false,
                        read_only: false,
                    },
                }));
            }
        }
        let path = grant_path()?;
        match std::fs::read(&path) {
            Ok(b) => {
                Ok(Some(serde_json::from_slice(&b).with_context(|| {
                    format!("授权文件格式错误: {}", path.display())
                })?))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("无法读取 {}", path.display())),
        }
    }

    pub fn save(&self) -> Result<()> {
        use std::io::Write;
        let path = grant_path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(&path)?
            .write_all(&serde_json::to_vec_pretty(self)?)
            .with_context(|| format!("无法写入 {}", path.display()))
    }

    pub fn remove() -> Result<()> {
        match std::fs::remove_file(grant_path()?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// 找到正在运行的桌面客户端的授权服务端口
pub async fn discover() -> Result<u16> {
    let path = client_dir()?.join(BRIDGE_FILE);
    let text = std::fs::read(&path).map_err(|_| {
        anyhow!(
            "找不到 V8 桌面客户端的授权服务（{}）：请先启动 V8",
            path.display()
        )
    })?;
    let info: BridgeInfo = serde_json::from_slice(&text).context("bridge.json 格式错误")?;
    // 文件可能是客户端异常退出后留下的
    match tokio::time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(("127.0.0.1", info.port)),
    )
    .await
    {
        Ok(Ok(_)) => Ok(info.port),
        _ => bail!("V8 桌面客户端没有在运行，请先启动 V8"),
    }
}

async fn open(path: &str, token: Option<&str>) -> Result<Socket> {
    let port = discover().await?;
    let stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .context("无法连接 V8 桌面客户端")?;
    let mut request = format!("ws://127.0.0.1:{port}{path}").into_client_request()?;
    if let Some(t) = token {
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {t}").parse()?);
    }
    let (socket, _) = tokio_tungstenite::client_async(request, stream)
        .await
        .map_err(|e| match e {
            tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == 401 => {
                anyhow!("授权无效或已被撤销，请重新注册：v8ctl register")
            }
            other => anyhow!("连接 V8 桌面客户端失败: {other}"),
        })?;
    Ok(socket)
}

async fn next_text(socket: &mut Socket) -> Result<String> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(t))) => return Ok(t.as_str().to_string()),
            Some(Ok(Message::Close(_))) | None => bail!("V8 桌面客户端关闭了连接"),
            Some(Ok(_)) => {}
            Some(Err(e)) => bail!("与 V8 桌面客户端的连接出错: {e}"),
        }
    }
}

/// 向桌面客户端申请授权。`on_code` 在拿到验证码时调用（让用户核对弹窗里的验证码）
pub async fn register(
    name: &str,
    wait: Duration,
    on_code: impl FnOnce(&str),
) -> Result<SavedGrant> {
    let mut socket = open("/register", None).await?;
    let request = serde_json::to_string(&RegisterRequest { name: name.into() })?;
    socket.send(Message::text(request)).await?;
    let mut on_code = Some(on_code);
    let result = tokio::time::timeout(wait, async {
        loop {
            let event: RegisterEvent =
                serde_json::from_str(&next_text(&mut socket).await?).context("授权服务响应异常")?;
            match event {
                RegisterEvent::Pending { code } => {
                    if let Some(f) = on_code.take() {
                        f(&code);
                    }
                }
                RegisterEvent::Granted { token, grant } => return Ok(SavedGrant { token, grant }),
                RegisterEvent::Denied { reason } => bail!("授权被拒绝: {reason}"),
            }
        }
    })
    .await
    .map_err(|_| anyhow!("等待批准超时"))?;
    result
}

/// 到桌面客户端的已授权连接。顺序使用：一次一个请求。
pub struct Ops {
    socket: Socket,
    next_id: u64,
}

impl Ops {
    pub async fn connect(token: &str) -> Result<Ops> {
        Ok(Ops {
            socket: open("/ops", Some(token)).await?,
            next_id: 1,
        })
    }

    /// 请求出错（含服务器拒绝）返回 `Err(Ok(消息))`，连接层错误返回 `Err(Err(..))`，
    /// 这样调用方可以区分“服务器说不行”和“连不上”
    pub async fn call(&mut self, op: OpsOp) -> Result<Result<OpsResult, String>> {
        let id = self.next_id;
        self.next_id += 1;
        let text = serde_json::to_string(&OpsCall { id, op })?;
        self.socket.send(Message::text(text)).await?;
        loop {
            let reply: OpsReply =
                serde_json::from_str(&next_text(&mut self.socket).await?).context("响应异常")?;
            if reply.id == id {
                return Ok(reply.result);
            }
        }
    }

    pub async fn info(&mut self) -> Result<GrantInfo> {
        match self.call(OpsOp::Info).await?.map_err(|e| anyhow!(e))? {
            OpsResult::Info(g) => Ok(g),
            _ => bail!("响应异常"),
        }
    }
}

/// 把到桌面客户端的授权连接包装成 [`Session`]，这样所有命令都不用关心请求是怎么到达服务器的
pub async fn session(token: &str, server: &str) -> Result<Session> {
    let mut ops = Ops::connect(token).await?;
    let (info, features, idle) = match ops
        .call(OpsOp::Connect {
            server: server.to_string(),
        })
        .await?
    {
        Ok(OpsResult::Connected {
            server,
            features,
            idle_timeout_secs,
        }) => (server, features, idle_timeout_secs),
        Ok(_) => bail!("响应异常"),
        Err(e) => bail!(e),
    };
    let (local, remote) = tokio::io::duplex(1 << 20);
    tokio::spawn(adapter(ops, info, remote));
    Ok(Session::from_stream(
        Box::new(local) as Box<dyn Stream>,
        idle,
        features,
    ))
}

/// `Session` 说的是 opsd 的帧协议；这里把它转成对桌面客户端的 `/ops` 调用
async fn adapter(mut ops: Ops, server: ServerInfo, mut pipe: tokio::io::DuplexStream) {
    while let Ok(message) = frame::read::<ClientMessage>(&mut pipe, frame::MAX_REQUEST_FRAME).await
    {
        let reply = match message {
            ClientMessage::Ping => ServerMessage::Pong,
            ClientMessage::Login { .. } => continue,
            ClientMessage::Call { id, request } => {
                let op = OpsOp::Call {
                    server: server.id.clone(),
                    request,
                };
                match ops.call(op).await {
                    Ok(Ok(OpsResult::Response(r))) => ServerMessage::Reply { id, result: Ok(r) },
                    Ok(Ok(_)) => ServerMessage::Fatal {
                        error: "响应异常".into(),
                    },
                    Ok(Err(e)) => ServerMessage::Reply { id, result: Err(e) },
                    Err(e) => ServerMessage::Fatal {
                        error: format!("{e:#}"),
                    },
                }
            }
        };
        let fatal = matches!(reply, ServerMessage::Fatal { .. });
        if frame::write(&mut pipe, &reply, frame::MAX_REPLY_FRAME)
            .await
            .is_err()
            || fatal
        {
            break;
        }
    }
}
