# Environment Variables Reference

All configuration options supported by Libris (`services/api`), [`docker-compose.example.yml`](../docker-compose.example.yml), and [`.env.example`](../.env.example).

## Application

| Variable | Default | Required | Description |
| --- | --- | --- | --- |
| `APP_NAME` | `Libris` | No | Application display name |
| `APP_ENV` | `local` | Yes | Runtime environment (`local`, `testing`, `production`). Enables strict fail-closed security checks when `production` |
| `APP_DEBUG` | `true` (`.env.example`) / `false` (Compose) | No | Enable debug error details (always set `false` in production) |
| `APP_URL` | `http://127.0.0.1:3000` | Yes | Public canonical URL used for CORS/Origin checks and redirects (e.g. `https://books.example.com`) |
| `APP_HOST` | `0.0.0.0` | No | Bind host used by `docker-entrypoint.sh` when launching `serve` |
| `APP_PORT` | `3000` | No | HTTP listen port for the API & SPA server |
| `APP_KEY` | *(empty)* | **Yes** | Base64 32-byte encryption key (`cargo run --bin api -- key-generate` or `api key-generate`). Required in production for AES-256-GCM encryption and KoSync password peppering |
| `LOG_LEVEL` | `info` | No | Minimum `tracing` log level (`error`, `warn`, `info`, `debug`, `trace`) |
| `LIBRIS_AUTO_MIGRATE` | `true` (on `api` in Compose) | No | When `true` or `1`, `docker-entrypoint.sh` runs `/app/api migrate` before `serve` |

## Database (PostgreSQL 17)

`DATABASE_URL` takes precedence over individual `DB_*` variables when set. If `DATABASE_URL` is unset, `services/api/src/config.rs` builds the PostgreSQL URI from `DB_HOST`, `DB_PORT`, `DB_DATABASE`, `DB_USERNAME`, and `DB_PASSWORD`.

| Variable | Default | Required | Description |
| --- | --- | --- | --- |
| `DATABASE_URL` | *(empty)* | Recommended | Full PostgreSQL connection URI (`postgres://user:pass@host:5432/libris`) |
| `DB_HOST` | `127.0.0.1` | If no `DATABASE_URL` | PostgreSQL hostname |
| `DB_PORT` | `5432` | If no `DATABASE_URL` | PostgreSQL TCP port |
| `DB_DATABASE` | `libris` | If no `DATABASE_URL` | PostgreSQL database name |
| `DB_USERNAME` | `libris` | If no `DATABASE_URL` | PostgreSQL username |
| `DB_PASSWORD` | *(empty)* | If no `DATABASE_URL` | PostgreSQL password |
| `DB_MAX_CONNECTIONS` | `20` (`10` in Compose) | No | SQLx `PgPool` maximum query connections per process (`LISTEN/NOTIFY` listeners use dedicated connections outside this pool) |
| `DB_STATEMENT_TIMEOUT_SECS` | `30` | No | PostgreSQL per-connection `statement_timeout` in seconds (`0` disables) |

## Sessions, Cache & Realtime (PostgreSQL 17)

Libris uses PostgreSQL tables (`sessions`, `jobs`, `failed_jobs`, `queue_state`, `cache_epochs`, `scheduled_runs`) and `LISTEN/NOTIFY` for realtime SSE (`GET /api/events`) and L2 route-cache invalidation—no Redis or WebSocket server is required.

| Variable | Default | Description |
| --- | --- | --- |
| `SESSION_LIFETIME` | `120` | Session idle lifetime in minutes (clamped to `1..=525600`) |
| `SESSION_COOKIE_SECURE` | `false` (`true` in production with `https://` `APP_URL`) | Set the `Secure` attribute on session cookies |

## Libris Storage, SPA & Security

| Variable | Default | Description |
| --- | --- | --- |
| `LIBRIS_PUBLIC_PATH` | `./public` (`/app/public` in Compose) | Directory containing the built Vue 3 SPA assets |
| `LIBRIS_INBOX_PATH` | `./tmp/inbox` (`/data/inbox` in Compose) | Watched directory for incoming ebook uploads/drops |
| `LIBRIS_LIBRARY_PATH` | `./tmp/library` (`/data/library` in Compose) | Organized library storage directory (books & covers) |
| `LIBRIS_COVER_FETCH_ALLOWLIST` | *(empty)* | Optional comma-separated allowlist of extra hostnames permitted for remote cover downloads (private/loopback/link-local IPs remain blocked by SSRF guards) |
| `LIBRIS_DOCS_URL` | `https://docs.libris.raz.wtf` | External documentation link shown in the UI |
| `TRUST_PROXY_HEADERS` | `false` | Trust `X-Forwarded-For` / `X-Real-IP` headers from any peer when `TRUSTED_PROXIES` is empty |
| `TRUSTED_PROXIES` | *(empty)* | Comma-separated proxy IPs/CIDRs (e.g. `172.16.0.0/12,10.0.0.0/8`). Only peers matching these CIDRs are trusted for `X-Forwarded-For` / `X-Real-IP` (parsed right-to-left) |
| `CORS_ALLOWED_ORIGINS` | *(empty)* | Comma-separated additional allowed origins for CORS and Origin/CSRF verification |

## Docker Compose & Runtime Tuning

| Variable | Default | Description |
| --- | --- | --- |
| `LIBRIS_IMAGE` | `ghcr.io/razgraf/libris-rs:latest` | Container image tag used by `docker-compose.example.yml` |
| `LIBRIS_INBOX_HOST_PATH` | `./data/inbox` | Host bind-mount path for `/data/inbox` |
| `LIBRIS_LIBRARY_HOST_PATH` | `./data/library` | Host bind-mount path for `/data/library` |
| `TOKIO_WORKER_THREADS` | *(CPU count)* | Override Tokio async worker thread count |
| `SHUTDOWN_DRAIN_TIMEOUT_SECS` | `20` | Maximum seconds to wait for active requests/jobs to drain after shutdown is signalled. Container `stop_grace_period` must exceed this by at least ~10–15s to cover post-drain lease release (2s) and Tokio runtime shutdown (5s) |
| `LIBRIS_STOP_GRACE_PERIOD` | `35s` (Compose) | Docker Compose `stop_grace_period` for Libris containers. Keep at least 10–15s higher than `SHUTDOWN_DRAIN_TIMEOUT_SECS` so `docker compose stop` does not send `SIGKILL` before lease release and runtime shutdown finish |
| `ARGON2_MAX_CONCURRENCY` | *(`clamp(CPU count, 1, 4)`)* | Maximum concurrent Argon2 password hash/verify operations per process |
| `MIMALLOC_PURGE_DELAY` | *(allocator default)* | Purge delay (ms) for `mimalloc` to return freed pages to the OS sooner on low-RAM hosts |

## Production Security Behavior (`APP_ENV=production`)

When `APP_ENV=production`:
- **`APP_KEY` is mandatory** (e.g. KoSync password peppering fails closed instead of using a fallback secret).
- **Localhost CORS/Origin bypasses are disabled** (`http://localhost:*` / `http://127.0.0.1:*` are only trusted in non-production unless explicitly listed in `APP_URL` or `CORS_ALLOWED_ORIGINS`).
- **OpenAPI / Scalar docs (`/_docs/*`) are disabled** (`404 Not Found`).
- **Remote cover downloads** enforce DNS resolution checks, private/reserved IPv4 & IPv6 blocking, redirect disabling, a 10 MiB streaming cap, and image magic-byte validation.
