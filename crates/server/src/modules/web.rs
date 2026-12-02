//! Nginx / Caddy 配置管理。所有修改都经过“快照 → 修改 → 校验 → 失败回滚”。

use super::Context;
use crate::exec::{self, DEFAULT_TIMEOUT};
use crate::util;
use anyhow::{bail, Context as _, Result};
use ops_proto::{ConfigFile, ServiceAction, SiteKind, SiteSpec, WebServer};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Component, Path, PathBuf};

const MAX_FILE: u64 = 1024 * 1024;

fn root(ctx: &Context, server: WebServer) -> &Path {
    match server {
        WebServer::Nginx => &ctx.paths.nginx_dir,
        WebServer::Caddy => &ctx.paths.caddy_dir,
    }
}

/// 所有配置目录：主目录，加上 Nginx 的额外站点目录（宝塔的 vhost）
fn roots(ctx: &Context, server: WebServer) -> Vec<&Path> {
    let mut list = vec![root(ctx, server)];
    if server == WebServer::Nginx {
        list.extend(ctx.paths.nginx_extra_dirs.iter().map(PathBuf::as_path));
    }
    list
}

/// 路径所在的配置目录，以及校验后的路径
fn locate<'a>(ctx: &'a Context, server: WebServer, path: &str) -> Result<(&'a Path, PathBuf)> {
    let list = roots(ctx, server);
    let wanted = Path::new(path);
    let root = list
        .iter()
        .copied()
        .rev()
        .find(|r| wanted.starts_with(r) && wanted != *r)
        .unwrap_or(list[0]);
    Ok((root, safe_path(root, path)?))
}

/// 限定路径必须位于配置目录内（解析符号链接后依然如此）。
fn safe_path(root: &Path, path: &str) -> Result<PathBuf> {
    let p = PathBuf::from(path);
    if !p.starts_with(root)
        || p == root
        || p.components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        || path.contains('\0')
    {
        bail!("路径必须位于 {} 内", root.display());
    }
    let real_root =
        fs::canonicalize(root).with_context(|| format!("配置目录 {} 不存在", root.display()))?;
    let parent = fs::canonicalize(p.parent().context("路径无效")?).context("父目录不存在")?;
    if !parent.starts_with(&real_root) {
        bail!("路径指向配置目录之外");
    }
    // 目标本身是符号链接（包括悬空链接）时，要求最终目标也在目录内
    if p.symlink_metadata().is_ok() {
        let real = fs::canonicalize(&p).context("无法解析符号链接")?;
        if !real.starts_with(&real_root) {
            bail!("该文件链接到配置目录之外，不允许操作");
        }
        if !real.is_file() {
            bail!("目标不是普通文件");
        }
    }
    Ok(p)
}

fn walk(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() {
            if depth > 0 {
                walk(&path, depth - 1, out);
            }
        } else if out.len() < 2000 {
            // 指向已列出文件的链接（sites-enabled）不重复显示
            let linked = kind.is_symlink() && dir.file_name().is_some_and(|n| n == "sites-enabled");
            if !linked && path.is_file() {
                out.push(path);
            }
        }
    }
}

fn parent_name(p: &Path) -> &str {
    p.parent()
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("")
}

/// sites-enabled 中指向 `target` 的链接
fn enabled_links(root: &Path, target: &Path) -> Vec<PathBuf> {
    let Ok(real) = fs::canonicalize(target) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(root.join("sites-enabled")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_symlink() && fs::canonicalize(p).is_ok_and(|r| r == real))
        .collect()
}

fn enabled_state(root: &Path, server: WebServer, p: &Path) -> Option<bool> {
    if server != WebServer::Nginx {
        return None;
    }
    let name = p.file_name()?.to_str()?;
    match parent_name(p) {
        "sites-available" => Some(!enabled_links(root, p).is_empty()),
        "conf.d" if name.ends_with(".conf") => Some(true),
        "conf.d" if name.ends_with(".conf.disabled") => Some(false),
        _ => None,
    }
}

pub fn files(ctx: &Context, server: WebServer) -> Result<Vec<ConfigFile>> {
    let primary = root(ctx, server);
    if !primary.is_dir() {
        bail!("配置目录 {} 不存在，软件可能未安装", primary.display());
    }
    let mut paths = Vec::new();
    for dir in roots(ctx, server) {
        // 额外目录已经在主目录之内时不重复列出
        if dir != primary && (dir.starts_with(primary) || !dir.is_dir()) {
            continue;
        }
        walk(dir, if dir == primary { 3 } else { 1 }, &mut paths);
    }
    paths.sort();
    paths.dedup();
    Ok(paths
        .into_iter()
        .map(|p| ConfigFile {
            size: p.metadata().map(|m| m.len()).unwrap_or(0),
            enabled: enabled_state(locate_root(ctx, server, &p), server, &p),
            path: p.to_string_lossy().into_owned(),
        })
        .collect())
}

/// 文件所在的配置目录（不做安全校验，只用于判断类型）
fn locate_root<'a>(ctx: &'a Context, server: WebServer, p: &Path) -> &'a Path {
    roots(ctx, server)
        .into_iter()
        .rev()
        .find(|r| p.starts_with(r))
        .unwrap_or_else(|| root(ctx, server))
}

pub fn read(ctx: &Context, server: WebServer, path: &str) -> Result<String> {
    let (_, p) = locate(ctx, server, path)?;
    if p.metadata().context("文件不存在")?.len() > MAX_FILE {
        bail!("文件过大，无法在线编辑");
    }
    String::from_utf8(fs::read(&p)?).map_err(|_| anyhow::anyhow!("不是 UTF-8 文本文件"))
}

enum Saved {
    Missing,
    File(Vec<u8>, u32),
    Link(PathBuf),
}

/// 修改前记录文件状态，便于回滚
struct Snapshot(Vec<(PathBuf, Saved)>);

impl Snapshot {
    fn take(paths: &[PathBuf]) -> Result<Snapshot> {
        let mut items = Vec::new();
        for p in paths {
            let saved = match p.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Saved::Missing,
                Err(e) => return Err(e.into()),
                Ok(m) if m.file_type().is_symlink() => Saved::Link(fs::read_link(p)?),
                Ok(m) => Saved::File(fs::read(p)?, m.permissions().mode() & 0o7777),
            };
            items.push((p.clone(), saved));
        }
        Ok(Snapshot(items))
    }

    fn restore(&self) -> Result<()> {
        for (path, saved) in &self.0 {
            match saved {
                Saved::Missing => remove_if_exists(path)?,
                Saved::File(data, mode) => util::write_atomic(path, data, *mode)?,
                Saved::Link(target) => {
                    remove_if_exists(path)?;
                    symlink(target, path)?;
                }
            }
        }
        Ok(())
    }
}

fn remove_if_exists(p: &Path) -> Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

async fn validate(ctx: &Context, server: WebServer) -> Result<String> {
    let out = match server {
        WebServer::Nginx => exec::run("nginx", &["-t"], DEFAULT_TIMEOUT).await?,
        WebServer::Caddy => {
            let file = ctx.paths.caddy_dir.join("Caddyfile");
            let file = file.to_str().context("路径无效")?;
            let args = ["validate", "--config", file, "--adapter", "caddyfile"];
            exec::run("caddy", &args, DEFAULT_TIMEOUT).await?
        }
    };
    exec::ensure_success("配置校验", &out)?;
    Ok(out.combined())
}

/// 应用修改并校验。若修改前配置是正确的而修改后出错，则回滚。
async fn apply(
    ctx: &Context,
    server: WebServer,
    touched: &[PathBuf],
    change: impl FnOnce() -> Result<()>,
) -> Result<String> {
    let was_valid = validate(ctx, server).await;
    // 软件未安装时直接报错，不做任何修改
    if exec::which(match server {
        WebServer::Nginx => "nginx",
        WebServer::Caddy => "caddy",
    })
    .is_none()
    {
        was_valid?;
        bail!("软件未安装");
    }
    let snapshot = Snapshot::take(touched)?;
    if let Err(e) = change() {
        snapshot.restore().context("回滚失败，请手动检查配置")?;
        return Err(e);
    }
    match validate(ctx, server).await {
        Ok(_) => Ok("配置校验通过".into()),
        Err(e) if was_valid.is_ok() => {
            snapshot.restore().context("回滚失败，请手动检查配置")?;
            Err(e.context("修改已回滚"))
        }
        // 原配置本就有错时保留修改，以便逐个修复
        Err(e) => Ok(format!(
            "已保存，但配置校验仍未通过（修改前就存在错误），暂不要重载服务：\n{e}"
        )),
    }
}

async fn reload(server: WebServer) -> Result<String> {
    super::system::control(server.service(), ServiceAction::Reload).await
}

pub async fn write(
    ctx: &Context,
    server: WebServer,
    path: &str,
    content: &str,
    do_reload: bool,
) -> Result<String> {
    replace(ctx, server, path, content, do_reload, |_| true).await
}

/// 同 [`write`]，但仅当现有内容满足 `unchanged` 时写入（在同一把锁内判断）
pub async fn replace(
    ctx: &Context,
    server: WebServer,
    path: &str,
    content: &str,
    do_reload: bool,
    unchanged: impl FnOnce(&str) -> bool,
) -> Result<String> {
    if content.len() as u64 > MAX_FILE {
        bail!("内容过大");
    }
    let _lock = ctx.web_lock.lock().await;
    let (_, p) = locate(ctx, server, path)?;
    // 写入链接指向的实际文件，保留链接本身
    let target = if p.is_symlink() {
        fs::canonicalize(&p)?
    } else {
        p
    };
    let mode = target
        .metadata()
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    if !unchanged(&fs::read_to_string(&target).unwrap_or_default()) {
        bail!("配置文件已被其他操作修改，请刷新后重试");
    }
    let mut msg = apply(ctx, server, std::slice::from_ref(&target), || {
        util::write_atomic(&target, content.as_bytes(), mode)
    })
    .await?;
    if do_reload && msg == "配置校验通过" {
        match reload(server).await {
            Ok(_) => msg.push_str("，服务已重载"),
            Err(e) => bail!("配置已保存并通过校验，但重载失败：{e}"),
        }
    }
    Ok(msg)
}

pub async fn delete(ctx: &Context, server: WebServer, path: &str) -> Result<String> {
    let _lock = ctx.web_lock.lock().await;
    let (root, p) = locate(ctx, server, path)?;
    if p == root.join("nginx.conf") || p == root.join("Caddyfile") {
        bail!("不允许删除主配置文件");
    }
    p.symlink_metadata().context("文件不存在")?;
    let mut touched = enabled_links(root, &p);
    touched.retain(|l| l != &p);
    touched.push(p);
    let msg = apply(ctx, server, &touched.clone(), || {
        touched.iter().try_for_each(|f| remove_if_exists(f))
    })
    .await?;
    Ok(format!("已删除。{msg}"))
}

pub async fn set_enabled(ctx: &Context, path: &str, enabled: bool) -> Result<String> {
    let server = WebServer::Nginx;
    let _lock = ctx.web_lock.lock().await;
    let (root, p) = locate(ctx, server, path)?;
    if !p.is_file() {
        bail!("文件不存在");
    }
    let state = enabled_state(root, server, &p).context("该文件不支持启用/禁用")?;
    if state == enabled {
        return Ok("状态未变化".into());
    }
    let name = p
        .file_name()
        .and_then(|n| n.to_str())
        .context("文件名无效")?;
    let msg = if parent_name(&p) == "sites-available" {
        if enabled {
            let dir = root.join("sites-enabled");
            fs::create_dir_all(&dir)?;
            let link = dir.join(name);
            if link.symlink_metadata().is_ok() {
                bail!("{} 已存在", link.display());
            }
            apply(ctx, server, std::slice::from_ref(&link), || {
                Ok(symlink(&p, &link)?)
            })
            .await?
        } else {
            let links = enabled_links(root, &p);
            apply(ctx, server, &links, || {
                links.iter().try_for_each(|l| remove_if_exists(l))
            })
            .await?
        }
    } else {
        let renamed = if enabled {
            p.with_file_name(name.trim_end_matches(".disabled"))
        } else {
            p.with_file_name(format!("{name}.disabled"))
        };
        if renamed.symlink_metadata().is_ok() {
            bail!("{} 已存在", renamed.display());
        }
        apply(ctx, server, &[p.clone(), renamed.clone()], || {
            Ok(fs::rename(&p, &renamed)?)
        })
        .await?
    };
    Ok(format!(
        "已{}。{msg}（重载服务后生效）",
        if enabled { "启用" } else { "禁用" }
    ))
}

/// 拒绝任何可能跳出配置语法的字符
fn check_token(what: &str, s: &str, extra: &str) -> Result<()> {
    let ok = !s.is_empty()
        && s.len() <= 255
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c));
    if !ok {
        bail!("{what}包含不允许的字符: {s:?}");
    }
    Ok(())
}

fn render_site(server: WebServer, site: &SiteSpec) -> Result<String> {
    util::check_name("站点名称", &site.name, "_.-", 64)?;
    let domains: Vec<&str> = site.domains.split_whitespace().collect();
    if domains.is_empty() {
        bail!("请填写域名");
    }
    for d in &domains {
        check_token("域名", d, ".-_*:")?;
    }
    match &site.kind {
        SiteKind::Static { root } => {
            check_token("网站目录", root, "/._-")?;
            if !root.starts_with('/') {
                bail!("网站目录必须是绝对路径");
            }
        }
        SiteKind::Proxy { upstream } => {
            check_token("上游地址", upstream, "/._-:[]")?;
            if !(upstream.starts_with("http://") || upstream.starts_with("https://")) {
                bail!("上游地址需以 http:// 或 https:// 开头");
            }
        }
    }
    let tls = match (&site.tls_cert, &site.tls_key) {
        (Some(c), Some(k)) => {
            check_token("证书路径", c, "/._-")?;
            check_token("私钥路径", k, "/._-")?;
            Some((c, k))
        }
        (None, None) => None,
        _ => bail!("证书和私钥路径需要同时填写"),
    };

    Ok(match server {
        WebServer::Nginx => {
            let names = domains.join(" ");
            let mut s = String::from("# 由 opsd 生成\n");
            if tls.is_some() {
                s.push_str(&format!(
                    "server {{\n    listen 80;\n    listen [::]:80;\n    server_name {names};\n    return 301 https://$host$request_uri;\n}}\n\n"
                ));
            }
            s.push_str("server {\n");
            if let Some((c, k)) = tls {
                s.push_str(&format!(
                    "    listen 443 ssl;\n    listen [::]:443 ssl;\n    ssl_certificate {c};\n    ssl_certificate_key {k};\n    ssl_protocols TLSv1.2 TLSv1.3;\n"
                ));
            } else {
                s.push_str("    listen 80;\n    listen [::]:80;\n");
            }
            s.push_str(&format!("    server_name {names};\n\n"));
            match &site.kind {
                SiteKind::Static { root } => s.push_str(&format!(
                    "    root {root};\n    index index.html index.htm;\n\n    location / {{\n        try_files $uri $uri/ =404;\n    }}\n"
                )),
                SiteKind::Proxy { upstream } => s.push_str(&format!(
                    "    location / {{\n        proxy_pass {upstream};\n        proxy_http_version 1.1;\n        proxy_set_header Host $host;\n        proxy_set_header X-Real-IP $remote_addr;\n        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n        proxy_set_header X-Forwarded-Proto $scheme;\n        proxy_set_header Upgrade $http_upgrade;\n        proxy_set_header Connection $http_connection;\n    }}\n"
                )),
            }
            s.push_str("}\n");
            s
        }
        WebServer::Caddy => {
            if tls.is_some() {
                bail!("Caddy 自动管理证书，无需填写证书路径");
            }
            let body = match &site.kind {
                SiteKind::Static { root } => format!("    root * {root}\n    file_server\n"),
                SiteKind::Proxy { upstream } => format!("    reverse_proxy {upstream}\n"),
            };
            format!("# 由 opsd 生成\n{} {{\n{body}}}\n", domains.join(", "))
        }
    })
}

pub async fn create_site(ctx: &Context, server: WebServer, site: &SiteSpec) -> Result<String> {
    let content = render_site(server, site)?;
    let _lock = ctx.web_lock.lock().await;
    let root = root(ctx, server);
    if !root.is_dir() {
        bail!("配置目录 {} 不存在", root.display());
    }
    let available = root.join("sites-available");
    let (file, link) = match server {
        WebServer::Nginx if available.is_dir() => {
            let name = format!("{}.conf", site.name);
            (
                available.join(&name),
                Some(root.join("sites-enabled").join(name)),
            )
        }
        // 宝塔只包含自己的 vhost 目录，新站点放在那里才会生效
        WebServer::Nginx
            if ctx
                .paths
                .nginx_extra_dirs
                .first()
                .is_some_and(|d| d.is_dir()) =>
        {
            (
                ctx.paths.nginx_extra_dirs[0].join(format!("{}.conf", site.name)),
                None,
            )
        }
        WebServer::Nginx => (
            root.join("conf.d").join(format!("{}.conf", site.name)),
            None,
        ),
        WebServer::Caddy => (
            root.join("conf.d").join(format!("{}.caddy", site.name)),
            None,
        ),
    };
    for p in std::iter::once(&file).chain(link.as_ref()) {
        if p.symlink_metadata().is_ok() {
            bail!("{} 已存在", p.display());
        }
        fs::create_dir_all(p.parent().context("路径无效")?)?;
    }
    let caddyfile = root.join("Caddyfile");
    let mut touched = vec![file.clone()];
    touched.extend(link.clone());
    if server == WebServer::Caddy {
        touched.push(caddyfile.clone());
    }
    // 默认建站目录下的网站目录不存在时自动创建
    if let SiteKind::Static { root } = &site.kind {
        let root = Path::new(root);
        let base = super::settings::site_dir(&ctx.paths)?;
        let inside = root.starts_with(&base)
            && root != base
            && !root.components().any(|c| c == Component::ParentDir);
        if inside && !root.exists() {
            fs::create_dir_all(root)
                .with_context(|| format!("创建网站目录 {} 失败", root.display()))?;
            fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
        }
    }
    let msg = apply(ctx, server, &touched, || {
        util::write_atomic(&file, content.as_bytes(), 0o644)?;
        if let Some(link) = &link {
            symlink(&file, link)?;
        }
        if server == WebServer::Caddy {
            let mut main = fs::read_to_string(&caddyfile).unwrap_or_default();
            if !main.lines().any(|l| l.trim() == "import conf.d/*.caddy") {
                if !main.is_empty() && !main.ends_with('\n') {
                    main.push('\n');
                }
                main.push_str("import conf.d/*.caddy\n");
                util::write_atomic(&caddyfile, main.as_bytes(), 0o644)?;
            }
        }
        Ok(())
    })
    .await?;
    Ok(format!(
        "已创建 {}。{msg}（重载服务后生效）",
        file.display()
    ))
}

pub async fn test(ctx: &Context, server: WebServer) -> Result<String> {
    validate(ctx, server).await
}

pub async fn logs(ctx: &Context, server: WebServer, lines: u32) -> Result<String> {
    match server {
        WebServer::Nginx => {
            let mut out = String::new();
            for name in ["error.log", "access.log"] {
                let path = ctx.paths.nginx_log_dir.join(name);
                let body = util::tail_file(&path, lines).unwrap_or_else(|e| e.to_string());
                out.push_str(&format!("===== {} =====\n{body}\n\n", path.display()));
            }
            Ok(out)
        }
        WebServer::Caddy => {
            let n = lines.clamp(1, 5000).to_string();
            let args = ["-u", "caddy", "-n", n.as_str(), "--no-pager"];
            Ok(exec::check("journalctl", &args, DEFAULT_TIMEOUT)
                .await?
                .combined())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("opsd-web-{}", util::random_hex(6).unwrap()));
        fs::create_dir_all(d.join("conf.d")).unwrap();
        fs::canonicalize(d).unwrap()
    }

    #[test]
    fn path_confinement() {
        let root = tmp();
        let ok = root.join("conf.d/a.conf");
        assert!(safe_path(&root, ok.to_str().unwrap()).is_ok());
        for bad in [
            "/etc/passwd".to_string(),
            format!("{}/../x", root.display()),
            format!("{}/conf.d/../../x", root.display()),
            root.display().to_string(),
        ] {
            assert!(safe_path(&root, &bad).is_err(), "{bad}");
        }
        // 指向外部的链接、悬空链接、指向外部目录的链接都必须拒绝
        symlink("/etc/hosts", root.join("conf.d/out")).unwrap();
        symlink("/nonexistent/x", root.join("conf.d/dangling")).unwrap();
        symlink("/tmp", root.join("dir")).unwrap();
        for bad in ["conf.d/out", "conf.d/dangling", "dir/x"] {
            let p = root.join(bad);
            assert!(safe_path(&root, p.to_str().unwrap()).is_err(), "{bad}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn extra_config_directories_are_listed_and_confined() {
        let main = tmp();
        let vhost = tmp();
        fs::write(main.join("nginx.conf"), "events {}\n").unwrap();
        fs::write(
            vhost.join("a.test.conf"),
            "server { server_name a.test; }\n",
        )
        .unwrap();
        let ctx = Context::new(crate::config::Paths {
            nginx_dir: main.clone(),
            nginx_extra_dirs: vec![vhost.clone()],
            ..crate::config::Paths::default()
        });
        let listed: Vec<String> = files(&ctx, WebServer::Nginx)
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert!(listed.contains(&main.join("nginx.conf").display().to_string()));
        let site = vhost.join("a.test.conf").display().to_string();
        assert!(listed.contains(&site));
        // 额外目录里的文件可以读，并且它所在的目录就是它的“根”
        assert!(read(&ctx, WebServer::Nginx, &site)
            .unwrap()
            .contains("a.test"));
        let (root, _) = locate(&ctx, WebServer::Nginx, &site).unwrap();
        assert_eq!(root, vhost.as_path());
        // 两个目录之外的路径仍然拒绝
        assert!(locate(&ctx, WebServer::Nginx, "/etc/passwd").is_err());
        assert!(read(&ctx, WebServer::Nginx, "/etc/hosts").is_err());
        // 站点目录在主配置目录之内时不重复列出
        let inner = main.join("vhost");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("b.conf"), "server {}\n").unwrap();
        let ctx = Context::new(crate::config::Paths {
            nginx_dir: main.clone(),
            nginx_extra_dirs: vec![inner.clone()],
            ..crate::config::Paths::default()
        });
        let all = files(&ctx, WebServer::Nginx).unwrap();
        let inner_hits = all
            .iter()
            .filter(|f| f.path.ends_with("vhost/b.conf"))
            .count();
        assert_eq!(inner_hits, 1);
        fs::remove_dir_all(main).unwrap();
        fs::remove_dir_all(vhost).unwrap();
    }

    #[test]
    fn snapshot_restores() {
        let root = tmp();
        let (a, b, c) = (root.join("a"), root.join("b"), root.join("c"));
        fs::write(&a, "old").unwrap();
        symlink(&a, &c).unwrap();
        let snap = Snapshot::take(&[a.clone(), b.clone(), c.clone()]).unwrap();
        fs::write(&a, "new").unwrap();
        fs::write(&b, "created").unwrap();
        fs::remove_file(&c).unwrap();
        snap.restore().unwrap();
        assert_eq!(fs::read_to_string(&a).unwrap(), "old");
        assert!(!b.exists());
        assert!(c.is_symlink());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn site_injection_rejected() {
        let mut site = SiteSpec {
            name: "demo".into(),
            domains: "example.com www.example.com".into(),
            kind: SiteKind::Proxy {
                upstream: "http://127.0.0.1:3000".into(),
            },
            tls_cert: None,
            tls_key: None,
        };
        assert!(render_site(WebServer::Nginx, &site)
            .unwrap()
            .contains("proxy_pass http://127.0.0.1:3000;"));
        assert!(render_site(WebServer::Caddy, &site)
            .unwrap()
            .contains("example.com, www.example.com {"));
        site.domains = "a.com; include /etc/passwd".into();
        assert!(render_site(WebServer::Nginx, &site).is_err());
        site.domains = "a.com".into();
        site.kind = SiteKind::Static {
            root: "/srv/x;}".into(),
        };
        assert!(render_site(WebServer::Nginx, &site).is_err());
    }
}
