#!/bin/sh
# 打包 macOS 客户端：dist/V8.app，可选同时生成 .dmg（并签名、公证）。
#
# 环境变量（都可选）：
#   TARGET             Rust 目标三元组，如 aarch64-apple-darwin；默认本机架构
#   CODESIGN_IDENTITY  签名身份，如 "Developer ID Application: 名称 (TEAMID)"；
#                      默认 "-"（临时签名，仅本机可用）。使用真实身份时启用 hardened runtime
#   MAKE_DMG=1         同时生成 dist/V8-<版本>-<架构>.dmg
#   NOTARY_APPLE_ID, NOTARY_TEAM_ID, NOTARY_PASSWORD
#                      三项都提供时，对 .dmg 提交公证并装订（需要 MAKE_DMG=1 与真实签名身份）
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/crates/client/Cargo.toml" | head -1)
IDENTITY=${CODESIGN_IDENTITY:--}

cd "$ROOT"
if [ -n "${TARGET:-}" ]; then
    cargo build --release --locked -p ops-client --target "$TARGET"
    BIN="$ROOT/target/$TARGET/release/ops-client"
    case "$TARGET" in
        aarch64-*) ARCH=arm64 ;;
        x86_64-*) ARCH=x86_64 ;;
        *) ARCH=$TARGET ;;
    esac
else
    cargo build --release --locked -p ops-client
    BIN="$ROOT/target/release/ops-client"
    ARCH=$(uname -m)
fi

APP="$ROOT/dist/V8.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/ops-client"
cp "$ROOT/assets/AppIcon.icns" "$APP/Contents/Resources/AppIcon.icns"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>V8</string>
    <key>CFBundleDisplayName</key><string>V8</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>CFBundleIdentifier</key><string>local.v8.client</string>
    <key>CFBundleExecutable</key><string>ops-client</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

sign() {
    if [ "$IDENTITY" = "-" ]; then
        codesign --force --sign - "$1"
    else
        codesign --force --options runtime --timestamp --sign "$IDENTITY" "$1"
    fi
}

sign "$APP"
codesign --verify --strict --verbose=2 "$APP"
echo "==> $APP"

if [ "${MAKE_DMG:-0}" = 1 ]; then
    DMG="$ROOT/dist/V8-$VERSION-$ARCH.dmg"
    STAGE=$(mktemp -d)
    trap 'rm -rf "$STAGE"' EXIT
    cp -R "$APP" "$STAGE/"
    ln -s /Applications "$STAGE/Applications"
    rm -f "$DMG"
    hdiutil create -volname "V8" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null
    [ "$IDENTITY" = "-" ] || codesign --force --timestamp --sign "$IDENTITY" "$DMG"
    if [ -n "${NOTARY_APPLE_ID:-}" ] && [ -n "${NOTARY_TEAM_ID:-}" ] && [ -n "${NOTARY_PASSWORD:-}" ]; then
        [ "$IDENTITY" != "-" ] || { echo "公证需要真实的签名身份" >&2; exit 1; }
        xcrun notarytool submit "$DMG" --apple-id "$NOTARY_APPLE_ID" \
            --team-id "$NOTARY_TEAM_ID" --password "$NOTARY_PASSWORD" --wait
        xcrun stapler staple "$DMG"
    fi
    echo "==> $DMG"
fi
