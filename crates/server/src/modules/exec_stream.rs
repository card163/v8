//! 流式执行命令：后台运行，客户端按偏移量轮询增量输出（长轮询）。
//!
//! 与 `agent::run` 一样以 opsd 的身份（root）运行、受 `allow_exec` 控制并写入审计日志。
//! 命令不依赖连接：客户端断开或重连后仍可凭编号继续读取，超时（上限 600 秒）后由服务端结束。

use crate::exec;
use anyhow::{bail, Context, Result};
use ops_proto::ExecChunk;
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Notify;

/// 保留最近的输出字节数
const BUFFER_CAP: usize = 4 * 1024 * 1024;
const MAX_TIMEOUT_SECS: u32 = 600;
const MAX_WAIT_MS: u32 = 25_000;
const MAX_RUNNING: usize = 16;
/// 结束后保留多久，供客户端取走剩余输出
const KEEP_FINISHED: Duration = Duration::from_secs(600);

#[derive(Default)]
struct State {
    buf: Vec<u8>,
    /// `buf[0]` 在整个输出流中的位置
    base: u64,
    done: Option<Done>,
    finished_at: Option<Instant>,
}

#[derive(Clone, Copy)]
struct Done {
    exit_code: Option<i32>,
    timed_out: bool,
    killed: bool,
}

struct Run {
    state: Mutex<State>,
    changed: Notify,
    kill: Notify,
}

static RUNS: LazyLock<Mutex<HashMap<String, Arc<Run>>>> = LazyLock::new(Default::default);

async fn pump(mut r: impl AsyncRead + Unpin, run: Arc<Run>) {
    let mut chunk = [0u8; 8192];
    while let Ok(n) = r.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        {
            let mut s = run.state.lock().unwrap();
            s.buf.extend_from_slice(&chunk[..n]);
            if s.buf.len() > BUFFER_CAP * 2 {
                let cut = s.buf.len() - BUFFER_CAP;
                s.buf.drain(..cut);
                s.base += cut as u64;
            }
        }
        run.changed.notify_waiters();
    }
}

pub fn start(command: &str, cwd: Option<&str>, timeout_secs: u32) -> Result<String> {
    if command.trim().is_empty() {
        bail!("命令为空");
    }
    let timeout = Duration::from_secs(u64::from(timeout_secs.clamp(1, MAX_TIMEOUT_SECS)));
    let mut cmd = exec::command("sh")?;
    cmd.arg("-c").arg(command);
    if let Some(dir) = cwd.filter(|d| !d.is_empty()) {
        if !Path::new(dir).is_absolute() || !Path::new(dir).is_dir() {
            bail!("工作目录不存在: {dir}");
        }
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);

    let mut runs = RUNS.lock().unwrap();
    runs.retain(|_, r| {
        r.state
            .lock()
            .unwrap()
            .finished_at
            .is_none_or(|t| t.elapsed() < KEEP_FINISHED)
    });
    let running = runs
        .values()
        .filter(|r| r.state.lock().unwrap().done.is_none())
        .count();
    if running >= MAX_RUNNING {
        bail!("同时执行的命令过多（上限 {MAX_RUNNING}）");
    }
    let mut child = cmd.spawn().context("无法启动 sh")?;
    let pid = child.id();
    let id = crate::util::random_hex(12)?;
    let run = Arc::new(Run {
        state: Default::default(),
        changed: Notify::new(),
        kill: Notify::new(),
    });
    runs.insert(id.clone(), run.clone());
    drop(runs);

    let out = tokio::spawn(pump(child.stdout.take().context("stdout")?, run.clone()));
    let err = tokio::spawn(pump(child.stderr.take().context("stderr")?, run.clone()));
    tokio::spawn(async move {
        let mut killed = false;
        let mut timed_out = false;
        let status = tokio::select! {
            s = child.wait() => s.ok(),
            _ = tokio::time::sleep(timeout) => { timed_out = true; None }
            _ = run.kill.notified() => { killed = true; None }
        };
        let status = match status {
            Some(s) => Some(s),
            None => {
                if let Some(pid) = pid {
                    // SAFETY: 向刚创建的独立进程组发送信号
                    unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
                }
                let _ = child.wait().await;
                None
            }
        };
        // 子进程可能遗留后台进程占用管道，只多等一小段时间
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            let _ = out.await;
            let _ = err.await;
        })
        .await;
        {
            let mut s = run.state.lock().unwrap();
            s.done = Some(Done {
                exit_code: status.and_then(|s| s.code()),
                timed_out,
                killed,
            });
            s.finished_at = Some(Instant::now());
        }
        run.changed.notify_waiters();
    });
    Ok(id)
}

fn find(id: &str) -> Result<Arc<Run>> {
    RUNS.lock()
        .unwrap()
        .get(id)
        .cloned()
        .context("没有这个命令（编号错误或已过期）")
}

pub fn kill(id: &str) -> Result<String> {
    let run = find(id)?;
    if run.state.lock().unwrap().done.is_some() {
        return Ok("命令已结束".into());
    }
    run.kill.notify_one();
    Ok("已发送终止信号".into())
}

/// 取 `offset` 之后的输出；没有新输出且未结束时最多等 `wait_ms`
pub async fn poll(id: &str, offset: u64, wait_ms: u32) -> Result<ExecChunk> {
    let run = find(id)?;
    let deadline = Instant::now() + Duration::from_millis(u64::from(wait_ms.min(MAX_WAIT_MS)));
    loop {
        // 先登记再检查，避免错过检查与等待之间到达的通知
        let notified = run.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(chunk) = snapshot(&run, offset, Instant::now() >= deadline) {
            return Ok(chunk);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let _ = tokio::time::timeout(left, notified).await;
    }
}

/// 有可返回的内容、已结束或 `last`（等待到期）时返回
fn snapshot(run: &Run, offset: u64, last: bool) -> Option<ExecChunk> {
    let s = run.state.lock().unwrap();
    let start = offset.max(s.base);
    let skipped = start - offset;
    let from = (start - s.base).min(s.buf.len() as u64) as usize;
    let bytes = &s.buf[from..];
    let done = s.done;
    let take = match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        // 末尾是被截断的多字节字符：留到下一次，除非命令已结束
        Err(e) if e.error_len().is_none() && done.is_none() => e.valid_up_to(),
        Err(_) => bytes.len(),
    };
    if take == 0 && done.is_none() && !last && skipped == 0 {
        return None;
    }
    // 命令已结束时只有取完全部输出才算 done
    let finished = done.filter(|_| take == bytes.len());
    Some(ExecChunk {
        data: String::from_utf8_lossy(&bytes[..take]).into_owned(),
        next: start + take as u64,
        skipped,
        done: finished.is_some(),
        exit_code: finished.and_then(|d| d.exit_code),
        timed_out: finished.is_some_and(|d| d.timed_out),
        killed: finished.is_some_and(|d| d.killed),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn collect(id: &str) -> (String, ExecChunk) {
        let mut out = String::new();
        let mut offset = 0;
        loop {
            let c = poll(id, offset, 5000).await.unwrap();
            out.push_str(&c.data);
            offset = c.next;
            if c.done {
                return (out, c);
            }
        }
    }

    #[tokio::test]
    async fn streams_incrementally() {
        let id = start("echo one; sleep 1; echo two >&2; exit 4", None, 10).unwrap();
        // 第一次读取应在命令结束前就拿到 one
        let first = poll(&id, 0, 5000).await.unwrap();
        assert!(first.data.contains("one") && !first.done, "{first:?}");
        let (rest, last) = collect(&id).await;
        assert!(rest.contains("one") && rest.contains("two"));
        assert_eq!(last.exit_code, Some(4));
        // 结束后可重复读取
        assert!(poll(&id, 0, 0).await.unwrap().done);
        assert!(poll("nope", 0, 0).await.is_err());
    }

    #[tokio::test]
    async fn timeout_and_kill() {
        let id = start("sleep 30 & sleep 31", None, 1).unwrap();
        let (_, c) = collect(&id).await;
        assert!(c.timed_out && c.exit_code.is_none());

        let id = start("sleep 30", None, 60).unwrap();
        kill(&id).unwrap();
        let (_, c) = collect(&id).await;
        assert!(c.killed && !c.timed_out);
    }

    #[tokio::test]
    async fn validation_and_wait() {
        assert!(start(" ", None, 1).is_err());
        assert!(start("true", Some("relative"), 1).is_err());
        let id = start("sleep 1", None, 10).unwrap();
        let t = Instant::now();
        // 没有输出时等待到期后返回空块
        let c = poll(&id, 0, 300).await.unwrap();
        assert!(c.data.is_empty() && !c.done && t.elapsed() >= Duration::from_millis(250));
        let _ = kill(&id);
    }

    #[tokio::test]
    async fn splits_only_on_char_boundaries() {
        let id = start("printf '\\xe4\\xbd'; sleep 1; printf '\\xa0x'", None, 10).unwrap();
        let (out, _) = collect(&id).await;
        assert_eq!(out, "你x");
    }
}
