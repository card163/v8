#!/bin/sh
# 用 Docker 构建静态链接 (musl) 的服务端安装包，一个二进制适用于所有支持的发行版。
# 用法: scripts/build-server.sh [x86_64|aarch64|all]
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
IMAGE=${BUILD_IMAGE:-rust:1-alpine}
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/crates/server/Cargo.toml" | head -1)

case "${1:-all}" in
    x86_64) ARCHES="x86_64" ;;
    aarch64) ARCHES="aarch64" ;;
    all) ARCHES="x86_64 aarch64" ;;
    *) echo "用法: $0 [x86_64|aarch64|all]" >&2; exit 2 ;;
esac

mkdir -p "$ROOT/dist"
for arch in $ARCHES; do
    case "$arch" in
        x86_64) platform=linux/amd64 ;;
        aarch64) platform=linux/arm64 ;;
    esac
    echo "==> 构建 $arch"
    docker run --rm --platform "$platform" \
        -v "$ROOT":/src -w /src \
        -v "opsd-cargo-$arch":/usr/local/cargo/registry \
        -e CARGO_TARGET_DIR="/src/target/linux-$arch" \
        "$IMAGE" sh -ec 'apk add --no-cache musl-dev gcc >/dev/null; cargo build --release --locked -p opsd'

    name="opsd-$VERSION-linux-$arch"
    stage="$ROOT/dist/$name"
    mkdir -p "$stage"
    cp "$ROOT/target/linux-$arch/release/opsd" "$ROOT/packaging/install.sh" "$stage/"
    chmod 0755 "$stage/opsd" "$stage/install.sh"
    COPYFILE_DISABLE=1 tar -C "$ROOT/dist" -czf "$ROOT/dist/$name.tar.gz" "$name"
    (cd "$ROOT/dist" && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")
    echo "==> dist/$name.tar.gz"
done
