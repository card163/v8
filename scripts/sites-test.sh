#!/bin/sh
# 在一次性容器中用真实 Nginx（和 PHP-FPM）验证站点管理。需要容器能访问软件源。
# 容器内没有 systemd，重载由测试程序直接调用 nginx。
# 用法: scripts/sites-test.sh <镜像> [本机端口]
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
IMAGE=${1:?用法: sites-test.sh <镜像> [端口]}
PORT=${2:-17830}
case "$(docker version --format '{{.Server.Arch}}')" in
    amd64) ARCH=x86_64 ;;
    *) ARCH=aarch64 ;;
esac
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/crates/server/Cargo.toml" | head -1)
PKG="$ROOT/dist/opsd-$VERSION-linux-$ARCH"
[ -x "$PKG/opsd" ] || { echo "请先运行 scripts/build-server.sh $ARCH" >&2; exit 1; }

NAME="opsd-site-$$"
PASSWORD=$(openssl rand -hex 16)
cleanup() { docker rm -f "$NAME" >/dev/null 2>&1 || true; }
trap cleanup EXIT INT TERM

docker run -d --name "$NAME" -p "127.0.0.1:$PORT:7810" -v "$PKG":/pkg:ro "$IMAGE" sleep 3600 >/dev/null
echo "==> 安装依赖 ($IMAGE)"
docker exec "$NAME" sh -ec '
if command -v apt-get >/dev/null; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y -qq nginx php-fpm curl >/dev/null 2>&1
    rm -f /etc/nginx/sites-enabled/default
    mkdir -p /run/php
    $(ls /usr/sbin/php-fpm* | head -1) -D
else
    PM=$(command -v dnf || command -v yum)
    $PM install -y -q nginx php-fpm >/dev/null
    command -v curl >/dev/null || $PM install -y -q curl >/dev/null
    mkdir -p /run/php-fpm
    php-fpm -D
fi
nginx'

printf '%s' "$PASSWORD" | docker exec -i "$NAME" sh -c 'umask 077; cat > /root/pw'
docker exec "$NAME" /pkg/install.sh --no-service --password-file /root/pw >/dev/null 2>&1
docker exec "$NAME" rm /root/pw
docker exec -d "$NAME" sh -c 'opsd serve > /var/log/opsd/server.log 2>&1'
sleep 2

FINGERPRINT=$(docker exec "$NAME" opsd fingerprint)
cd "$ROOT"
status=0
OPS_ADDR="127.0.0.1:$PORT" OPS_USER=admin OPS_PASSWORD="$PASSWORD" OPS_FINGERPRINT="$FINGERPRINT" \
    OPS_CONTAINER="$NAME" cargo run -q -p ops-client --example sites || status=$?
exit "$status"
