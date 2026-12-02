//! 站点管理联调：在一次性容器里修改真实的 Nginx 配置并用请求验证效果。
//! 由 `scripts/sites-test.sh` 调用，切勿对生产服务器运行。

use anyhow::{bail, Context, Result};
use ops_client::net::{self, Client, Event};
use ops_proto::*;
use std::process::Command;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

struct Run {
    client: Client,
    rx: UnboundedReceiver<Event>,
    container: String,
    failures: u32,
}

impl Run {
    async fn call(&mut self, request: Request) -> Result<Result<Response, String>> {
        self.client.call(request);
        match self.rx.recv().await.context("连接关闭")? {
            Event::Reply { result, .. } => Ok(result),
            Event::Closed(reason) => bail!("连接关闭: {reason}"),
        }
    }

    fn check(&mut self, name: &str, passed: bool, detail: &str) {
        let short: String = detail.replace('\n', " | ").chars().take(260).collect();
        println!("[{}] {name}: {short}", if passed { "PASS" } else { "FAIL" });
        self.failures += u32::from(!passed);
    }

    /// 在容器内执行脚本，返回标准输出
    fn sh(&self, script: &str) -> Result<String> {
        let out = Command::new("docker")
            .args(["exec", &self.container, "sh", "-c", script])
            .output()?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// 状态码与跳转地址
    fn http(&self, host: &str, path: &str, extra: &str) -> Result<String> {
        self.sh(&format!(
            "curl -sk -o /dev/null -w '%{{http_code}} %{{redirect_url}}' {extra} -H 'Host: {host}' 'http://127.0.0.1{path}'"
        ))
    }

    fn body(&self, host: &str, path: &str) -> Result<String> {
        self.sh(&format!(
            "curl -sk -H 'Host: {host}' 'http://127.0.0.1{path}'"
        ))
    }

    async fn sites(&mut self) -> Result<Vec<SiteSummary>> {
        let request = Request::SiteList {
            server: WebServer::Nginx,
        };
        match self.call(request).await? {
            Ok(Response::Sites(s)) => Ok(s),
            other => bail!("无法列出站点: {other:?}"),
        }
    }

    async fn find(&mut self, domain: &str) -> Result<SiteSummary> {
        self.sites()
            .await?
            .into_iter()
            .find(|s| s.domains.iter().any(|d| d == domain))
            .with_context(|| format!("列表中没有 {domain}"))
    }

    async fn detail(&mut self, path: &str) -> Result<SiteDetail> {
        let request = Request::SiteGet {
            server: WebServer::Nginx,
            path: path.into(),
        };
        match self.call(request).await? {
            Ok(Response::Site(d)) => Ok(*d),
            other => bail!("无法读取站点: {other:?}"),
        }
    }

    /// 提交一项修改并让 nginx 重新加载（容器内没有 systemd）
    async fn change(&mut self, path: &str, change: SiteChange, expect_ok: bool) -> Result<String> {
        let revision = self.detail(path).await?.revision;
        let label = change.label();
        let request = Request::SiteUpdate {
            path: path.into(),
            revision,
            change,
        };
        let result = self.call(request).await?;
        let text = match &result {
            Ok(r) => format!("{r:?}"),
            Err(e) => e.clone(),
        };
        let name = if expect_ok {
            format!("保存{label}")
        } else {
            format!("拒绝{label}")
        };
        self.check(&name, result.is_ok() == expect_ok, &text);
        self.reload()?;
        Ok(text)
    }

    fn reload(&self) -> Result<()> {
        self.sh("nginx -s reload; sleep 1")?;
        Ok(())
    }

    fn expect(&mut self, name: &str, actual: String, wanted: &str) {
        self.check(name, actual.starts_with(wanted), &actual);
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let var = |k: &str| std::env::var(k).with_context(|| format!("缺少环境变量 {k}"));
    let (tx, rx) = unbounded_channel();
    let client = net::connect(
        &var("OPS_ADDR")?,
        &var("OPS_USER")?,
        &var("OPS_PASSWORD")?,
        &var("OPS_FINGERPRINT")?,
        move |e| {
            let _ = tx.send(e);
        },
    )
    .await?;
    let supported = client.supports(FEATURE_SITES);
    let mut r = Run {
        client,
        rx,
        container: var("OPS_CONTAINER")?,
        failures: 0,
    };
    r.check("服务端声明支持", supported, "");

    r.sh("mkdir -p /srv/a /srv/b/sub; echo A-HOME > /srv/a/index.html; echo B-HOME > /srv/b/index.html; echo PIC > /srv/b/x.jpg; echo '<?php echo \"PHP-\".(6*7);' > /srv/b/p.php; chmod -R a+rX /srv")?;
    let create = Request::WebCreateSite {
        server: WebServer::Nginx,
        site: SiteSpec {
            name: "demo".into(),
            domains: "a.test".into(),
            kind: SiteKind::Static {
                root: "/srv/a".into(),
            },
            tls_cert: None,
            tls_key: None,
        },
    };
    let created = r.call(create).await?;
    r.check("创建站点", created.is_ok(), &format!("{created:?}"));
    r.reload()?;
    let site = r.find("a.test").await?;
    let path = site.path.clone();
    r.check(
        "列表信息",
        site.root.as_deref() == Some("/srv/a") && site.ssl.is_none() && site.readonly.is_none(),
        &format!("{site:?}"),
    );
    r.expect("首页", r.body("a.test", "/")?, "A-HOME");

    r.change(
        &path,
        SiteChange::Domains(vec!["a.test".into(), "b.test".into()]),
        true,
    )
    .await?;
    r.change(
        &path,
        SiteChange::Directory {
            root: "/srv/b".into(),
            index: "index.html".into(),
        },
        true,
    )
    .await?;
    r.expect("新域名与目录生效", r.body("b.test", "/")?, "B-HOME");

    r.change(
        &path,
        SiteChange::Rewrite("$uri $uri/ /index.html".into()),
        true,
    )
    .await?;
    r.expect("伪静态生效", r.body("a.test", "/no/such/page")?, "B-HOME");

    let redirects = vec![Redirect {
        path: "/old".into(),
        target: "https://example.test/new".into(),
        code: 302,
    }];
    r.change(&path, SiteChange::Redirects(redirects), true)
        .await?;
    r.expect(
        "重定向生效",
        r.http("a.test", "/old", "")?,
        "302 https://example.test/new",
    );

    let deny = AccessRule {
        mode: AccessMode::Deny,
        addresses: vec!["127.0.0.1".into()],
    };
    r.change(&path, SiteChange::Access(deny), true).await?;
    r.expect("拒绝访问生效", r.http("a.test", "/", "")?, "403");
    r.change(&path, SiteChange::Access(AccessRule::default()), true)
        .await?;
    r.expect("解除限制", r.http("a.test", "/", "")?, "200");

    r.change(
        &path,
        SiteChange::RateLimit(Some(RateLimit {
            rate_kb: 100,
            after_kb: 10,
        })),
        true,
    )
    .await?;
    r.expect("限速后可访问", r.http("a.test", "/", "")?, "200");

    let hotlink = Hotlink {
        extensions: vec!["jpg".into()],
        allowed: vec!["cdn.test".into()],
        allow_empty: true,
    };
    r.change(&path, SiteChange::Hotlink(Some(hotlink)), true)
        .await?;
    r.expect("直接访问允许", r.http("a.test", "/x.jpg", "")?, "200");
    r.expect(
        "盗链被拒绝",
        r.http("a.test", "/x.jpg", "-e http://evil.test/")?,
        "403",
    );
    r.expect(
        "本站引用允许",
        r.http("a.test", "/x.jpg", "-e http://b.test/page")?,
        "200",
    );
    r.expect(
        "名单内引用允许",
        r.http("a.test", "/x.jpg", "-e http://cdn.test/")?,
        "200",
    );

    let sockets = r.detail(&path).await?.php_sockets;
    if let Some(socket) = sockets.first().cloned() {
        r.change(&path, SiteChange::Php(Some(socket.clone())), true)
            .await?;
        r.expect(
            &format!("PHP 执行 ({socket})"),
            r.body("a.test", "/p.php")?,
            "PHP-42",
        );
        r.change(&path, SiteChange::Php(None), true).await?;
        let raw = r.body("a.test", "/p.php")?;
        r.check("关闭 PHP", !raw.contains("PHP-42"), &raw);
        r.change(&path, SiteChange::Php(Some(socket)), true).await?;
    } else {
        println!("    没有 PHP-FPM 套接字，跳过 PHP");
    }

    r.call(Request::CertSelfSigned {
        name: "demo".into(),
        domains: vec!["a.test".into(), "b.test".into()],
        days: 30,
    })
    .await?
    .map_err(anyhow::Error::msg)?;
    let Ok(Response::Certs(certs)) = r.call(Request::CertList).await? else {
        bail!("无法列出证书");
    };
    let cert = certs
        .iter()
        .find(|c| c.name == "demo")
        .context("没有证书")?;
    let ssl = |force_https| {
        SiteChange::Ssl(Some(SslSetting {
            cert_path: cert.cert_path.clone(),
            key_path: cert.key_path.clone(),
            force_https,
        }))
    };
    let https =
        "curl -sk -o /dev/null -w '%{http_code}' --resolve a.test:443:127.0.0.1 https://a.test/";
    r.change(&path, ssl(true), true).await?;
    r.expect(
        "强制跳转 HTTPS",
        r.http("a.test", "/", "")?,
        "301 https://a.test/",
    );
    r.expect("HTTPS 可访问", r.sh(https)?, "200");
    let listed = r.find("a.test").await?;
    r.check(
        "列表显示证书天数",
        listed
            .ssl
            .as_ref()
            .and_then(|c| c.days_left)
            .is_some_and(|d| d >= 28),
        &format!("{:?}", listed.ssl),
    );
    r.change(&path, ssl(false), true).await?;
    r.expect("取消强制后 HTTP 可访问", r.http("a.test", "/", "")?, "200");
    r.change(&path, SiteChange::Ssl(None), true).await?;
    r.expect("关闭 HTTPS", r.sh(https)?, "000");

    // 代理：转发到同一台 nginx 上的另一个站点
    r.sh("printf 'server { listen 127.0.0.1:8099; location / { return 200 UPSTREAM; } }\\n' > /etc/nginx/conf.d/upstream.conf; nginx -s reload; sleep 1")?;
    r.change(&path, SiteChange::Hotlink(None), true).await?;
    r.change(
        &path,
        SiteChange::Proxy(Some("http://127.0.0.1:8099".into())),
        true,
    )
    .await?;
    r.expect("反向代理生效", r.body("a.test", "/")?, "UPSTREAM");
    r.change(&path, SiteChange::Proxy(None), true).await?;
    r.expect("关闭代理恢复静态", r.body("a.test", "/")?, "B-HOME");

    // 校验失败回滚
    let before = r.detail(&path).await?;
    let error = r
        .change(
            &path,
            SiteChange::Raw("server {\n    listen 80;\n    bogus_directive on;\n}\n".into()),
            false,
        )
        .await?;
    let after = r.detail(&path).await?;
    r.check(
        "错误配置已回滚",
        error.contains("回滚") && after.content == before.content,
        &error,
    );
    // 与已有规则冲突的分项修改同样回滚
    let clash = vec![Redirect {
        path: "/dup".into(),
        target: "/a".into(),
        code: 301,
    }];
    let with_location = before.content.replacen(
        "server {\n",
        "server {\n    location = /dup { return 204; }\n",
        1,
    );
    r.change(&path, SiteChange::Raw(with_location), true)
        .await?;
    r.change(&path, SiteChange::Redirects(clash), false).await?;
    r.expect("冲突回滚后原规则仍在", r.http("a.test", "/dup", "")?, "204");
    let stale = r
        .call(Request::SiteUpdate {
            path: path.clone(),
            revision: before.revision,
            change: SiteChange::Domains(vec!["c.test".into()]),
        })
        .await?;
    r.check("过期版本被拒绝", stale.is_err(), &format!("{stale:?}"));

    let log = r
        .call(Request::SiteLogs {
            path: path.clone(),
            error: false,
            lines: 5,
        })
        .await?;
    r.check(
        "访问日志",
        format!("{log:?}").contains("GET"),
        &format!("{log:?}"),
    );

    // certbot 风格的手写配置
    let conf = format!(
        "server {{\n    server_name c.test;\n    root /srv/a; # 手写\n    listen 443 ssl; # managed by Certbot\n    ssl_certificate {cert}; # managed by Certbot\n    ssl_certificate_key {key}; # managed by Certbot\n}}\nserver {{\n    if ($host = c.test) {{\n        return 301 https://$host$request_uri;\n    }} # managed by Certbot\n    listen 80;\n    server_name c.test;\n    return 404; # managed by Certbot\n}}\n",
        cert = cert.cert_path,
        key = cert.key_path,
    );
    r.sh(&format!(
        "cat > /etc/nginx/conf.d/certbot.conf <<'EOF'\n{conf}EOF\nnginx -s reload; sleep 1"
    ))?;
    let c = r.find("c.test").await?;
    r.expect(
        "certbot 站点跳转",
        r.http("c.test", "/", "")?,
        "301 https://c.test/",
    );
    r.change(
        &c.path,
        SiteChange::Domains(vec!["c.test".into(), "d.test".into()]),
        true,
    )
    .await?;
    r.expect(
        "新域名同样跳转",
        r.http("d.test", "/", "")?,
        "301 https://d.test/",
    );
    r.change(&c.path, SiteChange::Ssl(None), true).await?;
    r.expect("关闭后用 HTTP 访问", r.body("c.test", "/")?, "A-HOME");
    let kept = r.detail(&c.path).await?.content;
    r.check("手写注释保留", kept.contains("# 手写"), &kept);

    // 手写布局：跳转写在 location / 里
    let conf = format!(
        "server {{\n    listen 80;\n    server_name e.test;\n    location / {{ return 301 https://$host$request_uri; }}\n}}\nserver {{\n    listen 443 ssl;\n    ssl_certificate {cert};\n    ssl_certificate_key {key};\n    server_name e.test;\n    root /srv/a;\n    index index.html;\n    location / {{ try_files $uri $uri/ /index.html; }}\n}}\n",
        cert = cert.cert_path,
        key = cert.key_path,
    );
    r.sh(&format!(
        "cat > /etc/nginx/conf.d/manual.conf <<'EOF'\n{conf}EOF\nnginx -s reload; sleep 1"
    ))?;
    let e = r.find("e.test").await?;
    r.check(
        "读取手写站点目录",
        e.root.as_deref() == Some("/srv/a") && e.readonly.is_none(),
        &format!("{e:?}"),
    );
    r.expect(
        "手写站点跳转",
        r.http("e.test", "/", "")?,
        "301 https://e.test/",
    );
    r.change(
        &e.path,
        SiteChange::Directory {
            root: "/srv/b".into(),
            index: "index.html".into(),
        },
        true,
    )
    .await?;
    let secure = "curl -sk --resolve e.test:443:127.0.0.1 https://e.test/";
    r.expect("改目录后 HTTPS 内容", r.sh(secure)?, "B-HOME");
    r.change(&e.path, SiteChange::Ssl(None), true).await?;
    r.expect("手写站点关闭 SSL", r.body("e.test", "/")?, "B-HOME");

    // 启停
    for (enabled, wanted) in [(false, false), (true, true)] {
        let current = r.find("c.test").await?;
        let result = r
            .call(Request::SiteSetEnabled {
                path: current.path.clone(),
                enabled,
            })
            .await?;
        r.reload()?;
        let now = r.find("c.test").await?;
        let served = r.body("c.test", "/")? == "A-HOME";
        r.check(
            if enabled {
                "启用站点"
            } else {
                "停用站点"
            },
            result.is_ok() && now.enabled == Some(wanted) && served == wanted,
            &format!("{result:?} enabled={:?} served={served}", now.enabled),
        );
    }

    let current = r.find("a.test").await?;
    let deleted = r
        .call(Request::WebDelete {
            server: WebServer::Nginx,
            path: current.path,
        })
        .await?;
    let gone = r.find("a.test").await.is_err();
    r.check("删除站点", deleted.is_ok() && gone, &format!("{deleted:?}"));
    r.check(
        "配置最终有效",
        r.sh("nginx -t 2>&1")?.contains("successful"),
        "",
    );

    println!("失败项: {}", r.failures);
    std::process::exit(i32::from(r.failures > 0));
}
