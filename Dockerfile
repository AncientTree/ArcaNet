# syntax=docker/dockerfile:1
# ArcaNet relay runtime image — uses a prebuilt Linux binary (no compilation on VPS).
#
# 先在 Linux/WSL 构建并放到仓库根目录：
#   cargo build --release -p arcanet-node
#   cp target/release/arcanet-node ./arcanet-node-linux
# 然后 docker compose up -d --build（只需几秒）。

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY arcanet-node-linux /usr/local/bin/arcanet-node
COPY scripts/relay-entrypoint.sh /usr/local/bin/relay-entrypoint.sh
RUN chmod +x /usr/local/bin/arcanet-node /usr/local/bin/relay-entrypoint.sh

ENV NO_COLOR=1 \
    RUST_LOG=info
VOLUME ["/data"]
EXPOSE 61216/tcp 61216/udp

ENTRYPOINT ["/usr/local/bin/relay-entrypoint.sh"]
