# syntax=docker/dockerfile:1.7

FROM rust:1.94-bookworm AS builder

WORKDIR /app

RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY src ./src

# --locked: Cargo.lock is copied above, so fail fast instead of silently
# re-resolving dependencies; keeps the image reproducible.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked \
    && cp /app/target/release/sime-asr-tts /usr/local/bin/sime-asr-tts

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /app/logs

WORKDIR /app

COPY --from=builder /usr/local/bin/sime-asr-tts /usr/local/bin/sime-asr-tts

# Documentation only: the real port comes from `server.port` in config.yaml.
# Keep this in sync when overriding the configured port.
EXPOSE 9999

# The app installs a SIGINT (ctrl_c) handler but no SIGTERM handler, and Linux
# ignores default-action signals for PID 1. Without this line `docker stop`
# would wait out its grace period and SIGKILL, skipping session cleanup.
STOPSIGNAL SIGINT

# Liveness probe, deliberately not a readiness probe: /voice/diagnose returns a
# config snapshot with a hardcoded healthy flag and never contacts ASR/TTS, so
# a provider outage will not restart the container. /voice/health does probe the
# providers but still answers 200 when degraded, so `curl -f` cannot gate on it.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS "${SIME_HEALTHCHECK_URL:-http://127.0.0.1:9999/voice/diagnose}"

CMD ["/usr/local/bin/sime-asr-tts"]
