# syntax=docker/dockerfile:1
# ArcaNet relay runtime image (no Rust compilation, no binary inside the image).
# The compiled Linux binary is bind-mounted at runtime by docker-compose.yml.

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY scripts/relay-entrypoint.sh /usr/local/bin/relay-entrypoint.sh
RUN chmod +x /usr/local/bin/relay-entrypoint.sh

ENV NO_COLOR=1 \
    RUST_LOG=info
VOLUME ["/data"]
EXPOSE 61216/tcp 61216/udp

ENTRYPOINT ["/usr/local/bin/relay-entrypoint.sh"]
