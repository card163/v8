//! 可复用的并发客户端：一条长连接上同时发多个请求，自动心跳，断线后下次调用时自动重连。
//!
//! [`Client`] 可以随意 `clone` 并在多个任务中同时使用，适合 V9CODE 这类长期运行、
//! 反复操作同一台服务器的程序。凭据只保存在内存中，用于重连。
//!
//! 重连只发生在**发送请求之前**；已发出而连接中断的请求会返回错误，不会自动重发
//! （重发可能让修改类操作执行两次）。读取类请求由调用方决定是否重试。

use crate::{login, Proxy, ServerError};
use anyhow::{anyhow, bail, Result};
use ops_proto::{frame, ClientMessage, Request, Response, ServerMessage};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;

const DEAD_PEER_TIMEOUT: Duration = Duration::from_secs(ops_proto::PING_INTERVAL_SECS * 3);

#[derive(Clone)]
pub struct ConnectOptions {
    pub address: String,
    pub username: String,
    pub password: String,
    pub fingerprint: String,
    pub proxy: Option<Proxy>,
}

impl std::fmt::Debug for ConnectOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectOptions")
            .field("address", &self.address)
            .field("username", &self.username)
            .field("password", &"…")
            .finish()
    }
}

struct Pending {
    request: Request,
    reply: oneshot::Sender<Result<Response>>,
}

struct Shared {
    tx: mpsc::UnboundedSender<Pending>,
    features: Mutex<Vec<String>>,
    idle_timeout_secs: Mutex<u64>,
    driver: OnceLock<AbortHandle>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(d) = self.driver.get() {
            d.abort();
        }
    }
}

/// 可复制的连接句柄；所有副本释放后连接关闭
#[derive(Clone)]
pub struct Client {
    shared: Arc<Shared>,
}

enum Event {
    Message(ServerMessage),
    Closed(String),
}

struct Link {
    writer: WriteHalf<TlsStream<TcpStream>>,
    events: mpsc::Receiver<Event>,
    reader: AbortHandle,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn read_loop(mut reader: ReadHalf<TlsStream<TcpStream>>, tx: mpsc::Sender<Event>) {
    let reason = loop {
        match timeout(
            DEAD_PEER_TIMEOUT,
            frame::read::<ServerMessage>(&mut reader, frame::MAX_REPLY_FRAME),
        )
        .await
        {
            Ok(Ok(msg)) => {
                if tx.send(Event::Message(msg)).await.is_err() {
                    return;
                }
            }
            Ok(Err(e)) => break format!("与服务器的连接已断开: {e}"),
            Err(_) => break "服务器长时间无响应".to_string(),
        }
    };
    let _ = tx.send(Event::Closed(reason)).await;
}

async fn open(opts: &ConnectOptions, shared: &Shared) -> Result<Link> {
    let (stream, idle, features) = login(
        &opts.address,
        &opts.username,
        &opts.password,
        &opts.fingerprint,
        opts.proxy.as_ref(),
    )
    .await?;
    *shared.features.lock().unwrap() = features;
    *shared.idle_timeout_secs.lock().unwrap() = idle;
    let (reader, writer) = tokio::io::split(stream);
    let (tx, events) = mpsc::channel(64);
    let reader = tokio::spawn(read_loop(reader, tx)).abort_handle();
    Ok(Link {
        writer,
        events,
        reader,
    })
}

type Waiting = HashMap<u64, oneshot::Sender<Result<Response>>>;

fn fail_all(waiting: &mut Waiting, reason: &str) {
    for (_, reply) in waiting.drain() {
        let _ = reply.send(Err(anyhow!("{reason}")));
    }
}

async fn next_event(link: &mut Option<Link>) -> Event {
    match link {
        Some(l) => l
            .events
            .recv()
            .await
            .unwrap_or_else(|| Event::Closed("连接已关闭".into())),
        None => std::future::pending().await,
    }
}

async fn drive(
    opts: ConnectOptions,
    shared: Weak<Shared>,
    first: Link,
    mut rx: mpsc::UnboundedReceiver<Pending>,
) {
    // 驱动任务不持有 Shared 的强引用，否则所有句柄释放后也无法结束
    let mut link = Some(first);
    let mut waiting = Waiting::new();
    let mut next_id = 1u64;
    let mut ping = tokio::time::interval(Duration::from_secs(ops_proto::PING_INTERVAL_SECS));
    ping.tick().await;
    loop {
        tokio::select! {
            item = rx.recv() => {
                let Some(Pending { request, reply }) = item else { break };
                if link.is_none() {
                    let Some(sh) = shared.upgrade() else { break };
                    match open(&opts, &sh).await {
                        Ok(l) => link = Some(l),
                        Err(e) => {
                            let _ = reply.send(Err(e));
                            continue;
                        }
                    }
                }
                let id = next_id;
                next_id += 1;
                let l = link.as_mut().unwrap();
                let msg = ClientMessage::Call { id, request };
                match frame::write(&mut l.writer, &msg, frame::MAX_REQUEST_FRAME).await {
                    Ok(()) => {
                        waiting.insert(id, reply);
                    }
                    // 超出大小限制时尚未写出任何数据，连接仍可用
                    Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                        let _ = reply.send(Err(anyhow!("请求内容过大")));
                    }
                    Err(e) => {
                        link = None;
                        fail_all(&mut waiting, "与服务器的连接已断开");
                        let _ = reply.send(Err(anyhow!("发送请求失败: {e}")));
                    }
                }
            }
            event = next_event(&mut link) => match event {
                Event::Message(ServerMessage::Reply { id, result }) => {
                    if let Some(reply) = waiting.remove(&id) {
                        let _ = reply.send(result.map_err(|e| ServerError(e).into()));
                    }
                }
                Event::Message(ServerMessage::Fatal { error }) => {
                    link = None;
                    fail_all(&mut waiting, &error);
                }
                Event::Message(_) => {}
                Event::Closed(reason) => {
                    link = None;
                    fail_all(&mut waiting, &reason);
                }
            },
            _ = ping.tick() => {
                if let Some(l) = link.as_mut() {
                    if frame::write(&mut l.writer, &ClientMessage::Ping, frame::MAX_REQUEST_FRAME)
                        .await
                        .is_err()
                    {
                        link = None;
                        fail_all(&mut waiting, "与服务器的连接已断开");
                    }
                }
            }
        }
    }
    fail_all(&mut waiting, "客户端已关闭");
}

impl Client {
    /// 连接并登录；失败时立即返回错误（凭据、指纹、网络问题都在这里暴露）
    pub async fn connect(opts: ConnectOptions) -> Result<Client> {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            tx,
            features: Mutex::new(Vec::new()),
            idle_timeout_secs: Mutex::new(0),
            driver: OnceLock::new(),
        });
        let first = open(&opts, &shared).await?;
        let task = tokio::spawn(drive(opts, Arc::downgrade(&shared), first, rx));
        let _ = shared.driver.set(task.abort_handle());
        Ok(Client { shared })
    }

    pub async fn call(&self, request: Request) -> Result<Response> {
        self.call_timeout(request, crate::DEFAULT_CALL_TIMEOUT)
            .await
    }

    /// 超时只放弃等待这一次回复，连接和其他请求不受影响
    pub async fn call_timeout(&self, request: Request, limit: Duration) -> Result<Response> {
        let (reply, rx) = oneshot::channel();
        if self.shared.tx.send(Pending { request, reply }).is_err() {
            bail!("客户端已关闭");
        }
        match timeout(limit, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("客户端已关闭"),
            Err(_) => bail!("等待服务器响应超时"),
        }
    }

    /// 服务端是否支持某项可选功能（以最近一次登录为准）
    pub fn supports(&self, feature: &str) -> bool {
        self.shared
            .features
            .lock()
            .unwrap()
            .iter()
            .any(|f| f == feature)
    }

    pub fn features(&self) -> Vec<String> {
        self.shared.features.lock().unwrap().clone()
    }

    pub fn idle_timeout_secs(&self) -> u64 {
        *self.shared.idle_timeout_secs.lock().unwrap()
    }
}
