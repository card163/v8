#!/bin/sh
# 由 assets/icon.svg 生成各平台图标（需要 rsvg-convert；.icns 还需要 macOS 的 iconutil）。
# 生成结果已提交到仓库，只在修改图标设计后重新运行。
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
SVG="$ROOT/assets/icon.svg"
SET="$ROOT/target/AppIcon.iconset"

rm -rf "$SET"
mkdir -p "$SET"
for size in 16 32 128 256 512; do
    rsvg-convert -w $size -h $size "$SVG" -o "$SET/icon_${size}x${size}.png"
    rsvg-convert -w $((size * 2)) -h $((size * 2)) "$SVG" -o "$SET/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$SET" -o "$ROOT/assets/AppIcon.icns"
# 窗口图标（运行时嵌入）
rsvg-convert -w 256 -h 256 "$SVG" -o "$ROOT/assets/icon-256.png"
echo "==> assets/AppIcon.icns assets/icon-256.png"
