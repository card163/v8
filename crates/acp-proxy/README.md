# acp-proxy

独立的 ACP（Agent Client Protocol）代理服务，连接标准与 V8 设置里的「远程 ACP 代理」一致：把服务器上的 agent 以 WebSocket 提供给 V8（或任何 ACP 客户端）使用。独立 crate，不属于根 workspace，自带 `Cargo.lock` 与 `target`。

## V8 里怎么填

| 字段 | 填写 |
|---|---|
| 代理地址 | `服务器IP:8765`（只填 host:port） |
| 访问令牌 | 服务器上 `/etc/acp-proxy.env` 里的 `ACP_TOKEN` |
| agent 名称 | 留空用默认；服务器上有多个 agent 时填 `/etc/acp-proxy.agents` 里的名称 |

连接不加密：跨公网请用 VPN / SSH 隧道，或用 `--allow` 限制来源。

## 协议（与 V8 的 ACP 代理一致）

- 连接 `ws://地址:端口/?token=令牌[&agent=名称]`，路径任意；令牌也可放 `Authorization: Bearer 令牌`。令牌错误 401，agent 不存在 404。
- `agent` 按名称匹配（不区分大小写）；不填用 `--default-agent`，再不然用第一个。
- 每个连接一个 agent 子进程，JSON-RPC 消息按行原样双向转发；连接断开即结束子进程。代理自己的令牌不会传给 agent。
- 调整两处：
  1. `session/new|load|resume|fork` 的 `cwd` 在本机不存在时换成用户目录；
  2. 客户端在 `initialize` 里声明 `clientCapabilities._meta["v8.tools"]=true` 时，代理在本机起一个 MCP 服务（工具 `exec` / `read_file` / `write_file`）交给 agent，并关掉 agent 自带的本机工具；调用经 ACP 的 `_v8/tool` 请求回到客户端，在 V8 连接的服务器上执行。agent 需支持 HTTP MCP，否则 `session/new` 返回 `-32603`。
- 不含：自定义模型提供商（`providers/set`）。

## 运行

    acp-proxy --token <至少16位> \
      --agent 'Claude=claude-agent-acp' --agent 'Codex=codex-acp' \
      [--default-agent Claude] [--listen 0.0.0.0:8765] [--cwd /root] \
      [--max-conn 4] [--allow 10.0.0.0/8 --allow 1.2.3.4]

选项都可用环境变量：`ACP_TOKEN / ACP_LISTEN / ACP_AGENT / ACP_AGENTS_FILE / ACP_DEFAULT_AGENT / ACP_CWD / ACP_MAX_CONN / ACP_ALLOW`。`--agents-file` 每行一个 `名称=命令 参数…`，`#` 开头为注释。

## 安装

用 `scripts/build-release.sh` 打出 `dist/acp-proxy-<版本>-linux-<架构>.tar.gz`，在服务器上解压后：

    sudo ./install.sh [--port 8765] [--agent 名称=命令 ...] [--allow IP/CIDR ...] [--open-firewall]

默认会装 Node.js 18+ 与适配器 `@agentclientprotocol/claude-agent-acp`，并注册 systemd 服务；重复执行即升级，配置与令牌保留。完整选项见 `./install.sh --help`。

## 开发

    cargo test        # 单元测试 + 端到端测试（需要 python3，用来扮演假 agent）
    # Linux 静态二进制（需 zig + cargo-zigbuild + rustup 的 musl target）
    scripts/build-release.sh

端到端测试扮演 V8 客户端，覆盖握手、选 agent、令牌隔离、`cwd` 改写与完整的 `_v8/tool` 往返。
