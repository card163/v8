//! acp-proxy：独立的 ACP 代理服务，连接标准与 V8 的“远程 ACP 代理”一致。
//!
//! 客户端连 `ws://地址:端口/?token=令牌[&agent=名称]`（或带 `Authorization: Bearer 令牌`），
//! 每个连接启动一个 agent 子进程，ACP 的 JSON-RPC 消息原样双向转发。

macro_rules! log {
    ($($t:tt)*) => { eprintln!("[acp-proxy] {}", format_args!($($t)*)) };
}

mod mcp;
mod session;
mod util;

use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

/// 同时处于握手阶段（尚未鉴权）的连接上限
const PENDING_HANDSHAKES: usize = 64;

const USAGE: &str = "\
acp-proxy - standalone ACP proxy, compatible with V8's remote ACP proxy

USAGE:
    acp-proxy --token <TOKEN> [OPTIONS]

OPTIONS (each also readable from an env var):
    --token <TOKEN>         shared secret, at least 16 chars              [ACP_TOKEN] (required)
    --listen <ADDR>         listen address                  [ACP_LISTEN] (default 0.0.0.0:8765)
    --agent <NAME=CMD>      add an agent, repeatable; NAME is what clients pass as ?agent=
                            e.g. --agent 'Claude=claude-agent-acp'        [ACP_AGENT]
    --agents-file <FILE>    one `NAME=CMD` per line, `#` for comments     [ACP_AGENTS_FILE]
    --default-agent <NAME>  agent used when the client names none (default: the first)
                                                                          [ACP_DEFAULT_AGENT]
    --cwd <DIR>             working dir of agents, also the fallback when a client's
                            directory does not exist here (default: $HOME) [ACP_CWD]
    --max-conn <N>          concurrent authenticated sessions (default 4) [ACP_MAX_CONN]
    --handshake-timeout <S> seconds a new connection has to finish the WebSocket handshake
                            before it is dropped (default 10)             [ACP_HANDSHAKE_TIMEOUT]
    --allow <IP/CIDR>       only accept these sources (repeatable, comma-separated in the
                            env var; loopback is always accepted)         [ACP_ALLOW]

With no agent configured, `claude-agent-acp` is used.
Clients put `host:port` in V8's settings; V8 connects to ws://host:port/?token=...&agent=...";

#[derive(Debug, Clone)]
pub struct Agent {
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
}

pub struct Config {
    pub token: String,
    pub listen: SocketAddr,
    pub agents: Vec<Agent>,
    pub default_agent: Option<String>,
    pub cwd: Option<String>,
    pub max_conn: usize,
    pub handshake_timeout: std::time::Duration,
    pub allow: Vec<util::Cidr>,
}

/// `名称=命令 参数…`；没有名称时用可执行文件名
fn parse_agent(entry: &str) -> Result<Agent, String> {
    let entry = entry.trim();
    let (name, command) = match entry.split_once('=') {
        Some((n, c)) if !n.is_empty() && !n.contains(char::is_whitespace) && !n.contains('/') => {
            (Some(n.to_string()), c.trim())
        }
        _ => (None, entry),
    };
    let mut parts = command.split_whitespace().map(String::from);
    let program = parts
        .next()
        .ok_or_else(|| format!("empty agent command: {entry:?}"))?;
    let name = name.unwrap_or_else(|| program.rsplit('/').next().unwrap_or(&program).to_string());
    Ok(Agent {
        name,
        program,
        args: parts.collect(),
    })
}

fn parse_args() -> Result<Config, String> {
    let mut single: std::collections::HashMap<&str, String> = Default::default();
    let mut agents_cli: Vec<String> = Vec::new();
    let mut allow_cli: Vec<String> = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let key = match a.as_str() {
            "--token" => "token",
            "--listen" => "listen",
            "--agent" => "agent",
            "--agents-file" => "agents_file",
            "--default-agent" => "default_agent",
            "--cwd" => "cwd",
            "--max-conn" => "max_conn",
            "--handshake-timeout" => "handshake_timeout",
            "--allow" => "allow",
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        };
        let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
        match key {
            "agent" => agents_cli.push(v),
            "allow" => allow_cli.push(v),
            _ => {
                single.insert(key, v);
            }
        }
    }
    let get = |k: &str, env: &str| single.get(k).cloned().or_else(|| std::env::var(env).ok());

    let token = get("token", "ACP_TOKEN").ok_or("missing --token / ACP_TOKEN")?;
    if token.len() < 16 {
        return Err("token must be at least 16 characters".into());
    }
    let listen = get("listen", "ACP_LISTEN")
        .unwrap_or_else(|| "0.0.0.0:8765".into())
        .parse()
        .map_err(|e| format!("bad --listen: {e}"))?;

    let mut entries = agents_cli;
    if let Some(file) = get("agents_file", "ACP_AGENTS_FILE") {
        let text =
            std::fs::read_to_string(&file).map_err(|e| format!("cannot read {file}: {e}"))?;
        entries.extend(
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(String::from),
        );
    }
    if let Ok(e) = std::env::var("ACP_AGENT") {
        if !e.trim().is_empty() {
            entries.push(e);
        }
    }
    if entries.is_empty() {
        entries.push("claude-agent-acp".into());
    }
    let mut agents: Vec<Agent> = Vec::new();
    for e in &entries {
        let agent = parse_agent(e)?;
        if agents
            .iter()
            .any(|a| a.name.eq_ignore_ascii_case(&agent.name))
        {
            return Err(format!("duplicate agent name: {}", agent.name));
        }
        agents.push(agent);
    }
    let default_agent = get("default_agent", "ACP_DEFAULT_AGENT").filter(|d| !d.is_empty());
    if let Some(d) = &default_agent {
        if !agents.iter().any(|a| a.name.eq_ignore_ascii_case(d)) {
            return Err(format!("default agent not found: {d}"));
        }
    }

    let mut allow_specs = allow_cli;
    if let Ok(v) = std::env::var("ACP_ALLOW") {
        allow_specs.extend(v.split(',').map(String::from));
    }
    let allow = allow_specs
        .iter()
        .filter(|s| !s.trim().is_empty())
        .map(|s| util::Cidr::parse(s))
        .collect::<Result<Vec<_>, _>>()?;

    let max_conn = get("max_conn", "ACP_MAX_CONN")
        .map(|s| s.parse().map_err(|e| format!("bad --max-conn: {e}")))
        .transpose()?
        .unwrap_or(4);
    let handshake_secs: u64 = get("handshake_timeout", "ACP_HANDSHAKE_TIMEOUT")
        .map(|s| {
            s.parse()
                .map_err(|e| format!("bad --handshake-timeout: {e}"))
        })
        .transpose()?
        .unwrap_or(10);
    if handshake_secs == 0 {
        return Err("--handshake-timeout must be at least 1".into());
    }
    Ok(Config {
        token,
        listen,
        agents,
        default_agent,
        cwd: get("cwd", "ACP_CWD"),
        max_conn,
        handshake_timeout: std::time::Duration::from_secs(handshake_secs),
        allow,
    })
}

#[tokio::main]
async fn main() {
    let cfg = match parse_args() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let listener = TcpListener::bind(cfg.listen).await.unwrap_or_else(|e| {
        eprintln!("cannot bind {}: {e}", cfg.listen);
        std::process::exit(1);
    });
    let names: Vec<&str> = cfg.agents.iter().map(|a| a.name.as_str()).collect();
    log!(
        "listening on ws://{}/ , agents: {}",
        cfg.listen,
        names.join(", ")
    );
    // 名额只给通过鉴权的会话；握手阶段另有上限，扫描器之类的空连接占不满，也占不久（见握手超时）
    let sessions = Arc::new(Semaphore::new(cfg.max_conn));
    let handshakes = Arc::new(Semaphore::new(PENDING_HANDSHAKES));

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            r = listener.accept() => {
                let Ok((stream, peer)) = r else { continue };
                // 同时处于握手阶段的连接太多：直接丢弃，不记日志（公网上的扫描流量会刷屏）
                let Ok(pending) = handshakes.clone().try_acquire_owned() else {
                    continue;
                };
                tokio::spawn(session::serve(stream, peer, cfg.clone(), sessions.clone(), pending));
            }
        }
    }
    log!("shutting down");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_entries() {
        let a = parse_agent("Codex=codex-acp --flag x=1").unwrap();
        assert_eq!(
            (a.name.as_str(), a.program.as_str()),
            ("Codex", "codex-acp")
        );
        assert_eq!(a.args, ["--flag", "x=1"]);
        let b = parse_agent("/usr/local/bin/claude-agent-acp").unwrap();
        assert_eq!(b.name, "claude-agent-acp");
        // 参数里的 = 不是名称分隔符
        let c = parse_agent("node --foo=bar agent.js").unwrap();
        assert_eq!((c.name.as_str(), c.program.as_str()), ("node", "node"));
        assert!(parse_agent("  ").is_err());
        assert!(parse_agent("X=").is_err());
    }
}
