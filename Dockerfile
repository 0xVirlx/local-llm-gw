# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS builder
ARG TARGETPLATFORM
WORKDIR /app
ENV CARGO_TARGET_DIR=/build/target

# Layer 1: manifests only. Changing src/ never invalidates this layer.
COPY Cargo.toml Cargo.lock ./

# Layer 2: pre-build the whole dependency tree with an empty main.
# The cache mounts survive between builds: when Cargo.lock changes, cargo
# reuses downloads and partial artifacts instead of starting from scratch.
RUN --mount=type=cache,id=cargo-registry-${TARGETPLATFORM},target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git-${TARGETPLATFORM},target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=cargo-target-${TARGETPLATFORM},target=/build/target,sharing=locked \
    mkdir src \
    && echo "fn main() {}" > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

# Layer 3: real sources. A change here only recompiles this crate, not the deps.
COPY src ./src
RUN --mount=type=cache,id=cargo-registry-${TARGETPLATFORM},target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git-${TARGETPLATFORM},target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=cargo-target-${TARGETPLATFORM},target=/build/target,sharing=locked \
    touch src/main.rs \
    && cargo build --release --locked \
    && cp /build/target/release/local-llm-gw /usr/local/bin/local-llm-gw

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /usr/local/bin/local-llm-gw /usr/local/bin/local-llm-gw

EXPOSE 8318
ENTRYPOINT ["/usr/local/bin/local-llm-gw"]
CMD ["--config", "/etc/local-llm-gw/config.toml"]
