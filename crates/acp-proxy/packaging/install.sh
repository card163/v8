#!/bin/sh
# acp-proxy 安装脚本：安装代理二进制、Node.js 与 ACP 适配器，并注册 systemd 服务。
# 支持: Debian / Ubuntu / CentOS / RHEL / Rocky / AlmaLinux / Alibaba Cloud Linux / Anolis 等（apt / dnf / yum）
set -eu

BIN_DEST=/usr/local/bin/acp-proxy
ENV_FILE=/etc/acp-proxy.env
AGENTS_FILE=/etc/acp-proxy.agents
UNIT=/etc/systemd/system/acp-proxy.service
ADAPTER_PKG=@agentclientprotocol/claude-agent-acp
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)

BINARY=""
PORT=8765
BIND=0.0.0.0
AGENTS=""
DEFAULT_AGENT=""
ALLOW=""
RUN_USER=root
WORKDIR=""
MAX_CONN=4
NPM_REGISTRY=""
TOKEN_FILE=""
NO_AGENT=0
UPGRADE_AGENT=0
OPEN_FIREWALL=0
NO_SERVICE=0
UNINSTALL=0
PURGE=0

usage() {
    cat <<'USAGE'
用法: sudo ./install.sh [选项]

  --binary <文件>        acp-proxy 可执行文件（默认使用脚本同目录下的 acp-proxy）
  --port <端口>          监听端口，默认 8765（仅首次安装生效）
  --bind <地址>          监听地址，默认 0.0.0.0；放在反向代理后面时可用 127.0.0.1
  --agent <名称=命令>    添加一个 agent，可重复；名称就是 V8 里填的“agent 名称”
                         例: --agent 'Claude=claude-agent-acp' --agent 'Codex=codex-acp'
                         不指定时默认只有 Claude=claude-agent-acp（并自动安装其适配器）
  --default-agent <名称> 客户端没指定 agent 时使用的那个，默认第一个
  --allow <IP/CIDR>      只接受这些来源的连接，可重复（本机回环始终允许；仅首次安装生效）
  --user <用户名>        以该用户运行服务，默认 root（该用户需要自己登录 Claude）
  --cwd <目录>           agent 的工作目录，默认为运行用户的家目录
  --max-conn <N>         最大并发会话数，默认 4
  --token-file <文件>    从文件读取 token（至少 16 位）；默认随机生成
  --npm-registry <URL>   安装适配器时使用的 npm 镜像，例如 https://registry.npmmirror.com
  --no-agent             不安装 Node.js 与适配器（agent 由你自己提供）
  --upgrade-agent        适配器已安装时也重新安装（升级到最新版）；默认已装则跳过
  --open-firewall        在 ufw / firewalld 中放行监听端口（云厂商安全组仍需自行放行）
  --no-service           不注册 systemd 服务（容器等环境）
  --uninstall            卸载程序与服务（保留配置；不会卸载 Node.js 与适配器）
  --purge                与 --uninstall 一起使用：同时删除配置文件（含 token）
  -h, --help             显示帮助

重复执行本脚本即为升级：配置与 token 都会保留，端口等选项不会被覆盖。
USAGE
}

info() { printf '==> %s\n' "$*"; }
warn() { printf '警告: %s\n' "$*" >&2; }
die() { printf '错误: %s\n' "$*" >&2; exit 1; }
need_value() { [ $# -ge 2 ] && [ -n "$2" ] || die "选项 $1 缺少参数"; }

while [ $# -gt 0 ]; do
    case "$1" in
        --binary) need_value "$@"; BINARY=$2; shift ;;
        --port)
            need_value "$@"
            case "$2" in *[!0-9]*) die "--port 必须是数字: $2" ;; esac
            { [ "$2" -ge 1 ] && [ "$2" -le 65535 ]; } || die "--port 超出范围: $2"
            PORT=$2; shift ;;
        --bind)
            need_value "$@"
            case "$2" in *[!0-9A-Fa-f.:]*) die "--bind 含非法字符: $2" ;; esac
            BIND=$2; shift ;;
        --agent)
            need_value "$@"
            if [ -z "$AGENTS" ]; then AGENTS=$2; else AGENTS="$AGENTS
$2"; fi
            shift ;;
        --default-agent) need_value "$@"; DEFAULT_AGENT=$2; shift ;;
        --allow)
            need_value "$@"
            case "$2" in *[!0-9A-Fa-f.:/]*) die "--allow 含非法字符: $2" ;; esac
            ALLOW="${ALLOW:+$ALLOW,}$2"; shift ;;
        --user) need_value "$@"; RUN_USER=$2; shift ;;
        --cwd) need_value "$@"; WORKDIR=$2; shift ;;
        --max-conn)
            need_value "$@"
            case "$2" in ''|*[!0-9]*) die "--max-conn 必须是正整数: $2" ;; esac
            MAX_CONN=$2; shift ;;
        --token-file) need_value "$@"; TOKEN_FILE=$2; shift ;;
        --npm-registry) need_value "$@"; NPM_REGISTRY=$2; shift ;;
        --no-agent) NO_AGENT=1 ;;
        --upgrade-agent) UPGRADE_AGENT=1 ;;
        --open-firewall) OPEN_FIREWALL=1 ;;
        --no-service) NO_SERVICE=1 ;;
        --uninstall) UNINSTALL=1 ;;
        --purge) PURGE=1 ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; die "未知选项: $1" ;;
    esac
    shift
done

[ "$(id -u)" -eq 0 ] || die "请使用 root 运行（sudo ./install.sh）"
[ "$(uname -s)" = Linux ] || die "仅支持 Linux"
[ "$PURGE" -eq 0 ] || [ "$UNINSTALL" -eq 1 ] || die "--purge 只能与 --uninstall 一起使用"
# 没指定 agent 时默认 Claude；只有用到 claude-agent-acp 时才需要安装它的适配器
if [ -z "$AGENTS" ]; then
    AGENTS="Claude=claude-agent-acp"
elif ! printf '%s\n' "$AGENTS" | grep -q 'claude-agent-acp'; then
    NO_AGENT=1
fi

have_systemd() { [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; }

# ---------- 卸载 ----------
if [ "$UNINSTALL" -eq 1 ]; then
    if have_systemd; then
        systemctl disable --now acp-proxy 2>/dev/null || true
    fi
    rm -f "$UNIT" "$BIN_DEST"
    have_systemd && systemctl daemon-reload 2>/dev/null || true
    if [ "$PURGE" -eq 1 ]; then
        rm -f "$ENV_FILE" "$AGENTS_FILE"
        info "已卸载并删除配置"
    else
        info "已卸载，配置保留在 $ENV_FILE"
    fi
    info "Node.js 与 $ADAPTER_PKG 未被卸载，如不需要请手动处理"
    exit 0
fi

# ---------- 检查二进制 ----------
[ -n "$BINARY" ] || BINARY="$SCRIPT_DIR/acp-proxy"
[ -f "$BINARY" ] || die "找不到二进制: $BINARY（用 --binary 指定）"
chmod 0755 "$BINARY" 2>/dev/null || true
"$BINARY" --help >/dev/null 2>&1 || die "二进制无法在本机运行，请确认 CPU 架构（$(uname -m)）与安装包一致"

id "$RUN_USER" >/dev/null 2>&1 || die "用户不存在: $RUN_USER"
RUN_HOME=$(getent passwd "$RUN_USER" | cut -d: -f6)
[ -n "$WORKDIR" ] || WORKDIR=$RUN_HOME
[ -d "$WORKDIR" ] || die "工作目录不存在: $WORKDIR"

# ---------- Node.js 与适配器 ----------
node_major() { node -v 2>/dev/null | sed 's/^v//; s/\..*//'; }

pkg_install() {
    if command -v apt-get >/dev/null 2>&1; then
        DEBIAN_FRONTEND=noninteractive apt-get update -qq || true
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "$@"
    elif command -v dnf >/dev/null 2>&1; then
        dnf install -y -q "$@"
    elif command -v yum >/dev/null 2>&1; then
        yum install -y -q "$@"
    else
        die "没有可用的包管理器（apt / dnf / yum），请手动安装 Node.js 18+ 后加 --no-agent 重试"
    fi
}

# npm 安装时内存峰值可达 500MB 左右；内存小且没有 swap 的机器会被 OOM 杀掉，这里临时挂一个 swap，用完即删
SWAPFILE=/var/tmp/acp-install.swap
cleanup_swap() {
    if [ -f "$SWAPFILE" ]; then
        swapoff "$SWAPFILE" 2>/dev/null || true
        rm -f "$SWAPFILE"
    fi
}

with_temp_swap() {
    mem_kb=$(sed -n 's/^MemTotal:[[:space:]]*\([0-9]*\) kB.*/\1/p' /proc/meminfo)
    swap_kb=$(sed -n 's/^SwapTotal:[[:space:]]*\([0-9]*\) kB.*/\1/p' /proc/meminfo)
    if [ "${mem_kb:-0}" -lt 1900000 ] && [ "${swap_kb:-0}" -eq 0 ]; then
        info "内存较小且没有 swap，临时创建 1GB swap 用于安装"
        trap cleanup_swap EXIT INT TERM
        if dd if=/dev/zero of="$SWAPFILE" bs=1M count=1024 status=none 2>/dev/null \
            && chmod 600 "$SWAPFILE" && mkswap "$SWAPFILE" >/dev/null 2>&1 && swapon "$SWAPFILE" 2>/dev/null; then
            "$@"
            rc=$?
            cleanup_swap
            trap - EXIT INT TERM
            return $rc
        fi
        warn "无法创建临时 swap，继续尝试直接安装"
        cleanup_swap
        trap - EXIT INT TERM
    fi
    "$@"
}

npm_install_adapter() {
    if [ -n "$NPM_REGISTRY" ]; then
        NODE_OPTIONS=--max-old-space-size=384 npm install -g --no-audit --no-fund --registry "$NPM_REGISTRY" "$ADAPTER_PKG"
    else
        NODE_OPTIONS=--max-old-space-size=384 npm install -g --no-audit --no-fund "$ADAPTER_PKG"
    fi
}

if [ "$NO_AGENT" -eq 0 ]; then
    if ! command -v node >/dev/null 2>&1 || [ "$(node_major)" -lt 18 ] 2>/dev/null; then
        info "安装 Node.js"
        pkg_install nodejs
    fi
    command -v npm >/dev/null 2>&1 || { info "安装 npm"; pkg_install npm; }
    command -v node >/dev/null 2>&1 || die "Node.js 安装失败"
    [ "$(node_major)" -ge 18 ] 2>/dev/null || die "Node.js 版本过低（$(node -v)），适配器需要 18 以上，请从 nodesource 或官网安装新版"
    if command -v claude-agent-acp >/dev/null 2>&1 && [ "$UPGRADE_AGENT" -eq 0 ]; then
        info "适配器已安装，跳过（需要升级请加 --upgrade-agent）"
    else
        info "安装 ACP 适配器 $ADAPTER_PKG"
        with_temp_swap npm_install_adapter
    fi
    command -v claude-agent-acp >/dev/null 2>&1 || die "适配器安装后找不到 claude-agent-acp，请检查 npm 全局目录是否在 PATH 中"
fi

# ---------- 安装二进制（先写临时文件再改名，升级时不会半截覆盖） ----------
info "安装 $BIN_DEST"
install -m 0755 "$BINARY" "$BIN_DEST.new"
mv -f "$BIN_DEST.new" "$BIN_DEST"

# ---------- 配置文件（已存在则保留） ----------
NEW_TOKEN=""
if [ -f "$ENV_FILE" ]; then
    info "保留已有配置 $ENV_FILE"
else
    if [ -n "$TOKEN_FILE" ]; then
        [ -f "$TOKEN_FILE" ] || die "找不到 token 文件: $TOKEN_FILE"
        NEW_TOKEN=$(tr -d '\r\n ' < "$TOKEN_FILE")
    else
        NEW_TOKEN=$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')
    fi
    [ "${#NEW_TOKEN}" -ge 16 ] || die "token 至少需要 16 个字符"
    case "$NEW_TOKEN" in *[!A-Za-z0-9._~-]*) die "token 只能包含字母、数字和 . _ ~ -" ;; esac
    ( umask 077
      printf '%s\n' "$AGENTS" > "$AGENTS_FILE"
      cat > "$ENV_FILE" <<ENVEOF
ACP_TOKEN=$NEW_TOKEN
ACP_LISTEN=$BIND:$PORT
ACP_AGENTS_FILE=$AGENTS_FILE
ACP_CWD=$WORKDIR
ACP_MAX_CONN=$MAX_CONN
ENVEOF
      [ -z "$DEFAULT_AGENT" ] || echo "ACP_DEFAULT_AGENT=$DEFAULT_AGENT" >> "$ENV_FILE"
      [ -z "$ALLOW" ] || echo "ACP_ALLOW=$ALLOW" >> "$ENV_FILE"
    )
    info "已生成 $ENV_FILE 与 $AGENTS_FILE"
fi
chmod 600 "$ENV_FILE"
LISTEN_PORT=$(sed -n 's/^ACP_LISTEN=.*:\([0-9]*\)$/\1/p' "$ENV_FILE" | head -1)
[ -n "$LISTEN_PORT" ] || LISTEN_PORT=$PORT

# ---------- 服务 ----------
if [ "$NO_SERVICE" -eq 1 ] || ! have_systemd; then
    [ "$NO_SERVICE" -eq 1 ] || warn "未检测到 systemd，已跳过服务注册"
    info "手动运行: set -a; . $ENV_FILE; set +a; $BIN_DEST"
else
    NPM_BIN=$(command -v claude-agent-acp 2>/dev/null || true)
    NPM_DIR=""
    [ -z "$NPM_BIN" ] || NPM_DIR=$(dirname "$NPM_BIN")
    cat > "$UNIT" <<UNITEOF
[Unit]
Description=ACP proxy (stdio agent over WebSocket)
After=network-online.target
Wants=network-online.target

[Service]
User=$RUN_USER
EnvironmentFile=$ENV_FILE
Environment=HOME=$RUN_HOME
Environment=PATH=$RUN_HOME/.local/bin:$NPM_DIR:/usr/local/bin:/usr/bin:/bin
ExecStart=$BIN_DEST
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
UNITEOF
    # 配置文件只有 root 可读，systemd 以 root 读取 EnvironmentFile，再切换到运行用户
    systemctl daemon-reload
    systemctl enable acp-proxy >/dev/null 2>&1
    systemctl restart acp-proxy
    sleep 1
    systemctl is-active --quiet acp-proxy || { journalctl -u acp-proxy -n 20 --no-pager >&2 || true; die "服务启动失败"; }
    info "服务已启动: systemctl status acp-proxy"
fi

# ---------- 防火墙 ----------
if [ "$OPEN_FIREWALL" -eq 1 ]; then
    if command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -q "Status: active"; then
        ufw allow "$LISTEN_PORT/tcp" >/dev/null && info "ufw 已放行 $LISTEN_PORT/tcp"
    elif command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
        firewall-cmd --permanent --add-port="$LISTEN_PORT/tcp" >/dev/null && firewall-cmd --reload >/dev/null \
            && info "firewalld 已放行 $LISTEN_PORT/tcp"
    else
        warn "未发现已启用的 ufw / firewalld，跳过"
    fi
fi

# ---------- 收尾提示 ----------
echo
info "安装完成"
echo "    V8 里填写: 代理地址 <服务器IP>:$LISTEN_PORT，访问令牌见下，agent 名称留空用默认，或填 agents 文件里的名称"
echo "    协议地址: ws://<服务器IP>:$LISTEN_PORT/?token=<token>[&agent=<名称>]（也可用 Authorization: Bearer <token>）"
if [ -n "$NEW_TOKEN" ]; then
    echo "    token:    $NEW_TOKEN   （仅此一次显示；以后见 $ENV_FILE）"
else
    echo "    token:    见 $ENV_FILE"
fi
echo "    agents:   $AGENTS_FILE（每行 名称=命令；修改后 systemctl restart acp-proxy）"
echo "    提醒:     云服务器需在安全组放行 TCP $LISTEN_PORT；当前为明文 ws，公网使用建议加 TLS 或限制来源 IP"
if [ "$NO_AGENT" -eq 0 ]; then
    echo "    登录:     agent 需要 Claude 登录态：以 $RUN_USER 身份运行 claude 完成登录，或在 $ENV_FILE 中追加 ANTHROPIC_API_KEY=..."
fi
