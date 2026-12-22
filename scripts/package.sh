#!/usr/bin/env bash
# 为当前 Linux 主机编译并打包发布产物：
#   dist/arcanet-<version>-<target-triple>.tar.gz
#   dist/SHA256SUMS.txt
# 用法：./scripts/package.sh        （SKIP_BUILD=1 可跳过编译）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

VERSION="$(sed -n '/^\[workspace\.package\]/,/^\[/p' Cargo.toml \
    | sed -n 's/^version *= *"\(.*\)"/\1/p' | head -n1)"
if [[ -z "$VERSION" ]]; then
    echo "无法从 Cargo.toml 的 [workspace.package] 中解析 version" >&2
    exit 1
fi

HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
if [[ "$HOST_TRIPLE" == *windows* ]]; then
    echo "package.sh 仅用于 Linux 宿主；Windows 请使用 scripts/package-windows.ps1" >&2
    exit 1
fi
if [[ "$HOST_TRIPLE" == *apple-darwin* ]]; then
    echo "package.sh 仅用于 Linux 宿主；macOS 请使用 scripts/package-macos.sh" >&2
    exit 1
fi

NAME="arcanet-${VERSION}-${HOST_TRIPLE}"
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
    BIN="$CARGO_TARGET_DIR/release/arcanet-node"
else
    BIN="target/release/arcanet-node"
fi

if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
    echo "==> cargo build --release --locked -p arcanet-node"
    cargo build --release --locked -p arcanet-node
fi
if [[ ! -x "$BIN" ]]; then
    echo "未找到构建产物 $BIN，请先运行 cargo build --release -p arcanet-node" >&2
    exit 1
fi

DIST="$ROOT/dist"
STAGE="$DIST/$NAME"
rm -rf "$STAGE"
mkdir -p "$STAGE"

cp "$BIN" "$STAGE/arcanet-node"
cp README.md LICENSE-MIT LICENSE-APACHE CHANGELOG.md "$STAGE/"

tar -czf "$DIST/${NAME}.tar.gz" \
    --owner=0 --group=0 --numeric-owner \
    -C "$DIST" "$NAME"
rm -rf "$STAGE"

# 重新生成 dist/ 下所有发布包的校验和
(
    cd "$DIST"
    find . -maxdepth 1 -type f \( -name '*.tar.gz' -o -name '*.zip' \) -printf '%f\n' \
        | sort | xargs -r sha256sum > SHA256SUMS.txt
)

echo ""
echo "打包完成："
echo "  dist/${NAME}.tar.gz"
echo "  dist/SHA256SUMS.txt"
