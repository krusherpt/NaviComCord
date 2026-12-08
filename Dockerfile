# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        cmake \
        pkg-config \
        libopus-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Cache dependency compilation separately from the bot sources.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && printf 'fn main() {}\n' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
# The dummy build above leaves fingerprints newer than the copied sources;
# refresh their mtimes so cargo rebuilds the real binary.
RUN find src -type f -exec touch {} + \
    && cargo build --release --locked

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libopus0 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home navicomcord

COPY --from=builder /app/target/release/navicomcord /usr/local/bin/navicomcord

USER navicomcord
ENTRYPOINT ["/usr/local/bin/navicomcord"]
