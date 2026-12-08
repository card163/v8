//! 客户端在线更新。
//!
//! 从 GitHub Release 取得与本机系统、架构对应的安装文件，按 GitHub 给出的 sha256 校验后，
//! 退出当前进程并由一个独立的小脚本完成替换与重启：
//! - macOS：挂载 .dmg，用其中的 V8.app 替换正在运行的应用包，再重新打开；
//! - Windows：把正在运行的 exe 改名（Windows 允许），放入新文件后启动。

use crate::app::Session;
use crate::upgrade::{self, Asset};
use ops_client::i18n::tr;
use ops_client::tf;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Idle,
    Checking,
    Current,
    Available,
    Downloading,
    /// 已下载并校验，等待用户确认重启
    Ready,
    Failed(String),
}

impl Phase {
    pub fn working(&self) -> bool {
        matches!(self, Phase::Checking | Phase::Downloading)
    }
}

enum Msg {
    Release(Result<upgrade::Release, String>),
    Downloaded(Result<PathBuf, String>),
}

pub struct ClientUpdate {
    pub open: bool,
    pub phase: Phase,
    pub latest: String,
    asset: Option<Asset>,
    file: Option<PathBuf>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    runtime: Option<tokio::runtime::Handle>,
    repaint: Option<eframe::egui::Context>,
}

/// 与本机对应的安装文件名；不支持的系统返回 `None`
fn asset_name(os: &str, arch: &str, version: &str) -> Option<String> {
    match (os, arch) {
        ("macos", "aarch64") => Some(format!("V8-{version}-arm64.dmg")),
        ("macos", "x86_64") => Some(format!("V8-{version}-x86_64.dmg")),
        ("windows", "x86_64") => Some("ops-client.exe".into()),
        _ => None,
    }
}

impl ClientUpdate {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        ClientUpdate {
            open: false,
            phase: Phase::Idle,
            latest: String::new(),
            asset: None,
            file: None,
            tx,
            rx,
            runtime: None,
            repaint: None,
        }
    }

    pub fn attach(&mut self, runtime: tokio::runtime::Handle, ctx: eframe::egui::Context) {
        self.runtime = Some(runtime);
        self.repaint = Some(ctx);
    }

    fn background(&self, work: impl std::future::Future<Output = Msg> + Send + 'static) {
        let Some(rt) = &self.runtime else {
            return;
        };
        let (tx, ctx) = (self.tx.clone(), self.repaint.clone());
        rt.spawn(async move {
            let _ = tx.send(work.await);
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }
}

async fn download(asset: Asset, version: String) -> Result<PathBuf, String> {
    let expected = asset
        .digest
        .strip_prefix("sha256:")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if expected.len() != 64 {
        return Err(tr("缺少安装包的校验信息，已放弃更新").into());
    }
    let client = upgrade::http()?;
    let data = upgrade::get_bytes(&client, &asset.url).await?;
    let actual: String = Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual != expected {
        return Err(tr("安装包校验失败（sha256 不一致），已放弃更新").into());
    }
    let dir = std::env::temp_dir().join(format!("v8-update-{version}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| tf!("无法写入临时目录: {}", e))?;
    let path = dir.join(&asset.name);
    std::fs::write(&path, &data).map_err(|e| tf!("无法写入临时目录: {}", e))?;
    Ok(path)
}

/// 正在运行的应用包（macOS）：`…/V8.app/Contents/MacOS/ops-client` 向上三级
#[cfg(target_os = "macos")]
fn app_bundle() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    exe.ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .map(Path::to_path_buf)
        .ok_or_else(|| tr("当前不是从 V8.app 运行的，无法自动更新").to_string())
}

#[cfg(target_os = "macos")]
fn apply(file: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let app = app_bundle()?;
    let parent = app
        .parent()
        .ok_or_else(|| tr("无法确定安装位置").to_string())?;
    // 提前确认目录可写，免得退出后才发现替换不了
    let probe = parent.join(".v8-update-probe");
    std::fs::write(&probe, b"")
        .map_err(|_| tf!("没有权限写入 {}，请手动更新", parent.display()))?;
    let _ = std::fs::remove_file(probe);
    let script = file.with_file_name("apply.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
PID=$1; DMG=$2; APP=$3
while kill -0 "$PID" 2>/dev/null; do sleep 0.3; done
MNT=$(mktemp -d /tmp/v8-mnt.XXXXXX)
if hdiutil attach -nobrowse -readonly -noverify -mountpoint "$MNT" "$DMG" >/dev/null 2>&1; then
  if [ -d "$MNT/V8.app" ] && ditto "$MNT/V8.app" "$APP.update"; then
    rm -rf "$APP" && mv "$APP.update" "$APP"
  else
    rm -rf "$APP.update"
  fi
  hdiutil detach "$MNT" >/dev/null 2>&1 || hdiutil detach -force "$MNT" >/dev/null 2>&1
fi
rmdir "$MNT" 2>/dev/null
rm -f "$DMG"
open "$APP"
"#,
    )
    .map_err(|e| e.to_string())?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    Command::new("/bin/sh")
        .arg(&script)
        .arg(std::process::id().to_string())
        .arg(file)
        .arg(&app)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| tf!("无法启动更新程序: {}", e))?;
    Ok(())
}

#[cfg(windows)]
fn apply(file: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let old = exe.with_extension("exe.old");
    let staged = exe.with_extension("exe.new");
    let denied = |e: std::io::Error| tf!("无法替换 {}: {}", exe.display(), e);
    let _ = std::fs::remove_file(&old);
    std::fs::copy(file, &staged).map_err(denied)?;
    // 正在运行的 exe 不能覆盖，但可以改名
    if let Err(e) = std::fs::rename(&exe, &old) {
        let _ = std::fs::remove_file(&staged);
        return Err(denied(e));
    }
    if let Err(e) = std::fs::rename(&staged, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(denied(e));
    }
    let _ = std::fs::remove_file(file);
    std::process::Command::new(&exe)
        .spawn()
        .map_err(|e| tf!("无法启动新版本: {}", e))?;
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn apply(_file: &Path) -> Result<(), String> {
    Err(tr("当前系统不支持自动更新").into())
}

impl Session {
    /// 打开更新对话框并检查最新版本
    pub fn open_client_update(&mut self) {
        self.client_update.open = true;
        if !self.client_update.phase.working() && self.client_update.phase != Phase::Ready {
            self.check_client_update();
        }
    }

    pub fn check_client_update(&mut self) {
        if self.client_update.phase.working() {
            return;
        }
        self.client_update.phase = Phase::Checking;
        self.client_update
            .background(async { Msg::Release(upgrade::fetch_release().await) });
    }

    pub fn poll_client_update(&mut self) {
        while let Ok(msg) = self.client_update.rx.try_recv() {
            let u = &mut self.client_update;
            match msg {
                Msg::Release(Ok(release)) => {
                    u.latest = release.version.clone();
                    if !upgrade::newer(&release.version, env!("CARGO_PKG_VERSION")) {
                        u.phase = Phase::Current;
                        continue;
                    }
                    let wanted = asset_name(
                        std::env::consts::OS,
                        std::env::consts::ARCH,
                        &release.version,
                    );
                    let found =
                        wanted.and_then(|n| release.assets.into_iter().find(|a| a.name == n));
                    match found {
                        Some(asset) => {
                            u.asset = Some(asset);
                            u.phase = Phase::Available;
                        }
                        None => {
                            u.phase = Phase::Failed(tr("最新版本没有适合本机系统的安装包").into())
                        }
                    }
                }
                Msg::Release(Err(e)) | Msg::Downloaded(Err(e)) => u.phase = Phase::Failed(e),
                Msg::Downloaded(Ok(path)) => {
                    u.file = Some(path);
                    u.phase = Phase::Ready;
                }
            }
        }
    }

    pub fn download_client_update(&mut self) {
        let u = &mut self.client_update;
        let Some(asset) = u.asset.clone() else {
            return;
        };
        if u.phase != Phase::Available {
            return;
        }
        u.phase = Phase::Downloading;
        let version = u.latest.clone();
        u.background(async move { Msg::Downloaded(download(asset, version).await) });
    }

    /// 替换并重启
    pub fn install_client_update(&mut self) {
        let Some(file) = self.client_update.file.clone() else {
            return;
        };
        if self.unsaved() {
            self.client_update.phase =
                Phase::Failed(tr("还有未保存的修改或进行中的传输，请先处理后再更新").into());
            return;
        }
        match apply(&file) {
            Ok(()) => {
                self.client_update.open = false;
                self.quit = true;
            }
            Err(e) => self.client_update.phase = Phase::Failed(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_installer_for_this_platform() {
        assert_eq!(
            asset_name("macos", "aarch64", "0.2.0").as_deref(),
            Some("V8-0.2.0-arm64.dmg")
        );
        assert_eq!(
            asset_name("macos", "x86_64", "0.2.0").as_deref(),
            Some("V8-0.2.0-x86_64.dmg")
        );
        assert_eq!(
            asset_name("windows", "x86_64", "0.2.0").as_deref(),
            Some("ops-client.exe")
        );
        assert_eq!(asset_name("linux", "x86_64", "0.2.0"), None);
    }
}
