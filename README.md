# Libris

A fast, self-hosted ebook library manager built with **Pure Rust** (**Axum 0.8 + Tokio + SQLx 0.8**), **PostgreSQL 17**, and **Vue 3**.

Libris compiles into a single unified container image that serves both the REST API and the Vue 3 SPA, with PostgreSQL 17 as its **only** external dependency (no Redis or separate WebSocket server required).

## Features

- **Ebook Ingestion & Organization**: Watch an inbox folder (`inbox-watch`) or upload via the web UI (`EPUB`, `PDF`, `MOBI`, `AZW3`, `FB2`, `CBZ`, `CBR`), extract metadata and covers, embed EPUB metadata, and organize files into a clean library directory.
- **Metadata Enrichment & Hardcover Sync**: Search and refetch metadata, manage series, and synchronize reading progress/lists with [Hardcover](https://hardcover.app).
- **OPDS 1.2 Catalog**: Browse, search, and download books from e-reader apps using scoped App Passwords over HTTP Basic Auth (`/opds`).
- **KOReader Progress Sync (KoSync)**: Full `/kosync` protocol support for syncing reading progress and history across KOReader devices.
- **Multi-User RBAC & Reading Stats**: Role-based admin/user management, per-user reading statuses (`want_to_read`, `reading`, `finished`), streaks, and yearly reading statistics.
- **Realtime Updates**: Live ingestion, job progress, and session revocation notifications over Server-Sent Events (`GET /api/events`) backed by PostgreSQL `LISTEN/NOTIFY`.

## Quick Start (Docker Compose)

1. Download or copy [`docker-compose.example.yml`](docker-compose.example.yml) to `docker-compose.yml`:
   ```bash
   cp docker-compose.example.yml docker-compose.yml
   ```
2. Generate a valid `APP_KEY` using the container image:
   ```bash
   docker run --rm ghcr.io/razgraf/libris-rs:latest key-generate
   ```
3. Create a `.env` file alongside `docker-compose.yml` with your generated secrets:
   ```dotenv
   APP_KEY=base64:YOUR_GENERATED_KEY
   DB_PASSWORD=choose-a-strong-database-password
   ```
4. Create host storage directories writable by UID `1000` (the container's `libris` user):
   ```bash
   mkdir -p ./data/inbox ./data/library
   chown -R 1000:1000 ./data/inbox ./data/library
   ```
5. Start the stack (`postgres`, `api`, `worker`, `watcher`, `scheduler`):
   ```bash
   docker compose up -d
   ```
6. Open `http://localhost:3000` in your browser to create the first administrator account.

For reverse proxy setup (Caddy, Nginx, Traefik), upgrades, backups, and tuning, see the [Deployment Guide](docs/deployment.md) and [Environment Reference](docs/environment.md).

## Local Development

If you use Nix + [`devenv`](https://devenv.sh):

```bash
devenv shell
cp .env.example .env
cp services/api/.env.example services/api/.env
pnpm install
cd services/api && cargo run --bin api -- key-generate
```

Or run manually with **Rust 1.99+**, **PostgreSQL 17**, **Node.js 26**, and **pnpm 12**:

```bash
pnpm install
cd services/api && cargo run --bin api -- migrate
cd services/api && cargo run --bin api -- serve
```

## Documentation

- [Self-Hosting & Deployment Guide](docs/deployment.md)
- [Environment Variables Reference](docs/environment.md)
- [System Architecture](docs/architecture.md)
- [Database Schema & Indexing](docs/database.md)
- [Benchmark Report (100,000 Books)](docs/benchmark-report.md)
- [Contributing](CONTRIBUTING.md)
- [Security Policy](SECURITY.md)

## License

[MIT](LICENSE)
