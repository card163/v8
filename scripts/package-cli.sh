#!/bin/sh
# 构建并打包命令行客户端 v8ctl。
# 用法: scripts/package-cli.sh <rust target> <系统> <架构>
#   scripts/package-cli.sh x86_64-unknown-linux-musl linux x86_64
#   scripts/package-cli.sh aarch64-apple-darwin macos arm64
#   scripts/package-cli.sh x86_64-pc-windows-msvc windows x86_64      （产物为 .zip）
# 产物: dist/v8ctl-<版本>-<系统>-<架构>.tar.gz（Windows 为 .zip）及 .sha256
#
# macOS 的环境变量（都可选，与客户端 scripts/package-macos.sh 一致）：
#   CODESIGN_IDENTITY  Developer ID 签名身份；默认 "-"（临时签名，仅本机可用）
#   NOTARY_APPLE_ID, NOTARY_TEAM_ID, NOTARY_PASSWORD  三项都提供时提交公证
#                      （单个可执行文件无法装订公证票据，用户首次运行时由系统联网校验）
set -eu

[ $# -eq 3 ] || { sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }
TARGET=$1
OS=$2
ARCH=$3

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/crates/cli/Cargo.toml" | head -1)
NAME="v8ctl-$VERSION-$OS-$ARCH"
EXE=v8ctl
[ "$OS" = windows ] && EXE=v8ctl.exe

echo "==> 构建 $NAME ($TARGET)"
cargo build --release --locked -p v8ctl --target "$TARGET"

STAGE="$ROOT/dist/$NAME"
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp "$ROOT/target/$TARGET/release/$EXE" "$STAGE/"
cp "$ROOT/README.md" "$STAGE/README.md"

if [ "$OS" = macos ]; then
    IDENTITY=${CODESIGN_IDENTITY:--}
    if [ "$IDENTITY" = "-" ]; then
        codesign --force --sign - "$STAGE/$EXE"
    else
        codesign --force --options runtime --timestamp --sign "$IDENTITY" "$STAGE/$EXE"
        if [ -n "${NOTARY_APPLE_ID:-}" ] && [ -n "${NOTARY_TEAM_ID:-}" ] && [ -n "${NOTARY_PASSWORD:-}" ]; then
            echo "==> 提交公证"
            ZIP=$(mktemp -d)/v8ctl.zip
            ditto -c -k --keepParent "$STAGE/$EXE" "$ZIP"
            xcrun notarytool submit "$ZIP" --apple-id "$NOTARY_APPLE_ID" \
                --team-id "$NOTARY_TEAM_ID" --password "$NOTARY_PASSWORD" --wait
            rm -f "$ZIP"
        fi
    fi
    codesign --verify --strict --verbose=2 "$STAGE/$EXE"
fi

cd "$ROOT/dist"
if [ "$OS" = windows ]; then
    # Windows 的 runner 自带 7z；其他环境用 zip
    if command -v 7z >/dev/null 2>&1; then
        7z a -tzip "$NAME.zip" "$NAME" >/dev/null
    else
        zip -qr "$NAME.zip" "$NAME"
    fi
    FILE="$NAME.zip"
else
    COPYFILE_DISABLE=1 tar -czf "$NAME.tar.gz" "$NAME"
    FILE="$NAME.tar.gz"
fi
if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$FILE" > "$FILE.sha256"
else
    sha256sum "$FILE" > "$FILE.sha256"
fi
rm -rf "$STAGE"
echo "==> dist/$FILE"
