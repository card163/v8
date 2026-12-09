#!/bin/sh
# 在一次性容器中安装 opsd，启动 nginx / MariaDB / cron，然后从本机运行客户端联调。
# 覆盖任务调度：切换用户、超时清理进程、秒级触发等。
# 容器内没有 systemd，因此不覆盖服务启停与 systemd 单元。
# 用法: scripts/integration-test.sh <镜像> [本机端口]
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
IMAGE=${1:?用法: integration-test.sh <镜像> [端口]}
PORT=${2:-17810}
case "$(docker version --format '{{.Server.Arch}}')" in
    amd64) ARCH=x86_64 ;;
    *) ARCH=aarch64 ;;
esac
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/crates/server/Cargo.toml" | head -1)
PKG="$ROOT/dist/opsd-$VERSION-linux-$ARCH"
[ -x "$PKG/opsd" ] || { echo "请先运行 scripts/build-server.sh $ARCH" >&2; exit 1; }

NAME="opsd-it-$$"
PASSWORD=$(openssl rand -hex 16)
cleanup() { docker rm -f "$NAME" >/dev/null 2>&1 || true; }
trap cleanup EXIT INT TERM

docker run -d --name "$NAME" -p "127.0.0.1:$PORT:7810" -v "$PKG":/pkg:ro "$IMAGE" sleep 3600 >/dev/null

echo "==> 安装依赖 ($IMAGE)"
docker exec "$NAME" sh -ec '
if command -v apt-get >/dev/null; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y -qq nginx mariadb-server cron logrotate curl python3 >/dev/null
else
    PM=$(command -v dnf || command -v yum)
    $PM install -y -q nginx mariadb-server cronie logrotate util-linux python3 >/dev/null
    command -v curl >/dev/null || $PM install -y -q curl >/dev/null
fi'

echo "==> 安装 opsd"
printf '%s' "$PASSWORD" | docker exec -i "$NAME" sh -c 'umask 077; cat > /root/pw'
docker exec "$NAME" /pkg/install.sh --no-service --password-file /root/pw
# 重复执行应当保持配置与账号（升级场景）
docker exec "$NAME" /pkg/install.sh --no-service >/dev/null
docker exec "$NAME" rm /root/pw

echo "==> 启动服务"
docker exec "$NAME" sh -ec '
nginx
if [ -x /etc/init.d/mariadb ]; then
    /etc/init.d/mariadb start >/dev/null
else
    mariadb-install-db --user=mysql >/dev/null
    mkdir -p /run/mariadb && chown mysql:mysql /run/mariadb
    (mysqld_safe --user=mysql >/dev/null 2>&1 &)
fi
for i in $(seq 1 60); do mysqladmin ping >/dev/null 2>&1 && break; sleep 1; done
mysqladmin ping >/dev/null
if command -v crond >/dev/null; then crond; else cron; fi'
docker exec -d "$NAME" sh -c 'opsd serve > /var/log/opsd/server.log 2>&1'
sleep 2

FINGERPRINT=$(docker exec "$NAME" opsd fingerprint)
echo "==> 客户端联调"
cd "$ROOT"
status=0
OPS_ADDR="127.0.0.1:$PORT" OPS_USER=admin OPS_PASSWORD="$PASSWORD" OPS_FINGERPRINT="$FINGERPRINT" \
    cargo run -q -p ops-client --example smoke || status=$?
if [ "$status" -ne 0 ]; then
    echo "==> 服务端日志"
    docker exec "$NAME" tail -30 /var/log/opsd/server.log
fi
echo "==> 权限检查"
docker exec "$NAME" sh -c 'stat -c "%a %U %n" /etc/opsd /etc/opsd/users.json /etc/opsd/tls/server.key /var/lib/opsd /var/lib/opsd/jobs.db /var/log/opsd/jobs /var/log/opsd/audit.log'
echo "==> 残留进程检查"
# 直接读 /proc，精简镜像中可能没有 ps
docker exec "$NAME" sh -c '
if for f in /proc/[0-9]*/cmdline; do tr "\0" " " < "$f" 2>/dev/null; echo; done | grep -E "^sleep 6[12] $"; then
    echo "存在未清理的任务进程"; exit 1
fi
echo 无残留' || status=1
exit "$status"
