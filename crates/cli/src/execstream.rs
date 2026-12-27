//! 流式执行命令：边执行边取得输出。
//!
//! 服务端支持 `exec-stream` 时命令在后台运行，这里按偏移量长轮询增量输出；
//! 连接中途断开后可凭偏移量继续读取（读取是幂等的）。旧版服务端没有该功能时，
//! 退回一次性的 `ExecRun`，输出在命令结束时一次给出。

use crate::{Client, ServerError, Session};
use anyhow::{bail, Result};
use ops_proto::{ExecChunk, Request, Response, FEATURE_EXEC_STREAM};
use std::time::Duration;

/// 能发送请求的连接：[`Session`]（顺序）或 [`Client`]（并发、可重连）
#[allow(async_fn_in_trait)]
pub trait Transport {
    async fn send(&mut self, request: Request, limit: Duration) -> Result<Response>;
    fn has_feature(&self, feature: &str) -> bool;
}

impl Transport for Session {
    async fn send(&mut self, request: Request, limit: Duration) -> Result<Response> {
        self.call_timeout(request, limit).await
    }
    fn has_feature(&self, feature: &str) -> bool {
        self.supports(feature)
    }
}

impl Transport for Client {
    async fn send(&mut self, request: Request, limit: Duration) -> Result<Response> {
        self.call_timeout(request, limit).await
    }
    fn has_feature(&self, feature: &str) -> bool {
        self.supports(feature)
    }
}

/// 每次长轮询服务端最多等待的毫秒数
const POLL_WAIT_MS: u32 = 20_000;
/// 轮询请求自身的等待上限（应大于服务端等待时间）
const POLL_LIMIT: Duration = Duration::from_secs(40);
const MAX_RETRIES: u32 = 3;

enum Mode {
    Streaming {
        id: String,
        offset: u64,
        done: bool,
    },
    /// 旧版服务端：一次性结果
    Buffered(Option<ExecChunk>),
}

pub struct ExecStream {
    mode: Mode,
}

impl ExecStream {
    /// 开始执行。`timeout_secs` 为命令本身的超时（服务端上限 600 秒）
    pub async fn start(
        conn: &mut impl Transport,
        command: &str,
        cwd: Option<&str>,
        timeout_secs: u32,
    ) -> Result<ExecStream> {
        if conn.has_feature(FEATURE_EXEC_STREAM) {
            let reply = conn
                .send(
                    Request::ExecStart {
                        command: command.into(),
                        cwd: cwd.map(str::to_string),
                        timeout_secs,
                    },
                    Duration::from_secs(60),
                )
                .await?;
            let Response::Ok(id) = reply else {
                bail!("服务器响应异常");
            };
            return Ok(ExecStream {
                mode: Mode::Streaming {
                    id,
                    offset: 0,
                    done: false,
                },
            });
        }
        let limit = Duration::from_secs(u64::from(timeout_secs) + 30);
        let reply = conn
            .send(
                Request::ExecRun {
                    command: command.into(),
                    cwd: cwd.map(str::to_string),
                    timeout_secs,
                },
                limit,
            )
            .await?;
        let Response::Exec(r) = reply else {
            bail!("服务器响应异常");
        };
        Ok(ExecStream {
            mode: Mode::Buffered(Some(ExecChunk {
                data: r.output,
                next: 0,
                skipped: 0,
                done: true,
                exit_code: r.exit_code,
                timed_out: r.timed_out,
                killed: false,
            })),
        })
    }

    /// 取下一段输出。返回 `done` 的那一段是最后一段（可能带有数据）；此后再调用返回 `None`。
    pub async fn next(&mut self, conn: &mut impl Transport) -> Result<Option<ExecChunk>> {
        self.next_wait(conn, POLL_WAIT_MS).await
    }

    /// 同 [`next`](Self::next)，自定义没有新输出时服务端最多等待的毫秒数（上限 25000）。
    /// 等待期间无法响应其他事件（如 Ctrl-C），需要及时响应时用较短的值。
    pub async fn next_wait(
        &mut self,
        conn: &mut impl Transport,
        wait_ms: u32,
    ) -> Result<Option<ExecChunk>> {
        let (id, offset) = match &mut self.mode {
            Mode::Buffered(chunk) => return Ok(chunk.take()),
            Mode::Streaming { done: true, .. } => return Ok(None),
            Mode::Streaming { id, offset, .. } => (id.clone(), *offset),
        };
        let mut attempt = 0;
        let chunk = loop {
            let request = Request::ExecPoll {
                id: id.clone(),
                offset,
                wait_ms,
            };
            match conn.send(request, POLL_LIMIT).await {
                Ok(Response::ExecChunk(c)) => break c,
                Ok(_) => bail!("服务器响应异常"),
                // 服务端明确拒绝（编号过期等）不重试
                Err(e) if e.downcast_ref::<ServerError>().is_some() => return Err(e),
                Err(e) => {
                    attempt += 1;
                    if attempt > MAX_RETRIES {
                        return Err(e);
                    }
                    tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt))).await;
                }
            }
        };
        if let Mode::Streaming { offset, done, .. } = &mut self.mode {
            *offset = chunk.next;
            *done = chunk.done;
        }
        Ok(Some(chunk))
    }

    /// 请求终止命令；之后继续调用 [`next`](Self::next) 直到结束
    pub async fn kill(&self, conn: &mut impl Transport) -> Result<()> {
        if let Mode::Streaming {
            id, done: false, ..
        } = &self.mode
        {
            conn.send(
                Request::ExecKill { id: id.clone() },
                Duration::from_secs(30),
            )
            .await?;
        }
        Ok(())
    }

    /// 是否是真正的流式（否则输出只会在结束时一次给出）
    pub fn is_streaming(&self) -> bool {
        matches!(self.mode, Mode::Streaming { .. })
    }
}
