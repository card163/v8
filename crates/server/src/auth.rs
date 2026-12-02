//! 用户存储、密码校验与登录限速。会话状态绑定在 TCP 连接上（见 `net`）。

use crate::util;
use anyhow::{bail, Context, Result};
use argon2::password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const MIN_PASSWORD_LEN: usize = 10;
const MAX_PASSWORD_LEN: usize = 256;
const MAX_FAILURES: usize = 5;
const FAIL_WINDOW: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Serialize, Deserialize)]
pub struct User {
    pub password_hash: String,
}

pub struct UserStore {
    path: PathBuf,
}

impl UserStore {
    pub fn new(path: &Path) -> Self {
        UserStore { path: path.into() }
    }

    pub fn load(&self) -> Result<BTreeMap<String, User>> {
        match std::fs::read(&self.path) {
            Ok(data) => serde_json::from_slice(&data).context("用户文件格式错误"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e).context("无法读取用户文件"),
        }
    }

    /// 账号仍存在且密码未被修改
    pub fn unchanged(&self, name: &str, password_hash: &str) -> Result<bool> {
        Ok(self
            .load()?
            .get(name)
            .is_some_and(|u| u.password_hash == password_hash))
    }

    fn save(&self, users: &BTreeMap<String, User>) -> Result<()> {
        util::write_atomic(&self.path, &serde_json::to_vec_pretty(users)?, 0o600)
    }

    pub fn set_password(&self, name: &str, password: &str, create: bool) -> Result<()> {
        util::check_name("用户名", name, "_.-", 32)?;
        check_password(password)?;
        let mut users = self.load()?;
        match (create, users.contains_key(name)) {
            (true, true) => bail!("用户 {name} 已存在"),
            (false, false) => bail!("用户 {name} 不存在"),
            _ => {}
        }
        users.insert(
            name.to_string(),
            User {
                password_hash: hash_password(password)?,
            },
        );
        self.save(&users)
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        let mut users = self.load()?;
        if users.remove(name).is_none() {
            bail!("用户 {name} 不存在");
        }
        self.save(&users)
    }

    /// 校验成功时返回当前密码哈希。用户不存在时也执行一次哈希运算，避免时间侧信道。
    pub fn verify(&self, name: &str, password: &str) -> Result<Option<String>> {
        static DUMMY: OnceLock<String> = OnceLock::new();
        if password.len() > MAX_PASSWORD_LEN {
            return Ok(None);
        }
        let users = self.load()?;
        let found = users.get(name);
        let hash = match found {
            Some(u) => u.password_hash.clone(),
            None => DUMMY
                .get_or_init(|| hash_password("dummy-password-value").unwrap_or_default())
                .clone(),
        };
        let parsed = PasswordHash::new(&hash).map_err(|e| anyhow::anyhow!("密码哈希无效: {e}"))?;
        let ok = Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok();
        Ok((ok && found.is_some()).then_some(hash))
    }
}

pub fn check_password(password: &str) -> Result<()> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        bail!("密码至少需要 {MIN_PASSWORD_LEN} 个字符");
    }
    if password.len() > MAX_PASSWORD_LEN {
        bail!("密码过长");
    }
    Ok(())
}

fn hash_password(password: &str) -> Result<String> {
    Ok(Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|e| anyhow::anyhow!("密码哈希失败: {e}"))?
        .to_string())
}

/// 按来源地址限速：任意 `FAIL_WINDOW` 内最多 `MAX_FAILURES` 次失败。IPv6 按 /64 归并。
#[derive(Default)]
pub struct RateLimiter {
    /// 每个来源在窗口内尚未退还的尝试时间，按先后排列
    map: Mutex<HashMap<IpAddr, Vec<Instant>>>,
}

fn bucket(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let masked = u128::from(v6) & !u128::from(u64::MAX);
            IpAddr::V6(masked.into())
        }
        v4 => v4,
    }
}

impl RateLimiter {
    /// 在校验密码**之前**记一次尝试，防止并发请求绕过限制；成功后调用 [`Self::success`]。
    pub fn try_attempt(&self, ip: IpAddr) -> bool {
        self.try_attempt_at(ip, Instant::now())
    }

    fn try_attempt_at(&self, ip: IpAddr, now: Instant) -> bool {
        let recent = |t: &Instant| now.saturating_duration_since(*t) < FAIL_WINDOW;
        let mut map = self.map.lock().unwrap();
        if map.len() > 10_000 {
            map.retain(|_, times| times.iter().any(recent));
        }
        let times = map.entry(bucket(ip)).or_default();
        times.retain(recent);
        if times.len() >= MAX_FAILURES {
            return false;
        }
        times.push(now);
        true
    }

    /// 只退还本次成功的那一次计数。之前的失败记录保留，
    /// 否则同一来源的任意一次成功登录都能让限速清零。
    pub fn success(&self, ip: IpAddr) {
        let key = bucket(ip);
        let mut map = self.map.lock().unwrap();
        if let Some(times) = map.get_mut(&key) {
            times.pop();
            if times.is_empty() {
                map.remove(&key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_and_session_lifecycle() {
        let dir = std::env::temp_dir().join(format!("opsd-auth-{}", util::random_hex(6).unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = UserStore::new(&dir.join("users.json"));
        assert!(store.set_password("admin", "short", true).is_err());
        store
            .set_password("admin", "correct horse battery", true)
            .unwrap();
        assert!(store.verify("admin", "wrong password!").unwrap().is_none());
        assert!(store.verify("nobody", "wrong password!").unwrap().is_none());
        let hash = store
            .verify("admin", "correct horse battery")
            .unwrap()
            .unwrap();

        assert!(store.unchanged("admin", &hash).unwrap());
        store
            .set_password("admin", "another long password", false)
            .unwrap();
        assert!(!store.unchanged("admin", &hash).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rate_limit() {
        let r = RateLimiter::default();
        let ip: IpAddr = "2001:db8::1".parse().unwrap();
        let same64: IpAddr = "2001:db8::ffff".parse().unwrap();
        for _ in 0..MAX_FAILURES {
            assert!(r.try_attempt(ip));
        }
        assert!(!r.try_attempt(same64));
        assert!(r.try_attempt("10.0.0.1".parse().unwrap()));
    }

    #[test]
    fn success_does_not_clear_failures() {
        let r = RateLimiter::default();
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        // 失败之间穿插成功登录，失败次数照常累计
        for _ in 0..MAX_FAILURES - 1 {
            assert!(r.try_attempt(ip));
            assert!(r.try_attempt(ip));
            r.success(ip);
        }
        assert!(r.try_attempt(ip));
        assert!(!r.try_attempt(ip));
    }

    #[test]
    fn failures_expire_individually() {
        let r = RateLimiter::default();
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let start = Instant::now();
        let minute = std::time::Duration::from_secs(60);
        for i in 0..MAX_FAILURES as u32 {
            assert!(r.try_attempt_at(ip, start + minute * i));
        }
        assert!(!r.try_attempt_at(ip, start + FAIL_WINDOW - minute));
        // 最早的一次过期后只空出一个名额
        assert!(r.try_attempt_at(ip, start + FAIL_WINDOW));
        assert!(!r.try_attempt_at(ip, start + FAIL_WINDOW));
    }

    #[test]
    fn successful_logins_do_not_accumulate() {
        let r = RateLimiter::default();
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        for _ in 0..100 {
            assert!(r.try_attempt(ip));
            r.success(ip);
        }
    }
}
