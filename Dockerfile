# syntax=docker/dockerfile:1
# ArcaNet relay node image (multi-stage build)

FROM rust:1-bookworm AS builder
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY apps ./apps

RUN cargo build --release --locked -p arcanet-node

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/arcanet-node /usr/local/bin/arcanet-node
COPY scripts/relay-entrypoint.sh /usr/local/bin/relay-entrypoint.sh
RUN chmod +x /usr/local/bin/arcanet-node /usr/local/bin/relay-entrypoint.sh

ENV NO_COLOR=1 \
    RUST_LOG=info
VOLUME ["/data"]
EXPOSE 61216/tcp 61216/udp

ENTRYPOINT ["/usr/local/bin/relay-entrypoint.sh"]
