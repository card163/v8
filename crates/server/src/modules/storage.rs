//! 对象存储挂载：用 rclone 把阿里云 OSS、腾讯云 COS、华为云 OBS 的存储桶挂成服务器上的目录。
//!
//! - 配置与密钥保存在数据目录里（仅 root 可读），文件管理不开放访问。
//! - 每个存储对应一个 systemd 服务 `opsd-mount-<id>`，开机自动挂载，异常退出会自动重试。
//! - 挂载点被设为备份目录后，一旦掉线就拒绝写入，避免备份悄悄落到本地磁盘。

use super::{settings, Context};
use crate::config::Paths;
use crate::exec::{self, DEFAULT_TIMEOUT, LONG_TIMEOUT};
use crate::util;
use anyhow::{bail, Context as _, Result};
use chacha20poly1305::aead::Aead;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use ops_proto::{StorageProvider, StorageRemote, StorageSpec, StorageStatus};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 串行化配置与挂载的修改
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const UNIT_DIR: &str = "/etc/systemd/system";
/// rclone 配置里统一使用的远端名
const REMOTE: &str = "opsd";

#[derive(Clone, Serialize, Deserialize)]
struct Remote {
    id: String,
    name: String,
    provider: StorageProvider,
    region: String,
    endpoint: String,
    bucket: String,
    prefix: String,
    mount_path: PathBuf,
    access_key: String,
    secret_key: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    remotes: Vec<Remote>,
}

fn store_file(paths: &Paths) -> PathBuf {
    paths.data_dir.join("storage.json")
}

fn work_dir(paths: &Paths) -> PathBuf {
    paths.data_dir.join("storage")
}

fn cache_dir(paths: &Paths, id: &str) -> PathBuf {
    work_dir(paths).join("cache").join(id)
}

fn unit_name(id: &str) -> String {
    format!("opsd-mount-{id}.service")
}

fn unit_file(id: &str) -> PathBuf {
    Path::new(UNIT_DIR).join(unit_name(id))
}

// ---------- 密钥加密 ----------
//
// 云账号的访问密钥用服务器本机的密钥文件（storage.key，仅 root 可读）加密后保存。
// 开机自动挂载需要服务器自己能解密，所以这防的是配置文件、备份、快照被拷走，
// 不能防已经取得 root 的人。

const SEALED: &str = "enc1:";

fn key_file(paths: &Paths) -> PathBuf {
    paths.data_dir.join("storage.key")
}

fn cipher(paths: &Paths, create: bool) -> Result<ChaCha20Poly1305> {
    let file = key_file(paths);
    let key = match fs::read(&file) {
        Ok(k) if k.len() == 32 => k,
        Ok(_) => bail!("本机密钥文件 {} 已损坏", file.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            let mut k = vec![0u8; 32];
            getrandom::fill(&mut k).map_err(|e| anyhow::anyhow!("系统随机数不可用: {e}"))?;
            util::write_atomic(&file, &k, 0o600)?;
            k
        }
        Err(e) => {
            return Err(e).with_context(|| format!("读取本机密钥文件 {} 失败", file.display()))
        }
    };
    ChaCha20Poly1305::new_from_slice(&key).map_err(|_| anyhow::anyhow!("本机密钥无效"))
}

fn seal(c: &ChaCha20Poly1305, plain: &str) -> Result<String> {
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("系统随机数不可用: {e}"))?;
    let ct = c
        .encrypt(&Nonce::from(nonce), plain.as_bytes())
        .map_err(|_| anyhow::anyhow!("加密失败"))?;
    Ok(format!("{SEALED}{}{}", hex::encode(nonce), hex::encode(ct)))
}

/// 返回明文，以及它原先是否未加密
fn open(c: &ChaCha20Poly1305, text: &str) -> Result<(String, bool)> {
    let Some(body) = text.strip_prefix(SEALED) else {
        return Ok((text.to_string(), true));
    };
    let raw = hex::decode(body).context("加密内容格式错误")?;
    if raw.len() < 12 {
        bail!("加密内容格式错误");
    }
    let (nonce, ct) = raw.split_at(12);
    let plain = c
        .decrypt(
            &Nonce::try_from(nonce).map_err(|_| anyhow::anyhow!("加密内容格式错误"))?,
            ct,
        )
        .map_err(|_| {
            anyhow::anyhow!("解密失败：本机密钥文件与配置不匹配（是否被替换或迁移过？）")
        })?;
    Ok((String::from_utf8(plain).context("解密结果无效")?, false))
}

/// 读取配置，密钥解密到内存里。发现旧的明文配置时就地转成加密存放。
fn load(paths: &Paths) -> Result<Store> {
    let mut store: Store = match fs::read(store_file(paths)) {
        Ok(data) => serde_json::from_slice(&data).context("对象存储配置文件已损坏")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Store::default()),
        Err(e) => return Err(e).context("读取对象存储配置失败"),
    };
    if store.remotes.is_empty() {
        return Ok(store);
    }
    let any_plain = store
        .remotes
        .iter()
        .any(|r| !r.access_key.starts_with(SEALED) || !r.secret_key.starts_with(SEALED));
    let c = cipher(paths, any_plain)?;
    for r in &mut store.remotes {
        r.access_key = open(&c, &r.access_key)?.0;
        r.secret_key = open(&c, &r.secret_key)?.0;
    }
    if any_plain {
        save(paths, &store)?;
        // 旧版本留下的明文 rclone 配置
        if let Ok(dir) = fs::read_dir(work_dir(paths)) {
            for f in dir
                .flatten()
                .filter(|f| f.path().extension().is_some_and(|e| e == "conf"))
            {
                let _ = fs::remove_file(f.path());
            }
        }
    }
    Ok(store)
}

fn save(paths: &Paths, store: &Store) -> Result<()> {
    util::ensure_dir(&work_dir(paths), 0o700)?;
    let c = cipher(paths, true)?;
    let mut sealed = Store {
        remotes: store.remotes.clone(),
    };
    for r in &mut sealed.remotes {
        r.access_key = seal(&c, &r.access_key)?;
        r.secret_key = seal(&c, &r.secret_key)?;
    }
    util::write_atomic(
        &store_file(paths),
        &serde_json::to_vec_pretty(&sealed)?,
        0o600,
    )
}

// ---------- 挂载状态 ----------

/// `/proc/self/mountinfo` 中的 FUSE 挂载点
fn fuse_mounts(info: &str) -> Vec<PathBuf> {
    info.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let fstype = right.split_whitespace().next()?;
            let point = left.split_whitespace().nth(4)?;
            fstype
                .starts_with("fuse")
                .then(|| PathBuf::from(unescape(point)))
        })
        .collect()
}

/// mountinfo 把空格等字符写成 `\040` 这样的八进制转义
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let octal = (b[i] == b'\\' && i + 4 <= b.len())
            .then(|| std::str::from_utf8(&b[i + 1..i + 4]).ok())
            .flatten()
            .and_then(|d| u8::from_str_radix(d, 8).ok());
        match octal {
            Some(byte) => {
                out.push(byte);
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_mounted(path: &Path) -> bool {
    fs::read_to_string("/proc/self/mountinfo")
        .map(|info| fuse_mounts(&info).iter().any(|m| m == path))
        .unwrap_or(false)
}

/// 备份目录是某个对象存储的挂载点却没有挂上时报错
pub fn ensure_mounted(paths: &Paths, dir: &Path) -> Result<()> {
    let Ok(store) = load(paths) else {
        return Ok(());
    };
    for r in &store.remotes {
        if dir.starts_with(&r.mount_path) && !is_mounted(&r.mount_path) {
            bail!(
                "备份目录 {} 是对象存储“{}”的挂载点，但当前没有挂载。已停止写入，避免备份落到本地磁盘；请先在文件管理的对象存储中重新挂载",
                dir.display(),
                r.name
            );
        }
    }
    Ok(())
}

// ---------- 配置校验与生成 ----------

fn plain_path(what: &str, s: &str) -> Result<()> {
    let ok = s.len() <= 200
        && !s.contains("//")
        && s.split('/').all(|p| p != "." && p != "..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c));
    if !ok {
        bail!("{what}只能包含字母、数字和 / . _ -，且不能含 .. 或连续的 /");
    }
    Ok(())
}

fn key_text(what: &str, s: &str) -> Result<()> {
    let ok = !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_+/=".contains(c));
    if !ok {
        bail!("{what}格式不正确（只能含字母、数字和 - _ + / =）");
    }
    Ok(())
}

/// 校验并整理表单内容。`secret` 为空时沿用旧值（由调用方处理），这里只校验非空时的格式。
fn clean(ctx: &Context, spec: &StorageSpec, editing: bool) -> Result<Remote> {
    util::check_name("名称", spec.name.trim(), "-_.", 32)?;
    util::check_name("区域", spec.region.trim(), "-", 40)?;
    util::check_name("存储桶", spec.bucket.trim(), "-._", 63)?;
    let endpoint = spec
        .endpoint
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string();
    if !endpoint.is_empty() {
        util::check_name("接入点", &endpoint, "-.", 100)?;
    }
    let prefix = spec.prefix.trim().trim_matches('/').to_string();
    plain_path("子目录", &prefix)?;
    if !(editing && spec.access_key.trim().is_empty()) {
        key_text("访问密钥 ID", spec.access_key.trim())?;
    }
    if !(editing && spec.secret_key.is_empty()) {
        key_text("访问密钥", spec.secret_key.trim())?;
    }
    let path = settings::check(ctx, "挂载目录", spec.mount_path.trim())?;
    if settings::resolve(&path) != path {
        bail!("挂载目录不能经过符号链接");
    }
    check_apparmor(&path)?;
    Ok(Remote {
        id: spec.id.clone(),
        name: spec.name.trim().into(),
        provider: spec.provider,
        region: spec.region.trim().into(),
        endpoint,
        bucket: spec.bucket.trim().into(),
        prefix,
        mount_path: path,
        access_key: spec.access_key.trim().into(),
        secret_key: spec.secret_key.trim().into(),
    })
}

// ---------- AppArmor ----------
//
// Ubuntu 等系统的 AppArmor 限定 fusermount 只能挂载到 /mnt、/media、/home、/tmp 下，
// 其他目录会被内核拒绝，所以保存和挂载时提前提示，不去改系统的安全配置。

const APPARMOR_PROFILE: &str = "/etc/apparmor.d/fusermount3";
const APPARMOR_ALLOWED: [&str; 4] = ["/mnt", "/media", "/home", "/tmp"];

fn check_apparmor(path: &Path) -> Result<()> {
    if Path::new(APPARMOR_PROFILE).exists() && !APPARMOR_ALLOWED.iter().any(|a| path.starts_with(a))
    {
        bail!(
            "这台服务器的 AppArmor 只允许把 FUSE 挂载到 {} 下，{} 会被系统拒绝。请改用 /mnt 下的目录，如 /mnt/{}",
            APPARMOR_ALLOWED.join("、"),
            path.display(),
            path.file_name().and_then(|n| n.to_str()).unwrap_or("storage")
        );
    }
    Ok(())
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn endpoint_of(r: &Remote) -> String {
    if r.endpoint.is_empty() {
        r.provider.endpoint(&r.region)
    } else {
        r.endpoint.clone()
    }
}

/// 通过环境变量把远端定义和密钥交给 rclone（S3 兼容接口），不在磁盘上留明文配置
fn rclone_env(r: &Remote) -> Vec<(String, String)> {
    let provider = match r.provider {
        StorageProvider::AliyunOss => "Alibaba",
        StorageProvider::TencentCos => "TencentCOS",
        StorageProvider::HuaweiObs => "HuaweiOBS",
    };
    let name = REMOTE.to_uppercase();
    [
        ("TYPE", "s3".to_string()),
        ("PROVIDER", provider.into()),
        ("ENV_AUTH", "false".into()),
        ("ACCESS_KEY_ID", r.access_key.clone()),
        ("SECRET_ACCESS_KEY", r.secret_key.clone()),
        ("ENDPOINT", endpoint_of(r)),
        ("REGION", r.region.clone()),
        ("NO_CHECK_BUCKET", "true".into()),
    ]
    .into_iter()
    .map(|(k, v)| (format!("RCLONE_CONFIG_{name}_{k}"), v))
    .collect()
}

fn remote_spec(r: &Remote) -> String {
    if r.prefix.is_empty() {
        format!("{REMOTE}:{}", r.bucket)
    } else {
        format!("{REMOTE}:{}/{}", r.bucket, r.prefix)
    }
}

/// systemd 服务单元：由 `opsd storage-run` 解密密钥后启动 rclone，
/// 所有可变部分都经过字符集校验，不含空白与特殊字符。
fn unit_text(paths: &Paths, r: &Remote, opsd: &Path, fusermount: &Path) -> String {
    let path = r.mount_path.display();
    format!(
        "[Unit]\nDescription=opsd object storage mount: {name}\nAfter=network-online.target\nWants=network-online.target\n\n\
[Service]\nType=simple\n\
ExecStartPre=-{fusermount} -uz {path}\n\
ExecStart={opsd} storage-run --data-dir {data} {id}\n\
Restart=on-failure\nRestartSec=5\n\n\
[Install]\nWantedBy=multi-user.target\n",
        name = r.name,
        fusermount = fusermount.display(),
        opsd = opsd.display(),
        data = paths.data_dir.display(),
        id = r.id,
    )
}

/// `opsd storage-run`：解密密钥并用 rclone 挂载，进程被 rclone 替换
pub fn run_mount(data_dir: &Path, id: &str) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let paths = Paths {
        data_dir: data_dir.to_path_buf(),
        ..Paths::default()
    };
    let r = find(&load(&paths)?, id)?;
    let rclone = exec::which("rclone").context("服务器上没有安装 rclone")?;
    let err = std::process::Command::new(rclone)
        .env("PATH", exec::SAFE_PATH)
        .envs(rclone_env(&r))
        .args(["mount", &remote_spec(&r)])
        .arg(&r.mount_path)
        .args(["--config", "/dev/null", "--cache-dir"])
        .arg(cache_dir(&paths, &r.id))
        .args([
            "--vfs-cache-mode",
            "writes",
            "--vfs-cache-max-size",
            "2G",
            "--dir-perms",
            "0700",
            "--file-perms",
            "0600",
            "--uid",
            "0",
            "--gid",
            "0",
        ])
        .exec();
    Err(err).context("启动 rclone 失败")
}

// ---------- 环境 ----------

fn fusermount() -> Option<PathBuf> {
    exec::which("fusermount3").or_else(|| exec::which("fusermount"))
}

async fn rclone_version() -> String {
    match exec::run("rclone", &["version"], Duration::from_secs(10)).await {
        Ok(o) if o.success => o
            .stdout
            .lines()
            .next()
            .unwrap_or("rclone")
            .trim_start_matches("rclone")
            .trim()
            .to_string(),
        _ => String::new(),
    }
}

fn has_fuse() -> bool {
    Path::new("/dev/fuse").exists() && fusermount().is_some()
}

fn mask(key: &str) -> String {
    let tail: String = key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("****{tail}")
}

// ---------- 对外接口 ----------

pub async fn list(ctx: &Context) -> Result<StorageStatus> {
    let store = load(&ctx.paths)?;
    let backup = settings::configured_backup_dir(&ctx.paths)?;
    let remotes = store
        .remotes
        .iter()
        .map(|r| StorageRemote {
            id: r.id.clone(),
            name: r.name.clone(),
            provider: r.provider,
            region: r.region.clone(),
            endpoint: r.endpoint.clone(),
            bucket: r.bucket.clone(),
            prefix: r.prefix.clone(),
            mount_path: r.mount_path.display().to_string(),
            access_key_hint: mask(&r.access_key),
            mounted: is_mounted(&r.mount_path),
            is_backup_dir: backup == r.mount_path,
        })
        .collect();
    Ok(StorageStatus {
        rclone: rclone_version().await,
        fuse: has_fuse(),
        remotes,
        backup_dir: backup.display().to_string(),
    })
}

pub async fn save_remote(ctx: &Context, spec: &StorageSpec) -> Result<String> {
    let _guard = LOCK.lock().await;
    let mut store = load(&ctx.paths)?;
    let editing = !spec.id.is_empty();
    let mut next = clean(ctx, spec, editing)?;
    let old = if editing {
        let old = store
            .remotes
            .iter()
            .find(|r| r.id == spec.id)
            .context("存储配置不存在")?
            .clone();
        if is_mounted(&old.mount_path) {
            bail!("该存储正在挂载中，请先卸载再修改");
        }
        if next.access_key.is_empty() {
            next.access_key.clone_from(&old.access_key);
        }
        if next.secret_key.is_empty() {
            next.secret_key.clone_from(&old.secret_key);
        }
        if settings::configured_backup_dir(&ctx.paths)? == old.mount_path
            && old.mount_path != next.mount_path
        {
            bail!("该存储的挂载目录正被用作备份目录，请先在设置里改用其他备份目录");
        }
        Some(old)
    } else {
        next.id = util::random_hex(4)?;
        None
    };
    for other in store.remotes.iter().filter(|r| r.id != next.id) {
        if other.name == next.name {
            bail!("已有同名的存储配置“{}”", next.name);
        }
        if overlaps(&other.mount_path, &next.mount_path) {
            bail!(
                "挂载目录与存储“{}”的挂载目录（{}）重叠",
                other.name,
                other.mount_path.display()
            );
        }
    }
    match store.remotes.iter_mut().find(|r| r.id == next.id) {
        Some(slot) => *slot = next.clone(),
        None => store.remotes.push(next.clone()),
    }
    save(&ctx.paths, &store)?;
    Ok(if old.is_some() {
        "存储配置已保存".into()
    } else {
        "存储配置已添加，可以测试连接并挂载了".into()
    })
}

fn find(store: &Store, id: &str) -> Result<Remote> {
    store
        .remotes
        .iter()
        .find(|r| r.id == id)
        .cloned()
        .context("存储配置不存在")
}

pub async fn test(ctx: &Context, id: &str) -> Result<String> {
    let r = find(&load(&ctx.paths)?, id)?;
    if exec::which("rclone").is_none() {
        bail!("服务器上还没有安装 rclone，请先安装");
    }
    let target = format!("{REMOTE}:{}", r.bucket);
    let mut cmd = exec::command("rclone")?;
    cmd.envs(rclone_env(&r));
    cmd.args([
        "lsd",
        target.as_str(),
        "--max-depth",
        "1",
        "--config",
        "/dev/null",
        "--timeout",
        "20s",
        "--contimeout",
        "10s",
        "--retries",
        "1",
        "--low-level-retries",
        "1",
    ]);
    let out = exec::run_command(cmd, None, Duration::from_secs(60)).await?;
    if !out.success {
        bail!(
            "连接失败，请检查区域、接入点、存储桶名称和密钥是否正确：\n{}",
            util::last_lines(&out.combined(), 8)
        );
    }
    Ok(format!(
        "连接成功：存储桶 {} 可以访问（{}）",
        r.bucket,
        endpoint_of(&r)
    ))
}

async fn systemctl(args: &[&str]) -> Result<exec::Output> {
    exec::run("systemctl", args, DEFAULT_TIMEOUT * 2).await
}

pub async fn mount(ctx: &Context, id: &str) -> Result<String> {
    let _guard = LOCK.lock().await;
    let r = find(&load(&ctx.paths)?, id)?;
    exec::which("rclone").context("服务器上还没有安装 rclone，请先安装")?;
    let opsd = std::env::current_exe().context("找不到 opsd 程序路径")?;
    let fuse = fusermount().filter(|_| Path::new("/dev/fuse").exists());
    let fuse = fuse.context("服务器不支持 FUSE（缺少 /dev/fuse 或 fusermount），请先安装")?;
    if exec::which("systemctl").is_none() {
        bail!("需要 systemd 来管理挂载服务");
    }
    check_apparmor(&r.mount_path)?;
    if is_mounted(&r.mount_path) {
        bail!("{} 已经有挂载了", r.mount_path.display());
    }
    if settings::resolve(&r.mount_path) != r.mount_path {
        bail!("挂载目录不能经过符号链接");
    }
    if r.mount_path.exists() {
        if !r.mount_path.is_dir() {
            bail!("{} 不是目录", r.mount_path.display());
        }
        if fs::read_dir(&r.mount_path)?.next().is_some() {
            bail!(
                "挂载目录 {} 不是空的，挂载后里面原有的文件会被遮住。请换一个空目录",
                r.mount_path.display()
            );
        }
    }
    util::ensure_dir(&r.mount_path, 0o700)?;
    util::ensure_dir(&work_dir(&ctx.paths), 0o700)?;
    util::ensure_dir(&cache_dir(&ctx.paths, &r.id), 0o700)?;
    let unit = unit_name(&r.id);
    util::write_atomic(
        &unit_file(&r.id),
        unit_text(&ctx.paths, &r, &opsd, &fuse).as_bytes(),
        0o644,
    )?;
    exec::check("systemctl", &["daemon-reload"], DEFAULT_TIMEOUT).await?;
    exec::check(
        "systemctl",
        &["enable", "--now", &unit],
        DEFAULT_TIMEOUT * 2,
    )
    .await?;
    for _ in 0..20 {
        if is_mounted(&r.mount_path) {
            return Ok(format!(
                "已挂载到 {}，开机会自动挂载",
                r.mount_path.display()
            ));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    // 没挂上：取日志，撤销服务，避免反复重试
    let log = exec::run(
        "journalctl",
        &["-u", &unit, "-n", "20", "--no-pager", "-o", "cat"],
        DEFAULT_TIMEOUT,
    )
    .await
    .map(|o| o.combined())
    .unwrap_or_default();
    remove_unit(&r.id).await;
    bail!(
        "挂载失败，请检查密钥、存储桶和网络：\n{}",
        util::last_lines(&log, 12)
    )
}

async fn remove_unit(id: &str) {
    let unit = unit_name(id);
    let _ = systemctl(&["disable", "--now", &unit]).await;
    let _ = fs::remove_file(unit_file(id));
    let _ = systemctl(&["daemon-reload"]).await;
}

pub async fn unmount(ctx: &Context, id: &str) -> Result<String> {
    let _guard = LOCK.lock().await;
    let r = find(&load(&ctx.paths)?, id)?;
    remove_unit(&r.id).await;
    if is_mounted(&r.mount_path) {
        if let Some(fuse) = fusermount() {
            let _ = exec::run(
                &fuse.display().to_string(),
                &["-u", &r.mount_path.display().to_string()],
                DEFAULT_TIMEOUT,
            )
            .await;
        }
    }
    if is_mounted(&r.mount_path) {
        bail!(
            "卸载失败：{} 正被程序使用，请先结束使用它的进程",
            r.mount_path.display()
        );
    }
    Ok("已卸载，开机不再自动挂载".into())
}

pub async fn delete(ctx: &Context, id: &str) -> Result<String> {
    let _guard = LOCK.lock().await;
    let mut store = load(&ctx.paths)?;
    let r = find(&store, id)?;
    if is_mounted(&r.mount_path) {
        bail!("该存储正在挂载中，请先卸载");
    }
    if settings::configured_backup_dir(&ctx.paths)?.starts_with(&r.mount_path) {
        bail!("该存储的挂载目录正被用作备份目录，请先在设置里改用其他备份目录");
    }
    remove_unit(&r.id).await;
    store.remotes.retain(|x| x.id != r.id);
    save(&ctx.paths, &store)?;
    let _ = fs::remove_dir_all(cache_dir(&ctx.paths, &r.id));
    Ok(format!(
        "已删除存储配置“{}”（挂载目录 {} 保留，存储桶里的文件不受影响）",
        r.name,
        r.mount_path.display()
    ))
}

/// opsd 启动时调用：对有挂载服务（用户挂载过且没有卸载）却没挂上的存储，触发挂载。
/// 开机时 systemd 可能因网络未就绪等原因没能挂上，这里补一次。
pub async fn restore(paths: &Paths) {
    let _guard = LOCK.lock().await;
    let store = match load(paths) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("读取对象存储配置失败，跳过自动挂载: {e:#}");
            return;
        }
    };
    let wanted: Vec<&Remote> = store
        .remotes
        .iter()
        .filter(|r| unit_file(&r.id).exists() && !is_mounted(&r.mount_path))
        .collect();
    if wanted.is_empty() {
        return;
    }
    let _ = systemctl(&["daemon-reload"]).await;
    for r in wanted {
        let unit = unit_name(&r.id);
        match exec::check("systemctl", &["start", &unit], DEFAULT_TIMEOUT * 2).await {
            Ok(_) => tracing::info!("已触发对象存储“{}”挂载 {}", r.name, r.mount_path.display()),
            Err(e) => tracing::warn!("触发对象存储“{}”挂载失败: {e:#}", r.name),
        }
    }
}

pub async fn install() -> Result<String> {
    let (manager, args): (&str, Vec<&str>) = if exec::which("apt-get").is_some() {
        (
            "apt-get",
            vec![
                "install",
                "-y",
                "-o",
                "DPkg::Lock::Timeout=120",
                "rclone",
                "fuse3",
            ],
        )
    } else if exec::which("dnf").is_some() {
        ("dnf", vec!["install", "-y", "rclone", "fuse3"])
    } else if exec::which("yum").is_some() {
        ("yum", vec!["install", "-y", "rclone", "fuse3"])
    } else {
        bail!("未找到受支持的包管理器（apt / dnf / yum），请手动安装 rclone 和 fuse3");
    };
    let mut cmd = exec::command(manager)?;
    cmd.args(&args).env("DEBIAN_FRONTEND", "noninteractive");
    let out = exec::run_command(cmd, None, LONG_TIMEOUT).await?;
    if !out.success {
        let hint = if manager == "apt-get" {
            "可先在软件管理里“刷新软件源”后重试"
        } else {
            "rclone 在 CentOS / RHEL 系需要先启用 EPEL 软件源"
        };
        bail!(
            "安装失败：{hint}\n{}",
            util::last_lines(&out.combined(), 15)
        );
    }
    let version = rclone_version().await;
    if version.is_empty() || !has_fuse() {
        bail!("安装命令已完成，但仍检测不到 rclone 或 FUSE，请在服务器上检查");
    }
    Ok(format!("已安装 rclone {version}"))
}

pub async fn use_as_backup(ctx: &Context, id: &str) -> Result<String> {
    let _guard = LOCK.lock().await;
    let r = find(&load(&ctx.paths)?, id)?;
    if !is_mounted(&r.mount_path) {
        bail!("该存储还没有挂载，请先挂载");
    }
    let old = settings::configured_backup_dir(&ctx.paths)?;
    if old == r.mount_path {
        return Ok("该存储已经是备份目录".into());
    }
    settings::set_backup_dir(ctx, &r.mount_path)?;
    Ok(format!(
        "备份目录已改为 {}：之后的数据库手动备份和计划备份会直接写入“{}”。原有备份仍在 {}，不会自动搬移",
        r.mount_path.display(),
        r.name,
        old.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote() -> Remote {
        Remote {
            id: "ab12cd34".into(),
            name: "oss-main".into(),
            provider: StorageProvider::AliyunOss,
            region: "cn-hangzhou".into(),
            endpoint: String::new(),
            bucket: "my-bucket".into(),
            prefix: "backups/db".into(),
            mount_path: "/mnt/oss-main".into(),
            access_key: "AKID".into(),
            secret_key: "SECRET".into(),
        }
    }

    #[test]
    fn mountinfo_lists_only_fuse_points() {
        let info = "36 35 98:0 / /mnt/a rw - fuse.rclone oss: rw\n\
                    37 35 98:0 / /mnt/with\\040space rw - fuse.rclone x rw\n\
                    38 35 8:1 / /data rw - ext4 /dev/sda1 rw\n";
        let m = fuse_mounts(info);
        assert_eq!(
            m,
            vec![PathBuf::from("/mnt/a"), PathBuf::from("/mnt/with space")]
        );
    }

    #[test]
    fn env_and_unit_are_rendered() {
        let r = remote();
        let env = rclone_env(&r);
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("RCLONE_CONFIG_OPSD_PROVIDER"), Some("Alibaba"));
        assert_eq!(
            get("RCLONE_CONFIG_OPSD_ENDPOINT"),
            Some("oss-cn-hangzhou.aliyuncs.com")
        );
        let paths = Paths::default();
        let unit = unit_text(
            &paths,
            &r,
            Path::new("/usr/local/bin/opsd"),
            Path::new("/usr/bin/fusermount3"),
        );
        assert!(unit.contains(
            "ExecStart=/usr/local/bin/opsd storage-run --data-dir /var/lib/opsd ab12cd34"
        ));
        assert!(unit.contains("-/usr/bin/fusermount3 -uz /mnt/oss-main"));
        assert!(!unit.contains("SECRET"));
        let mut cos = remote();
        cos.provider = StorageProvider::TencentCos;
        cos.region = "ap-guangzhou".into();
        cos.prefix = String::new();
        let env = rclone_env(&cos);
        assert!(env
            .iter()
            .any(|(k, v)| k.ends_with("ENDPOINT") && v == "cos.ap-guangzhou.myqcloud.com"));
        assert_eq!(remote_spec(&cos), "opsd:my-bucket");
    }

    #[test]
    fn keys_are_encrypted_at_rest_and_plaintext_is_migrated() {
        let root = std::env::temp_dir().join(format!("opsd-enc-{}", util::random_hex(6).unwrap()));
        fs::create_dir_all(&root).unwrap();
        let paths = Paths {
            data_dir: root.clone(),
            ..Paths::default()
        };
        save(
            &paths,
            &Store {
                remotes: vec![remote()],
            },
        )
        .unwrap();
        let raw = fs::read_to_string(store_file(&paths)).unwrap();
        assert!(!raw.contains("SECRET") && !raw.contains("AKID"));
        assert!(raw.contains(SEALED));
        assert_eq!(load(&paths).unwrap().remotes[0].secret_key, "SECRET");
        // 旧版本的明文配置
        let plain = serde_json::to_vec(&Store {
            remotes: vec![remote()],
        })
        .unwrap();
        fs::write(store_file(&paths), plain).unwrap();
        assert_eq!(load(&paths).unwrap().remotes[0].access_key, "AKID");
        assert!(!fs::read_to_string(store_file(&paths))
            .unwrap()
            .contains("SECRET"));
        // 换了本机密钥就解不开
        fs::remove_file(key_file(&paths)).unwrap();
        fs::write(key_file(&paths), [7u8; 32]).unwrap();
        assert!(load(&paths).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn user_text_is_restricted() {
        assert!(plain_path("x", "a/b-c_d.e").is_ok());
        for bad in ["a/../b", "a//b", "a b", "a\nb", "a;b", "$HOME", "a%b"] {
            assert!(plain_path("x", bad).is_err(), "{bad}");
        }
        assert!(key_text("k", "AKIDabc+/=").is_ok());
        for bad in ["", "a b", "a\nb", "a\"b"] {
            assert!(key_text("k", bad).is_err(), "{bad:?}");
        }
        assert_eq!(mask("AKIDEXAMPLE1234"), "****1234");
    }

    #[test]
    fn unmounted_backup_dir_is_refused() {
        let root = std::env::temp_dir().join(format!("opsd-st-{}", util::random_hex(6).unwrap()));
        fs::create_dir_all(&root).unwrap();
        let paths = Paths {
            data_dir: root.clone(),
            ..Paths::default()
        };
        let mut r = remote();
        r.mount_path = root.join("mnt");
        save(
            &paths,
            &Store {
                remotes: vec![r.clone()],
            },
        )
        .unwrap();
        assert!(ensure_mounted(&paths, &root.join("mnt")).is_err());
        assert!(ensure_mounted(&paths, &root.join("mnt/sub")).is_err());
        assert!(ensure_mounted(&paths, &root.join("other")).is_ok());
        fs::remove_dir_all(root).unwrap();
    }
}
