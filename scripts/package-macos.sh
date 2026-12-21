#!/usr/bin/env bash
# 为当前 macOS 主机编译并打包发布产物：
#   dist/ArcaNet-<version>-<target-triple>.app.tar.gz        （内含 ArcaNet.app：桌面端 + 同目录 arcanet-node）
#   dist/arcanet-node-<version>-<target-triple>.tar.gz       （仅 CLI/daemon 节点）
#   dist/SHA256SUMS.txt
# 用法：./scripts/package-macos.sh        （SKIP_BUILD=1 可跳过编译）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "package-macos.sh 仅用于 macOS 宿主；Windows 请使用 scripts/package-windows.ps1，Linux 请使用 scripts/package.sh" >&2
    exit 1
fi

VERSION="$(sed -n '/^\[workspace\.package\]/,/^\[/p' Cargo.toml \
    | sed -n 's/^version *= *"\(.*\)"/\1/p' | head -n1)"
if [[ -z "$VERSION" ]]; then
    echo "无法从 Cargo.toml 的 [workspace.package] 中解析 version" >&2
    exit 1
fi
# CFBundleShortVersionString / CFBundleVersion 要求数字版本号（如 0.2.0）
BUNDLE_VERSION="${VERSION%%-*}"

HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
if [[ "$HOST_TRIPLE" != *apple-darwin* ]]; then
    echo "未识别到 macOS 目标三元组（当前 host: $HOST_TRIPLE）" >&2
    exit 1
fi

NODE_BIN="target/release/arcanet-node"
DESKTOP_BIN="target/release/arcanet-desktop"

if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
    echo "==> cargo build --release --locked -p arcanet-node -p arcanet-desktop"
    cargo build --release --locked -p arcanet-node -p arcanet-desktop
fi
if [[ ! -x "$NODE_BIN" ]]; then
    echo "未找到构建产物 $NODE_BIN，请先运行 cargo build --release -p arcanet-node" >&2
    exit 1
fi
if [[ ! -x "$DESKTOP_BIN" ]]; then
    echo "未找到桌面端产物 $DESKTOP_BIN，请先运行 cargo build --release -p arcanet-desktop" >&2
    exit 1
fi

DIST="$ROOT/dist"
mkdir -p "$DIST"

# 1) ArcaNet.app：两个二进制都放在 Contents/MacOS，桌面端才能找到同目录 arcanet-node
APP_NAME="ArcaNet"
APP_STAGE="$DIST/app-stage"
APP_BUNDLE="$APP_STAGE/$APP_NAME.app"
rm -rf "$APP_STAGE"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"

cp "$DESKTOP_BIN" "$APP_BUNDLE/Contents/MacOS/arcanet-desktop"
cp "$NODE_BIN" "$APP_BUNDLE/Contents/MacOS/arcanet-node"
chmod +x "$APP_BUNDLE/Contents/MacOS/arcanet-desktop" "$APP_BUNDLE/Contents/MacOS/arcanet-node"

cat > "$APP_BUNDLE/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleDisplayName</key>
    <string>${APP_NAME}</string>
    <key>CFBundleExecutable</key>
    <string>arcanet-desktop</string>
    <key>CFBundleIdentifier</key>
    <string>org.arcanet.desktop</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${BUNDLE_VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${BUNDLE_VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
</dict>
</plist>
EOF

# 可选 ad-hoc 签名，减少首次启动时 Gatekeeper 的直接拒绝（仍需用户右键打开 / 去隔离）
if command -v codesign >/dev/null 2>&1; then
    if ! codesign --force --deep --sign - "$APP_BUNDLE" >/dev/null 2>&1; then
        echo "警告：ad-hoc codesign 失败，不影响从源码构建运行" >&2
    fi
fi

APP_ARCHIVE="ArcaNet-${VERSION}-${HOST_TRIPLE}.app.tar.gz"
rm -f "$DIST/$APP_ARCHIVE"
COPYFILE_DISABLE=1 tar -czf "$DIST/$APP_ARCHIVE" -C "$APP_STAGE" "$APP_NAME.app"
rm -rf "$APP_STAGE"

# 2) 仅 CLI/daemon 节点
NODE_NAME="arcanet-node-${VERSION}-${HOST_TRIPLE}"
NODE_STAGE="$DIST/$NODE_NAME"
rm -rf "$NODE_STAGE"
mkdir -p "$NODE_STAGE"
cp "$NODE_BIN" "$NODE_STAGE/"
cp README.md LICENSE-MIT LICENSE-APACHE CHANGELOG.md "$NODE_STAGE/"
rm -f "$DIST/${NODE_NAME}.tar.gz"
COPYFILE_DISABLE=1 tar -czf "$DIST/${NODE_NAME}.tar.gz" -C "$DIST" "$NODE_NAME"
rm -rf "$NODE_STAGE"

# 3) 重新生成 dist/ 下所有发布包的校验和（macOS 使用 shasum）
(
    cd "$DIST"
    find . -maxdepth 1 -type f \( -name '*.tar.gz' -o -name '*.zip' \) -print \
        | sed 's|^\./||' | LC_ALL=C sort | while IFS= read -r file; do
            shasum -a 256 "$file"
        done > SHA256SUMS.txt
)

echo ""
echo "打包完成："
echo "  dist/${APP_ARCHIVE}"
echo "  dist/${NODE_NAME}.tar.gz"
echo "  dist/SHA256SUMS.txt"
