# Libris (Pure Rust Monorepo)

Libris is a self-hosted ebook library manager built as a monorepo:
- `services/api`: **Pure Rust (`Axum 0.8 + Tokio + SQLx 0.8`)** API, static Vue SPA fallback (`LIBRIS_PUBLIC_PATH`), Postgres `FOR UPDATE SKIP LOCKED` queue worker, UTC cron scheduler, `inbox-watch` daemon, and Server-Sent Events (`GET /api/events`) via Postgres `LISTEN/NOTIFY` (PostgreSQL 17 only, no Redis).
- `packages/api-client`: `@hey-api/openapi-ts` TypeScript client generated from `services/api/openapi.json`.
- `apps/web`: Vue 3 SPA bundled with Vite+.
- Root deployment & CI: unified multi-stage [Dockerfile](Dockerfile), [docker-entrypoint.sh](docker-entrypoint.sh), [docker-compose.example.yml](docker-compose.example.yml), and [.github/workflows/](.github/workflows/).

## Workspace Rules & Commands

- Run toolchain commands inside `devenv shell` (`cargo`, `sqlx`, `node`, `pnpm`, `psql`).
- Keep a single binary in `services/api/src/main.rs`; add CLI subcommands (`serve`, `worker`, `scheduler`, `inbox-watch`, `migrate`, `openapi-export`, `key-generate`, `all`) via `clap 4` in `src/main.rs`.
- Regenerate the TypeScript client whenever Rust routes or `utoipa` DTOs change:
  `pnpm openapi:export && pnpm codegen:client && pnpm --filter @libris/api-client typecheck`
- Verify before finishing changes:
  - Backend: `cd services/api && cargo test` (requires PostgreSQL 17 on `127.0.0.1:5432`, database `libris`).
  - Frontend: `pnpm --filter @libris/web typecheck && pnpm --filter @libris/web build`.

## Context Pointers

- Backend work (`services/api/`): read [services/api/AGENTS.md](services/api/AGENTS.md) for Axum extractors/guards, `SmartPgSessionStore`, L1+L2 `RouteCache`, SSE (`SseHub`), Postgres queue/scheduler, and 100k-book SQL rules.
- Frontend work (`apps/web/`): read [apps/web/AGENTS.md](apps/web/AGENTS.md) for `@libris/api-client` wiring, `authClient`, native `EventSource` SSE subscriptions, Vite+ (`vp`), and simplified Jobs UI.
- OpenAPI client (`packages/api-client/`): read [packages/api-client/AGENTS.md](packages/api-client/AGENTS.md) for codegen workflow and generated-file boundaries.
- Self-hosting & deployment guide: read [docs/deployment.md](docs/deployment.md).
- Environment variables reference: read [docs/environment.md](docs/environment.md).
- System architecture & pipelines: read [docs/architecture.md](docs/architecture.md).
- Database schema, indexes & 100k-book query rules: read [docs/database.md](docs/database.md).
- Benchmark suite & 100k-book results: read [docs/benchmark-report.md](docs/benchmark-report.md).
