# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan

# Multi-stage Docker build for Project Quack Satellite Server (`quackctl satellite-serve`)
# + identical Slint-WASM `CompanionWindow` frontend (`/display`).
#
# Build from repository root:
#   docker build -f packaging/satellite/Dockerfile -t quack-satellite:latest .

FROM rust:1-slim-trixie AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential \
        pkg-config \
        libssl-dev \
        ca-certificates \
        python3 \
        gzip \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add wasm32-unknown-unknown

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY third_party ./third_party
COPY brand ./brand
COPY locales ./locales

ARG CARGO_BUILD_JOBS=2
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}

# 1. Build identical Slint-WASM CompanionWindow bundle (`crates/quack-display-wasm`).
RUN cargo build --manifest-path /src/crates/quack-display-wasm/Cargo.toml \
        --target wasm32-unknown-unknown --release \
    && WB_VER=$(cargo metadata --manifest-path /src/crates/quack-display-wasm/Cargo.toml --format-version 1 \
        | python3 -c 'import json,sys; d=json.load(sys.stdin); print(next(p["version"] for p in d["packages"] if p["name"]=="wasm-bindgen"))') \
    && cargo install --locked wasm-bindgen-cli --version "$WB_VER" --root /opt/wb \
    && mkdir -p /opt/quack/display-wasm \
    && /opt/wb/bin/wasm-bindgen --target web --no-typescript \
        --out-dir /opt/quack/display-wasm \
        /src/crates/quack-display-wasm/target/wasm32-unknown-unknown/release/quack_display_wasm.wasm \
    && gzip -9 -k -f /opt/quack/display-wasm/quack_display_wasm_bg.wasm \
    && cp /src/crates/quack-display-wasm/web/* /opt/quack/display-wasm/

# 2. Build pure-Rust `quackctl` release binary using the locked workspace dependency graph.
RUN cargo build --locked -p quack-agent --bin quackctl --release \
    && install -m 0755 /src/target/release/quackctl /usr/local/bin/quackctl

FROM debian:trixie-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --home-dir /var/lib/quack-satellite --shell /usr/sbin/nologin quack \
    && mkdir -p /var/lib/quack-satellite /opt/quack/display-wasm \
    && chown -R quack:quack /var/lib/quack-satellite

COPY --from=builder /usr/local/bin/quackctl /usr/local/bin/quackctl
COPY --from=builder /opt/quack/display-wasm /opt/quack/display-wasm

USER quack
WORKDIR /var/lib/quack-satellite

ENV QUACK_BIND_ADDR=0.0.0.0:8088 \
    QUACK_DATA_DIR=/var/lib/quack-satellite \
    QUACK_DISPLAY_WASM_DIR=/opt/quack/display-wasm \
    QUACK_UNIT_NAME="Quack Satellite" \
    QUACK_CAST_MUTE_MODE=require-muted \
    RUST_LOG=quack_agent=info,warn

EXPOSE 8088

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8088/api/health || exit 1

ENTRYPOINT ["/usr/local/bin/quackctl"]
CMD ["satellite-serve"]
