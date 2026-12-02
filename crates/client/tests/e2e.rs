//! 在进程内启动服务端，用真实客户端走完整的 TCP + TLS 流程。
#![cfg(unix)]

use ops_client::net::{self, Client, Event};
use ops_proto::{CertSource, Request, Response};
use opsd::config::{Config, Paths};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

const PASSWORD: &str = "correct horse battery";

struct Server {
    dir: PathBuf,
    address: String,
    fingerprint: String,
    config: Config,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn start(tweak: impl FnOnce(&mut Config)) -> Server {
    let dir = std::env::temp_dir().join(format!("opsd-e2e-{}", opsd::util::random_hex(8).unwrap()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = Config {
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
    tweak(&mut config);
    opsd::tls::generate(&config.tls_cert, &config.tls_key, vec!["localhost".into()]).unwrap();
    opsd::auth::UserStore::new(&config.users_file)
        .set_password("admin", PASSWORD, true)
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let fingerprint = opsd::tls::fingerprint(&config.tls_cert).unwrap();
    tokio::spawn(opsd::net::serve_on(listener, config.clone()));
    Server {
        dir,
        address,
        fingerprint,
        config,
    }
}

async fn login(s: &Server, password: &str) -> anyhow::Result<(Client, UnboundedReceiver<Event>)> {
    let (tx, rx) = unbounded_channel();
    let client = net::connect(&s.address, "admin", password, &s.fingerprint, move |e| {
        let _ = tx.send(e);
    })
    .await?;
    Ok((client, rx))
}

async fn next(rx: &mut UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(20), rx.recv())
        .await
        .expect("等待响应超时")
        .expect("事件通道已关闭")
}

async fn call(
    client: &Client,
    rx: &mut UnboundedReceiver<Event>,
    request: Request,
) -> Result<Response, String> {
    let expected = client.call(request);
    match next(rx).await {
        Event::Reply { id, result } => {
            assert_eq!(id, expected);
            result
        }
        Event::Closed(reason) => panic!("连接关闭: {reason}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn login_and_manage() {
    let s = start(|_| {}).await;
    assert_eq!(
        net::probe_fingerprint(&s.address).await.unwrap(),
        s.fingerprint
    );
    let (client, mut rx) = login(&s, PASSWORD).await.unwrap();
    assert_eq!(client.idle_timeout_secs, 30 * 60);

    let made = call(
        &client,
        &mut rx,
        Request::CertSelfSigned {
            name: "demo".into(),
            domains: vec!["example.test".into()],
            days: 10,
        },
    )
    .await;
    assert!(matches!(made, Ok(Response::Ok(_))), "{made:?}");
    let Ok(Response::Certs(certs)) = call(&client, &mut rx, Request::CertList).await else {
        panic!("应返回证书列表");
    };
    assert_eq!(certs.len(), 1);
    assert_eq!(certs[0].source, CertSource::Local);

    // 业务错误以结果返回，连接保持可用
    let err = call(&client, &mut rx, Request::JobDelete { id: "none".into() }).await;
    assert_eq!(err.unwrap_err(), "任务不存在");
    let info = call(&client, &mut rx, Request::SystemInfo).await;
    assert!(matches!(info, Ok(Response::System(_))), "{info:?}");

    let audit = std::fs::read_to_string(s.config.paths.log_dir.join("audit.log")).unwrap();
    assert!(audit.contains("login ok"));
    assert!(audit.contains("cert self-signed \"demo\" -> ok"));
    assert!(!audit.contains(PASSWORD));
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_password_and_rate_limit() {
    let s = start(|_| {}).await;
    for _ in 0..5 {
        let e = login(&s, "wrong password!!").await.err().unwrap();
        assert!(e.to_string().contains("用户名或密码错误"), "{e}");
    }
    // 达到上限后，正确密码同样被拒绝
    let e = login(&s, PASSWORD).await.err().unwrap();
    assert!(e.to_string().contains("次数过多"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn fingerprint_mismatch_is_rejected() {
    let mut s = start(|_| {}).await;
    s.fingerprint = "00".repeat(32);
    let e = login(&s, PASSWORD).await.err().unwrap();
    assert!(format!("{e:#}").contains("指纹不匹配"), "{e:#}");
}

#[tokio::test(flavor = "multi_thread")]
async fn password_change_invalidates_other_sessions() {
    let s = start(|_| {}).await;
    let (first, mut rx1) = login(&s, PASSWORD).await.unwrap();
    let (second, mut rx2) = login(&s, PASSWORD).await.unwrap();
    let changed = call(
        &first,
        &mut rx1,
        Request::ChangePassword {
            old: PASSWORD.into(),
            new: "a brand new password".into(),
        },
    )
    .await;
    assert!(changed.is_ok(), "{changed:?}");
    assert!(call(&first, &mut rx1, Request::JobList { follow: false })
        .await
        .is_ok());

    second.call(Request::JobList { follow: false });
    match next(&mut rx2).await {
        Event::Closed(reason) => assert!(reason.contains("账号已变更"), "{reason}"),
        other => panic!("旧会话应被关闭: {other:?}"),
    }
    assert!(login(&s, PASSWORD).await.is_err());
    assert!(login(&s, "a brand new password").await.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn allow_list_blocks_other_sources() {
    let s = start(|c| c.allow = vec!["10.9.9.9".into()]).await;
    assert!(login(&s, PASSWORD).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn plaintext_and_foreign_clients_get_nothing() {
    let s = start(|_| {}).await;
    // 明文请求只会得到 TLS 告警或直接断开
    let mut tcp = tokio::net::TcpStream::connect(&s.address).await.unwrap();
    tcp.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut reply = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), tcp.read_to_end(&mut reply))
        .await
        .expect("服务端应主动断开");
    assert!(!reply.starts_with(b"HTTP"));
    assert!(reply.len() < 16);
}

/// 客户端经 HTTP 代理连接服务器
#[tokio::test]
async fn connects_through_proxy() {
    use ops_proto::ProxySettings;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let s = start(|_| {}).await;
    let server_port: u16 = s.address.rsplit(':').next().unwrap().parse().unwrap();
    let tunnels = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    let counter = tunnels.clone();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = listener.accept().await {
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(c.read_u8().await.unwrap());
                }
                assert!(String::from_utf8_lossy(&head).starts_with("CONNECT opsd.test:"));
                counter.fetch_add(1, Ordering::SeqCst);
                // 把任意主机名“解析”为本机的服务端
                let mut upstream = tokio::net::TcpStream::connect(("127.0.0.1", server_port))
                    .await
                    .unwrap();
                c.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut c, &mut upstream).await;
            });
        }
    });

    ops_client::proxy::set(ProxySettings {
        enabled: true,
        host: "127.0.0.1".into(),
        port: proxy_port,
        ..Default::default()
    });
    let (tx, _rx) = unbounded_channel();
    let client = net::connect(
        &format!("opsd.test:{server_port}"),
        "admin",
        PASSWORD,
        &s.fingerprint,
        move |e| {
            let _ = tx.send(e);
        },
    )
    .await;
    ops_client::proxy::set(ProxySettings::default());
    let _client = client.expect("经代理登录失败");
    assert_eq!(tunnels.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn assistant_can_run_commands_unless_disabled() {
    let server = start(|_| {}).await;
    let (client, mut rx) = login(&server, PASSWORD).await.unwrap();
    assert!(client.supports(ops_proto::FEATURE_EXEC));
    let run = Request::ExecRun {
        command: "echo hello; exit 4".into(),
        cwd: None,
        timeout_secs: 10,
    };
    match call(&client, &mut rx, run).await.unwrap() {
        Response::Exec(r) => {
            assert_eq!(r.exit_code, Some(4));
            assert!(r.output.contains("hello"));
        }
        other => panic!("unexpected {other:?}"),
    }
    let file = server.dir.join("note.txt");
    let path = file.to_string_lossy().into_owned();
    let write = Request::ExecWriteFile {
        path: path.clone(),
        content: "abc\n".into(),
    };
    call(&client, &mut rx, write).await.unwrap();
    match call(&client, &mut rx, Request::ExecReadFile { path })
        .await
        .unwrap()
    {
        Response::Text(t) => assert_eq!(t, "abc\n"),
        other => panic!("unexpected {other:?}"),
    }

    // 配置关闭后既不声明该功能，也拒绝请求
    let off = start(|c| c.allow_exec = false).await;
    let (client, mut rx) = login(&off, PASSWORD).await.unwrap();
    assert!(!client.supports(ops_proto::FEATURE_EXEC));
    let run = Request::ExecRun {
        command: "true".into(),
        cwd: None,
        timeout_secs: 5,
    };
    assert!(call(&client, &mut rx, run).await.is_err());
}
