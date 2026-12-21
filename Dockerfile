# 可选：仅当想自己构建一个不含二进制的运行时镜像时使用。
# 默认 docker-compose.yml 直接使用 debian:trixie-slim 镜像，不执行 docker build。
FROM debian:trixie-slim

COPY scripts/relay-entrypoint.sh /usr/local/bin/relay-entrypoint.sh
RUN chmod +x /usr/local/bin/relay-entrypoint.sh

ENV NO_COLOR=1 \
    RUST_LOG=info
VOLUME ["/data"]
EXPOSE 61216/tcp 61216/udp

ENTRYPOINT ["/usr/local/bin/relay-entrypoint.sh"]
