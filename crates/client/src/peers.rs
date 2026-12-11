//! 跨服务器操作：AI 助手要在“当前连接”之外的服务器上执行命令时，按需另开一条连接。
//!
//! 连接用的密码来自密码库（需要已解锁且保存过该服务器的密码）。连接在第一次用到时建立，
//! 断开或退出登录后丢弃；调用在连接建立期间排队。

use crate::profiles::Profile;
use ops_client::i18n::tr;
use ops_client::net::{self, Client, Event};
use ops_proto::{Request, Response, FEATURE_EXEC};
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};

/// 助手对另一台服务器的一次调用
pub struct Call {
    /// 目标服务器（`拓扑::key`）
    pub key: String,
    /// 助手会话的轮次，对话重置后迟到的结果据此丢弃
    pub epoch: u64,
    pub ticket: u64,
    pub request: Request,
}

pub struct Done {
    pub epoch: u64,
    pub ticket: u64,
    pub result: Result<Response, String>,
}

enum Msg {
    Reply {
        key: String,
        conn: u64,
        id: u64,
        result: Result<Response, String>,
    },
    Closed {
        key: String,
        conn: u64,
        reason: String,
    },
    Connected {
        key: String,
        conn: u64,
        result: Result<Box<Client>, String>,
    },
}

struct Waiting {
    epoch: u64,
    ticket: u64,
    request: Request,
}

enum State {
    Connecting(Vec<Waiting>),
    Ready(Box<Client>),
}

struct Peer {
    conn: u64,
    state: State,
    /// 已发出、等待回复的请求：请求编号 → (轮次, 票据)
    pending: HashMap<u64, (u64, u64)>,
}

pub struct Hub {
    runtime: tokio::runtime::Handle,
    ctx: eframe::egui::Context,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    peers: HashMap<String, Peer>,
    counter: u64,
}

impl Hub {
    pub fn new(runtime: tokio::runtime::Handle, ctx: eframe::egui::Context) -> Hub {
        let (tx, rx) = channel();
        Hub {
            runtime,
            ctx,
            tx,
            rx,
            peers: HashMap::new(),
            counter: 0,
        }
    }

    /// 断开全部连接；还没有结果的调用不再回复
    pub fn close_all(&mut self) {
        self.peers.clear();
        while self.rx.try_recv().is_ok() {}
    }

    /// 在 `profile` 上执行一次调用。`password` 为空且尚未连接时直接失败。
    /// 立即能确定的失败放进 `done`。
    pub fn submit(
        &mut self,
        call: Call,
        profile: &Profile,
        password: Option<String>,
        done: &mut Vec<Done>,
    ) {
        let fail = |done: &mut Vec<Done>, call: &Call, error: String| {
            done.push(Done {
                epoch: call.epoch,
                ticket: call.ticket,
                result: Err(error),
            })
        };
        if let Some(peer) = self.peers.get_mut(&call.key) {
            match &mut peer.state {
                State::Connecting(queue) => queue.push(Waiting {
                    epoch: call.epoch,
                    ticket: call.ticket,
                    request: call.request,
                }),
                State::Ready(client) => {
                    let id = client.call(call.request);
                    peer.pending.insert(id, (call.epoch, call.ticket));
                }
            }
            return;
        }
        let Some(password) = password else {
            return fail(
                done,
                &call,
                tr("没有这台服务器保存的密码：请先在登录页勾选“记住密码”并解锁密码库，再重试。")
                    .into(),
            );
        };
        self.counter += 1;
        let conn = self.counter;
        let key = call.key.clone();
        self.peers.insert(
            key.clone(),
            Peer {
                conn,
                state: State::Connecting(vec![Waiting {
                    epoch: call.epoch,
                    ticket: call.ticket,
                    request: call.request,
                }]),
                pending: HashMap::new(),
            },
        );
        let (address, username, fingerprint) = (
            profile.address.clone(),
            profile.username.clone(),
            profile.fingerprint.clone(),
        );
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.runtime.spawn(async move {
            let on_event = {
                let (tx, ctx, key) = (tx.clone(), ctx.clone(), key.clone());
                move |event: Event| {
                    let _ = tx.send(match event {
                        Event::Reply { id, result } => Msg::Reply {
                            key: key.clone(),
                            conn,
                            id,
                            result,
                        },
                        Event::Closed(reason) => Msg::Closed {
                            key: key.clone(),
                            conn,
                            reason,
                        },
                    });
                    ctx.request_repaint();
                }
            };
            let result = net::connect(&address, &username, &password, &fingerprint, on_event)
                .await
                .map(Box::new)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Connected { key, conn, result });
            ctx.request_repaint();
        });
    }

    /// 取回已完成的调用
    pub fn poll(&mut self) -> Vec<Done> {
        let mut done = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Connected { key, conn, result } => {
                    let Some(peer) = self.peers.get_mut(&key).filter(|p| p.conn == conn) else {
                        continue;
                    };
                    let State::Connecting(queue) = &mut peer.state else {
                        continue;
                    };
                    let queue = std::mem::take(queue);
                    match result {
                        Ok(client) if client.supports(FEATURE_EXEC) => {
                            for w in queue {
                                let id = client.call(w.request);
                                peer.pending.insert(id, (w.epoch, w.ticket));
                            }
                            peer.state = State::Ready(client);
                        }
                        other => {
                            let error = match other {
                                Ok(_) => tr("服务器不支持或已关闭命令执行").to_string(),
                                Err(e) => e,
                            };
                            for w in queue {
                                done.push(Done {
                                    epoch: w.epoch,
                                    ticket: w.ticket,
                                    result: Err(format!("{}: {error}", tr("连接服务器失败"))),
                                });
                            }
                            self.peers.remove(&key);
                        }
                    }
                }
                Msg::Reply {
                    key,
                    conn,
                    id,
                    result,
                } => {
                    if let Some((epoch, ticket)) = self
                        .peers
                        .get_mut(&key)
                        .filter(|p| p.conn == conn)
                        .and_then(|p| p.pending.remove(&id))
                    {
                        done.push(Done {
                            epoch,
                            ticket,
                            result,
                        });
                    }
                }
                Msg::Closed { key, conn, reason } => {
                    if self.peers.get(&key).is_some_and(|p| p.conn == conn) {
                        if let Some(peer) = self.peers.remove(&key) {
                            for (epoch, ticket) in peer.pending.into_values() {
                                done.push(Done {
                                    epoch,
                                    ticket,
                                    result: Err(format!(
                                        "{}: {reason}",
                                        tr("与服务器的连接已断开")
                                    )),
                                });
                            }
                        }
                    }
                }
            }
        }
        done
    }
}
