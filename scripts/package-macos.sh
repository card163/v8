#!/bin/sh
# 在 macOS 上打包客户端 .app（本机架构，未签名）
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)

cd "$ROOT"
cargo build --release --locked -p ops-client

APP="$ROOT/dist/OpsPanel.app"
mkdir -p "$APP/Contents/MacOS"
cp "$ROOT/target/release/ops-client" "$APP/Contents/MacOS/ops-client"
cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>OpsPanel</string>
    <key>CFBundleIdentifier</key><string>local.opspanel.client</string>
    <key>CFBundleExecutable</key><string>ops-client</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
codesign --force --sign - "$APP"
echo "==> $APP"
