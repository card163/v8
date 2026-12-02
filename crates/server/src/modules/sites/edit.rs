//! 把一项站点设置变更应用到配置文本上。所有取值都先严格校验，
//! 避免跳出配置语法。

use super::conf::{self, Node};
use super::{layout, Layout};
use crate::config::Cidr;
use anyhow::{bail, Context, Result};
use ops_proto::{AccessMode, AccessRule, Hotlink, RateLimit, Redirect, SiteChange, SslSetting};
use serde::{de::DeserializeOwned, Serialize};

pub const FORCE_HTTPS: &str = "force-https";
pub const REDIRECT: &str = "redirect";
pub const ACCESS: &str = "access";
pub const LIMIT: &str = "limit";
pub const HOTLINK: &str = "hotlink";
const PHP: &str = "php";
const PROXY: &str = "proxy";

/// 读取托管区块头部保存的参数
pub fn params<T: DeserializeOwned>(text: &str, server: &Node, name: &str) -> Option<T> {
    let (_, json) = conf::managed(text, server, name)?;
    serde_json::from_str(&json).ok()
}

fn token(what: &str, value: &str, extra: &str) -> Result<()> {
    let ok = !value.is_empty()
        && value.len() <= 512
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c));
    if !ok {
        bail!("{what}包含不允许的字符: {value:?}");
    }
    Ok(())
}

fn absolute(what: &str, value: &str) -> Result<()> {
    token(what, value, "/._-")?;
    if !value.starts_with('/') || value.split('/').any(|p| p == "..") {
        bail!("{what}必须是绝对路径");
    }
    Ok(())
}

fn url(what: &str, value: &str) -> Result<()> {
    token(what, value, "/._-:[]?=&%~+@,")?;
    if !(value.starts_with("http://") || value.starts_with("https://")) {
        bail!("{what}需以 http:// 或 https:// 开头");
    }
    Ok(())
}

fn domain(value: &str) -> Result<()> {
    token("域名", value, ".-_*")
}

/// 解析后的 server 区块序号
fn blocks(text: &str) -> Result<Layout> {
    let nodes = conf::parse(text)?;
    Ok(layout(&conf::servers(&nodes)))
}

/// 对某个 server 区块做查询
fn with_server<T>(text: &str, index: usize, f: impl FnOnce(&Node) -> T) -> Result<T> {
    let nodes = conf::parse(text)?;
    let servers = conf::servers(&nodes);
    Ok(f(servers.get(index).context("找不到 server 区块")?))
}

/// 在所有承载内容的区块上写入或删除托管区块
fn managed_all<T: Serialize>(
    text: &mut String,
    name: &str,
    value: Option<(&T, String)>,
) -> Result<()> {
    for index in blocks(text)?.main {
        match &value {
            Some((params, body)) => {
                let json = serde_json::to_string(params)?;
                conf::set_managed(text, index, name, Some((&json, body)))?;
            }
            None => conf::set_managed(text, index, name, None)?,
        }
    }
    Ok(())
}

fn set_all(text: &mut String, name: &str, value: Option<&str>) -> Result<()> {
    for index in blocks(text)?.main {
        conf::set(text, index, name, value)?;
    }
    Ok(())
}

pub fn apply(content: &str, change: &SiteChange) -> Result<String> {
    let mut text = content.to_string();
    match change {
        SiteChange::Domains(list) => domains(&mut text, list)?,
        SiteChange::Directory { root, index } => {
            absolute("网站目录", root)?;
            let files: Vec<&str> = index.split_whitespace().collect();
            for f in &files {
                token("默认文档", f, "._-")?;
            }
            set_all(&mut text, "root", Some(root))?;
            let joined = files.join(" ");
            set_all(&mut text, "index", (!files.is_empty()).then_some(&joined))?;
        }
        SiteChange::Ssl(setting) => ssl(&mut text, setting.as_ref())?,
        SiteChange::SslCustom { .. } => bail!("自备证书需先保存后再启用"),
        SiteChange::Php(address) => php(&mut text, address.as_deref())?,
        SiteChange::Proxy(target) => proxy(&mut text, target.as_deref())?,
        SiteChange::Rewrite(rule) => rewrite(&mut text, rule)?,
        SiteChange::Redirects(list) => redirects(&mut text, list)?,
        SiteChange::Access(rule) => access(&mut text, rule)?,
        SiteChange::RateLimit(limit) => rate_limit(&mut text, limit.as_ref())?,
        SiteChange::Hotlink(setting) => hotlink(&mut text, setting.as_ref())?,
        SiteChange::Raw(content) => text.clone_from(content),
    }
    Ok(text)
}

fn domains(text: &mut String, list: &[String]) -> Result<()> {
    if list.is_empty() || list.len() > 100 {
        bail!("请填写 1 到 100 个域名");
    }
    list.iter().try_for_each(|d| domain(d))?;
    let old = with_server(
        text,
        *blocks(text)?.main.first().context("没有站点区块")?,
        super::names,
    )?;
    let joined = list.join(" ");
    let layout = blocks(text)?;
    for index in layout.main.iter().chain(&layout.redirect) {
        conf::set(text, *index, "server_name", Some(&joined))?;
    }
    // certbot 的跳转写法按域名逐条判断，域名变化后需要重建
    for index in blocks(text)?.redirect {
        let by_host = with_server(text, index, |s| s.child("if").is_some())?;
        if by_host && !old.iter().eq(list.iter()) {
            conf::set(text, index, "if", None)?;
            conf::set(text, index, "return", Some("301 https://$host$request_uri"))?;
        }
    }
    // 防盗链名单包含本站域名
    let main = *blocks(text)?.main.first().context("没有站点区块")?;
    if let Some(setting) = with_server(text, main, |s| params::<Hotlink>(text, s, HOTLINK))? {
        hotlink(text, Some(&setting))?;
    }
    Ok(())
}

pub fn is_ssl_listen(node: &Node) -> bool {
    node.args.iter().any(|a| a == "ssl" || a == "quic")
        || node
            .args
            .first()
            .is_some_and(|a| a == "443" || a.ends_with(":443"))
}

/// 删除符合条件的 listen 指令
fn drop_listens(text: &mut String, index: usize, pick: impl Fn(&Node) -> bool) -> Result<()> {
    loop {
        let found = with_server(text, index, |s| s.all("listen").find(|n| pick(n)).cloned())?;
        match found {
            Some(node) => conf::remove(text, &node),
            None => return Ok(()),
        }
    }
}

fn ensure_listen(text: &mut String, index: usize, secure: bool) -> Result<()> {
    let present = with_server(text, index, |s| {
        s.all("listen").any(|n| is_ssl_listen(n) == secure)
    })?;
    if !present {
        let lines = if secure {
            "listen 443 ssl;\nlisten [::]:443 ssl;"
        } else {
            "listen 80;\nlisten [::]:80;"
        };
        let nodes = conf::parse(text)?;
        let server = conf::servers(&nodes)[index];
        conf::append(text, server, lines);
    }
    Ok(())
}

fn remove_redirect_blocks(text: &mut String) -> Result<()> {
    loop {
        let nodes = conf::parse(text)?;
        let servers = conf::servers(&nodes);
        let Some(index) = layout(&servers).redirect.first().copied() else {
            return Ok(());
        };
        let node = servers[index].clone();
        conf::remove(text, &node);
    }
}

fn ssl(text: &mut String, setting: Option<&SslSetting>) -> Result<()> {
    let layout = blocks(text)?;
    let [main] = layout.main[..] else {
        bail!("该站点由多个 server 区块组成，请在配置文件中设置 SSL");
    };
    let redirecting = !layout.redirect.is_empty();
    match setting {
        Some(s) => {
            absolute("证书路径", &s.cert_path)?;
            absolute("私钥路径", &s.key_path)?;
            ensure_listen(text, main, true)?;
            conf::set(text, main, "ssl_certificate", Some(&s.cert_path))?;
            conf::set(text, main, "ssl_certificate_key", Some(&s.key_path))?;
            let has_protocols = with_server(text, main, |n| {
                // certbot 通过引入文件设置协议
                n.child("ssl_protocols").is_some()
                    || n.all("include")
                        .any(|i| i.args.iter().any(|a| a.contains("ssl")))
            })?;
            if !has_protocols {
                conf::set(text, main, "ssl_protocols", Some("TLSv1.2 TLSv1.3"))?;
            }
            if s.force_https {
                // 已有独立跳转区块时不重复添加
                if !redirecting {
                    ensure_listen(text, main, false)?;
                    let body =
                        "if ($scheme = http) {\n    return 301 https://$host$request_uri;\n}";
                    conf::set_managed(text, main, FORCE_HTTPS, Some(("", body)))?;
                }
            } else {
                conf::set_managed(text, blocks(text)?.main[0], FORCE_HTTPS, None)?;
                if redirecting {
                    remove_redirect_blocks(text)?;
                }
                ensure_listen(text, blocks(text)?.main[0], false)?;
            }
        }
        None => {
            conf::set_managed(text, main, FORCE_HTTPS, None)?;
            // 跳转到已关闭的 HTTPS 会让站点无法访问
            remove_redirect_blocks(text)?;
            let main = blocks(text)?.main[0];
            drop_listens(text, main, is_ssl_listen)?;
            ensure_listen(text, main, false)?;
            for name in [
                "ssl_certificate",
                "ssl_certificate_key",
                "ssl_protocols",
                "ssl_ciphers",
                "ssl_prefer_server_ciphers",
                "ssl_session_cache",
                "ssl_session_timeout",
                "ssl_dhparam",
                "ssl_trusted_certificate",
                "ssl_stapling",
                "ssl_stapling_verify",
                "http2",
            ] {
                conf::set(text, main, name, None)?;
            }
            loop {
                let include = with_server(text, main, |s| {
                    s.all("include")
                        .find(|i| i.args.iter().any(|a| a.contains("options-ssl")))
                        .cloned()
                })?;
                match include {
                    Some(node) => conf::remove(text, &node),
                    None => break,
                }
            }
        }
    }
    Ok(())
}

fn check_address(address: &str) -> Result<()> {
    if let Some(path) = address.strip_prefix("unix:") {
        absolute("套接字路径", path)
    } else {
        token("PHP-FPM 地址", address, ".-_:[]")?;
        let port = address.rsplit_once(':').map(|(_, p)| p.parse::<u16>());
        if !matches!(port, Some(Ok(_))) {
            bail!("PHP-FPM 地址需为 unix:/路径 或 主机:端口");
        }
        Ok(())
    }
}

/// 手写的、带 `fastcgi_pass` 的 location
fn handwritten_pass<'a>(text: &str, node: &'a Node) -> Option<&'a Node> {
    let managed = conf::managed_ranges(text);
    node.children.iter().find_map(|c| {
        if managed.iter().any(|m| m.contains(&c.span.start)) {
            None
        } else if c.name == "fastcgi_pass" {
            Some(c)
        } else {
            handwritten_pass(text, c)
        }
    })
}

fn php(text: &mut String, address: Option<&str>) -> Result<()> {
    if let Some(a) = address {
        check_address(a)?;
    }
    for index in blocks(text)?.main {
        let existing = with_server(text, index, |s| handwritten_pass(text, s).cloned())?;
        if let Some(node) = existing {
            let Some(address) = address else {
                bail!("PHP 配置是手写的，请在配置文件中移除");
            };
            // 只替换目标地址，其余参数保留
            text.replace_range(node.span.clone(), &format!("fastcgi_pass {address};"));
            continue;
        }
        let body = address.map(|a| {
            format!(
                "location ~ \\.php$ {{\n    try_files $uri =404;\n    include fastcgi_params;\n    fastcgi_param SCRIPT_FILENAME $document_root$fastcgi_script_name;\n    fastcgi_pass {a};\n}}"
            )
        });
        let params = serde_json::to_string(&address)?;
        conf::set_managed(
            text,
            index,
            PHP,
            body.as_deref().map(|b| (params.as_str(), b)),
        )?;
        if address.is_some() {
            let current = with_server(text, index, |s| s.child("index").map(|n| n.args.clone()))?;
            let mut files = current.unwrap_or_else(|| vec!["index.html".into()]);
            if !files.iter().any(|f| f == "index.php") {
                files.insert(0, "index.php".into());
                conf::set(text, index, "index", Some(&files.join(" ")))?;
            }
        }
    }
    Ok(())
}

/// 只含静态文件规则、可以安全替换的 `location /`
fn plain_static(location: &Node) -> bool {
    location
        .children
        .iter()
        .all(|c| matches!(c.name.as_str(), "try_files" | "index"))
}

fn proxy(text: &mut String, target: Option<&str>) -> Result<()> {
    if let Some(t) = target {
        url("上游地址", t)?;
    }
    for index in blocks(text)?.main {
        // 之前由 opsd 创建：恢复原内容后按新值处理
        let saved: Option<ProxyParams> = with_server(text, index, |s| params(text, s, PROXY))?;
        if let Some(saved) = &saved {
            conf::set_managed(text, index, PROXY, None)?;
            if let Some(original) = &saved.replaced {
                if target.is_none() {
                    let nodes = conf::parse(text)?;
                    conf::append(text, conf::servers(&nodes)[index], original);
                }
            }
        }
        let location = with_server(text, index, |s| s.root_location().cloned())?;
        let mut replaced = saved.and_then(|s| s.replaced);
        if let Some(location) = location {
            let pass = location.child("proxy_pass");
            match (pass, target) {
                (Some(pass), Some(t)) => {
                    text.replace_range(pass.span.clone(), &format!("proxy_pass {t};"));
                    continue;
                }
                (Some(_), None) => bail!("反向代理是手写的，请在配置文件中修改"),
                (None, Some(_)) if plain_static(&location) => {
                    // 记下原来的规则，关闭代理时恢复
                    replaced = Some(dedent(text, &location));
                    conf::remove(text, &location);
                }
                (None, Some(_)) => {
                    bail!("已有自定义的 location / 规则，请在配置文件中处理后再设置代理")
                }
                (None, None) => continue,
            }
        }
        let Some(t) = target else { continue };
        let body = format!(
            "location / {{\n    proxy_pass {t};\n    proxy_http_version 1.1;\n    proxy_set_header Host $host;\n    proxy_set_header X-Real-IP $remote_addr;\n    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n    proxy_set_header X-Forwarded-Proto $scheme;\n    proxy_set_header Upgrade $http_upgrade;\n    proxy_set_header Connection $http_connection;\n}}"
        );
        let params = serde_json::to_string(&ProxyParams { replaced })?;
        conf::set_managed(text, index, PROXY, Some((&params, &body)))?;
    }
    Ok(())
}

#[derive(Serialize, serde::Deserialize)]
struct ProxyParams {
    /// 被代理规则替换掉的原 `location /`
    replaced: Option<String>,
}

/// 指令原文，去掉所在行的缩进
fn dedent(text: &str, node: &Node) -> String {
    let line = text[..node.span.start].rfind('\n').map_or(0, |i| i + 1);
    let pad = &text[line..node.span.start];
    text[node.span.clone()]
        .lines()
        .map(|l| l.strip_prefix(pad).unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n")
}

fn rewrite(text: &mut String, rule: &str) -> Result<()> {
    let words: Vec<&str> = rule.split_whitespace().collect();
    if words.len() < 2 {
        bail!("规则至少需要一个候选路径和一个兜底项，如 $uri $uri/ =404");
    }
    for w in &words {
        token("规则", w, "$_/.?&=-%@:")?;
    }
    let line = words.join(" ");
    for index in blocks(text)?.main {
        let location = with_server(text, index, |s| s.root_location().cloned())?;
        match location {
            Some(location) if location.child("proxy_pass").is_some() => {
                bail!("反向代理站点不使用伪静态规则")
            }
            Some(location) => match location.child("try_files") {
                Some(node) => text.replace_range(node.span.clone(), &format!("try_files {line};")),
                None => conf::append(text, &location, &format!("try_files {line};")),
            },
            None => {
                let nodes = conf::parse(text)?;
                let block = format!("location / {{\n    try_files {line};\n}}");
                conf::append(text, conf::servers(&nodes)[index], &block);
            }
        }
    }
    Ok(())
}

fn redirects(text: &mut String, list: &[Redirect]) -> Result<()> {
    if list.len() > 100 {
        bail!("重定向最多 100 条");
    }
    let mut lines = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for r in list {
        token("来源路径", &r.path, "/._-%~+@,")?;
        if !r.path.starts_with('/') || !seen.insert(&r.path) {
            bail!("来源路径需以 / 开头且不能重复: {}", r.path);
        }
        if r.target.starts_with('/') {
            token("目标路径", &r.target, "/._-?=&%~+@,")?;
        } else {
            url("目标地址", &r.target)?;
        }
        if !matches!(r.code, 301 | 302) {
            bail!("状态码只支持 301 和 302");
        }
        lines.push(format!(
            "location = {} {{\n    return {} {};\n}}",
            r.path, r.code, r.target
        ));
    }
    let value = list.to_vec();
    let body = lines.join("\n");
    managed_all(text, REDIRECT, (!list.is_empty()).then_some((&value, body)))
}

fn access(text: &mut String, rule: &AccessRule) -> Result<()> {
    if rule.mode == AccessMode::Off {
        return managed_all::<AccessRule>(text, ACCESS, None);
    }
    if rule.addresses.is_empty() || rule.addresses.len() > 200 {
        bail!("请填写 1 到 200 个 IP 或网段");
    }
    for a in &rule.addresses {
        token("地址", a, ".:/")?;
        a.parse::<Cidr>()?;
    }
    let verb = if rule.mode == AccessMode::Deny {
        "deny"
    } else {
        "allow"
    };
    let mut lines: Vec<String> = rule
        .addresses
        .iter()
        .map(|a| format!("{verb} {a};"))
        .collect();
    if rule.mode == AccessMode::Allow {
        lines.push("deny all;".into());
    }
    managed_all(text, ACCESS, Some((rule, lines.join("\n"))))
}

fn rate_limit(text: &mut String, limit: Option<&RateLimit>) -> Result<()> {
    if limit.is_some_and(|l| l.rate_kb == 0 || l.rate_kb > 10_000_000) {
        bail!("限速需在 1 到 10000000 KB/s 之间");
    }
    let value = limit.map(|l| {
        let mut body = format!("limit_rate {}k;", l.rate_kb);
        if l.after_kb > 0 {
            body.push_str(&format!("\nlimit_rate_after {}k;", l.after_kb));
        }
        (l, body)
    });
    managed_all(text, LIMIT, value)
}

fn hotlink(text: &mut String, setting: Option<&Hotlink>) -> Result<()> {
    let Some(h) = setting else {
        return managed_all::<Hotlink>(text, HOTLINK, None);
    };
    if h.extensions.is_empty() {
        bail!("请填写要保护的扩展名");
    }
    for e in &h.extensions {
        token("扩展名", e, "")?;
    }
    h.allowed.iter().try_for_each(|d| domain(d))?;
    for index in blocks(text)?.main {
        let (own, proxied) = with_server(text, index, |s| {
            let proxied = s
                .root_location()
                .is_some_and(|l| l.child("proxy_pass").is_some());
            (super::names(s), proxied)
        })?;
        // 静态文件的正则规则会抢在代理之前匹配
        if proxied {
            bail!("反向代理站点请在上游应用中设置防盗链");
        }
        let mut referers = Vec::new();
        if h.allow_empty {
            referers.push("none".to_string());
            referers.push("blocked".to_string());
        }
        referers.push("server_names".to_string());
        referers.extend(h.allowed.iter().filter(|d| !own.contains(d)).cloned());
        let body = format!(
            "location ~* \\.({})$ {{\n    valid_referers {};\n    if ($invalid_referer) {{\n        return 403;\n    }}\n}}",
            h.extensions.join("|"),
            referers.join(" ")
        );
        let json = serde_json::to_string(h)?;
        conf::set_managed(text, index, HOTLINK, Some((&json, &body)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
