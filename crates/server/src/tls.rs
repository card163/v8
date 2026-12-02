use crate::util;
use anyhow::{Context, Result};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;

pub fn generate(cert_path: &Path, key_path: &Path, names: Vec<String>) -> Result<()> {
    let ck = rcgen::generate_simple_self_signed(names).context("生成证书失败")?;
    for p in [cert_path, key_path] {
        util::ensure_dir(p.parent().context("证书路径无效")?, 0o700)?;
    }
    util::write_atomic(key_path, ck.signing_key.serialize_pem().as_bytes(), 0o600)?;
    util::write_atomic(cert_path, ck.cert.pem().as_bytes(), 0o644)
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let certs: Vec<_> = CertificateDer::pem_file_iter(path)
        .with_context(|| format!("读取证书 {} 失败", path.display()))?
        .collect::<std::result::Result<_, _>>()
        .context("证书格式错误")?;
    anyhow::ensure!(!certs.is_empty(), "证书文件为空");
    Ok(certs)
}

/// 叶子证书 DER 的 SHA-256，格式 `AA:BB:...`
pub fn fingerprint(cert_path: &Path) -> Result<String> {
    let certs = load_certs(cert_path)?;
    Ok(Sha256::digest(certs[0].as_ref())
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":"))
}

/// 仅启用 TLS 1.3。
pub fn server_config(cert_path: &Path, key_path: &Path) -> Result<Arc<rustls::ServerConfig>> {
    let certs = load_certs(cert_path)?;
    let key = PrivateKeyDer::from_pem_file(key_path).context("读取私钥失败")?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("证书与私钥不匹配")?;
    cfg.alpn_protocols = vec![ops_proto::ALPN.to_vec()];
    Ok(Arc::new(cfg))
}
