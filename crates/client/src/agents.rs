//! AI 助手（ACP agent）的注册信息：名称、可执行文件、解释器、参数与环境变量。
//! 环境变量里可能有密钥，文件仅当前用户可读。

use crate::profiles;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentConfig {
    pub id: String,
    pub name: String,
    pub executable: String,
    /// 可执行文件是脚本时填写，解释器以它为第一个参数运行
    #[serde(default)]
    pub interpreter: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// 自定义模型提供商（通过 ACP 的 `providers/set` 交给 agent）；为空则用 agent 自带的登录与默认服务
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderConfig>,
    /// 不在本机挂 V8 的 MCP 服务器工具：agent 不在本机运行（如远程 ACP 代理）时它连不上本机的 MCP 服务，
    /// 改为请代理在它那一侧提供同名的工具，调用经 ACP 的 `_v8/tool` 请求回到这里执行
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_mcp: bool,
}

/// 自定义模型提供商：接口地址与密钥
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub url: String,
    #[serde(default)]
    pub api_key: String,
    /// 携带密钥的请求头；为 Authorization 时自动加 `Bearer ` 前缀
    #[serde(default = "default_key_header")]
    pub key_header: String,
}

fn default_key_header() -> String {
    "Authorization".into()
}

impl Default for ProviderConfig {
    fn default() -> Self {
        ProviderConfig {
            url: String::new(),
            api_key: String::new(),
            key_header: default_key_header(),
        }
    }
}

impl ProviderConfig {
    /// `providers/set` 的请求头；没有密钥时为空
    pub fn headers(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut map = serde_json::Map::new();
        let key = self.api_key.trim();
        let name = self.key_header.trim();
        if !key.is_empty() && !name.is_empty() {
            let value = if name.eq_ignore_ascii_case("authorization")
                && !key.to_ascii_lowercase().starts_with("bearer ")
            {
                format!("Bearer {key}")
            } else {
                key.to_string()
            };
            map.insert(name.into(), value.into());
        }
        map
    }
}

impl AgentConfig {
    pub fn new(name: &str, executable: &str, args: &[&str]) -> AgentConfig {
        AgentConfig {
            id: new_id(),
            name: name.into(),
            executable: executable.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            ..AgentConfig::default()
        }
    }

    /// 远程代理用本程序的桥接模式运行，注册时记下的是当时的程序路径；
    /// 程序被移动、改名或升级替换后该路径失效，此时改用当前正在运行的程序
    fn bridge_fallback(&self, executable: String, args: &[String]) -> String {
        if args.first().map(String::as_str) == Some(crate::acp_bridge::FLAG)
            && !std::path::Path::new(&executable).is_file()
        {
            if let Ok(exe) = std::env::current_exe() {
                return exe.to_string_lossy().into_owned();
            }
        }
        executable
    }

    /// 实际启动的程序与参数
    pub fn command(&self) -> (String, Vec<String>) {
        let executable = self.executable.trim().to_string();
        let interpreter = self.interpreter.trim();
        let args: Vec<String> = self
            .args
            .iter()
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect();
        if interpreter.is_empty() {
            (self.bridge_fallback(executable, &args), args)
        } else {
            let mut all = vec![executable];
            all.extend(args);
            (interpreter.to_string(), all)
        }
    }

    /// 还不能保存的原因
    pub fn problem(&self) -> Option<&'static str> {
        use ops_client::i18n::tr;
        if self.name.trim().is_empty() {
            Some(tr("请填写名称"))
        } else if self.executable.trim().is_empty() {
            Some(tr("请填写可执行文件"))
        } else if self
            .env
            .iter()
            .any(|(k, _)| k.trim().is_empty() || k.contains('='))
        {
            Some(tr("环境变量名称无效"))
        } else if self.provider.as_ref().is_some_and(|p| {
            let url = p.url.trim();
            !(url.starts_with("http://") || url.starts_with("https://"))
        }) {
            Some(tr("模型提供商的地址需以 http:// 或 https:// 开头"))
        } else {
            None
        }
    }
}

fn new_id() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{nanos:x}{n:x}")
}

/// 手动添加时的预设（Claude Code 与 Codex 使用一键配置）
pub fn presets() -> Vec<AgentConfig> {
    vec![AgentConfig::new(
        "Gemini CLI",
        "gemini",
        &["--experimental-acp"],
    )]
}

fn path() -> Result<PathBuf> {
    Ok(profiles::config_dir()?.join("agents.json"))
}

pub fn load() -> Vec<AgentConfig> {
    path()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default()
}

pub fn save(list: &[AgentConfig]) -> Result<()> {
    let p = path()?;
    std::fs::create_dir_all(p.parent().context("path")?)?;
    let tmp = p.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(&tmp)?, &serde_json::to_vec_pretty(list)?)?;
    std::fs::rename(tmp, p)?;
    Ok(())
}

/// 图形界面启动的程序往往只有最精简的 PATH，补上常见的安装位置
pub fn search_path() -> String {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.retain(|d| !d.as_os_str().is_empty());
    let mut extra: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        // 安装 Node.js 后本程序若未重启，拿到的仍是旧 PATH，直接补上默认位置
        for var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(d) = std::env::var_os(var) {
                extra.push(PathBuf::from(d).join("nodejs"));
            }
        }
        if let Some(d) = std::env::var_os("LOCALAPPDATA") {
            extra.push(PathBuf::from(&d).join("Programs").join("nodejs"));
            extra.push(PathBuf::from(&d).join("Volta").join("bin"));
        }
        if let Some(d) = std::env::var_os("APPDATA") {
            extra.push(PathBuf::from(d).join("npm"));
        }
        if let Some(d) = std::env::var_os("NVM_SYMLINK") {
            extra.push(PathBuf::from(d));
        }
        // fnm 每个终端的 multishell 目录是临时的，改用它的默认版本别名
        let fnm_roots = [
            std::env::var_os("FNM_DIR").map(PathBuf::from),
            std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("fnm")),
            std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("fnm")),
        ];
        for root in fnm_roots.into_iter().flatten() {
            extra.push(root.join("aliases").join("default"));
        }
    }
    #[cfg(not(windows))]
    extra.extend(["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"].map(PathBuf::from));
    if let Some(home) = dirs::home_dir() {
        for d in [".local/bin", ".cargo/bin", ".volta/bin", ".bun/bin"] {
            extra.push(home.join(d));
        }
    }
    for d in extra {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    std::env::join_paths(dirs)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 某目录下 `program` 的实际文件；Windows 上依次尝试 .exe/.cmd 等可执行扩展名
fn locate_in(dir: &std::path::Path, program: &str) -> Option<PathBuf> {
    let plain = dir.join(program);
    #[cfg(windows)]
    {
        let has_ext = std::path::Path::new(program).extension().is_some();
        if has_ext && plain.is_file() {
            return Some(plain);
        }
        for ext in ["exe", "cmd", "bat", "com"] {
            let p = dir.join(format!("{program}.{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
        None
    }
    #[cfg(not(windows))]
    plain.is_file().then_some(plain)
}

pub fn resolve(program: &str, path: &str) -> PathBuf {
    if program.contains('/') || program.contains(std::path::MAIN_SEPARATOR) {
        return PathBuf::from(program);
    }
    std::env::split_paths(path)
        .find_map(|d| locate_in(&d, program))
        .unwrap_or_else(|| PathBuf::from(program))
}

/// 在补全后的 PATH 中查找程序
pub fn find(program: &str) -> Option<PathBuf> {
    let path = search_path();
    let found = resolve(program, &path);
    found.is_file().then_some(found)
}

/// 可以一键配置的 agent
pub struct Spec {
    pub id: &'static str,
    pub name: &'static str,
    /// 适配器的 npm 包名与它提供的命令
    pub package: &'static str,
    pub bin: &'static str,
    /// agent 自带的命令行程序，用于提示用户是否已安装
    pub cli: &'static str,
}

pub const SPECS: [Spec; 2] = [
    Spec {
        id: "builtin-claude",
        name: "Claude Code",
        package: "@agentclientprotocol/claude-agent-acp",
        bin: "claude-agent-acp",
        cli: "claude",
    },
    Spec {
        id: "builtin-codex",
        name: "Codex",
        package: "@agentclientprotocol/codex-acp",
        bin: "codex-acp",
        cli: "codex",
    },
];

/// 本机对某个 agent 的检测结果
pub struct Detection {
    pub spec: &'static Spec,
    /// agent 命令行程序
    pub cli: Option<PathBuf>,
    /// 是否找到登录信息（只是提示，不保证有效）
    pub signed_in: bool,
    /// 已安装的 ACP 适配器
    pub adapter: Option<PathBuf>,
    /// 可用来安装适配器的 npm
    pub npm: Option<PathBuf>,
    pub configured: bool,
}

/// 一键配置使用的私有安装目录（npm 的 --prefix）
pub fn install_dir(spec: &Spec) -> Result<PathBuf> {
    Ok(profiles::config_dir()?.join("agents").join(spec.bin))
}

fn signed_in(spec: &Spec) -> bool {
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    match spec.cli {
        "claude" => {
            std::env::var_os("ANTHROPIC_API_KEY").is_some()
                || std::fs::read_to_string(home.join(".claude.json"))
                    .is_ok_and(|t| t.contains("oauthAccount"))
        }
        _ => {
            std::env::var_os("OPENAI_API_KEY").is_some() || home.join(".codex/auth.json").is_file()
        }
    }
}

/// 适配器的候选位置：私有安装目录、PATH、`~/.local/<名称>/bin`
fn find_adapter(spec: &Spec) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    // npm 的 --prefix 在 Unix 下把命令放在 bin/，Windows 下直接放在 prefix 根目录
    if let Ok(dir) = install_dir(spec) {
        candidates.push(dir.join("bin"));
        candidates.push(dir);
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local").join(spec.bin).join("bin"));
    }
    candidates
        .into_iter()
        .find_map(|d| locate_in(&d, spec.bin))
        .or_else(|| find(spec.bin))
}

pub fn detect(registered: &[AgentConfig]) -> Vec<Detection> {
    SPECS
        .iter()
        .map(|spec| Detection {
            spec,
            cli: find(spec.cli),
            signed_in: signed_in(spec),
            adapter: find_adapter(spec),
            npm: find("npm"),
            configured: registered.iter().any(|a| a.id == spec.id),
        })
        .collect()
}

/// 用适配器生成注册信息；id 固定，重复配置会覆盖原有项
pub fn config_for(spec: &Spec, adapter: &std::path::Path) -> AgentConfig {
    AgentConfig {
        id: spec.id.into(),
        name: spec.name.into(),
        executable: adapter.to_string_lossy().into_owned(),
        ..AgentConfig::default()
    }
}

/// 加入或替换同 id 的注册项
pub fn upsert(list: &mut Vec<AgentConfig>, config: AgentConfig) {
    match list.iter_mut().find(|a| a.id == config.id) {
        Some(existing) => {
            // 保留用户加过的参数与环境变量
            let (args, env) = (existing.args.clone(), existing.env.clone());
            *existing = AgentConfig {
                args,
                env,
                ..config
            };
        }
        None => list.push(config),
    }
}

/// 把适配器安装到私有目录（阻塞，最长 5 分钟）。返回适配器命令的路径。
pub fn install(spec: &Spec) -> Result<PathBuf> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let npm = find("npm").context(ops_client::i18n::tr("未找到 npm，请先安装 Node.js"))?;
    let dir = install_dir(spec)?;
    std::fs::create_dir_all(&dir)?;
    let mut child = Command::new(npm)
        .args(["install", "-g", "--prefix"])
        .arg(&dir)
        .args([spec.package, "--no-audit", "--no-fund", "--loglevel=error"])
        .env("PATH", search_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context(ops_client::i18n::tr("无法运行 npm"))?;
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > std::time::Duration::from_secs(300) {
            let _ = child.kill();
            anyhow::bail!("{}", ops_client::i18n::tr("安装超时"));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    if !status.success() {
        let mut text = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut text);
        }
        let tail: Vec<&str> = text.lines().rev().take(6).collect();
        anyhow::bail!(ops_client::tf!(
            "npm 安装失败：{}",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        ));
    }
    locate_in(&dir.join("bin"), spec.bin)
        .or_else(|| locate_in(&dir, spec.bin))
        .with_context(|| ops_client::tf!("安装完成但没有找到 {}", spec.bin))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_bridge_path_falls_back_to_current_exe() {
        let gone = "/definitely/missing/ops-client";
        let bridge = AgentConfig::new("远程", gone, &[crate::acp_bridge::FLAG, "ws://1.2.3.4:5"]);
        let (program, _) = bridge.command();
        assert_eq!(
            program,
            std::env::current_exe().unwrap().to_string_lossy().as_ref()
        );
        // 普通 agent 不受影响
        let other = AgentConfig::new("x", gone, &["--acp"]);
        assert_eq!(other.command().0, gone);
    }

    #[test]
    fn provider_headers_add_bearer_for_authorization() {
        let mut p = ProviderConfig {
            url: "https://x".into(),
            api_key: "sk-1".into(),
            key_header: "Authorization".into(),
        };
        assert_eq!(p.headers()["Authorization"], "Bearer sk-1");
        p.api_key = "Bearer sk-2".into();
        assert_eq!(p.headers()["Authorization"], "Bearer sk-2");
        p.key_header = "x-api-key".into();
        p.api_key = "sk-3".into();
        assert_eq!(p.headers()["x-api-key"], "sk-3");
        p.api_key = " ".into();
        assert!(p.headers().is_empty());
    }

    #[test]
    fn interpreter_runs_the_executable_as_argument() {
        let mut a = AgentConfig::new("x", " /opt/acp/cli.js ", &["--flag", " "]);
        assert_eq!(
            a.command(),
            ("/opt/acp/cli.js".into(), vec!["--flag".into()])
        );
        a.interpreter = "/opt/homebrew/bin/node".into();
        assert_eq!(
            a.command(),
            (
                "/opt/homebrew/bin/node".into(),
                vec!["/opt/acp/cli.js".into(), "--flag".into()]
            )
        );
    }

    #[test]
    fn validation() {
        let mut a = AgentConfig::new("Codex", "codex-acp", &[]);
        assert!(a.problem().is_none());
        a.env.push(("A=B".into(), "1".into()));
        assert!(a.problem().is_some());
        a.env.clear();
        a.name.clear();
        assert!(a.problem().is_some());
    }

    #[test]
    fn upsert_replaces_by_id_and_keeps_user_settings() {
        let spec = &SPECS[1];
        let mut list = vec![AgentConfig::new("Other", "x", &[])];
        upsert(
            &mut list,
            config_for(spec, std::path::Path::new("/a/codex-acp")),
        );
        assert_eq!(list.len(), 2);
        list[1].args.push("--flag".into());
        list[1].env.push(("K".into(), "V".into()));
        upsert(
            &mut list,
            config_for(spec, std::path::Path::new("/b/codex-acp")),
        );
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].executable, "/b/codex-acp");
        assert_eq!(list[1].args, ["--flag"]);
        assert_eq!(list[1].env.len(), 1);
        assert!(detect(&list)
            .iter()
            .any(|d| d.spec.id == spec.id && d.configured));
    }

    #[test]
    fn presets_are_valid_and_unique() {
        let list = presets();
        assert!(list.iter().all(|p| p.problem().is_none()));
        let mut ids: Vec<_> = list.iter().map(|p| p.id.clone()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), list.len());
    }
}
