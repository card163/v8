#!/bin/sh
# opsd 安装脚本
# 支持: CentOS / RHEL / Rocky / AlmaLinux / OpenCloudOS / Alibaba Cloud Linux / Anolis
#       Debian / Ubuntu / Deepin / UOS
set -eu

BIN_DEST=/usr/local/bin/opsd
CONFIG=/etc/opsd/config.toml
UNIT=/etc/systemd/system/opsd.service
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)

BINARY=""
PORT=7810
NAMES=""
ALLOW=""
ADMIN=admin
PASSWORD_FILE=""
OPEN_FIREWALL=0
NO_SERVICE=0
FORCE=0
UNINSTALL=0
PURGE=0

usage() {
    cat <<'EOF'
用法: sudo ./install.sh [选项]

  --binary <文件>        opsd 可执行文件（默认使用脚本同目录下的 opsd）
  --port <端口>          监听端口，默认 7810（仅首次安装生效）
  --name <域名或IP>      写入证书的名称，可重复
  --allow <IP/CIDR>      仅允许这些来源连接，可重复（仅首次安装生效）
  --admin <用户名>       首个登录账号，默认 admin
  --password-file <文件> 从文件读取该账号密码（用于无人值守安装）
  --open-firewall        在 firewalld / ufw 中放行监听端口
  --no-service           不注册 systemd 服务（容器等环境）
  --force                在未识别的发行版上继续安装
  --uninstall            卸载程序（保留配置与数据）
  --purge                与 --uninstall 一起使用：同时删除配置、任务与日志
  -h, --help             显示帮助

重复执行本脚本即为升级：配置、证书和账号都会保留。
EOF
}

info() { printf '==> %s\n' "$*"; }
warn() { printf '警告: %s\n' "$*" >&2; }
die() { printf '错误: %s\n' "$*" >&2; exit 1; }
need_value() { [ $# -ge 2 ] && [ -n "$2" ] || die "选项 $1 缺少参数"; }

while [ $# -gt 0 ]; do
    case "$1" in
        --binary) need_value "$@"; BINARY=$2; shift ;;
        --port) need_value "$@"; PORT=$2; shift ;;
        --name)
            need_value "$@"
            case "$2" in *[!A-Za-z0-9.:_-]*) die "--name 含非法字符: $2" ;; esac
            NAMES="$NAMES $2"; shift ;;
        --allow)
            need_value "$@"
            case "$2" in *[!0-9A-Fa-f.:/]*) die "--allow 含非法字符: $2" ;; esac
            ALLOW="${ALLOW:+$ALLOW, }\"$2\""; shift ;;
        --admin) need_value "$@"; ADMIN=$2; shift ;;
        --password-file) need_value "$@"; PASSWORD_FILE=$2; shift ;;
        --open-firewall) OPEN_FIREWALL=1 ;;
        --no-service) NO_SERVICE=1 ;;
        --force) FORCE=1 ;;
        --uninstall) UNINSTALL=1 ;;
        --purge) PURGE=1 ;;
        -h|--help) usage; exit 0 ;;
        *) die "未知选项: $1（使用 --help 查看帮助）" ;;
    esac
    shift
done

case "$PORT" in ''|*[!0-9]*) die "端口无效: $PORT" ;; esac
[ "$PORT" -ge 1 ] && [ "$PORT" -le 65535 ] || die "端口超出范围: $PORT"
[ "$(id -u)" -eq 0 ] || die "请使用 root 运行（sudo ./install.sh）"

if [ "$UNINSTALL" -eq 1 ]; then
    if command -v systemctl >/dev/null 2>&1; then
        systemctl disable --now opsd >/dev/null 2>&1 || true
    fi
    rm -f "$UNIT" "$BIN_DEST" /etc/logrotate.d/opsd
    command -v systemctl >/dev/null 2>&1 && systemctl daemon-reload >/dev/null 2>&1 || true
    if [ "$PURGE" -eq 1 ]; then
        rm -f /etc/cron.d/opsd-tasks
        rm -rf /etc/opsd /var/lib/opsd /var/log/opsd
        info "已删除配置、任务与日志。数据库备份 /var/backups/opsd 和站点证书 /etc/ssl/opsd 予以保留。"
    else
        [ -f /etc/cron.d/opsd-tasks ] && warn "旧版计划任务 /etc/cron.d/opsd-tasks 仍会按时执行，如不需要请使用 --purge"
        info "任务调度由 opsd 负责，卸载后任务不再执行"
    fi
    info "卸载完成"
    exit 0
fi

# ---------- 环境检查 ----------
[ "$(uname -s)" = Linux ] || die "服务端仅支持 Linux"
[ -r /etc/os-release ] || die "无法识别系统（缺少 /etc/os-release）"
# shellcheck disable=SC1091
OS_ID=$(. /etc/os-release && printf '%s' "${ID:-}" | tr '[:upper:]' '[:lower:]')
# shellcheck disable=SC1091
OS_LIKE=$(. /etc/os-release && printf '%s' "${ID_LIKE:-}" | tr '[:upper:]' '[:lower:]')
# shellcheck disable=SC1091
OS_NAME=$(. /etc/os-release && printf '%s' "${PRETTY_NAME:-$OS_ID}")

FAMILY=""
for id in $OS_ID $OS_LIKE; do
    case "$id" in
        centos|rhel|fedora|rocky|almalinux|opencloudos|tencentos|alinux|anolis) FAMILY=rhel ;;
        debian|ubuntu|deepin|uos) FAMILY=debian ;;
    esac
    [ -n "$FAMILY" ] && break
done
if [ -z "$FAMILY" ]; then
    [ "$FORCE" -eq 1 ] || die "未支持的系统: $OS_NAME（可用 --force 强制安装）"
    FAMILY=unknown
fi
info "系统: $OS_NAME ($FAMILY, $(uname -m))"

if [ "$NO_SERVICE" -eq 0 ]; then
    [ -d /run/systemd/system ] || die "未检测到正在运行的 systemd（容器环境请使用 --no-service）"
fi

[ -n "$BINARY" ] || BINARY="$SCRIPT_DIR/opsd"
[ -f "$BINARY" ] || die "找不到可执行文件 $BINARY（用 --binary 指定，或先运行 scripts/build-server.sh）"

# ---------- 安装 ----------
TMP_BIN="$BIN_DEST.new"
mkdir -p "$(dirname "$BIN_DEST")"
cp "$BINARY" "$TMP_BIN"
chmod 0755 "$TMP_BIN"
"$TMP_BIN" --version >/dev/null 2>&1 || { rm -f "$TMP_BIN"; die "该程序无法在本机运行，请确认 CPU 架构 $(uname -m) 匹配"; }
mv -f "$TMP_BIN" "$BIN_DEST"
command -v restorecon >/dev/null 2>&1 && restorecon "$BIN_DEST" || true
info "已安装 $("$BIN_DEST" --version) 到 $BIN_DEST"

FIRST_INSTALL=0
[ -f "$CONFIG" ] || FIRST_INSTALL=1

set -- init --listen "0.0.0.0:$PORT"
for n in $NAMES; do set -- "$@" --name "$n"; done
# 常见情况下把本机 IP 写入证书
for ip in $(hostname -I 2>/dev/null || true); do set -- "$@" --name "$ip"; done
"$BIN_DEST" "$@" >/dev/null

if [ "$FIRST_INSTALL" -eq 1 ] && [ -n "$ALLOW" ]; then
    sed -i "s|^allow = \[\]\$|allow = [$ALLOW]|" "$CONFIG"
    grep -q '^allow = \["' "$CONFIG" || die "写入访问白名单失败，请手动编辑 $CONFIG"
elif [ -n "$ALLOW" ]; then
    warn "配置已存在，--allow 未生效；请手动编辑 $CONFIG"
fi
ACTUAL_PORT=$(sed -n 's/^listen = ".*:\([0-9]*\)"$/\1/p' "$CONFIG")
[ -n "$ACTUAL_PORT" ] || ACTUAL_PORT=$PORT
[ "$ACTUAL_PORT" = "$PORT" ] || warn "沿用已有配置中的端口 $ACTUAL_PORT"

# ---------- 账号 ----------
if [ -z "$("$BIN_DEST" user list)" ]; then
    if [ -n "$PASSWORD_FILE" ]; then
        "$BIN_DEST" user add "$ADMIN" --password-stdin < "$PASSWORD_FILE"
    elif [ -t 0 ]; then
        info "创建登录账号 $ADMIN"
        until "$BIN_DEST" user add "$ADMIN"; do
            warn "请重试（Ctrl+C 退出）"
        done
    else
        warn "尚未创建账号，请执行: sudo opsd user add $ADMIN"
    fi
fi

if [ -d /etc/logrotate.d ]; then
    cat > /etc/logrotate.d/opsd <<'EOF'
/var/log/opsd/audit.log {
    su root root
    weekly
    rotate 4
    maxsize 10M
    compress
    missingok
    notifempty
    copytruncate
}
EOF
    chmod 0644 /etc/logrotate.d/opsd
fi

if [ "$NO_SERVICE" -eq 0 ]; then
    cat > "$UNIT" <<EOF
[Unit]
Description=opsd operations management server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=$BIN_DEST serve
Restart=on-failure
RestartSec=3
UMask=0022
LimitNOFILE=4096

[Install]
WantedBy=multi-user.target
EOF
    chmod 0644 "$UNIT"
    systemctl daemon-reload
    systemctl enable opsd >/dev/null 2>&1
    systemctl restart opsd
    sleep 2
    systemctl is-active --quiet opsd || die "服务启动失败，请查看: journalctl -u opsd -n 50"
    info "服务 opsd 已启动"
fi

# ---------- 防火墙 ----------
if [ "$OPEN_FIREWALL" -eq 1 ]; then
    if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
        firewall-cmd --permanent --add-port="$ACTUAL_PORT/tcp" >/dev/null
        firewall-cmd --reload >/dev/null
        info "firewalld 已放行 $ACTUAL_PORT/tcp"
    elif command -v ufw >/dev/null 2>&1 && ufw status | grep -q '^Status: active'; then
        ufw allow "$ACTUAL_PORT/tcp" >/dev/null
        info "ufw 已放行 $ACTUAL_PORT/tcp"
    else
        warn "未发现启用中的 firewalld / ufw，未做改动"
    fi
else
    info "如启用了防火墙，请放行 TCP $ACTUAL_PORT（或重新执行并加 --open-firewall）"
fi

command -v curl >/dev/null 2>&1 || warn "未安装 curl，HTTP 类型任务与失败告警需要它"
command -v python3 >/dev/null 2>&1 || warn "未安装 python3，Python 类型任务需要它"

cat <<EOF

安装完成
  端口        : $ACTUAL_PORT/tcp (TLS 1.3)
  配置文件    : $CONFIG
  证书指纹    : $("$BIN_DEST" fingerprint)

请在客户端中核对该指纹。云服务器还需在安全组中放行端口，建议只对可信 IP 开放。
EOF
