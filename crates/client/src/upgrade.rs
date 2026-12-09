//! 在线升级服务端。
//!
//! 客户端从 GitHub Release 取得最新版本与对应架构的安装包（走客户端设置的网络代理），
//! 校验 sha256 后经现有连接上传到服务器，再由服务器上的安装脚本替换程序并重启服务。
//! 只使用文件上传与命令执行这两个旧版服务端就已具备的请求，所以也能升级还没有该功能的旧版服务端。

use crate::app::{Session, Tag, ToastKind};
use base64::{engine::general_purpose::STANDARD, Engine};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{ExecResult, Request, Response, FEATURE_EXEC, FEATURE_FILES, FILE_CHUNK};
use sha2::{Digest, Sha256};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

const REPO: &str = "card163/v8";
/// 安装包在服务器上的临时位置
const REMOTE_PACKAGE: &str = "/var/tmp/opsd-upgrade.tar.gz";
const UPLOAD_ID: &str = "c0ffee0badc0de";
/// 安装脚本检测到服务将被重启时输出的标记
const STARTED: &str = "OPSD_UPGRADE_STARTED";
const MANUAL: &str = "OPSD_UPGRADE_MANUAL";

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Idle,
    /// 正在查询最新版本
    Checking,
    /// 已是最新
    Current,
    /// 有新版本可升级
    Available,
    /// 正在确认服务器的 CPU 架构
    Arch,
    Downloading,
    Uploading {
        done: usize,
        total: usize,
    },
    Installing,
    /// 已替换程序，但需要手动重启服务
    Manual,
    Failed(String),
}

impl Phase {
    /// 升级进行中，不能重新检查或关闭
    pub fn working(&self) -> bool {
        matches!(
            self,
            Phase::Arch
                | Phase::Downloading
                | Phase::Uploading { .. }
                | Phase::Installing
                | Phase::Checking
        )
    }
}

/// 升级过程中等待服务器回复的步骤
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Arch,
    Chunk,
    Install,
}

enum Msg {
    Latest(Result<Release, String>),
    Package(Result<Vec<u8>, String>),
}

pub struct Upgrade {
    pub open: bool,
    pub phase: Phase,
    pub latest: String,
    assets: Vec<Asset>,
    /// 升级到的版本，连接因重启断开后用于提示
    pub target: String,
    package: Vec<u8>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    runtime: Option<tokio::runtime::Handle>,
    repaint: Option<eframe::egui::Context>,
}

impl Upgrade {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        Upgrade {
            open: false,
            phase: Phase::Idle,
            latest: String::new(),
            assets: Vec::new(),
            target: String::new(),
            package: Vec::new(),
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

/// `0.1.9` → `[0, 1, 9]`；无法解析时为 `None`
fn parse_version(v: &str) -> Option<Vec<u64>> {
    let parts: Option<Vec<u64>> = v
        .trim()
        .trim_start_matches('v')
        .split('.')
        .map(|p| p.parse().ok())
        .collect();
    parts.filter(|p| !p.is_empty())
}

pub fn newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

pub fn http() -> Result<reqwest::Client, String> {
    crate::cloud::guard::build_client_timeout(true, Duration::from_secs(300))
        .map_err(|e| format!("{e:#}"))
}

/// Release 里的一个文件
#[derive(Debug, Clone)]
pub struct Asset {
    pub name: String,
    pub url: String,
    /// `sha256:<十六进制>`，由 GitHub 在上传时计算
    pub digest: String,
}

pub struct Release {
    pub version: String,
    pub assets: Vec<Asset>,
}

/// 服务端与客户端独立发版：标签分别为 `server-vX.Y.Z` 与 `client-vX.Y.Z`；
/// 早期不带前缀的 `vX.Y.Z` 同时包含两者
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Server,
    Client,
}

impl Kind {
    /// 标签对应的版本号；不属于该组件的标签返回 `None`
    fn version_of(self, tag: &str) -> Option<&str> {
        let prefix = match self {
            Kind::Server => "server-v",
            Kind::Client => "client-v",
        };
        let version = tag.strip_prefix(prefix).or_else(|| {
            tag.strip_prefix('v')
                .filter(|v| v.starts_with(|c: char| c.is_ascii_digit()))
        })?;
        parse_version(version).map(|_| version)
    }
}

/// 该组件的最新 Release（跳过草稿与预发布，按版本号而不是发布时间比较）
pub async fn fetch_release(kind: Kind) -> Result<Release, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases?per_page=50");
    let reply = http()?
        .get(url)
        .header("User-Agent", "v8-client")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| tf!("无法连接 GitHub: {}", e))?;
    if !reply.status().is_success() {
        return Err(tf!("查询最新版本失败（HTTP {}）", reply.status().as_u16()));
    }
    let json: serde_json::Value = reply
        .json()
        .await
        .map_err(|e| tf!("无法解析最新版本信息: {}", e))?;
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    let mut best: Option<(Vec<u64>, &serde_json::Value, String)> = None;
    for item in json.as_array().into_iter().flatten() {
        if item["draft"].as_bool() == Some(true) || item["prerelease"].as_bool() == Some(true) {
            continue;
        }
        let tag = text(&item["tag_name"]);
        let Some(version) = kind.version_of(&tag) else {
            continue;
        };
        let Some(key) = parse_version(version) else {
            continue;
        };
        if best.as_ref().is_none_or(|(k, _, _)| key > *k) {
            best = Some((key, item, version.to_string()));
        }
    }
    let Some((_, item, version)) = best else {
        return Err(tr("没有找到可用的发布版本").into());
    };
    let assets = item["assets"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|a| Asset {
                    name: text(&a["name"]),
                    url: text(&a["browser_download_url"]),
                    digest: text(&a["digest"]),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Release { version, assets })
}

pub async fn get_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let reply = client
        .get(url)
        .header("User-Agent", "v8-client")
        .send()
        .await
        .map_err(|e| tf!("下载失败: {}", e))?;
    if !reply.status().is_success() {
        return Err(tf!("下载失败（HTTP {}）", reply.status().as_u16()));
    }
    reply
        .bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| tf!("下载失败: {}", e))
}

/// 下载 Release 里的文件，按 GitHub 给出的 sha256 校验
pub async fn download_verified(asset: Asset) -> Result<Vec<u8>, String> {
    let expected = asset
        .digest
        .strip_prefix("sha256:")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if expected.len() != 64 {
        return Err(tr("缺少安装包的校验信息，已放弃升级").into());
    }
    let data = get_bytes(&http()?, &asset.url).await?;
    let actual: String = Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual != expected {
        return Err(tr("安装包校验失败（sha256 不一致），已放弃升级").into());
    }
    Ok(data)
}

fn install_script(version: &str) -> String {
    // 先在临时目录里确认新程序能在本机运行且版本正确，再交给安装脚本。
    // 安装脚本会重启 opsd，所以用 systemd-run 放到 opsd 的进程组之外延后执行，
    // 否则重启时脚本会连同 opsd 一起被终止。
    format!(
        r#"set -e
D=/var/tmp/opsd-upgrade
rm -rf "$D"
mkdir -p "$D"
tar xzf {REMOTE_PACKAGE} -C "$D" --strip-components=1
rm -f {REMOTE_PACKAGE}
chmod +x "$D/opsd" "$D/install.sh"
"$D/opsd" --version | grep -q '{version}' || {{ echo "新版本程序无法在本机运行或版本不符"; exit 1; }}
if [ -d /run/systemd/system ] && command -v systemd-run >/dev/null 2>&1; then
  # 旧版 systemd（如 CentOS 7 的 219）不认识 --collect / --no-block，依次降级重试
  U="opsd-upgrade-$(date +%s)"
  J="sleep 3; cd $D && ./install.sh > $D/install.log 2>&1"
  systemd-run --no-block --collect --unit="$U" sh -c "$J" >/dev/null 2>&1 \
    || systemd-run --no-block --unit="$U" sh -c "$J" >/dev/null 2>&1 \
    || systemd-run --unit="$U" sh -c "$J" >/dev/null 2>&1 \
    || {{ echo "systemd-run 启动安装脚本失败"; exit 1; }}
  echo {STARTED}
else
  cd "$D" && ./install.sh --no-service
  echo {MANUAL}
fi
"#
    )
}

impl Session {
    /// 打开升级对话框并检查最新版本
    pub fn open_upgrade(&mut self) {
        self.upgrade.open = true;
        if !self.upgrade.phase.working() {
            self.check_upgrade();
        }
    }

    pub fn check_upgrade(&mut self) {
        if self.upgrade.phase.working() {
            return;
        }
        self.upgrade.phase = Phase::Checking;
        self.upgrade
            .background(async { Msg::Latest(fetch_release(Kind::Server).await) });
    }

    /// 取回后台任务的结果，推进升级流程
    pub fn poll_upgrade(&mut self) {
        while let Ok(msg) = self.upgrade.rx.try_recv() {
            match msg {
                Msg::Latest(Ok(Release { version, assets })) => {
                    self.upgrade.assets = assets;
                    let current = self
                        .system()
                        .map(|i| i.server_version.clone())
                        .unwrap_or_default();
                    self.upgrade.phase = if newer(&version, &current) {
                        Phase::Available
                    } else {
                        Phase::Current
                    };
                    self.upgrade.latest = version;
                }
                Msg::Latest(Err(e)) => self.upgrade.phase = Phase::Failed(e),
                Msg::Package(Ok(data)) => {
                    self.upgrade.package = data;
                    self.upload_chunk(0);
                }
                Msg::Package(Err(e)) => self.upgrade_failed(e),
            }
        }
    }

    pub fn start_upgrade(&mut self) {
        if self.upgrade.phase != Phase::Available {
            return;
        }
        for feature in [FEATURE_EXEC, FEATURE_FILES] {
            if !self.client.supports(feature) {
                let reason = if feature == FEATURE_EXEC {
                    tr("服务器已关闭命令执行（配置项 allow_exec），无法在线升级")
                } else {
                    tr("服务端不支持文件上传，无法在线升级")
                };
                return self.upgrade_failed(reason.into());
            }
        }
        self.upgrade.target = self.upgrade.latest.clone();
        self.upgrade.phase = Phase::Arch;
        self.send(
            Request::ExecRun {
                command: "uname -m 2>/dev/null".into(),
                cwd: None,
                timeout_secs: 15,
            },
            Tag::Upgrade(Step::Arch),
        );
    }

    fn upgrade_failed(&mut self, error: String) {
        self.upgrade.package = Vec::new();
        self.upgrade.phase = Phase::Failed(error);
    }

    fn upload_chunk(&mut self, offset: usize) {
        let total = self.upgrade.package.len();
        let end = (offset + FILE_CHUNK).min(total);
        let data = STANDARD.encode(&self.upgrade.package[offset..end]);
        self.upgrade.phase = Phase::Uploading { done: end, total };
        self.send(
            Request::FileUpload {
                path: REMOTE_PACKAGE.into(),
                id: UPLOAD_ID.into(),
                offset: offset as u64,
                data,
                done: end == total,
                overwrite: true,
            },
            Tag::Upgrade(Step::Chunk),
        );
    }

    /// 服务器对升级过程中某个请求的回复
    pub fn upgrade_replied(&mut self, step: Step, result: Result<Response, String>) {
        let response = match result {
            Ok(r) => r,
            Err(e) => return self.upgrade_failed(e),
        };
        match (step, response) {
            (Step::Arch, Response::Exec(out)) => {
                // 登录 shell 可能在输出里混入 locale 之类的警告，只认识别得出的那一行
                let arch = out.output.lines().find_map(|l| match l.trim() {
                    "x86_64" | "amd64" => Some("x86_64"),
                    "aarch64" | "arm64" => Some("aarch64"),
                    _ => None,
                });
                let Some(arch) = arch else {
                    return self.upgrade_failed(tf!("不支持的服务器架构: {}", out.output.trim()));
                };
                self.upgrade.phase = Phase::Downloading;
                let name = format!("opsd-{}-linux-{arch}.tar.gz", self.upgrade.target);
                let Some(asset) = self.upgrade.assets.iter().find(|a| a.name == name).cloned()
                else {
                    return self
                        .upgrade_failed(tf!("最新版本没有适合该服务器的安装包（{}）", name));
                };
                self.upgrade
                    .background(async move { Msg::Package(download_verified(asset).await) });
            }
            (Step::Chunk, _) => {
                let total = self.upgrade.package.len();
                let done = match self.upgrade.phase {
                    Phase::Uploading { done, .. } => done,
                    _ => return,
                };
                if done < total {
                    return self.upload_chunk(done);
                }
                self.upgrade.package = Vec::new();
                self.upgrade.phase = Phase::Installing;
                self.send(
                    Request::ExecRun {
                        command: install_script(&self.upgrade.target),
                        cwd: None,
                        timeout_secs: 120,
                    },
                    Tag::Upgrade(Step::Install),
                );
            }
            (Step::Install, Response::Exec(out)) => self.installed(out),
            _ => self.upgrade_failed(tr("服务器响应异常").into()),
        }
    }

    fn installed(&mut self, out: ExecResult) {
        if out.exit_code != Some(0) {
            return self.upgrade_failed(out.output);
        }
        if out.output.contains(MANUAL) {
            self.upgrade.phase = Phase::Manual;
            self.toast(
                ToastKind::Warning,
                tr("已安装新版本，但无法自动重启服务，请在服务器上手动重启 opsd"),
            );
        }
        // STARTED：服务几秒后重启，连接随之断开，见 `closed_message`
    }

    /// 升级中连接断开是预期的结果，给出对应的提示
    pub fn upgrade_closed_message(&self) -> Option<String> {
        matches!(self.upgrade.phase, Phase::Installing).then(|| {
            tf!(
                "服务端正在升级到 {}，请稍候几秒后重新登录",
                self.upgrade.target
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_numerically() {
        assert!(newer("0.1.9", "0.1.8"));
        assert!(newer("0.1.10", "0.1.9"));
        assert!(newer("v1.0.0", "0.9.9"));
        assert!(!newer("0.1.9", "0.1.9"));
        assert!(!newer("0.1.8", "0.1.9"));
        assert!(!newer("garbage", "0.1.9"));
    }

    #[test]
    fn release_tags_belong_to_one_component() {
        assert_eq!(Kind::Server.version_of("server-v0.2.1"), Some("0.2.1"));
        assert_eq!(Kind::Client.version_of("server-v0.2.1"), None);
        assert_eq!(Kind::Client.version_of("client-v0.3.0"), Some("0.3.0"));
        assert_eq!(Kind::Server.version_of("client-v0.3.0"), None);
        // 早期的统一版本两者都算
        assert_eq!(Kind::Server.version_of("v0.2.0"), Some("0.2.0"));
        assert_eq!(Kind::Client.version_of("v0.2.0"), Some("0.2.0"));
        assert_eq!(Kind::Server.version_of("nightly"), None);
    }

    #[test]
    fn install_script_names_expected_version() {
        let s = install_script("0.2.0");
        assert!(s.contains("grep -q '0.2.0'"));
        assert!(s.contains(STARTED) && s.contains(MANUAL));
    }
}
