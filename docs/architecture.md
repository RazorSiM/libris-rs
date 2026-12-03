# Libris Architecture

## Monorepo Layout

| Workspace | Purpose | Key Stack |
|---|---|---|
| `services/api` | HTTP API, auth, OPDS, KOReader sync, queue worker, scheduler, SSE hub, inbox watcher | Rust (`rustc 1.99`), `axum 0.8`, `tokio`, `sqlx 0.8`, `utoipa-axum`, PostgreSQL 17 |
| `packages/api-client` | Typed TypeScript SDK & DTOs generated from OpenAPI | `@hey-api/openapi-ts`, `@hey-api/client-fetch` |
| `apps/web` | Single-page application | Vue 3, Pinia, Pinia Colada, `@nuxt/ui`, native `EventSource`, Vite+ |

## Process Topology

In local development (`devenv.nix`) and production, all components share one PostgreSQL 17 database (no Redis):

1. **`api`** (`cargo run --bin api -- serve` / `/app/api serve`): Serves `/api/*` (including SSE `GET /api/events`), `/opds/*`, `/kosync/*`, `/config.json`, `/_docs/openapi.json`, and (when `LIBRIS_PUBLIC_PATH` contains a built SPA) the static Vue 3 bundle via stateless fallback (`src/http/handlers/spa.rs`).
2. **`worker`** (`cargo run --bin api -- worker`): Polls PostgreSQL `jobs` with `FOR UPDATE SKIP LOCKED` across all Libris queues (`book-detected`, `book-parse-file`, `book-fetch-metadata`, `book-organize`, `hardcover-sync`, `db-maintenance`, `default`).
3. **`scheduler`** (`cargo run --bin api -- scheduler`): Evaluates UTC cron schedules (`cron 0.15`), claims runs atomically via `scheduled_runs`, and enqueues periodic maintenance jobs.
4. **`watcher`** (`cargo run --bin api -- inbox-watch`): Watches `LIBRIS_INBOX_PATH` via `notify` for newly dropped ebook files and enqueues `BookDetectedJob`.
5. **`web`** (`vp dev` / static bundle): Vue 3 SPA; in dev, Vite proxies `/api`, `/config.json`, `/_docs`, `/opds`, and `/kosync` to `:3000`. In production Docker deployments (`Dockerfile`, `docker-compose.example.yml`), `apps/web/dist` is baked into `/app/public` inside the unified image and served directly by `api`.

## Postgres-Only Design & Performance Architecture

- **Data, sessions, cache, queues, cron claims, and pub/sub** all live in PostgreSQL 17.
- **Debounced Session Store (`SmartPgSessionStore`)**: Reads always query Postgres directly so bans, logouts, and session revocations apply immediately. Unchanged-payload `UPDATE sessions` writes are debounced for 30 seconds to avoid per-`GET` row-lock contention.
- **Two-Tier Route Cache (`src/cache/mod.rs`)**: Combines a bounded zero-copy `bytes::Bytes` L1 cache (`1024` entries, 5s TTL cap) with Postgres `cache_epochs` + `LISTEN/NOTIFY` invalidation for `/api/stats`, `/api/library/facets`, and `/opds/*`.
- **Realtime SSE (`src/realtime/`)**: `SseHub` subscribes to PostgreSQL `LISTEN libris_events` (`PgListener`) and fans out `book.*`, `job.*`, `hardcover.*`, and `session.closed` events over `GET /api/events`.

## Authentication & Security Boundaries

- **Browser Sessions**: Encrypted `libris_session` cookie + Origin/CSRF middleware (`src/auth/csrf.rs`) on state-changing requests.
- **App Passwords (`api_keys`)**: SHA-256 hashed tokens accepted via `Authorization: Bearer`, `x-api-key`, or HTTP Basic (`/opds/*`). Blocked from sensitive account/admin/settings routes by `SessionUser`.
- **KOReader Sync (`/kosync/*`)**: `x-auth-user` + `x-auth-key` verified against `kosync_credentials` using an `APP_KEY`-derived pepper.
- **Authorization**: `BookPolicy` enforces owner-or-admin access for inbox/review/mutations; `AdminUser`, `SessionUser`, and `ApiCaller` extractors guard administrative and authenticated endpoints.

## Book Ingestion & Sync Pipeline

1. **Detection**: File uploaded via `POST /api/inbox/upload` or detected by `inbox-watch` → `BookDetectedJob` deduplicates by checksum and creates `books` (`inbox`) + `book_files`.
2. **Parsing**: `BookParseFileJob` extracts EPUB OPF metadata, content hashes, language (`whatlang`), and cover image (`book-parse-file` queue), emitting `book.parsed`.
3. **Metadata Lookup**: `BookFetchMetadataJob` queries configured external sources (Hardcover) and stores `book_metadata_candidates`, moving the book to `review` and emitting `book.metadata-ready`.
4. **Approval & Organization**: User reviews/approves fields (`POST /api/books/{id}/approve`) → `BookOrganizeJob` writes organized files under `LIBRIS_LIBRARY_PATH`, invalidates OPDS/stats caches, and emits `book.organized`.
5. **Scheduled Maintenance & Sync**: Daily jobs handle Hardcover sync (`HardcoverSyncJob`, emitting `hardcover.sync-progress` and `hardcover.sync-complete`), progress history pruning, stale inbox cleanup, and orphaned file cleanup.

## OpenAPI-First Client Pipeline

`services/api` derives OpenAPI 3.1 schemas via `utoipa` + `utoipa-axum` (`src/http/handlers/openapi.rs`). Running `pnpm openapi:export && pnpm codegen:client` exports `services/api/openapi.json` via `cargo run --bin api -- openapi-export` and regenerates `packages/api-client/src/generated/` via `@hey-api/openapi-ts`.
