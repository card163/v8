//! 站点管理。Nginx 站点支持分项设置，修改经“校验 → 失败回滚 → 重载”。
//! Caddy 站点只列出，设置通过编辑配置文件完成。

mod conf;
mod edit;

use super::{certs, system, web, Context};
use crate::util;
use anyhow::{bail, Context as _, Result};
use conf::Node;
use ops_proto::{
    AccessMode, AccessRule, ServiceAction, SiteCert, SiteChange, SiteDetail, SiteSummary,
    SslSetting, WebServer,
};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn revision(content: &str) -> String {
    hex::encode(&Sha256::digest(content.as_bytes())[..16])
}

fn https_return(n: &Node) -> bool {
    n.name == "return"
        && n.args.len() == 2
        && matches!(n.args[0].as_str(), "301" | "302" | "307" | "308")
        && n.args[1].starts_with("https://")
}

/// 只做 HTTP → HTTPS 跳转的 server 区块。支持三种写法：
/// 直接 `return`、certbot 的 `if` 判断、`location / { return ...; }`。
/// 监听 SSL 的跳转区块（如 www 跳裸域名）不算，避免关闭 SSL 时被删除。
fn redirect_only(server: &Node) -> bool {
    if server.all("listen").any(edit::is_ssl_listen) {
        return false;
    }
    let mut by_location = false;
    for location in server.all("location") {
        if location.args == ["/"] {
            if !location.children.iter().all(https_return) || location.children.is_empty() {
                return false;
            }
            by_location = true;
        } else if !location
            .args
            .last()
            .is_some_and(|a| a.starts_with("/.well-known"))
        {
            // 除证书验证目录外还有其他规则，说明它在提供内容
            return false;
        }
    }
    let serves = ["proxy_pass", "fastcgi_pass"]
        .iter()
        .any(|n| server.child(n).is_some());
    let direct = server.children.iter().any(https_return);
    // certbot 写法：if ($host = x) { return 301 https://...; }
    let conditional = server
        .all("if")
        .any(|c| c.children.iter().any(https_return))
        && server.child("root").is_none()
        && server.all("location").next().is_none();
    !serves && (by_location || direct || conditional)
}

fn names(server: &Node) -> Vec<String> {
    let mut list: Vec<String> = server
        .all("server_name")
        .flat_map(|n| n.args.clone())
        .filter(|n| !n.is_empty())
        .collect();
    list.dedup();
    list
}

/// 承载内容的区块、纯跳转区块与“兜底拒绝”区块（序号）
pub(super) struct Layout {
    pub main: Vec<usize>,
    pub redirect: Vec<usize>,
    /// 未匹配域名或 IP 直接断开的区块（`server_name _` 加 `return 444`）：
    /// 不是任何站点，分项设置不展示也不修改它
    pub ignored: Vec<usize>,
}

/// 只负责拒绝未知域名的兜底区块：`server_name _`（或没有 server_name 但是 default_server），
/// 没有任何提供内容的指令，只有 `return`
fn catch_all(server: &Node) -> bool {
    let names = names(server);
    let default = server
        .all("listen")
        .any(|l| l.args.iter().any(|a| a == "default_server"));
    let wild = if names.is_empty() {
        default
    } else {
        names.iter().all(|n| n == "_")
    };
    let serves = [
        "root",
        "index",
        "proxy_pass",
        "fastcgi_pass",
        "try_files",
        "alias",
    ]
    .iter()
    .any(|n| find_deep(server, n).is_some())
        || server.all("location").next().is_some();
    wild && !serves && server.child("return").is_some()
}

pub(super) fn layout(servers: &[&Node]) -> Layout {
    let (mut redirect, mut main, mut ignored) = (Vec::new(), Vec::new(), Vec::new());
    for (i, server) in servers.iter().enumerate() {
        if redirect_only(server) {
            redirect.push(i);
        } else if catch_all(server) {
            ignored.push(i);
        } else {
            main.push(i);
        }
    }
    // 文件里没有别的站点时，兜底区块本身就是这个站点（如默认站点）
    if main.is_empty() {
        main = std::mem::take(&mut ignored);
    }
    Layout {
        main,
        redirect,
        ignored,
    }
}

/// 不能分项设置的原因
fn readonly_reason(servers: &[&Node]) -> Option<String> {
    let layout = layout(servers);
    let Some(first) = layout.main.first() else {
        return Some("只包含跳转规则".into());
    };
    let sorted = |i: usize| {
        let mut n = names(servers[i]);
        n.sort();
        n
    };
    let expected = sorted(*first);
    let other_main = layout.main.iter().any(|i| sorted(*i) != expected);
    // 跳转区块里出现别的域名，同样视为另一个站点
    let other_redirect = layout
        .redirect
        .iter()
        .any(|i| names(servers[*i]).iter().any(|n| !expected.contains(n)));
    if other_main || other_redirect {
        return Some("文件中包含多个站点".into());
    }
    None
}

/// 用来展示目录、代理等信息的区块：优先 HTTPS，其次有实际域名的
fn representative<'a>(servers: &[&'a Node], layout: &Layout) -> Option<&'a Node> {
    let main = || layout.main.iter().map(|i| servers[*i]);
    main()
        .find(|s| s.all("listen").any(edit::is_ssl_listen))
        .or_else(|| main().find(|s| names(s).iter().any(|n| n != "_")))
        .or_else(|| main().next())
}

/// 查找任意层级 location 中的指令
fn find_deep<'a>(node: &'a Node, name: &str) -> Option<&'a Node> {
    node.children.iter().find_map(|c| {
        if c.name == name {
            Some(c)
        } else {
            find_deep(c, name)
        }
    })
}

fn cert_of(servers: &[&Node]) -> Option<SiteCert> {
    let server = servers
        .iter()
        .find(|s| s.child("ssl_certificate").is_some())?;
    let value = |name: &str| {
        server
            .child(name)
            .and_then(|n| n.args.first().cloned())
            .unwrap_or_default()
    };
    let cert_path = value("ssl_certificate");
    Some(SiteCert {
        days_left: certs::days_left(Path::new(&cert_path)),
        key_path: value("ssl_certificate_key"),
        cert_path,
    })
}

/// 从配置文本提取列表信息。没有 server 区块时返回 `None`。
fn summarize(path: &Path, enabled: Option<bool>, content: &str) -> Option<SiteSummary> {
    let mut summary = SiteSummary {
        path: path.to_string_lossy().into_owned(),
        enabled,
        ..SiteSummary::default()
    };
    let nodes = match conf::parse(content) {
        Ok(n) => n,
        Err(e) => {
            // 看起来是站点配置但解析失败时仍列出，便于修复
            let looks = content
                .lines()
                .any(|l| l.trim_start().starts_with("server") && l.contains('{'));
            summary.readonly = Some(format!("无法解析配置：{e}"));
            return looks.then_some(summary);
        }
    };
    let servers = conf::servers(&nodes);
    if servers.is_empty() {
        return None;
    }
    let layout = layout(&servers);
    for (i, server) in servers.iter().enumerate() {
        // 兜底拒绝区块的 “_” 不是这个站点的域名
        if !layout.ignored.contains(&i) {
            for name in names(server) {
                if !summary.domains.contains(&name) {
                    summary.domains.push(name);
                }
            }
        }
        for listen in server.all("listen") {
            let Some(address) = listen.args.first() else {
                continue;
            };
            let port = match address.rsplit_once(':') {
                Some((_, p)) => p,
                None if address.chars().all(|c| c.is_ascii_digit()) => address,
                None => "80",
            };
            if !summary.ports.iter().any(|p| p == port) {
                summary.ports.push(port.to_string());
            }
        }
    }
    if let Some(server) = representative(&servers, &layout) {
        let first = |n: &Node| n.args.first().cloned();
        let location = server.root_location();
        summary.root = server
            .child("root")
            .or_else(|| location.and_then(|l| l.child("root")))
            .and_then(first);
        summary.proxy = location.and_then(|l| l.child("proxy_pass")).and_then(first);
        summary.php = find_deep(server, "fastcgi_pass").and_then(first);
    }
    summary.ssl = cert_of(&servers);
    summary.readonly = readonly_reason(&servers);
    Some(summary)
}

/// Caddyfile 中顶层区块的地址行
fn caddy_domains(content: &str) -> Vec<String> {
    let mut depth = 0i32;
    let mut list = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if depth == 0 {
            if let Some(head) = line.strip_suffix('{') {
                // 圆括号开头的是片段定义，空白的是全局选项
                if !head.trim().is_empty() && !head.starts_with('(') {
                    list.extend(
                        head.split([',', ' '])
                            .filter(|w| !w.is_empty())
                            .map(str::to_string),
                    );
                }
            }
        }
        depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
    }
    list
}

pub fn list(ctx: &Context, server: WebServer) -> Result<Vec<SiteSummary>> {
    let mut sites = Vec::new();
    for file in web::files(ctx, server)? {
        let path = PathBuf::from(&file.path);
        let Ok(content) = web::read(ctx, server, &file.path) else {
            continue;
        };
        let site = match server {
            WebServer::Nginx => summarize(&path, file.enabled, &content),
            WebServer::Caddy => {
                let domains = caddy_domains(&content);
                (!domains.is_empty()).then(|| SiteSummary {
                    path: file.path.clone(),
                    domains,
                    readonly: Some("Caddy 站点通过配置文件设置".into()),
                    ..SiteSummary::default()
                })
            }
        };
        sites.extend(site);
    }
    Ok(sites)
}

fn php_sockets() -> Vec<String> {
    let mut found: Vec<String> = ["/run/php", "/run/php-fpm", "/tmp"]
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?;
            let socket = name.ends_with(".sock") && (name.contains("php") || name == "www.sock");
            // 跳过指向另一个套接字的别名链接
            (socket && !p.is_symlink()).then(|| format!("unix:{}", p.display()))
        })
        .collect();
    found.sort();
    found
}

fn detail_of(path: &Path, enabled: Option<bool>, content: String) -> Result<SiteDetail> {
    let summary = summarize(path, enabled, &content).context("该文件不是站点配置")?;
    let mut detail = SiteDetail {
        revision: revision(&content),
        access_log: String::new(),
        ..SiteDetail::default()
    };
    if let Ok(nodes) = conf::parse(&content) {
        let servers = conf::servers(&nodes);
        let layout = layout(&servers);
        detail.force_https = !layout.redirect.is_empty();
        if let Some(server) = representative(&servers, &layout) {
            detail.index = server
                .child("index")
                .map(|n| n.args.join(" "))
                .unwrap_or_default();
            detail.try_files = server
                .root_location()
                .and_then(|l| l.child("try_files"))
                .map(|n| n.args.join(" "));
            let log = |name: &str| {
                server
                    .child(name)
                    .and_then(|n| n.args.first().cloned())
                    .filter(|p| p.starts_with('/') && !p.contains('$'))
                    .unwrap_or_default()
            };
            detail.access_log = log("access_log");
            detail.error_log = log("error_log");
            detail.force_https |= conf::managed(&content, server, edit::FORCE_HTTPS).is_some();
            detail.redirects = edit::params(&content, server, edit::REDIRECT).unwrap_or_default();
            detail.access = edit::params(&content, server, edit::ACCESS).unwrap_or(AccessRule {
                mode: AccessMode::Off,
                addresses: Vec::new(),
            });
            detail.rate_limit = edit::params(&content, server, edit::LIMIT);
            detail.hotlink = edit::params(&content, server, edit::HOTLINK);
        }
    }
    detail.summary = summary;
    detail.content = content;
    Ok(detail)
}

pub fn get(ctx: &Context, server: WebServer, path: &str) -> Result<SiteDetail> {
    let content = web::read(ctx, server, path)?;
    let enabled = web::files(ctx, server)?
        .into_iter()
        .find(|f| f.path == path)
        .context("站点不存在")?
        .enabled;
    let mut detail = detail_of(Path::new(path), enabled, content)?;
    detail.php_sockets = php_sockets();
    if detail.access_log.is_empty() {
        detail.access_log = log_default(ctx, "access.log");
    }
    if detail.error_log.is_empty() {
        detail.error_log = log_default(ctx, "error.log");
    }
    Ok(detail)
}

fn log_default(ctx: &Context, name: &str) -> String {
    ctx.paths
        .nginx_log_dir
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// 站点自备证书的名称，由配置文件名得出
fn site_cert_name(path: &str) -> String {
    let stem = Path::new(path)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let clean: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "_-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(50)
        .collect();
    format!("site-{clean}")
}

/// 应用一项修改：校验通过后重载服务，失败则恢复原文件
pub async fn update(
    ctx: &Context,
    path: &str,
    expected: &str,
    change: SiteChange,
) -> Result<String> {
    let server = WebServer::Nginx;
    let current = get(ctx, server, path)?;
    if current.revision != expected {
        bail!("配置文件已被其他操作修改，请刷新后重试");
    }
    // 自备证书：校验并保存证书文件，再按所选证书启用 HTTPS
    let custom = matches!(change, SiteChange::SslCustom { .. });
    let change = match change {
        SiteChange::SslCustom {
            cert_pem,
            key_pem,
            force_https,
        } => {
            let (cert_path, key_path) =
                certs::save_site_cert(ctx, &site_cert_name(path), &cert_pem, &key_pem)?;
            SiteChange::Ssl(Some(SslSetting {
                cert_path,
                key_path,
                force_https,
            }))
        }
        other => other,
    };
    let raw = matches!(change, SiteChange::Raw(_));
    if let Some(reason) = current.summary.readonly.as_ref().filter(|_| !raw) {
        bail!("该站点不能分项设置：{reason}");
    }
    let content = edit::apply(&current.content, &change)?;
    if content == current.content {
        // 替换同一站点的自备证书时配置不变，但需要重载才能使用新证书
        if custom && current.summary.enabled != Some(false) {
            return reload("证书已更新").await;
        }
        return Ok("没有需要保存的变化".into());
    }
    // 写入前再确认生成的结果可以解析；手工编辑的内容交给 nginx -t 判断
    if !raw {
        conf::parse(&content).context("生成的配置无法解析，未保存")?;
    }
    // 在配置锁内再次确认内容未变，随后写入、校验，失败回滚
    let message = web::replace(ctx, server, path, &content, false, |now| {
        revision(now) == expected
    })
    .await?;
    let label = change.label();
    if !message.starts_with("配置校验通过") {
        return Ok(format!("{label}已保存。{message}"));
    }
    if current.summary.enabled == Some(false) {
        return Ok(format!("{label}已保存。站点已停用，启用后生效"));
    }
    reload(&format!("{label}已保存")).await
}

async fn reload(done: &str) -> Result<String> {
    let service = WebServer::Nginx.service();
    if !system::status(service).await.active {
        return Ok(format!("{done}。Nginx 未运行，启动后生效"));
    }
    match system::control(service, ServiceAction::Reload).await {
        Ok(_) => Ok(format!("{done}并生效")),
        Err(e) => bail!("{done}并通过校验，但重载失败：{e}"),
    }
}

/// 启用或停用站点并立即生效
pub async fn set_enabled(ctx: &Context, path: &str, enabled: bool) -> Result<String> {
    let message = web::set_enabled(ctx, path, enabled).await?;
    if message.contains("仍未通过") {
        return Ok(message);
    }
    reload(if enabled {
        "站点已启用"
    } else {
        "站点已停用"
    })
    .await
}

/// 站点日志末尾。`error` 选择错误日志。
pub fn logs(ctx: &Context, path: &str, error: bool, lines: u32) -> Result<String> {
    let detail = get(ctx, WebServer::Nginx, path)?;
    let file = if error {
        detail.error_log
    } else {
        detail.access_log
    };
    let body = util::tail_file(Path::new(&file), lines)?;
    Ok(format!("===== {file} =====\n{body}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 手写的“80 端口跳转 + 443 端口提供内容”布局
    #[test]
    fn redirect_written_inside_location() {
        let conf = "server {\n    listen 80;\n    server_name a.test;\n    location / { return 301 https://$host$request_uri; }\n}\nserver {\n    listen 443 ssl;\n    http2 on;\n    ssl_certificate /nope/f.pem;\n    ssl_certificate_key /nope/k.pem;\n    server_name a.test;\n    root /www/wwwroot/a.test;\n    index index.html;\n    location /admin/ { proxy_pass http://127.0.0.1:8787; }\n    location / { try_files $uri $uri/ /index.html; }\n}\n";
        let d = detail_of(Path::new("a"), Some(true), conf.into()).unwrap();
        assert_eq!(d.summary.root.as_deref(), Some("/www/wwwroot/a.test"));
        assert_eq!(d.summary.proxy, None);
        assert_eq!(d.summary.readonly, None);
        assert!(d.force_https);
        assert_eq!(d.index, "index.html");
        assert_eq!(d.try_files.as_deref(), Some("$uri $uri/ /index.html"));

        let apply = |c| edit::apply(conf, &c).unwrap();
        let moved = apply(SiteChange::Directory {
            root: "/srv/new".into(),
            index: "index.html".into(),
        });
        // 只改提供内容的区块
        assert_eq!(moved.matches("root ").count(), 1);
        let off = apply(SiteChange::Ssl(None));
        assert!(!off.contains("return 301") && !off.contains("ssl") && !off.contains("http2"));
        assert!(off.contains("listen 80;") && off.contains("location /admin/"));

        // 带证书验证目录的跳转区块同样识别
        let acme = "server { listen 80; server_name a; location /.well-known/acme-challenge/ { root /x; } location / { return 301 https://a$request_uri; } }\nserver { listen 443 ssl; server_name a; root /y; }\n";
        let s = summarize(Path::new("a"), None, acme).unwrap();
        assert_eq!(s.root.as_deref(), Some("/y"));
        assert_eq!(s.readonly, None);
    }

    /// 真实服务器上的写法：兜底拒绝区块 + 同一个 server 里同时监听 80 和 443 ssl 的站点
    #[test]
    fn catch_all_block_is_not_another_site() {
        let conf = "# 未匹配的域名/IP 直接断开\nserver {\n    listen 80 default_server;\n    listen [::]:80 default_server;\n    server_name _;\n    return 444;\n}\n\nserver {\n    listen 80;\n    listen [::]:80;\n    listen 443 ssl;\n    listen [::]:443 ssl;\n    http2 on;\n    server_name meeting.example.cn www.meeting.example.cn;\n    root /data/www/meeting.example.cn;\n    index index.php index.html;\n\n    ssl_certificate     /etc/ssl/example/fullchain.pem;\n    ssl_certificate_key /etc/ssl/example/privkey.pem;\n    ssl_protocols TLSv1.2 TLSv1.3;\n    error_page 497 https://$host$request_uri;\n    location ~ [^/]\\.php(/|$) {\n        fastcgi_pass unix:/run/php/php8.3-fpm.sock;\n    }\n}\n";
        let d = detail_of(
            Path::new("/etc/nginx/sites-enabled/m.conf"),
            Some(true),
            conf.into(),
        )
        .unwrap();
        assert_eq!(d.summary.readonly, None);
        assert_eq!(
            d.summary.domains,
            ["meeting.example.cn", "www.meeting.example.cn"]
        );
        assert_eq!(
            d.summary.root.as_deref(),
            Some("/data/www/meeting.example.cn")
        );
        assert_eq!(
            d.summary.php.as_deref(),
            Some("unix:/run/php/php8.3-fpm.sock")
        );
        assert_eq!(
            d.summary.ssl.unwrap().cert_path,
            "/etc/ssl/example/fullchain.pem"
        );

        // 分项设置只改站点区块，兜底区块原样保留
        let catch = "server {\n    listen 80 default_server;\n    listen [::]:80 default_server;\n    server_name _;\n    return 444;\n}\n";
        let moved = edit::apply(
            conf,
            &SiteChange::Directory {
                root: "/srv/new".into(),
                index: "index.html".into(),
            },
        )
        .unwrap();
        assert!(moved.contains(catch) && moved.contains("root /srv/new;"));
        assert_eq!(moved.matches("root ").count(), 1);
        let renamed = edit::apply(conf, &SiteChange::Domains(vec!["b.example.cn".into()])).unwrap();
        assert!(
            renamed.contains("server_name _;") && renamed.contains("server_name b.example.cn;")
        );
        let swapped = edit::apply(
            conf,
            &SiteChange::Ssl(Some(ops_proto::SslSetting {
                cert_path: "/etc/ssl/new/fullchain.pem".into(),
                key_path: "/etc/ssl/new/privkey.pem".into(),
                force_https: false,
            })),
        )
        .unwrap();
        assert!(
            swapped.contains("/etc/ssl/new/fullchain.pem")
                && !swapped.contains("/etc/ssl/example/")
        );
        assert!(swapped.contains(catch));
        let off = edit::apply(conf, &SiteChange::Ssl(None)).unwrap();
        assert!(!off.contains("ssl_certificate") && off.contains(catch));

        // 只有兜底区块的文件（默认站点）仍然是一个站点
        let only = summarize(Path::new("a"), None, catch).unwrap();
        assert_eq!(only.readonly, None);
        // 有内容的默认站点不是兜底区块，和别的站点同文件时仍然不能分项设置
        let serving = "server { listen 80 default_server; server_name _; root /var/www/html; }\nserver { listen 443 ssl; server_name b.test; root /b; }\n";
        assert!(summarize(Path::new("a"), None, serving)
            .unwrap()
            .readonly
            .is_some());
    }

    #[test]
    fn other_hosts_are_not_treated_as_this_site() {
        // 默认站点与正式站点同在一个文件：展示正式站点，且不做分项设置
        let mixed = "server { listen 80 default_server; server_name _; location / { proxy_pass http://127.0.0.1:1; } }\nserver { listen 80; server_name b.test; location / { return 301 https://$host$request_uri; } }\nserver { listen 443 ssl; server_name b.test; location / { proxy_pass http://127.0.0.1:2; } }\n";
        let s = summarize(Path::new("a"), None, mixed).unwrap();
        assert_eq!(s.proxy.as_deref(), Some("http://127.0.0.1:2"));
        assert!(s.readonly.is_some());
        // 另一个域名的跳转区块不能被本站的 SSL 设置删掉
        let www = "server { listen 443 ssl; server_name www.c.test; return 301 https://c.test$request_uri; }\nserver { listen 443 ssl; server_name c.test; root /c; }\n";
        assert!(summarize(Path::new("a"), None, www)
            .unwrap()
            .readonly
            .is_some());
        let other = "server { listen 80; server_name old.test; return 301 https://c.test$request_uri; }\nserver { listen 443 ssl; server_name c.test; root /c; }\n";
        assert!(summarize(Path::new("a"), None, other)
            .unwrap()
            .readonly
            .is_some());
    }

    #[test]
    fn summaries() {
        let certbot = "server {\n    root /www/a;\n    server_name a.test www.a.test;\n    location / { try_files $uri =404; }\n    location ~ \\.php$ { fastcgi_pass unix:/run/php/php-fpm.sock; }\n    listen [::]:443 ssl ipv6only=on; # managed by Certbot\n    listen 443 ssl;\n    ssl_certificate /nope/fullchain.pem;\n    ssl_certificate_key /nope/privkey.pem;\n}\nserver {\n    if ($host = a.test) {\n        return 301 https://$host$request_uri;\n    } # managed by Certbot\n    listen 80;\n    server_name a.test www.a.test;\n    return 404;\n}\n";
        let s = summarize(Path::new("/etc/nginx/a"), Some(true), certbot).unwrap();
        assert_eq!(s.domains, ["a.test", "www.a.test"]);
        assert_eq!(s.ports, ["443", "80"]);
        assert_eq!(s.root.as_deref(), Some("/www/a"));
        assert_eq!(s.php.as_deref(), Some("unix:/run/php/php-fpm.sock"));
        assert_eq!(s.ssl.unwrap().days_left, None);
        assert_eq!(s.readonly, None);

        let two = "server { server_name a; root /a; }\nserver { server_name b; root /b; }\n";
        let s = summarize(Path::new("x"), None, two).unwrap();
        assert!(s.readonly.unwrap().contains("多个站点"));
        assert!(summarize(Path::new("x"), None, "gzip on;\n").is_none());
        assert!(summarize(Path::new("x"), None, "server {\n listen 80\n")
            .unwrap()
            .readonly
            .is_some());
        assert_eq!(
            caddy_domains("{\n email a@b\n}\n(snip) {\n}\na.test, b.test {\n  handle {\n  }\n}\n"),
            ["a.test", "b.test"]
        );
    }
}
