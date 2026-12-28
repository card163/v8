#!/bin/sh
# 分别发布服务端或客户端：各自独立的版本号与标签，互不影响。
#
#   scripts/release.sh server 0.2.1     升级 crates/server 的版本，打标签 server-v0.2.1
#   scripts/release.sh client 0.3.0     升级 crates/client 的版本，打标签 client-v0.3.0
#   scripts/release.sh cli 0.1.0        命令行客户端 v8ctl，打标签 cli-v0.1.0
#                                       （版本号与当前相同且标签不存在时，只打标签发布，不改版本）
#
# 选项：--no-push  只在本地提交并打标签，不推送
#
# 推送标签后 GitHub Actions 只构建并发布对应组件：
#   server-v*  → opsd 安装包（x86_64 / aarch64）
#   client-v*  → macOS .dmg 与 Windows .exe
#   cli-v*     → v8ctl（Linux / macOS / Windows）
# 客户端里“服务端升级”只看 server-v* 的发布，“客户端更新”只看 client-v* 的发布，
# 所以只改客户端时，已部署的服务端不会被提示升级。
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT"

usage() {
    sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//' >&2
    exit 2
}

[ $# -ge 2 ] || usage
KIND=$1
VERSION=$2
PUSH=1
[ "${3:-}" = "--no-push" ] && PUSH=0

case "$KIND" in
    server) PKG=opsd; CRATE=crates/server ;;
    client) PKG=ops-client; CRATE=crates/client ;;
    cli) PKG=v8ctl; CRATE=crates/cli ;;
    *) usage ;;
esac
TAG="$KIND-v$VERSION"

case "$VERSION" in
    ''|*[!0-9.]*|.*|*.|*..*) echo "版本号格式应为 X.Y.Z: $VERSION" >&2; exit 2 ;;
esac
[ "$(echo "$VERSION" | tr -cd . | wc -c | tr -d ' ')" = 2 ] || { echo "版本号格式应为 X.Y.Z: $VERSION" >&2; exit 2; }

[ "$(git rev-parse --abbrev-ref HEAD)" = main ] || { echo "请在 main 分支上发布" >&2; exit 1; }
[ -z "$(git status --porcelain)" ] || { echo "工作区有未提交的改动，请先提交" >&2; exit 1; }
git rev-parse -q --verify "refs/tags/$TAG" >/dev/null && { echo "标签 $TAG 已存在" >&2; exit 1; }

OLD=$(sed -n 's/^version = "\(.*\)"/\1/p' "$CRATE/Cargo.toml" | head -1)
if [ "$OLD" = "$VERSION" ]; then
    # 首次发布：版本号已是目标值，只需要打标签（上面已确认标签不存在）
    echo "==> $KIND $VERSION（版本号不变，只打标签）"
else
    echo "==> $KIND $OLD → $VERSION"
    sed -i.bak "s/^version = \"$OLD\"/version = \"$VERSION\"/" "$CRATE/Cargo.toml"
    rm -f "$CRATE/Cargo.toml.bak"
fi
# README 里的安装示例跟随服务端版本
if [ "$KIND" = server ]; then
    sed -i.bak "s/opsd-$OLD-linux/opsd-$VERSION-linux/g" README.md
    rm -f README.md.bak
fi
# 刷新 Cargo.lock（CI 使用 --locked）
cargo check -p "$PKG" >/dev/null

echo "==> 检查"
cargo fmt --check
python3 scripts/i18n.py missing
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked

git add -A Cargo.lock "$CRATE/Cargo.toml" README.md
git diff --cached --quiet || git commit -q -m "$KIND 版本号 $VERSION"
git tag "$TAG"
echo "==> 已提交并打标签 $TAG"

if [ "$PUSH" -eq 1 ]; then
    git push origin main
    git push origin "$TAG"
    echo "==> 已推送，GitHub Actions 将构建并发布 $TAG"
else
    echo "未推送。确认无误后执行: git push origin main && git push origin $TAG"
fi
