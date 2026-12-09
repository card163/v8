#!/bin/sh
# 在一次性容器中验证备份数据库任务。需要容器能访问软件源。
# 用法: scripts/backup-test.sh <镜像> [mariadb|mysql] [本机端口]
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
IMAGE=${1:?用法: backup-test.sh <镜像> [mariadb|mysql] [端口]}
ENGINE=${2:-mariadb}
PORT=${3:-17860}
case "$(docker version --format '{{.Server.Arch}}')" in
    amd64) ARCH=x86_64 ;;
    *) ARCH=aarch64 ;;
esac
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/crates/server/Cargo.toml" | head -1)
PKG="$ROOT/dist/opsd-$VERSION-linux-$ARCH"
[ -x "$PKG/opsd" ] || { echo "请先运行 scripts/build-server.sh $ARCH" >&2; exit 1; }

NAME="opsd-bk-$$"
PASSWORD=$(openssl rand -hex 16)
cleanup() { docker rm -f "$NAME" >/dev/null 2>&1 || true; }
trap cleanup EXIT INT TERM

docker run -d --init --name "$NAME" -p "127.0.0.1:$PORT:7810" -v "$PKG":/pkg:ro "$IMAGE" sleep 3600 >/dev/null
echo "==> 安装依赖 ($IMAGE, $ENGINE)"
docker exec -e ENGINE="$ENGINE" "$NAME" sh -ec '
if command -v apt-get >/dev/null; then
    export DEBIAN_FRONTEND=noninteractive
    # 软件源偶发下载失败时重试
    for i in 1 2 3 4 5; do
        apt-get update -qq -o Acquire::Retries=5 >/dev/null 2>&1 &&
            apt-get install -y -qq -o Acquire::Retries=5 "$ENGINE-server" curl python3 >/dev/null 2>&1 && break
        echo "安装依赖失败，重试 $i"; sleep 10
    done
    service "$ENGINE" start >/dev/null 2>&1 || service mariadb start >/dev/null
else
    PM=$(command -v dnf || command -v yum)
    $PM install -y -q mariadb-server python3 >/dev/null
    command -v curl >/dev/null || $PM install -y -q curl >/dev/null
    mariadb-install-db --user=mysql >/dev/null
    mkdir -p /run/mariadb && chown mysql:mysql /run/mariadb
    (mysqld_safe --user=mysql >/dev/null 2>&1 &)
fi
for i in $(seq 1 60); do mysqladmin ping >/dev/null 2>&1 && break; sleep 1; done
mysqladmin ping >/dev/null
mysql --version'

printf '%s' "$PASSWORD" | docker exec -i "$NAME" sh -c 'umask 077; cat > /root/pw'
docker exec "$NAME" /pkg/install.sh --no-service --password-file /root/pw >/dev/null 2>&1
docker exec "$NAME" rm /root/pw
# 接收通知的测试服务
docker exec -d "$NAME" python3 -c '
from http.server import BaseHTTPRequestHandler, HTTPServer
class H(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        open("/tmp/hooks", "ab").write(body + b"\n")
        self.send_response(204); self.end_headers()
    def log_message(self, *a): pass
HTTPServer(("127.0.0.1", 9999), H).serve_forever()'
docker exec -d "$NAME" sh -c 'opsd serve > /var/log/opsd/server.log 2>&1'
sleep 2

FINGERPRINT=$(docker exec "$NAME" opsd fingerprint)
cd "$ROOT"
status=0
OPS_ADDR="127.0.0.1:$PORT" OPS_USER=admin OPS_PASSWORD="$PASSWORD" OPS_FINGERPRINT="$FINGERPRINT" \
    OPS_CONTAINER="$NAME" cargo run -q -p ops-client --example backup || status=$?
exit "$status"
