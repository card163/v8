//! SSL 证书：查看有效期、自签、上传、通过 certbot 申请与续期。

use super::Context;
use crate::exec::{self, LONG_TIMEOUT};
use crate::util;
use anyhow::{bail, Context as _, Result};
use ops_proto::{CertInfo, CertSource};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use std::fs;
use std::path::{Path, PathBuf};
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::{FromDer, X509Certificate};

const DEPLOY_HOOK: &str = "systemctl reload nginx 2>/dev/null || true";

fn parse(path: &Path, key: PathBuf, name: String, source: CertSource) -> Result<CertInfo> {
    let der = CertificateDer::from_pem_file(path).context("证书格式错误")?;
    let (_, cert) =
        X509Certificate::from_der(der.as_ref()).map_err(|e| anyhow::anyhow!("解析失败: {e}"))?;
    let mut domains = Vec::new();
    if let Ok(Some(san)) = cert.subject_alternative_name() {
        for n in &san.value.general_names {
            match n {
                GeneralName::DNSName(d) => domains.push(d.to_string()),
                GeneralName::IPAddress(b) => {
                    if let Ok(v4) = <[u8; 4]>::try_from(*b) {
                        domains.push(std::net::Ipv4Addr::from(v4).to_string());
                    } else if let Ok(v6) = <[u8; 16]>::try_from(*b) {
                        domains.push(std::net::Ipv6Addr::from(v6).to_string());
                    }
                }
                _ => {}
            }
        }
    }
    let not_after = cert.validity().not_after;
    Ok(CertInfo {
        name,
        source,
        cert_path: path.to_string_lossy().into_owned(),
        key_path: key.to_string_lossy().into_owned(),
        domains,
        issuer: cert.issuer().to_string(),
        not_after: not_after.to_string(),
        days_left: (not_after.timestamp() - util::unix_now()).div_euclid(86400),
    })
}

/// 证书剩余天数；读不到或格式错误时返回 `None`
pub fn days_left(cert: &Path) -> Option<i64> {
    parse(cert, PathBuf::new(), String::new(), CertSource::Local)
        .ok()
        .map(|c| c.days_left)
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect()
}

fn dir_name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// 配置文本里 `ssl_certificate` / `ssl_certificate_key` 的路径，按出现顺序两两配对
fn referenced_pairs(content: &str) -> Vec<(PathBuf, PathBuf)> {
    let mut pairs = Vec::new();
    let mut cert: Option<PathBuf> = None;
    for line in content.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let mut words = line.trim_end_matches(';').split_whitespace();
        let (Some(directive), Some(path)) = (words.next(), words.next()) else {
            continue;
        };
        let path = path.trim_matches(|c| c == '"' || c == '\'');
        if !path.starts_with('/') || path.contains('$') {
            continue;
        }
        match directive {
            "ssl_certificate" => cert = Some(PathBuf::from(path)),
            "ssl_certificate_key" => {
                if let Some(c) = cert.take() {
                    pairs.push((c, PathBuf::from(path)));
                }
            }
            _ => {}
        }
    }
    pairs
}

/// Nginx 站点配置引用的证书，证书文件可以放在任何位置
fn site_certs(ctx: &Context, known: &[CertInfo]) -> Vec<CertInfo> {
    let mut found: Vec<CertInfo> = Vec::new();
    let Ok(files) = super::web::files(ctx, ops_proto::WebServer::Nginx) else {
        return found;
    };
    for file in files {
        let Ok(content) = super::web::read(ctx, ops_proto::WebServer::Nginx, &file.path) else {
            continue;
        };
        for (cert, key) in referenced_pairs(&content) {
            let text = cert.to_string_lossy().into_owned();
            // 系统自带的测试证书（snakeoil）不算
            if text.contains("snakeoil") || known.iter().chain(&found).any(|c| c.cert_path == text)
            {
                continue;
            }
            let name = cert
                .parent()
                .map(dir_name)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| text.clone());
            if let Ok(info) = parse(&cert, key, name, CertSource::Site) {
                found.push(info);
            }
        }
    }
    found
}

pub fn list(ctx: &Context) -> Result<Vec<CertInfo>> {
    let mut found = Vec::new();
    let sources = [
        (ctx.paths.cert_dir.clone(), CertSource::Local),
        (
            ctx.paths.letsencrypt_dir.join("live"),
            CertSource::LetsEncrypt,
        ),
    ];
    for (base, source) in sources {
        for d in subdirs(&base) {
            let cert = d.join("fullchain.pem");
            if let Ok(info) = parse(&cert, d.join("privkey.pem"), dir_name(&d), source) {
                found.push(info);
            }
        }
    }
    // 宝塔面板：<证书目录>/<域名>/{fullchain,privkey}.pem
    if let Some(panel) = &ctx.paths.panel_cert_dir {
        for d in subdirs(panel) {
            let cert = d.join("fullchain.pem");
            if let Ok(info) = parse(
                &cert,
                d.join("privkey.pem"),
                dir_name(&d),
                CertSource::Panel,
            ) {
                found.push(info);
            }
        }
    }
    // Caddy: certificates/<签发机构>/<域名>/<域名>.crt
    for issuer in subdirs(&ctx.paths.caddy_data_dir.join("certificates")) {
        for d in subdirs(&issuer) {
            let name = dir_name(&d);
            let cert = d.join(format!("{name}.crt"));
            let key = d.join(format!("{name}.key"));
            if let Ok(info) = parse(&cert, key, name, CertSource::Caddy) {
                found.push(info);
            }
        }
    }
    let referenced = site_certs(ctx, &found);
    found.extend(referenced);
    found.sort_by_key(|c| c.days_left);
    Ok(found)
}

fn check_domain(d: &str) -> Result<()> {
    let ok = !d.is_empty()
        && d.len() <= 253
        && !d.starts_with('-')
        && d.chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-*:_".contains(c));
    if !ok {
        bail!("域名无效: {d:?}");
    }
    Ok(())
}

/// 写入新的本地证书目录（不覆盖已有证书）
fn store(ctx: &Context, name: &str, cert: &str, key: &str) -> Result<String> {
    util::check_name("证书名称", name, "_.-", 64)?;
    let dir = ctx.paths.cert_dir.join(name);
    if dir.exists() {
        bail!("证书 {name} 已存在，请先删除或换一个名称");
    }
    util::ensure_dir(&dir, 0o755)?;
    let result = util::write_atomic(&dir.join("privkey.pem"), key.as_bytes(), 0o600)
        .and_then(|_| util::write_atomic(&dir.join("fullchain.pem"), cert.as_bytes(), 0o644));
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }
    Ok(format!(
        "证书已保存\n证书: {0}/fullchain.pem\n私钥: {0}/privkey.pem",
        dir.display()
    ))
}

pub fn self_signed(ctx: &Context, name: &str, domains: &[String], days: u32) -> Result<String> {
    if domains.is_empty() {
        bail!("请填写域名或 IP");
    }
    domains.iter().try_for_each(|d| check_domain(d))?;
    if !(1..=3650).contains(&days) {
        bail!("有效期需在 1-3650 天之间");
    }
    let mut params = rcgen::CertificateParams::new(domains.to_vec())?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, domains[0].clone());
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(days.into());
    let key = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key)?;
    store(ctx, name, &cert.pem(), &key.serialize_pem())
}

/// 校验证书链与私钥格式正确且互相匹配
fn validate(cert_pem: &str, key_pem: &str) -> Result<()> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<std::result::Result<_, _>>()
        .context("证书格式错误")?;
    if certs.is_empty() {
        bail!("未找到证书内容");
    }
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).context("私钥格式错误")?;
    let provider = rustls::crypto::ring::default_provider();
    rustls::sign::CertifiedKey::from_der(certs, key, &provider)
        .context("证书与私钥不匹配或算法不受支持")?;
    Ok(())
}

pub fn upload(ctx: &Context, name: &str, cert_pem: &str, key_pem: &str) -> Result<String> {
    validate(cert_pem, key_pem)?;
    store(ctx, name, cert_pem, key_pem)
}

/// 保存某个站点专用的自备证书，已有同名证书会被替换。返回 (证书路径, 私钥路径)。
pub fn save_site_cert(
    ctx: &Context,
    name: &str,
    cert_pem: &str,
    key_pem: &str,
) -> Result<(String, String)> {
    util::check_name("证书名称", name, "_.-", 64)?;
    validate(cert_pem, key_pem)?;
    let dir = ctx.paths.cert_dir.join(name);
    util::ensure_dir(&dir, 0o755)?;
    let (cert, key) = (dir.join("fullchain.pem"), dir.join("privkey.pem"));
    util::write_atomic(&key, key_pem.as_bytes(), 0o600)?;
    util::write_atomic(&cert, cert_pem.as_bytes(), 0o644)?;
    Ok((
        cert.to_string_lossy().into_owned(),
        key.to_string_lossy().into_owned(),
    ))
}

fn referenced_by(dir: &Path, needle: &str, depth: u32) -> Option<PathBuf> {
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if depth > 0 {
                if let Some(hit) = referenced_by(&p, needle, depth - 1) {
                    return Some(hit);
                }
            }
        } else if fs::read_to_string(&p).is_ok_and(|s| {
            s.lines()
                .any(|l| !l.trim_start().starts_with('#') && l.contains(needle))
        }) {
            return Some(p);
        }
    }
    None
}

pub async fn delete(ctx: &Context, name: &str, source: CertSource) -> Result<String> {
    util::check_name("证书名称", name, "_.-", 253)?;
    let base = match source {
        CertSource::Local => ctx.paths.cert_dir.clone(),
        CertSource::LetsEncrypt => ctx.paths.letsencrypt_dir.join("live"),
        CertSource::Caddy => bail!("Caddy 证书由 Caddy 自动管理，不支持删除"),
        CertSource::Panel => bail!("该证书由宝塔面板管理，请在宝塔面板中删除"),
        CertSource::Site => bail!("该证书文件由站点配置引用，请手动处理证书文件"),
    };
    let dir = base.join(name);
    if !dir.is_dir() {
        bail!("证书不存在");
    }
    // 删除正在使用的证书会导致 Nginx 无法启动
    let needle = format!("{}/", dir.display());
    for conf in [&ctx.paths.nginx_dir, &ctx.paths.caddy_dir] {
        if let Some(file) = referenced_by(conf, &needle, 3) {
            bail!("证书仍被 {} 引用，请先修改该配置", file.display());
        }
    }
    if source == CertSource::LetsEncrypt {
        let args = ["delete", "--non-interactive", "--cert-name", name];
        exec::check("certbot", &args, LONG_TIMEOUT).await?;
    } else {
        fs::remove_dir_all(&dir)?;
    }
    Ok(format!("已删除证书 {name}"))
}

fn issue_args(
    domains: &[String],
    email: &str,
    webroot: Option<&str>,
    staging: bool,
) -> Result<Vec<String>> {
    if domains.is_empty() {
        bail!("请填写域名");
    }
    let email_ok = email.contains('@')
        && !email.starts_with('-')
        && email.len() <= 254
        && !email.chars().any(|c| c.is_whitespace() || c.is_control());
    if !email_ok {
        bail!("邮箱无效");
    }
    let mut args: Vec<String> = [
        "certonly",
        "--non-interactive",
        "--agree-tos",
        "--keep-until-expiring",
        "--deploy-hook",
        DEPLOY_HOOK,
        "--email",
        email,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    match webroot {
        Some(root) => {
            if !Path::new(root).is_absolute() || !Path::new(root).is_dir() {
                bail!("网站根目录不存在: {root}");
            }
            args.extend(["--webroot".into(), "--webroot-path".into(), root.into()]);
        }
        None => args.push("--standalone".into()),
    }
    if staging {
        args.push("--staging".into());
    }
    for d in domains {
        check_domain(d)?;
        if d.contains('*') {
            bail!("泛域名证书需要 DNS 验证，暂不支持");
        }
        args.extend(["--domain".into(), d.clone()]);
    }
    Ok(args)
}

fn certbot_installed() -> Result<()> {
    if exec::which("certbot").is_none() {
        bail!("服务器未安装 certbot，请先在“软件管理”中安装 Certbot");
    }
    Ok(())
}

pub async fn issue(
    domains: &[String],
    email: &str,
    webroot: Option<&str>,
    staging: bool,
) -> Result<String> {
    let args = issue_args(domains, email, webroot, staging)?;
    certbot_installed()?;
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = exec::check("certbot", &refs, LONG_TIMEOUT).await?;
    Ok(util::last_lines(&out.combined(), 30))
}

pub async fn renew() -> Result<String> {
    certbot_installed()?;
    let out = exec::check("certbot", &["renew", "--non-interactive"], LONG_TIMEOUT).await?;
    Ok(util::last_lines(&out.combined(), 40))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Paths;

    #[tokio::test]
    async fn self_signed_upload_list_delete() {
        let tmp = std::env::temp_dir().join(format!("opsd-cert-{}", util::random_hex(6).unwrap()));
        let ctx = Context::new(Paths {
            cert_dir: tmp.join("certs"),
            letsencrypt_dir: tmp.join("le"),
            caddy_data_dir: tmp.join("caddy"),
            nginx_dir: tmp.join("nginx"),
            caddy_dir: tmp.join("caddyconf"),
            ..Paths::default()
        });
        fs::create_dir_all(&ctx.paths.cert_dir).unwrap();
        let domains = vec!["example.test".to_string(), "10.0.0.1".to_string()];
        self_signed(&ctx, "demo", &domains, 30).unwrap();
        assert!(self_signed(&ctx, "demo", &domains, 30).is_err());
        let all = list(&ctx).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].domains, domains);
        assert!((28..=30).contains(&all[0].days_left));

        let cert = fs::read_to_string(&all[0].cert_path).unwrap();
        let key = fs::read_to_string(&all[0].key_path).unwrap();
        upload(&ctx, "copy", &cert, &key).unwrap();
        let other = rcgen::KeyPair::generate().unwrap().serialize_pem();
        assert!(upload(&ctx, "bad", &cert, &other).is_err());

        fs::create_dir_all(&ctx.paths.nginx_dir).unwrap();
        let conf = ctx.paths.nginx_dir.join("a.conf");
        fs::write(&conf, format!("ssl_certificate {};", all[0].cert_path)).unwrap();
        assert!(delete(&ctx, "demo", CertSource::Local).await.is_err());
        delete(&ctx, "copy", CertSource::Local).await.unwrap();
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn site_certificate_is_validated_and_replaced() {
        let tmp = std::env::temp_dir().join(format!("opsd-site-{}", util::random_hex(6).unwrap()));
        let ctx = Context::new(Paths {
            cert_dir: tmp.join("certs"),
            ..Paths::default()
        });
        let domains = vec!["a.test".to_string()];
        self_signed(&ctx, "src", &domains, 30).unwrap();
        let cert = fs::read_to_string(ctx.paths.cert_dir.join("src/fullchain.pem")).unwrap();
        let key = fs::read_to_string(ctx.paths.cert_dir.join("src/privkey.pem")).unwrap();
        let other = rcgen::KeyPair::generate().unwrap().serialize_pem();
        assert!(save_site_cert(&ctx, "site-a", &cert, &other).is_err());
        assert!(!ctx.paths.cert_dir.join("site-a").exists());
        let (c, k) = save_site_cert(&ctx, "site-a", &cert, &key).unwrap();
        assert!(c.ends_with("site-a/fullchain.pem") && k.ends_with("site-a/privkey.pem"));
        // 再次保存会替换
        save_site_cert(&ctx, "site-a", &cert, &key).unwrap();
        fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn panel_certificates_are_listed_read_only() {
        let tmp = std::env::temp_dir().join(format!("opsd-panel-{}", util::random_hex(6).unwrap()));
        let site = tmp.join("panel/example.test");
        fs::create_dir_all(&site).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let params = rcgen::CertificateParams::new(vec!["example.test".to_string()]).unwrap();
        let cert = params.self_signed(&key).unwrap();
        fs::write(site.join("fullchain.pem"), cert.pem()).unwrap();
        fs::write(site.join("privkey.pem"), key.serialize_pem()).unwrap();
        let ctx = Context::new(Paths {
            cert_dir: tmp.join("certs"),
            letsencrypt_dir: tmp.join("le"),
            caddy_data_dir: tmp.join("caddy"),
            panel_cert_dir: Some(tmp.join("panel")),
            ..Paths::default()
        });
        let all = list(&ctx).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].source, CertSource::Panel);
        assert_eq!(all[0].domains, ["example.test"]);
        assert!(delete(&ctx, "example.test", CertSource::Panel)
            .await
            .is_err());
        assert!(site.join("fullchain.pem").exists());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn certificates_referenced_by_nginx_sites_are_listed() {
        let tmp =
            std::env::temp_dir().join(format!("opsd-site-cert-{}", util::random_hex(6).unwrap()));
        let ssl = tmp.join("ssl/renzehealth");
        let conf = tmp.join("nginx");
        fs::create_dir_all(&ssl).unwrap();
        fs::create_dir_all(&conf).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let params =
            rcgen::CertificateParams::new(vec!["meeting.example.test".to_string()]).unwrap();
        let cert = params.self_signed(&key).unwrap();
        fs::write(ssl.join("fullchain.pem"), cert.pem()).unwrap();
        fs::write(ssl.join("privkey.pem"), key.serialize_pem()).unwrap();
        fs::write(
            conf.join("meeting.conf"),
            format!(
                "server {{\n  listen 443 ssl;\n  ssl_certificate {0}/fullchain.pem;\n  ssl_certificate_key {0}/privkey.pem;\n  # ssl_certificate /nope.pem;\n}}\nserver {{\n  ssl_certificate /etc/ssl/certs/ssl-cert-snakeoil.pem;\n  ssl_certificate_key /etc/ssl/private/ssl-cert-snakeoil.key;\n}}\n",
                ssl.display()
            ),
        )
        .unwrap();
        let ctx = Context::new(Paths {
            cert_dir: tmp.join("certs"),
            letsencrypt_dir: tmp.join("le"),
            caddy_data_dir: tmp.join("caddy"),
            nginx_dir: conf.clone(),
            ..Paths::default()
        });
        let all = list(&ctx).unwrap();
        assert_eq!(all.len(), 1, "{all:?}");
        assert_eq!(all[0].source, CertSource::Site);
        assert_eq!(all[0].name, "renzehealth");
        assert_eq!(all[0].domains, ["meeting.example.test"]);
        // 同一个文件被多个站点引用也只列一次
        fs::write(
            conf.join("b.conf"),
            fs::read_to_string(conf.join("meeting.conf")).unwrap(),
        )
        .unwrap();
        assert_eq!(list(&ctx).unwrap().len(), 1);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert!(rt
            .block_on(delete(&ctx, "renzehealth", CertSource::Site))
            .is_err());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn certbot_arguments() {
        let d = vec!["a.example.com".to_string()];
        let args = issue_args(&d, "ops@example.com", None, true).unwrap();
        assert!(args.contains(&"--standalone".to_string()));
        assert!(args.contains(&"--staging".to_string()));
        assert!(issue_args(&d, "--bad@x", None, false).is_err());
        assert!(issue_args(&["--pre-hook=x".into()], "a@b.c", None, false).is_err());
    }
}
