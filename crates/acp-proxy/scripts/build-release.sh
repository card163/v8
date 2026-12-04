#!/bin/sh
# 交叉编译 acp-proxy 的 Linux 静态二进制 (musl)，并打包成「二进制 + install.sh」的 tar.gz。
# 需要: zig、cargo-zigbuild、rustup（及对应 musl target）。
# 用法: scripts/build-release.sh [x86_64|aarch64|all]
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)

case "${1:-all}" in
    x86_64) ARCHES="x86_64" ;;
    aarch64) ARCHES="aarch64" ;;
    all) ARCHES="x86_64 aarch64" ;;
    *) echo "用法: $0 [x86_64|aarch64|all]" >&2; exit 2 ;;
esac

command -v cargo-zigbuild >/dev/null 2>&1 || { echo "缺少 cargo-zigbuild（brew install zig cargo-zigbuild）" >&2; exit 1; }

# 若同时装有 Homebrew 的 rust 与 rustup，cargo 可能找不到 rustup 里的 musl 标准库，这里强制使用 rustup 的工具链
if command -v rustup >/dev/null 2>&1; then
    SYSROOT=$(rustup run stable rustc --print sysroot)
    PATH="$SYSROOT/bin:$PATH"
    RUSTC="$SYSROOT/bin/rustc"
    export PATH RUSTC
fi

mkdir -p "$ROOT/dist"
for arch in $ARCHES; do
    target="$arch-unknown-linux-musl"
    rustup target add "$target" >/dev/null 2>&1 || true
    echo "==> 构建 $arch"
    (cd "$ROOT" && cargo zigbuild --release --locked --target "$target")

    name="acp-proxy-$VERSION-linux-$arch"
    stage="$ROOT/dist/$name"
    rm -rf "$stage"
    mkdir -p "$stage"
    cp "$ROOT/target/$target/release/acp-proxy" "$ROOT/packaging/install.sh" "$stage/"
    chmod 0755 "$stage/acp-proxy" "$stage/install.sh"
    COPYFILE_DISABLE=1 tar -C "$ROOT/dist" -czf "$ROOT/dist/$name.tar.gz" "$name"
    (cd "$ROOT/dist" && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")
    echo "==> dist/$name.tar.gz"
done
