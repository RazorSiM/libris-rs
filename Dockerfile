# syntax=docker/dockerfile:1

# ── Stage 1: Build Rust API + Worker + Watcher + Scheduler binary ────────────
FROM rust:1.99-bookworm AS rust-builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app/services/api
COPY services/api/ ./

ENV SQLX_OFFLINE=true

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/services/api/target \
    cargo build --release --locked --bin api \
    && mkdir -p /out \
    && cp /app/services/api/target/release/api /out/api

# ── Stage 2: Build Vue 3 SPA & TypeScript API Client ─────────────────────────
FROM node:26-slim AS web-builder

# `ca-certificates` is required by the Vite+ (`vp`) binary for HTTPS.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

ENV PNPM_HOME="/pnpm" PATH="/pnpm:$PATH"
RUN npm install -g pnpm@12.9.0 vite-plus@0.3.2

WORKDIR /app
COPY package.json pnpm-lock.yaml pnpm-workspace.yaml ./
COPY apps/web/package.json apps/web/
COPY packages/api-client/package.json packages/api-client/

RUN pnpm install --frozen-lockfile

COPY services/api/openapi.json services/api/openapi.json
COPY packages/api-client/ packages/api-client/
COPY apps/web/ apps/web/

ARG VITE_DOCS_URL=https://docs.libris.raz.wtf
ENV VITE_DOCS_URL=${VITE_DOCS_URL}

RUN pnpm --filter @libris/api-client generate \
    && pnpm --filter @libris/api-client typecheck \
    && pnpm --filter @libris/web typecheck \
    && pnpm --filter @libris/web build

# ── Stage 3: Unified Runtime Image ───────────────────────────────────────────
FROM debian:bookworm-slim AS runner

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 libris \
    && useradd --uid 1000 --gid libris --create-home --shell /usr/sbin/nologin libris

WORKDIR /app

COPY --from=rust-builder --chown=libris:libris /out/api /app/api
COPY --from=web-builder --chown=libris:libris /app/apps/web/dist /app/public
COPY --chown=libris:libris --chmod=755 docker-entrypoint.sh /app/docker-entrypoint.sh

RUN mkdir -p /data/inbox /data/library \
    && chown -R libris:libris /data /app

ENV APP_ENV=production \
    APP_DEBUG=false \
    APP_HOST=0.0.0.0 \
    APP_PORT=3000 \
    LIBRIS_PUBLIC_PATH=/app/public \
    LIBRIS_INBOX_PATH=/data/inbox \
    LIBRIS_LIBRARY_PATH=/data/library \
    LIBRIS_AUTO_MIGRATE=true

USER libris
EXPOSE 3000

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${APP_PORT:-3000}/api/health/live" || exit 1

ENTRYPOINT ["/app/docker-entrypoint.sh"]
CMD ["serve"]
