# Contributing to Libris

Thank you for your interest in contributing to Libris!

## Prerequisites

- **Rust** (stable toolchain, 1.99+ / Edition 2024)
- **PostgreSQL 17** (only external runtime dependency; no Redis required)
- **Node.js 26** and **pnpm 12**
- Optional: **Nix + `devenv`** (provides pinned Rust, PostgreSQL 17, Node.js, pnpm, and `sqlx-cli` via `devenv shell`)

## Repository Layout

- `services/api`: Pure Rust (`Axum 0.8 + Tokio + SQLx 0.8`) backend API, SPA static fallback, Postgres `FOR UPDATE SKIP LOCKED` queue worker, UTC cron scheduler, Server-Sent Events (`GET /api/events`), and `inbox-watch` daemon.
  - Must keep a **single binary target** in `services/api/src/main.rs`; add new CLI subcommands via `clap 4` in `services/api/src/main.rs`.
- `packages/api-client`: Generated TypeScript client (`@hey-api/openapi-ts`) from `services/api/openapi.json`.
- `apps/web`: Vue 3 + TypeScript SPA bundled with Vite+.

## Development Workflow

1. Copy `.env.example` (and `services/api/.env.example` to `services/api/.env` if running backend commands directly) and generate an `APP_KEY`:
   ```bash
   cd services/api && cargo run --bin api -- key-generate
   ```
2. If you modify any Rust routes or `utoipa` DTOs, regenerate the OpenAPI spec and TypeScript client:
   ```bash
   pnpm openapi:export
   pnpm codegen:client
   pnpm --filter @libris/api-client typecheck
   ```

## Verification Before Opening a PR

Run all checks locally before submitting:

```bash
# Backend formatting, lints, and integration tests (requires PostgreSQL 17 database `libris`)
cd services/api
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test

# Frontend typecheck, tests, and production build
cd ../..
pnpm --filter @libris/web typecheck
pnpm --filter @libris/web test
pnpm --filter @libris/web build
```

## Guidelines

- Keep pull requests focused and include tests for new endpoints, bug fixes, or security-sensitive changes.
- Do not commit secrets, `.env` files, or local machine paths.
- Follow the project's [Code of Conduct](CODE_OF_CONDUCT.md).
