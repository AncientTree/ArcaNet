#!/bin/sh
set -eu

BIN="/usr/local/bin/arcanet-node"
CONFIG="${ARCANET_CONFIG:-/data/config.toml}"
DATA_DIR="${ARCANET_DATA_DIR:-/data}"
PORT="${ARCANET_PORT:-61216}"
PUBLIC_IP="${PUBLIC_IP:-}"

if [ ! -f "$CONFIG" ]; then
  echo "[relay] 初始化配置: $CONFIG"
  "$BIN" --config "$CONFIG" config init
  "$BIN" --config "$CONFIG" config set identity.data_dir "$DATA_DIR"
  "$BIN" --config "$CONFIG" config set network.mode relay
  "$BIN" --config "$CONFIG" config set network.port "$PORT"
  if [ -n "$PUBLIC_IP" ]; then
    "$BIN" --config "$CONFIG" config set network.public_ip "$PUBLIC_IP"
  fi
fi

# 每次启动通过 CLI 临时覆盖保证环境变量生效（不修改持久化 data_dir / identity.key）
set -- --config "$CONFIG" run --data-dir "$DATA_DIR" --port "$PORT"
if [ -n "$PUBLIC_IP" ]; then
  set -- "$@" --public-ip "$PUBLIC_IP"
fi

echo "[relay] 启动 ArcaNet relay（端口 $PORT，PUBLIC_IP=$PUBLIC_IP）"
exec "$BIN" "$@"
