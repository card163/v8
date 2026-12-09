#!/bin/sh
# 在一次性容器中验证软件管理：实际安装、排队、取消、卸载。需要容器能访问软件源。
# 容器内没有 systemd，因此不覆盖服务启停与开机启动。
# 用法: scripts/software-test.sh <镜像> [本机端口]
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
IMAGE=${1:?用法: software-test.sh <镜像> [端口]}
PORT=${2:-17820}
case "$(docker version --format '{{.Server.Arch}}')" in
    amd64) ARCH=x86_64 ;;
    *) ARCH=aarch64 ;;
esac
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/crates/server/Cargo.toml" | head -1)
PKG="$ROOT/dist/opsd-$VERSION-linux-$ARCH"
[ -x "$PKG/opsd" ] || { echo "请先运行 scripts/build-server.sh $ARCH" >&2; exit 1; }

NAME="opsd-sw-$$"
PASSWORD=$(openssl rand -hex 16)
cleanup() { docker rm -f "$NAME" >/dev/null 2>&1 || true; }
trap cleanup EXIT INT TERM

docker run -d --name "$NAME" -p "127.0.0.1:$PORT:7810" -v "$PKG":/pkg:ro "$IMAGE" sleep 3600 >/dev/null
printf '%s' "$PASSWORD" | docker exec -i "$NAME" sh -c 'umask 077; cat > /root/pw'
docker exec "$NAME" /pkg/install.sh --no-service --password-file /root/pw >/dev/null
docker exec "$NAME" rm /root/pw
docker exec -d "$NAME" sh -c 'opsd serve > /var/log/opsd/server.log 2>&1'
sleep 2

FINGERPRINT=$(docker exec "$NAME" opsd fingerprint)
cd "$ROOT"
status=0
OPS_ADDR="127.0.0.1:$PORT" OPS_USER=admin OPS_PASSWORD="$PASSWORD" OPS_FINGERPRINT="$FINGERPRINT" \
    cargo run -q -p ops-client --example software || status=$?
if [ "$status" -ne 0 ]; then
    echo "==> 服务端日志"
    docker exec "$NAME" tail -20 /var/log/opsd/server.log
fi
echo "==> 权限检查"
docker exec "$NAME" sh -c 'stat -c "%a %U %n" /var/lib/opsd/software-tasks.json /var/log/opsd/software'
exit "$status"
