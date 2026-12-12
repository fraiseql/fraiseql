# syntax=docker/dockerfile:1.4

# Build arguments for cross-compilation
ARG TARGETARCH
ARG TARGETVARIANT

# Stage 1: Builder - use rust image for target arch
FROM --platform=$BUILDPLATFORM rust:1.100.0-slim AS builder

ARG TARGETARCH
ARG TARGETVARIANT

# Set Rust target based on architecture
RUN case "${TARGETARCH:-amd64}" in \
      amd64) TARGET="x86_64-unknown-linux-gnu" ;; \
      arm64) TARGET="aarch64-unknown-linux-gnu" ;; \
      *) echo "Unsupported architecture: ${TARGETARCH}" && exit 1 ;; \
    esac && \
    echo "$TARGET" > /tmp/rust_target.txt && \
    rustup target add "$TARGET"

# The PostgreSQL driver is the pure-Rust tokio-postgres + rustls stack, so nothing
# here links libpq (pq-sys / libpq-sys / diesel appear nowhere in Cargo.lock) and no
# -sys crate in the DEFAULT feature set needs pkg-config. The two packages below are
# the case #1133's note anticipated — "if a feature is ever added that DOES link a
# system library, its build dependency belongs here":
#
#   curl + ca-certificates  the `v8` crate's build.rs downloads a prebuilt
#                           `librusty_v8` static archive and shells out to python3 or
#                           curl to do it. `rust:slim` has neither, so it panics at
#                           build.rs:508 with a bare `NotFound` — which reads as a
#                           corrupt toolchain rather than a missing downloader. This
#                           is why the Dockerfile could not build ANY function-capable
#                           image before #1326, and why release-smoke.yml — which
#                           builds the full stack on a GitHub runner, where curl is
#                           already present — never noticed.
#   g++                     `librusty_v8.a` is a C++ archive; linking it needs the
#                           C++ standard library.
#
# BUILDER STAGE ONLY. The runtime stage below copies just the binary, so none of this
# reaches a shipped image; what the binary is allowed to LINK is a separate property,
# pinned per variant by `imagePropsAllowedSonames` in .dagger/image_props.go.
RUN apt-get update && \
    apt-get install -y --no-install-recommends curl ca-certificates g++ && \
    rm -rf /var/lib/apt/lists/*

ARG CARGO_FEATURES=""

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY deploy ./deploy
# cargo loads the WHOLE workspace manifest before building anything, so every
# [workspace] members entry must be present or `-p fraiseql-server` fails to
# resolve. The example crates are members so `cargo clippy --workspace` covers
# them; they are not built here. Gated by tools/check-dockerfile-workspace-members.sh.
COPY examples ./examples
# A `[patch]` path source (`vendor/samael`) is resolved when the workspace loads, as a
# member is. Gated by the same script.
COPY vendor ./vendor

RUN TARGET=$(cat /tmp/rust_target.txt) && \
    if [ -n "$CARGO_FEATURES" ]; then \
      cargo build --release --target "$TARGET" -p fraiseql-server --features "$CARGO_FEATURES"; \
    else \
      cargo build --release --target "$TARGET" -p fraiseql-server; \
    fi

# Stage 2: Runtime
FROM debian:bookworm-slim AS runtime

LABEL org.opencontainers.image.version="2.19.1" \
      org.opencontainers.image.vendor="FraiseQL" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.description="FraiseQL GraphQL execution engine" \
      org.opencontainers.image.documentation="https://github.com/fraiseql/fraiseql" \
      security.compliance="production" \
      security.hardenings="non-root,readonly-capable,capabilities-dropped"

# Security updates
# ca-certificates for outbound TLS; curl for the HEALTHCHECK below. libpq5 was here
# for a driver this binary does not use — the built image's only dynamic
# dependencies are libc, libm and libgcc_s (#1133).
RUN apt-get update && apt-get upgrade -y && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Non-root user (UID 65532 for distroless compatibility)
RUN groupadd -g 65532 fraiseql && \
    useradd -r -u 65532 -g fraiseql -s /sbin/nologin -d /app fraiseql

# Create app directory with minimal permissions
RUN mkdir -p /app && chown -R fraiseql:fraiseql /app

WORKDIR /app

# Copy binary from builder (auto-detects target arch from build stage)
COPY --from=builder --chown=fraiseql:fraiseql /build/target/*/release/fraiseql-server .

USER fraiseql

# 8000, not 8815. `default_bind_addr()` is 127.0.0.1:8000, and every compose file,
# both k8s manifests and every runbook already pin 8000; 8815 is Arrow Flight's
# conventional port and matched nothing this binary serves. An image whose EXPOSE
# and HEALTHCHECK named a port its own process never listened on was reported
# UNHEALTHY forever and published a dead port (#1216).
EXPOSE 8000

# 0.0.0.0 rather than the process default, deliberately. #874 made the server
# default to loopback so a bare-metal run is not exposed by accident; a
# container's network namespace is the boundary that argument asks for, which is
# why every deployment in this repository already overrides it the same way.
# Without it the HEALTHCHECK below would pass — it runs INSIDE the namespace —
# while the container served nobody, which is worse than failing.
ENV RUST_LOG=info \
    FRAISEQL_BIND_ADDR=0.0.0.0:8000

# Health check. Executed, not merely written: `dagger call image-properties` runs
# this exact command out of the built image's config and requires it to fail
# before the server starts, pass while it serves, and fail again once it is killed.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -f http://localhost:8000/health || exit 1

CMD ["./fraiseql-server"]
