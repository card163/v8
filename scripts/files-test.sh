#!/bin/sh
# 在一次性容器中验证文件管理。需要容器能访问软件源（安装 zip / unzip）。
# 用法: scripts/files-test.sh <镜像> [本机端口]
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
IMAGE=${1:?用法: files-test.sh <镜像> [端口]}
PORT=${2:-17870}
case "$(docker version --format '{{.Server.Arch}}')" in
    amd64) ARCH=x86_64 ;;
    *) ARCH=aarch64 ;;
esac
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/crates/server/Cargo.toml" | head -1)
PKG="$ROOT/dist/opsd-$VERSION-linux-$ARCH"
[ -x "$PKG/opsd" ] || { echo "请先运行 scripts/build-server.sh $ARCH" >&2; exit 1; }

NAME="opsd-files-$$"
PASSWORD=$(openssl rand -hex 16)
cleanup() { docker rm -f "$NAME" >/dev/null 2>&1 || true; }
trap cleanup EXIT INT TERM

docker run -d --init --name "$NAME" -p "127.0.0.1:$PORT:7810" -v "$PKG":/pkg:ro "$IMAGE" sleep 3600 >/dev/null
echo "==> 安装依赖 ($IMAGE)"
docker exec "$NAME" sh -ec '
for i in 1 2 3 4 5; do
    if command -v apt-get >/dev/null; then
        apt-get update -qq -o Acquire::Retries=5 >/dev/null 2>&1 &&
            DEBIAN_FRONTEND=noninteractive apt-get install -y -qq -o Acquire::Retries=5 zip unzip >/dev/null 2>&1 && break
    else
        PM=$(command -v dnf || command -v yum)
        $PM install -y -q zip unzip tar gzip >/dev/null && break
    fi
    sleep 10
done
command -v zip >/dev/null'

printf '%s' "$PASSWORD" | docker exec -i "$NAME" sh -c 'umask 077; cat > /root/pw'
docker exec "$NAME" /pkg/install.sh --no-service --password-file /root/pw >/dev/null 2>&1
docker exec "$NAME" rm /root/pw
docker exec -d "$NAME" sh -c 'opsd serve > /var/log/opsd/server.log 2>&1'
sleep 2

FINGERPRINT=$(docker exec "$NAME" opsd fingerprint)
cd "$ROOT"
status=0
OPS_ADDR="127.0.0.1:$PORT" OPS_USER=admin OPS_PASSWORD="$PASSWORD" OPS_FINGERPRINT="$FINGERPRINT" \
    OPS_CONTAINER="$NAME" cargo run -q -p ops-client --example files || status=$?
exit "$status"
