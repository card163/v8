//! 执行单次任务：以指定用户启动进程、收集输出、处理超时与终止。

use crate::exec::{self, SAFE_PATH};
use crate::util;
use anyhow::{bail, Context, Result};
use ops_proto::{Job, JobKind, Run, RunStatus};
use std::ffi::{CStr, CString};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{lchown, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::sync::oneshot;

/// 单次执行最多保存的输出
const LOG_CAP: u64 = 10 * 1024 * 1024;
const TERM_GRACE: Duration = Duration::from_secs(5);

pub struct Account {
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    name: CString,
}

pub fn lookup_user(name: &str) -> Result<Account> {
    util::check_name("用户名", name, "_.-", 32)?;
    let c = CString::new(name)?;
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: 所有指针在调用期间有效；仅在 result 非空时读取 pwd
    unsafe {
        let rc = libc::getpwnam_r(
            c.as_ptr(),
            pwd.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() {
            bail!("系统用户 {name} 不存在");
        }
        let pwd = pwd.assume_init();
        Ok(Account {
            uid: pwd.pw_uid,
            gid: pwd.pw_gid,
            home: CStr::from_ptr(pwd.pw_dir).to_string_lossy().into_owned(),
            name: c,
        })
    }
}

/// 让子进程以目标用户身份运行（含附加组）。当前已是该用户时不做任何事。
fn switch_user(cmd: &mut tokio::process::Command, account: &Account) -> Result<()> {
    // SAFETY: geteuid 无副作用
    if account.uid == unsafe { libc::geteuid() } {
        return Ok(());
    }
    // 附加组必须在 fork 之前查询，fork 之后只能调用异步信号安全的函数
    let mut groups = vec![0 as libc::gid_t; 256];
    let mut count = groups.len() as libc::c_int;
    // SAFETY: groups 至少有 count 个元素
    let found = unsafe {
        libc::getgrouplist(
            account.name.as_ptr(),
            account.gid as _,
            groups.as_mut_ptr().cast(),
            &mut count,
        )
    };
    if found < 0 {
        bail!("用户所属组过多");
    }
    groups.truncate(count.max(0) as usize);
    let (uid, gid) = (account.uid, account.gid);
    // SAFETY: 闭包内只调用 setgroups / setgid / setuid
    unsafe {
        cmd.pre_exec(move || {
            if libc::setgroups(groups.len() as _, groups.as_ptr()) != 0
                || libc::setgid(gid) != 0
                || libc::setuid(uid) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// (程序, 参数, 标准输入, 需要清理的脚本文件)
struct Invocation {
    program: &'static str,
    args: Vec<String>,
    stdin: Option<Vec<u8>>,
    script: Option<PathBuf>,
}

/// 备份任务需要的服务端路径
#[derive(Debug, Clone)]
pub struct BackupEnv {
    pub dir: PathBuf,
    pub defaults_file: Option<PathBuf>,
}

/// 备份由 opsd 自身的子命令完成，与脚本任务一样受超时、终止和日志管理
fn backup_invocation(job: &Job, env: &BackupEnv) -> Invocation {
    let mut args = vec![
        "backup-db".to_string(),
        "--dir".into(),
        env.dir.display().to_string(),
        "--job".into(),
        job.id.clone(),
        "--keep".into(),
        job.backup.keep.to_string(),
    ];
    if !job.backup.database.is_empty() {
        args.push(format!("--database={}", job.backup.database));
    }
    if let Some(file) = &env.defaults_file {
        args.push(format!("--defaults-file={}", file.display()));
    }
    Invocation {
        // 即使磁盘上的程序已被升级替换，仍指向正在运行的版本
        program: "/proc/self/exe",
        args,
        stdin: None,
        script: None,
    }
}

fn invocation(
    job: &Job,
    run: &Run,
    account: &Account,
    work_dir: &Path,
    backup: &BackupEnv,
) -> Result<Invocation> {
    let (program, extension) = match job.kind {
        JobKind::Shell => ("bash", "sh"),
        JobKind::Python => ("python3", "py"),
        JobKind::Http => return Ok(http_invocation(job, &run.params)),
        JobKind::Backup => return Ok(backup_invocation(job, backup)),
    };
    let script = work_dir.join(format!("{}.{extension}", run.id));
    util::write_atomic(&script, format!("{}\n", job.script).as_bytes(), 0o500)?;
    lchown(&script, Some(account.uid), Some(account.gid)).context("设置脚本属主失败")?;
    let mut args = vec![script.to_string_lossy().into_owned()];
    if !run.params.is_empty() {
        args.push(run.params.clone());
    }
    Ok(Invocation {
        program,
        args,
        stdin: None,
        script: Some(script),
    })
}

fn http_invocation(job: &Job, param: &str) -> Invocation {
    let call = &job.http;
    // -q 忽略用户的 curlrc
    let mut args: Vec<String> = [
        "-q",
        "--silent",
        "--show-error",
        "--proto",
        "=http,https",
        "--connect-timeout",
        "15",
        "--write-out",
        "\nHTTP %{http_code}\n",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if call.method == "HEAD" {
        args.push("--head".into());
    } else {
        args.extend(["--request".into(), call.method.clone()]);
    }
    // 请求头、请求体和地址经标准输入传递，不出现在进程参数中
    args.extend(["--config".into(), "-".into()]);
    let body = call.body.replace("${param}", param);
    let url = call.url.replace("${param}", &percent_encode(param));
    let mut options: Vec<(&str, &str)> = call
        .headers
        .iter()
        .map(|h| ("header", h.as_str()))
        .collect();
    if !body.is_empty() {
        // data-binary 会把开头的 @ 当作文件名；data-raw 不会，但旧版 curl 没有它，仅在需要时使用
        let name = if body.starts_with('@') {
            "data-raw"
        } else {
            "data-binary"
        };
        options.push((name, &body));
    }
    options.push(("url", &url));
    Invocation {
        program: "curl",
        args,
        stdin: Some(exec::curl_config(options)),
        script: None,
    }
}

fn open_log(path: &Path) -> Result<fs::File> {
    if let Some(dir) = path.parent() {
        util::ensure_dir(dir, 0o700)?;
    }
    Ok(fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?)
}

pub fn append_log(path: &Path, text: &str) {
    if let Ok(mut f) = open_log(path) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// 将输出写入日志（超过上限后丢弃），`tail` 保留末尾若干字节
async fn copy(mut from: pipe::Receiver, mut to: fs::File, tail: &std::sync::Mutex<Vec<u8>>) {
    let mut chunk = [0u8; 8192];
    let mut written = 0u64;
    while let Ok(n) = from.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        {
            let mut t = tail.lock().unwrap();
            t.extend_from_slice(&chunk[..n]);
            let excess = t.len().saturating_sub(64);
            t.drain(..excess);
        }
        if written < LOG_CAP {
            let _ = to.write_all(&chunk[..n]);
            written += n as u64;
            if written >= LOG_CAP {
                let _ = to.write_all("\n[输出超过 10 MB，后续内容未保存]\n".as_bytes());
            }
        }
    }
}

fn signal_group(pid: u32, signal: libc::c_int) {
    // SAFETY: 向本任务创建的进程组发送信号
    unsafe { libc::kill(-(pid as i32), signal) };
}

pub struct Outcome {
    pub status: RunStatus,
    pub exit_code: Option<i32>,
    pub message: String,
}

impl Outcome {
    /// 没能启动任务
    pub fn failed(log: &Path, message: String) -> Outcome {
        append_log(log, &format!("无法执行: {message}\n"));
        Outcome {
            status: RunStatus::Failed,
            exit_code: None,
            message,
        }
    }
}

/// HTTP 任务以最后一行的状态码判断结果
fn http_status(tail: &[u8]) -> Option<u16> {
    String::from_utf8_lossy(tail)
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("HTTP "))
        .and_then(|v| v.trim().parse().ok())
}

/// `cancel` 收到的字符串是终止原因
pub async fn execute(
    job: &Job,
    run: &Run,
    log: &Path,
    work_dir: &Path,
    backup: &BackupEnv,
    cancel: oneshot::Receiver<&'static str>,
) -> Outcome {
    match try_execute(job, run, log, work_dir, backup, cancel).await {
        Ok(outcome) => outcome,
        Err(e) => Outcome::failed(log, format!("{e:#}")),
    }
}

async fn try_execute(
    job: &Job,
    run: &Run,
    log: &Path,
    work_dir: &Path,
    backup: &BackupEnv,
    mut cancel: oneshot::Receiver<&'static str>,
) -> Result<Outcome> {
    let account = lookup_user(&job.user)?;
    let file = open_log(log)?;
    let spec = invocation(job, run, &account, work_dir, backup)?;
    let result = async {
        let mut cmd = exec::command(spec.program)?;
        let home = Path::new(&account.home);
        cmd.args(&spec.args)
            // 不继承服务进程的环境变量
            .env_clear()
            .env("PATH", SAFE_PATH)
            .env("LANG", "C.UTF-8")
            .env("HOME", &account.home)
            .env("USER", &job.user)
            .env("LOGNAME", &job.user)
            .env("SHELL", "/bin/sh")
            .env("OPS_JOB_ID", &job.id)
            .env("OPS_RUN_ID", run.id.to_string())
            .env("OPS_ATTEMPT", run.attempt.to_string())
            .env("OPS_PARAM", &run.params)
            .current_dir(if home.is_dir() { home } else { Path::new("/") })
            .process_group(0)
            .kill_on_drop(true);
        switch_user(&mut cmd, &account)?;
        // 标准输出与标准错误写入同一管道，保持先后顺序
        let (reader, writer) = std::io::pipe()?;
        cmd.stdin(if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(writer.try_clone()?)
        .stderr(writer);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("无法启动 {}", spec.program))?;
        // 释放父进程持有的写端，子进程退出后读端才能读到结束
        drop(cmd);
        let pid = child.id().context("进程已退出")?;
        if let (Some(data), Some(mut input)) = (spec.stdin.clone(), child.stdin.take()) {
            tokio::spawn(async move {
                let _ = input.write_all(&data).await;
            });
        }
        let receiver = pipe::Receiver::from_owned_fd(reader.into())?;
        let tail = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let shared = tail.clone();
        let mut output = tokio::spawn(async move { copy(receiver, file, &shared).await });

        let limit = Duration::from_secs(job.timeout_secs);
        let stopped = tokio::select! {
            status = child.wait() => Ok(status?),
            _ = tokio::time::sleep(limit), if job.timeout_secs > 0 => {
                Err((RunStatus::Timeout, format!("执行超过 {} 秒", job.timeout_secs)))
            }
            reason = &mut cancel => {
                Err((RunStatus::Killed, reason.unwrap_or("已终止").to_string()))
            }
        };
        if stopped.is_err() {
            signal_group(pid, libc::SIGTERM);
            let _ = tokio::time::timeout(TERM_GRACE, child.wait()).await;
            // 清理忽略 SIGTERM 的进程及其子进程
            signal_group(pid, libc::SIGKILL);
            let _ = child.wait().await;
        }
        // 后台进程可能仍占用管道，只多等一小段时间
        if tokio::time::timeout(Duration::from_secs(2), &mut output)
            .await
            .is_err()
        {
            output.abort();
        }
        let outcome = match stopped {
            Err((status, message)) => Outcome {
                status,
                exit_code: None,
                message,
            },
            Ok(status) => {
                let code = status.code();
                let (ok, message) = match (job.kind, code) {
                    (JobKind::Http, Some(0)) => match http_status(&tail.lock().unwrap()) {
                        Some(s @ 200..=299) => (true, format!("HTTP {s}")),
                        Some(s) => (false, format!("HTTP {s}")),
                        None => (false, "没有收到 HTTP 状态码".into()),
                    },
                    (_, Some(0)) => (true, String::new()),
                    (_, Some(c)) => (false, format!("退出码 {c}")),
                    (_, None) => (false, "进程被信号终止".into()),
                };
                Outcome {
                    status: if ok {
                        RunStatus::Success
                    } else {
                        RunStatus::Failed
                    },
                    exit_code: code,
                    message,
                }
            }
        };
        Ok::<_, anyhow::Error>(outcome)
    }
    .await;
    if let Some(script) = &spec.script {
        let _ = fs::remove_file(script);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_job(url: &str) -> Job {
        let mut job = Job {
            kind: JobKind::Http,
            ..Job::default()
        };
        job.http.method = "POST".into();
        job.http.url = url.into();
        job
    }

    #[test]
    fn backup_arguments() {
        let mut job = Job {
            id: "ab12".into(),
            kind: JobKind::Backup,
            ..Job::default()
        };
        let env = BackupEnv {
            dir: "/var/backups/opsd".into(),
            defaults_file: None,
        };
        let all = backup_invocation(&job, &env).args.join(" ");
        assert_eq!(all, "backup-db --dir /var/backups/opsd --job ab12 --keep 3");
        job.backup.database = "shop".into();
        let one = backup_invocation(&job, &env).args;
        assert_eq!(one.last().unwrap(), "--database=shop");
    }

    #[test]
    fn http_arguments() {
        let mut job = http_job("http://x.test/run?token=URLKEY&v=${param}");
        job.http.headers = vec!["Authorization: Bearer HEADERKEY".into()];
        job.http.body = "@/etc/passwd BODYKEY ${param}".into();
        let inv = http_invocation(&job, "a b&c");
        // 地址、请求头、请求体都不出现在进程参数中
        let args = inv.args.join(" ");
        for secret in ["URLKEY", "HEADERKEY", "BODYKEY", "x.test"] {
            assert!(!args.contains(secret), "{secret} 出现在参数中");
        }
        let config = String::from_utf8(inv.stdin.unwrap()).unwrap();
        assert!(config.contains("url = \"http://x.test/run?token=URLKEY&v=a%20b%26c\"\n"));
        // 以 @ 开头的请求体不会被当作文件名
        assert!(config.contains("data-raw = \"@/etc/passwd BODYKEY a b&c\"\n"));
        assert_eq!(http_status(b"body\nHTTP 204\n"), Some(204));
        assert_eq!(http_status(b"nothing"), None);
    }

    /// 用真实的 curl 发送请求，确认经配置传递后内容逐字节一致
    #[test]
    fn curl_receives_exact_request() {
        use std::io::{Read, Write};
        let bodies = [
            "line1\nline2\r\n\t\"quoted\" \\back\\n # 中文 ${x} = end\\".to_string(),
            "@/etc/hosts".to_string(),
            format!("{}\n", "长".repeat(60_000)),
        ];
        for body in bodies {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let expected = body.len();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut data = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let n = stream.read(&mut chunk).unwrap();
                    data.extend_from_slice(&chunk[..n]);
                    let head = data.windows(4).position(|w| w == b"\r\n\r\n");
                    if n == 0 || head.is_some_and(|h| data.len() >= h + 4 + expected) {
                        break;
                    }
                }
                stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .unwrap();
                String::from_utf8(data).unwrap()
            });
            let mut job = http_job(&format!("http://127.0.0.1:{port}/p?k=v&n=1"));
            job.http.headers = vec![
                r#"X-Token: a"b\c #d"#.into(),
                // 避免 curl 为大请求体先等待 100 Continue
                "Expect:".into(),
            ];
            job.http.body = body.clone();
            let inv = http_invocation(&job, "");
            let mut child = std::process::Command::new("curl")
                .args(&inv.args)
                .args(["--max-time", "10", "--noproxy", "*"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&inv.stdin.unwrap())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert_eq!(
                http_status(&out.stdout),
                Some(204),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let request = server.join().unwrap();
            let (head, received) = request.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("POST /p?k=v&n=1 HTTP/1.1\r\n"), "{head}");
            assert!(head.contains("\r\nX-Token: a\"b\\c #d\r\n"), "{head}");
            assert!(received == body, "请求体不一致: {} 字节", received.len());
        }
    }
}
