//! 加密保存登录密码：总密码经 Argon2id 派生密钥，用 ChaCha20-Poly1305 加密每条密码。
//! 磁盘上只有盐、校验串与密文，总密码与密钥只留在内存里；每次启动输入一次总密码解锁。

use anyhow::{anyhow, bail, Context, Result};
use argon2::Argon2;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    ChaCha20Poly1305,
};
use ops_client::i18n::tr;
use ops_client::tf;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const CHECK: &[u8] = b"ops-vault-v1";

#[derive(Default, Serialize, Deserialize)]
struct File {
    /// Argon2 盐（base64），空表示尚未设置总密码
    #[serde(default)]
    salt: String,
    /// 用密钥加密的校验串，用来判断总密码是否正确
    #[serde(default)]
    check: String,
    #[serde(default)]
    entries: BTreeMap<String, String>,
}

#[derive(Default)]
pub struct Vault {
    file: File,
    key: Option<[u8; 32]>,
}

fn id(address: &str, username: &str) -> String {
    format!("{}\n{}", username.trim(), address.trim())
}

fn derive(master: &str, salt: &[u8]) -> Result<[u8; 32]> {
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(master.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow!("{e}"))?;
    Ok(key)
}

fn seal(key: &[u8; 32], plain: &[u8]) -> Result<String> {
    let cipher = ChaCha20Poly1305::new_from_slice(key).map_err(|e| anyhow!("{e}"))?;
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|e| anyhow!(tf!("系统随机数不可用: {}", e)))?;
    let ct = cipher
        .encrypt((&nonce).into(), plain)
        .map_err(|e| anyhow!("{e}"))?;
    let mut out = nonce.to_vec();
    out.extend(ct);
    Ok(B64.encode(out))
}

fn open(key: &[u8; 32], text: &str) -> Result<Vec<u8>> {
    let data = B64.decode(text)?;
    if data.len() < 12 {
        bail!("{}", tr("数据损坏"));
    }
    let (nonce, ct) = data.split_at(12);
    let cipher = ChaCha20Poly1305::new_from_slice(key).map_err(|e| anyhow!("{e}"))?;
    let nonce: [u8; 12] = nonce.try_into()?;
    cipher
        .decrypt((&nonce).into(), ct)
        .map_err(|_| anyhow!(tr("解密失败")))
}

impl Vault {
    fn path() -> Result<std::path::PathBuf> {
        Ok(crate::profiles::config_dir()?.join("vault.json"))
    }

    pub fn load() -> Self {
        let file = Self::path()
            .ok()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|d| serde_json::from_slice(&d).ok())
            .unwrap_or_default();
        Self { file, key: None }
    }

    fn save(&self) -> Result<()> {
        let p = Self::path()?;
        std::fs::create_dir_all(p.parent().context("路径无效")?)?;
        let tmp = p.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&self.file)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(tmp, p)?;
        Ok(())
    }

    /// 是否已设置过总密码
    pub fn exists(&self) -> bool {
        !self.file.salt.is_empty()
    }

    pub fn unlocked(&self) -> bool {
        self.key.is_some()
    }

    pub fn has(&self, address: &str, username: &str) -> bool {
        self.file.entries.contains_key(&id(address, username))
    }

    /// 首次设置总密码
    pub fn create(&mut self, master: &str) -> Result<()> {
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt).map_err(|e| anyhow!(tf!("系统随机数不可用: {}", e)))?;
        let key = derive(master, &salt)?;
        self.file = File {
            salt: B64.encode(salt),
            check: seal(&key, CHECK)?,
            entries: BTreeMap::new(),
        };
        self.save()?;
        self.key = Some(key);
        Ok(())
    }

    /// 用总密码解锁，密码错误时返回错误
    pub fn unlock(&mut self, master: &str) -> Result<()> {
        let salt = B64.decode(&self.file.salt)?;
        let key = derive(master, &salt)?;
        match open(&key, &self.file.check) {
            Ok(v) if v == CHECK => {
                self.key = Some(key);
                Ok(())
            }
            _ => bail!("{}", tr("总密码不正确")),
        }
    }

    /// 忘记总密码：删除全部已保存的密码，回到未设置状态
    pub fn reset(&mut self) -> Result<()> {
        match std::fs::remove_file(Self::path()?) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.file = File::default();
        self.key = None;
        Ok(())
    }

    pub fn get(&self, address: &str, username: &str) -> Option<String> {
        let key = self.key.as_ref()?;
        let text = self.file.entries.get(&id(address, username))?;
        String::from_utf8(open(key, text).ok()?).ok()
    }

    pub fn set(&mut self, address: &str, username: &str, password: &str) -> Result<()> {
        let key = self.key.as_ref().context(tr("尚未解锁"))?;
        let sealed = seal(key, password.as_bytes())?;
        self.file.entries.insert(id(address, username), sealed);
        self.save()
    }

    pub fn remove(&mut self, address: &str, username: &str) {
        if self.file.entries.remove(&id(address, username)).is_some() {
            let _ = self.save();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let salt = [7u8; 16];
        let key = derive("m", &salt).unwrap();
        let s = seal(&key, b"secret").unwrap();
        assert_eq!(open(&key, &s).unwrap(), b"secret");
        assert!(open(&derive("x", &salt).unwrap(), &s).is_err());
    }
}
