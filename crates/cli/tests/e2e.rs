//! 在进程内启动服务端，用 v8ctl 的连接库走完整的 TCP + TLS 流程。
#![cfg(unix)]

use ops_proto::{Request, Response};
use opsd::config::{Config, Paths};
use std::path::PathBuf;
use tokio::net::TcpListener;
use v8ctl::ServerError;

const PASSWORD: &str = "correct horse battery";

struct Server {
    dir: PathBuf,
    address: String,
    fingerprint: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn start() -> Server {
    let dir =
        std::env::temp_dir().join(format!("v8ctl-e2e-{}", opsd::util::random_hex(8).unwrap()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = Config {
        tls_cert: dir.join("tls/server.crt"),
        tls_key: dir.join("tls/server.key"),
        users_file: dir.join("users.json"),
        paths: Paths {
            data_dir: dir.join("data"),
            log_dir: dir.join("log"),
            backup_dir: dir.join("backup"),
            cert_dir: dir.join("certs"),
            letsencrypt_dir: dir.join("le"),
            caddy_data_dir: dir.join("caddy-data"),
            nginx_dir: dir.join("nginx"),
            caddy_dir: dir.join("caddy"),
            cron_file: dir.join("cron.d-opsd"),
            ..Paths::default()
        },
        ..Config::default()
    };
    opsd::tls::generate(&config.tls_cert, &config.tls_key, vec!["localhost".into()]).unwrap();
    opsd::auth::UserStore::new(&config.users_file)
        .set_password("admin", PASSWORD, true)
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let fingerprint = opsd::tls::fingerprint(&config.tls_cert).unwrap();
    tokio::spawn(opsd::net::serve_on(listener, config));
    Server {
        dir,
        address,
        fingerprint,
    }
}

#[tokio::test]
async fn login_call_and_pinning() {
    let s = start().await;

    // 探测到的指纹与服务端一致
    let seen = v8ctl::probe_fingerprint(&s.address).await.unwrap();
    assert_eq!(seen, v8ctl::normalize_fingerprint(&s.fingerprint).unwrap());

    let mut c = v8ctl::connect(&s.address, "admin", PASSWORD, &s.fingerprint)
        .await
        .unwrap();
    assert!(matches!(
        c.call(Request::SystemInfo).await,
        Ok(Response::System(_))
    ));

    // 多次调用共用一条连接
    assert!(c.call(Request::SettingsGet).await.is_ok());

    // 服务端拒绝的请求以 ServerError 返回，连接仍可用
    let err = c
        .call(Request::FileRead {
            path: "/etc/opsd/config.toml".into(),
        })
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<ServerError>().is_some());
    assert!(c.call(Request::SystemInfo).await.is_ok());

    // 指纹不符：拒绝连接
    let bad = "00".repeat(32);
    let err = v8ctl::connect(&s.address, "admin", PASSWORD, &bad)
        .await
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("指纹不匹配"), "{err:#}");

    // 密码错误
    assert!(
        v8ctl::connect(&s.address, "admin", "wrong password!!", &s.fingerprint)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn exec_roundtrip() {
    let s = start().await;
    let mut c = v8ctl::connect(&s.address, "admin", PASSWORD, &s.fingerprint)
        .await
        .unwrap();
    if !c.supports(ops_proto::FEATURE_EXEC) {
        return;
    }
    let reply = c
        .call(Request::ExecRun {
            command: "echo hi; exit 3".into(),
            cwd: None,
            timeout_secs: 10,
        })
        .await
        .unwrap();
    let Response::Exec(r) = reply else {
        panic!("响应类型错误")
    };
    assert_eq!(r.exit_code, Some(3));
    assert_eq!(r.output.trim(), "hi");
}

/// 最小代理：HTTP CONNECT（可要求 Basic 认证）或 SOCKS5（无认证），转发到请求的目标。
/// 返回代理端口与收到的目标。
async fn proxy(socks: bool, basic: Option<&str>) -> (u16, tokio::sync::mpsc::Receiver<String>) {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen, rx) = tokio::sync::mpsc::channel(8);
    let want = basic.map(|b| format!("Proxy-Authorization: Basic {}", STANDARD.encode(b)));
    tokio::spawn(async move {
        while let Ok((mut c, _)) = listener.accept().await {
            let (seen, want) = (seen.clone(), want.clone());
            tokio::spawn(async move {
                let target = if socks {
                    let mut hello = [0u8; 3];
                    c.read_exact(&mut hello).await.unwrap();
                    c.write_all(&[5, 0]).await.unwrap();
                    let mut head = [0u8; 4];
                    c.read_exact(&mut head).await.unwrap();
                    let host = match head[3] {
                        1 => {
                            let mut h = [0u8; 4];
                            c.read_exact(&mut h).await.unwrap();
                            std::net::Ipv4Addr::from(h).to_string()
                        }
                        3 => {
                            let l = c.read_u8().await.unwrap();
                            let mut h = vec![0u8; l as usize];
                            c.read_exact(&mut h).await.unwrap();
                            String::from_utf8(h).unwrap()
                        }
                        t => panic!("地址类型 {t}"),
                    };
                    let port = c.read_u16().await.unwrap();
                    c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
                    format!("{host}:{port}")
                } else {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        head.push(c.read_u8().await.unwrap());
                    }
                    let text = String::from_utf8(head).unwrap();
                    if want.as_ref().is_some_and(|w| !text.contains(w.as_str())) {
                        c.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                            .await
                            .unwrap();
                        return;
                    }
                    c.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .await
                        .unwrap();
                    text.split_whitespace().nth(1).unwrap().to_string()
                };
                let _ = seen.send(target.clone()).await;
                let mut up = tokio::net::TcpStream::connect(&target).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut c, &mut up).await;
            });
        }
    });
    (port, rx)
}

async fn login_via(s: &Server, proxy: &v8ctl::Proxy) -> anyhow::Result<v8ctl::Session> {
    v8ctl::connect_with(&s.address, "admin", PASSWORD, &s.fingerprint, Some(proxy)).await
}

#[tokio::test]
async fn through_proxies() {
    use v8ctl::Proxy;
    let s = start().await;

    // HTTP CONNECT + Basic 认证
    let (port, mut seen) = proxy(false, Some("u:p w")).await;
    let mut p = Proxy::parse(&format!("http://u:p%20w@127.0.0.1:{port}")).unwrap();
    p.direct_loopback = false; // 测试服务器在回环地址上，需要强制走代理
    let mut c = login_via(&s, &p).await.unwrap();
    assert!(c.call(Request::SystemInfo).await.is_ok());
    assert_eq!(seen.recv().await.unwrap(), s.address);

    // 凭据错误
    let mut bad = Proxy::parse(&format!("http://u:nope@127.0.0.1:{port}")).unwrap();
    bad.direct_loopback = false;
    let err = login_via(&s, &bad).await.err().unwrap();
    assert!(format!("{err:#}").contains("用户名或密码不正确"), "{err:#}");

    // SOCKS5；指纹校验仍在端到端生效
    let (port, mut seen) = proxy(true, None).await;
    let mut p = Proxy::parse(&format!("socks5://127.0.0.1:{port}")).unwrap();
    p.direct_loopback = false;
    let mut c = login_via(&s, &p).await.unwrap();
    assert!(c.call(Request::SystemInfo).await.is_ok());
    assert_eq!(seen.recv().await.unwrap(), s.address);
    let err = v8ctl::connect_with(&s.address, "admin", PASSWORD, &"00".repeat(32), Some(&p))
        .await
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("指纹不匹配"), "{err:#}");

    // 默认情况下回环目标直连，不经过代理
    let (port, mut seen) = proxy(false, None).await;
    let p = Proxy::parse(&format!("http://127.0.0.1:{port}")).unwrap();
    assert!(login_via(&s, &p).await.is_ok());
    assert!(seen.try_recv().is_err());
}

async fn run_stream(
    conn: &mut impl v8ctl::Transport,
    command: &str,
) -> (Vec<ops_proto::ExecChunk>, ops_proto::ExecChunk) {
    let mut stream = v8ctl::ExecStream::start(conn, command, None, 20)
        .await
        .unwrap();
    let mut chunks = Vec::new();
    while let Some(c) = stream.next(conn).await.unwrap() {
        let done = c.done;
        chunks.push(c);
        if done {
            break;
        }
    }
    let last = chunks.last().cloned().unwrap();
    (chunks, last)
}

#[tokio::test]
async fn exec_streams_incrementally() {
    let s = start().await;
    let mut c = v8ctl::connect(&s.address, "admin", PASSWORD, &s.fingerprint)
        .await
        .unwrap();
    assert!(c.supports(ops_proto::FEATURE_EXEC_STREAM));
    let (chunks, last) = run_stream(&mut c, "echo one; sleep 1; echo two >&2; exit 5").await;
    // 第一段输出在命令结束之前就已经到达
    assert!(chunks.len() >= 2 && chunks[0].data.contains("one") && !chunks[0].done);
    assert_eq!(
        chunks.iter().map(|c| c.data.as_str()).collect::<String>(),
        "one\ntwo\n"
    );
    assert_eq!(last.exit_code, Some(5));

    // 取消：kill 后命令很快结束
    let mut stream = v8ctl::ExecStream::start(&mut c, "sleep 30", None, 60)
        .await
        .unwrap();
    stream.kill(&mut c).await.unwrap();
    let t = std::time::Instant::now();
    let mut killed = false;
    while let Some(chunk) = stream.next(&mut c).await.unwrap() {
        if chunk.done {
            killed = chunk.killed;
            break;
        }
    }
    assert!(killed && t.elapsed() < std::time::Duration::from_secs(5));
}

/// 可随时切断所有连接的转发代理
async fn severable_proxy() -> (u16, impl Fn()) {
    use tokio::io::AsyncReadExt;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handles =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::<tokio::task::AbortHandle>::new()));
    let h = handles.clone();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = listener.accept().await {
            let task = tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(c.read_u8().await.unwrap());
                }
                let target = String::from_utf8(head)
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .to_string();
                c.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                let mut up = tokio::net::TcpStream::connect(target).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut c, &mut up).await;
            });
            h.lock().unwrap().push(task.abort_handle());
        }
    });
    (port, move || {
        for t in handles.lock().unwrap().drain(..) {
            t.abort();
        }
    })
}

use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn client_is_concurrent_and_reconnects() {
    let s = start().await;
    let (port, sever) = severable_proxy().await;
    let mut proxy = v8ctl::Proxy::parse(&format!("http://127.0.0.1:{port}")).unwrap();
    proxy.direct_loopback = false;
    let client = v8ctl::Client::connect(v8ctl::ConnectOptions {
        address: s.address.clone(),
        username: "admin".into(),
        password: PASSWORD.into(),
        fingerprint: s.fingerprint.clone(),
        proxy: Some(proxy),
    })
    .await
    .unwrap();

    // 同一条连接上并发多个请求，慢请求不阻塞快请求
    let slow = {
        let c = client.clone();
        tokio::spawn(async move {
            c.call(Request::ExecRun {
                command: "sleep 1; echo slow".into(),
                cwd: None,
                timeout_secs: 10,
            })
            .await
        })
    };
    let t = std::time::Instant::now();
    let fast: Vec<_> = (0..5)
        .map(|_| {
            let c = client.clone();
            tokio::spawn(async move { c.call(Request::SystemInfo).await })
        })
        .collect();
    for f in fast {
        assert!(f.await.unwrap().is_ok());
    }
    assert!(t.elapsed() < std::time::Duration::from_millis(900));
    let Ok(Response::Exec(r)) = slow.await.unwrap() else {
        panic!()
    };
    assert!(r.output.contains("slow"));

    // 连接被切断：这次调用失败，下一次自动重连成功
    sever();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let _ = client.call(Request::SystemInfo).await;
    assert!(client.call(Request::SystemInfo).await.is_ok());

    // 流式 exec 在 Client 上同样可用
    let mut conn = client.clone();
    let (_, last) = run_stream(&mut conn, "echo hi").await;
    assert_eq!(last.exit_code, Some(0));
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_shares_one_connection() {
    let s = start().await;
    let dir = std::env::temp_dir().join(format!("v8d-{}", opsd::util::random_hex(4).unwrap()));
    std::env::set_var("V8_RUNTIME_DIR", &dir);
    let opts = v8ctl::ConnectOptions {
        address: s.address.clone(),
        username: "admin".into(),
        password: PASSWORD.into(),
        fingerprint: s.fingerprint.clone(),
        proxy: None,
    };
    assert!(v8ctl::daemon::connect_local(&s.address, "admin")
        .await
        .is_none());
    let server = tokio::spawn(v8ctl::daemon::serve(
        opts,
        std::time::Duration::from_secs(1),
    ));
    let mut local = None;
    for _ in 0..50 {
        local = v8ctl::daemon::connect_local(&s.address, "admin").await;
        if local.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let mut a = local.expect("daemon 未启动");
    let mut b = v8ctl::daemon::connect_local(&s.address, "admin")
        .await
        .unwrap();
    // 无需密码即可使用；功能声明从服务器转发
    assert!(a.supports(ops_proto::FEATURE_EXEC_STREAM));
    assert!(matches!(
        a.call(Request::SystemInfo).await,
        Ok(Response::System(_))
    ));
    assert!(b.call(Request::SystemInfo).await.is_ok());
    // 服务端的拒绝原样转发，类型保持为 ServerError
    let err = a
        .call(Request::FileRead {
            path: "/etc/opsd/config.toml".into(),
        })
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<ServerError>().is_some());
    let (_, last) = run_stream(&mut b, "echo via-daemon").await;
    assert_eq!(last.exit_code, Some(0));

    // 没有连接且空闲超时后自动退出并清理 socket
    drop((a, b));
    tokio::time::timeout(std::time::Duration::from_secs(15), server)
        .await
        .expect("daemon 未按空闲时间退出")
        .unwrap()
        .unwrap();
    assert!(v8ctl::daemon::connect_local(&s.address, "admin")
        .await
        .is_none());
    let _ = std::fs::remove_dir_all(dir);
}
