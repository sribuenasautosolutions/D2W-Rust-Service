# syntax=docker/dockerfile:1.7
#
# D2W Boodmo Rust Service
#
# Build:  docker build -t d2w-boodmo-service .
# Run:    docker run --rm -p 8090:8090 --env-file .env --stop-timeout 60 d2w-boodmo-service
#
# Google Chrome is published for linux/amd64 only, so build and run this image as amd64
# (on Apple Silicon: docker build --platform linux/amd64 ...).

# ---------------------------------------------------------------------------
# 1. Build the release binary
# ---------------------------------------------------------------------------
# Cargo.toml uses edition 2024, which needs Rust 1.85 or later.
FROM rust:1-bookworm AS build
WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY src ./src

# The registry and target folders are BuildKit caches, so a code change does not rebuild every dependency.
# The binary is copied out of the cache inside the same step.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked \
 && cp target/release/d2w-boodmo-service /usr/local/bin/d2w-boodmo-service

# ---------------------------------------------------------------------------
# 2. Runtime: Chrome + a virtual screen (Boodmo does not render for a headless browser)
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

ARG DEBIAN_FRONTEND=noninteractive

# tini: PID 1 that forwards SIGTERM to the service and reaps orphaned Chrome processes.
# xvfb: the virtual screen for headed Chrome. curl: the health check.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gnupg tini xvfb xauth fonts-liberation \
 && curl -fsSL https://dl.google.com/linux/linux_signing_key.pub \
      | gpg --dearmor -o /usr/share/keyrings/google-chrome.gpg \
 && echo "deb [arch=amd64 signed-by=/usr/share/keyrings/google-chrome.gpg] https://dl.google.com/linux/chrome/deb/ stable main" \
      > /etc/apt/sources.list.d/google-chrome.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends google-chrome-stable \
 && apt-get purge -y gnupg \
 && apt-get autoremove -y \
 && rm -rf /var/lib/apt/lists/*

# Chrome refuses to run as root without --no-sandbox, so the service runs as its own user.
RUN useradd --create-home --uid 10001 --shell /usr/sbin/nologin boodmo \
 && mkdir -p /tmp/.X11-unix && chmod 1777 /tmp/.X11-unix

COPY --from=build /usr/local/bin/d2w-boodmo-service /usr/local/bin/d2w-boodmo-service
COPY --chmod=755 docker/boodmo-chrome.sh /usr/local/bin/boodmo-chrome
COPY --chmod=755 docker/entrypoint.sh /usr/local/bin/docker-entrypoint.sh

# Container defaults. Secrets are NOT set here: pass BOODMO_API_SECRET and BOODMO_CALLBACK_SECRET at run time,
# and set BOODMO_CALLBACK_ALLOWED_HOSTS to the Java backend's host name as the container sees it.
ENV BOODMO_API_HOST=0.0.0.0 \
    BOODMO_API_PORT=8090 \
    BOODMO_HEADED=true \
    BOODMO_CHROME=/usr/local/bin/boodmo-chrome \
    BOODMO_CHROME_NO_SANDBOX=false \
    BOODMO_PROFILE_DIR=/tmp/d2w-boodmo-profiles \
    RUST_LOG=info

USER boodmo
WORKDIR /home/boodmo
EXPOSE 8090

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
  CMD curl -fsS "http://127.0.0.1:${BOODMO_API_PORT}/api/v1/health" > /dev/null || exit 1

# The service finishes running scrapes for BOODMO_SHUTDOWN_GRACE_SECONDS (30) plus 20 s for the last callbacks,
# so give the container about 60 s to stop (docker run --stop-timeout 60, or terminationGracePeriodSeconds).
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/docker-entrypoint.sh"]
CMD ["d2w-boodmo-service"]
