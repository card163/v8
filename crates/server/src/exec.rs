//! 外部命令执行。所有命令都以参数数组方式调用，不经过 shell。

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

pub const SAFE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
pub const LONG_TIMEOUT: Duration = Duration::from_secs(600);
const OUTPUT_CAP: usize = 2 * 1024 * 1024;

pub struct Output {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn combined(&self) -> String {
        let mut s = self.stdout.trim_end().to_string();
        let e = self.stderr.trim_end();
        if !e.is_empty() {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(e);
        }
        s
    }
}

pub fn which(program: &str) -> Option<PathBuf> {
    SAFE_PATH
        .split(':')
        .map(PathBuf::from)
        // 宝塔自带的 nginx、mysql 等不在标准目录里
        .chain(crate::baota::bin_dirs())
        .map(|d| d.join(program))
        .find(|p| p.is_file())
}

pub fn command(program: &str) -> Result<Command> {
    let path = if program.starts_with('/') {
        PathBuf::from(program)
    } else {
        which(program).with_context(|| format!("服务器上未安装命令 {program}"))?
    };
    let mut cmd = Command::new(path);
    cmd.env("PATH", SAFE_PATH).env("LC_ALL", "C.UTF-8");
    Ok(cmd)
}

/// 持续读取输出，仅保留末尾 `OUTPUT_CAP` 字节。
async fn drain(mut r: impl AsyncRead + Unpin, buf: Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0u8; 8192];
    while let Ok(n) = r.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        let mut b = buf.lock().unwrap();
        b.extend_from_slice(&chunk[..n]);
        if b.len() > OUTPUT_CAP * 2 {
            let cut = b.len() - OUTPUT_CAP;
            b.drain(..cut);
        }
    }
}

pub async fn run_command(
    mut cmd: Command,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Output> {
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .process_group(0)
    .kill_on_drop(true);
    let name = cmd.as_std().get_program().to_string_lossy().into_owned();
    let mut child = cmd.spawn().with_context(|| format!("无法启动 {name}"))?;
    let pid = child.id();

    if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
        tokio::spawn(async move {
            let _ = pipe.write_all(&data).await;
        });
    }
    let out = Arc::new(Mutex::new(Vec::new()));
    let err = Arc::new(Mutex::new(Vec::new()));
    let t_out = tokio::spawn(drain(child.stdout.take().context("stdout")?, out.clone()));
    let t_err = tokio::spawn(drain(child.stderr.take().context("stderr")?, err.clone()));

    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(s) => s?,
        Err(_) => {
            if let Some(pid) = pid {
                // SAFETY: 向刚创建的独立进程组发送信号
                unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
            }
            let _ = child.wait().await;
            bail!("命令 {name} 执行超时（{} 秒）", timeout.as_secs());
        }
    };
    // 子进程可能遗留后台进程占用管道，只多等一小段时间
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let _ = t_out.await;
        let _ = t_err.await;
    })
    .await;

    let text = |b: &Mutex<Vec<u8>>| {
        let b = b.lock().unwrap();
        let start = b.len().saturating_sub(OUTPUT_CAP);
        String::from_utf8_lossy(&b[start..]).into_owned()
    };
    Ok(Output {
        success: status.success(),
        code: status.code(),
        stdout: text(&out),
        stderr: text(&err),
    })
}

pub async fn run(program: &str, args: &[&str], timeout: Duration) -> Result<Output> {
    let mut cmd = command(program)?;
    cmd.args(args);
    run_command(cmd, None, timeout).await
}

/// 生成 `curl --config -` 的内容。地址、请求头等可能带密钥，
/// 放在命令行参数里会被本机任何用户通过进程列表看到，因此经标准输入传给 curl。
pub fn curl_config<'a>(options: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<u8> {
    let mut out = String::new();
    for (name, value) in options {
        out.push_str(name);
        out.push_str(" = \"");
        for c in value.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                c => out.push(c),
            }
        }
        out.push_str("\"\n");
    }
    out.into_bytes()
}

/// 执行命令，非零退出码视为错误。
pub async fn check(program: &str, args: &[&str], timeout: Duration) -> Result<Output> {
    let out = run(program, args, timeout).await?;
    ensure_success(program, &out)?;
    Ok(out)
}

pub fn ensure_success(program: &str, out: &Output) -> Result<()> {
    if !out.success {
        let code = out
            .code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "信号".into());
        bail!(
            "{program} 执行失败（退出码 {code}）\n{}",
            crate::util::last_lines(&out.combined(), 40)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timeout_kills() {
        let err = run("sh", &["-c", "sleep 5"], Duration::from_millis(100)).await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn stdin_and_background() {
        let cmd = command("cat").unwrap();
        let o = run_command(cmd, Some(b"hi".to_vec()), DEFAULT_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(o.stdout, "hi");
        let o = run("sh", &["-c", "sleep 30 & echo done"], DEFAULT_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(o.stdout.trim(), "done");
    }
}
