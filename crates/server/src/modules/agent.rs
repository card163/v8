//! AI 助手使用的服务器操作：执行命令、读写文本文件。
//! 以 opsd 的身份（root）运行，等同于登录后的 shell；每次调用都会写入审计日志，
//! 并可通过配置项 `allow_exec = false` 整体关闭。

use crate::exec;
use crate::util;
use anyhow::{bail, Context, Result};
use ops_proto::ExecResult;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

/// 返回给客户端的输出上限（保留末尾）
const OUTPUT_LIMIT: usize = 200_000;
const MAX_FILE: u64 = 2 * 1024 * 1024;
const MAX_TIMEOUT_SECS: u32 = 600;

fn tail(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_string(), false);
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_string(), true)
}

pub async fn run(command: &str, cwd: Option<&str>, timeout_secs: u32) -> Result<ExecResult> {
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
    match exec::run_command(cmd, None, timeout).await {
        Ok(out) => {
            let (output, truncated) = tail(&out.combined(), OUTPUT_LIMIT);
            Ok(ExecResult {
                exit_code: out.code,
                output,
                truncated,
                timed_out: false,
            })
        }
        Err(e) if e.to_string().contains("执行超时") => Ok(ExecResult {
            exit_code: None,
            output: format!("命令执行超过 {} 秒，已被终止", timeout.as_secs()),
            truncated: false,
            timed_out: true,
        }),
        Err(e) => Err(e),
    }
}

fn absolute(path: &str) -> Result<&Path> {
    let p = Path::new(path);
    if !p.is_absolute() {
        bail!("需要绝对路径: {path}");
    }
    Ok(p)
}

pub fn read(path: &str) -> Result<String> {
    let p = absolute(path)?;
    let meta = fs::metadata(p).with_context(|| format!("无法读取 {path}"))?;
    if !meta.is_file() {
        bail!("不是普通文件: {path}");
    }
    if meta.len() > MAX_FILE {
        bail!("文件超过 2 MB: {path}");
    }
    let data = fs::read(p).with_context(|| format!("无法读取 {path}"))?;
    String::from_utf8(data).map_err(|_| anyhow::anyhow!("不是 UTF-8 文本文件: {path}"))
}

/// 原子写入；已有文件保留权限，新文件为 0644
pub fn write(path: &str, content: &str) -> Result<String> {
    let p = absolute(path)?;
    if content.len() as u64 > MAX_FILE {
        bail!("内容超过 2 MB");
    }
    // 写入链接指向的文件，保留链接
    let real = match fs::canonicalize(p) {
        Ok(r) => r,
        Err(_) => p.to_path_buf(),
    };
    let mode = fs::metadata(&real)
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    util::write_atomic(&real, content.as_bytes(), mode)?;
    Ok(format!("已写入 {path}（{} 字节）", content.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runs_commands() {
        let r = run("echo hi; echo err >&2; exit 3", None, 10)
            .await
            .unwrap();
        assert_eq!(r.exit_code, Some(3));
        assert!(r.output.contains("hi") && r.output.contains("err"));
        let r = run("sleep 5", None, 1).await.unwrap();
        assert!(r.timed_out && r.exit_code.is_none());
        assert!(run("  ", None, 1).await.is_err());
        assert!(run("true", Some("relative"), 1).await.is_err());
        let r = run("pwd", Some("/tmp"), 5).await.unwrap();
        assert!(r.output.contains("tmp"));
    }

    #[test]
    fn read_write_roundtrip() {
        let dir = std::env::temp_dir().join(format!("opsd-agent-{}", util::random_hex(6).unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        let path = file.to_str().unwrap();
        write(path, "héllo\n").unwrap();
        assert_eq!(read(path).unwrap(), "héllo\n");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        write(path, "x").unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(read("relative").is_err());
        assert!(read(dir.to_str().unwrap()).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tail_keeps_the_end_on_char_boundary() {
        let (t, cut) = tail("aébcd", 3);
        assert!(cut && t.ends_with("cd") && t.len() <= 3);
        assert_eq!(tail("abc", 10), ("abc".to_string(), false));
    }
}
