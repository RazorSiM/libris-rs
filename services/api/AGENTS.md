# `services/api` — Pure Rust Backend (Axum 0.8 + Tokio + SQLx 0.8)

## Structure & Single-Binary Constraint

- Keep `[[bin]]` in `Cargo.toml` limited to `src/main.rs` (`api`). Register CLI subcommands via `clap 4` in `src/main.rs` (`serve`, `worker`, `scheduler`, `inbox-watch`, `migrate`, `openapi-export`, `key-generate`, `all`).
- `src/http/mod.rs` wires routing (`/api/*`, `/opds/*`, `/kosync/*`, `/_docs/*`, `/config.json`, and static SPA fallback via `src/http/handlers/spa.rs`) and middleware (`Origin`/CSRF, `tower_governor` rate limiting, `TraceLayer`).
- `Cargo.toml` configures `[profile.release]` (`lto = "thin"`, `codegen-units = 1`, `strip = true`) for compact production binaries (`api`).

## Auth Extractors & Authorization (`src/auth/`, `src/policies/book_policy.rs`)

- `AuthUser` / `AdminUser` authenticate either Bearer/`x-api-key` app passwords or session cookies, rejecting banned users.
- `deny_app_password` (`require_cookie_session`) blocks app passwords from sensitive account/admin/credential/settings endpoints.
- `OpdsBasicAuth` validates HTTP Basic app passwords and spawns an async `last_used_at` update only when older than 60s (avoiding synchronous row locks on reads).
- `KoSyncAuth` caches the `APP_KEY`-derived pepper and verifies `x-auth-user` / `x-auth-key`.
- Enforce ownership/admin checks via `BookPolicy`.

## Sessions, Caching & SSE (`src/auth/session_store.rs`, `src/cache/mod.rs`, `src/realtime/`)

- `SmartPgSessionStore` stores sessions in PostgreSQL `sessions`. Reads query Postgres directly so bans, logouts, and session revocations take effect immediately; unchanged-payload `UPDATE sessions` writes are debounced for 30s to eliminate per-`GET` row-lock contention.
- `RouteCache` (`src/cache/mod.rs`) pairs a bounded zero-copy `bytes::Bytes` L1 cache (`1024` entries, 5s TTL cap) with PostgreSQL `cache_epochs` + `LISTEN/NOTIFY` cross-process invalidation for `/api/stats`, `/api/library/facets`, and `/opds/*`.
- Call `invalidate_opds_and_stats()` on book approvals, edits, organizations, and deletions; call `invalidate_stats()` on reading progress updates.
- `SseHub` (`src/realtime/`) listens on PostgreSQL `NOTIFY libris_events` (`PgListener`) and streams Server-Sent Events at `GET /api/events`.

## PostgreSQL & SQLx Conventions

- Use `DB_MAX_CONNECTIONS=20` in production/benchmarking environments.
- Use runtime-checked SQLx queries (`sqlx::query`, `sqlx::query_as`, `sqlx::query_scalar`) in `src/db/repos/` so `SQLX_OFFLINE=true` compiles without a live database.
- Wrap `to_tsquery('english', $1)` in `WITH q AS MATERIALIZED (SELECT to_tsquery('english', $1) AS tsq)` so Postgres does not inline and re-parse the query per row in generic prepared plans.
- Use `COLLATE "C"` range bounds (`lower(title) COLLATE "C" >= $1 AND lower(title) COLLATE "C" < $2`) rather than `LIKE $1` for prepared prefix index scans.
- `#[sqlx::test]` in `tests/` creates isolated per-test databases on `DATABASE_URL`.

## Queue & Scheduler (`src/queue/`, `src/jobs/`)

- `worker` polls PostgreSQL `jobs` using `FOR UPDATE SKIP LOCKED` across `default`, `book-detected`, `book-parse-file`, `book-fetch-metadata`, `book-organize`, `hardcover-sync`, and `db-maintenance`, with exponential backoff and `failed_jobs` dead-lettering.
- `scheduler` evaluates UTC cron expressions (`cron 0.15`) and claims each tick atomically via `scheduled_runs`.
