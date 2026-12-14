# Self-Hosting & Deployment Guide

Libris ships as a single unified container image (`ghcr.io/razgraf/libris-rs:latest`) containing the Pure Rust API binary (`/app/api`) and the compiled Vue 3 SPA (`/app/public`). **PostgreSQL 17** is the only external service required—no Redis or separate WebSocket server is needed.

## Architecture & Container Topology

The reference [`docker-compose.example.yml`](../docker-compose.example.yml) runs five services from the same image:

| Service | Command | Purpose |
| --- | --- | --- |
| `postgres` | `postgres:17-alpine` | Primary database, sessions, route-cache epochs, job queues, cron claims, and `LISTEN/NOTIFY` |
| `api` | `serve` (default) | HTTP API + SSE (`GET /api/events`) + static SPA fallback on port `3000`; runs database migrations on boot when `LIBRIS_AUTO_MIGRATE=true` |
| `worker` | `worker` | Executes ingestion, metadata, organization, Hardcover sync, and maintenance jobs (`FOR UPDATE SKIP LOCKED`) |
| `watcher` | `inbox-watch` | Watches `LIBRIS_INBOX_PATH` for newly added ebook files |
| `scheduler` | `scheduler` | Dispatches periodic maintenance jobs (stale inbox cleanup, orphan cleanup) via `scheduled_runs` |

> [!NOTE]
> `docker-entrypoint.sh` automatically runs `/app/api migrate` before starting `serve` when `LIBRIS_AUTO_MIGRATE=true` (enabled on `api` only). All other services (`worker`, `watcher`, `scheduler`) set `LIBRIS_AUTO_MIGRATE=false` and wait for `api` to become healthy.
>
> All Libris services inherit `stop_grace_period: ${LIBRIS_STOP_GRACE_PERIOD:-35s}` so Docker waits past `SHUTDOWN_DRAIN_TIMEOUT_SECS` (`20s` default) plus post-drain job lease release (2s) and Tokio runtime shutdown (5s) before sending `SIGKILL`. If you increase `SHUTDOWN_DRAIN_TIMEOUT_SECS`, increase `LIBRIS_STOP_GRACE_PERIOD` by at least 15s as well.

## 1. Prepare Host Directories & Permissions

The container runs as non-root user `libris` (**UID `1000` / GID `1000`**). Ensure the host bind mounts for your inbox and library exist and are writable by UID `1000`:

```bash
mkdir -p ./data/inbox ./data/library
chown -R 1000:1000 ./data/inbox ./data/library
```

You can override the host paths with `LIBRIS_INBOX_HOST_PATH` and `LIBRIS_LIBRARY_HOST_PATH`.

## 2. Generate Secrets & Configure `.env`

Copy [`docker-compose.example.yml`](../docker-compose.example.yml) to `docker-compose.yml` and generate a fresh `APP_KEY`:

```bash
cp docker-compose.example.yml docker-compose.yml
docker run --rm ghcr.io/razgraf/libris-rs:latest key-generate
```

Create `.env` in the same directory as `docker-compose.yml`:

```dotenv
APP_KEY=base64:YOUR_GENERATED_APP_KEY
APP_URL=http://localhost:3000

DB_PASSWORD=replace-with-a-strong-db-password
```

- Never commit `.env` or reuse default secrets in production.

## 3. Start the Stack

```bash
docker compose up -d
docker compose ps
```

Verify health endpoints:

- `GET /api/health/live` — liveness probe (`{"status":"ok"}`)
- `GET /api/health/ready` — readiness probe (checks PostgreSQL connectivity)
- `GET /api/health` — full health check (PostgreSQL + inbox/library storage directories; returns `503` if degraded)

Open `http://localhost:3000` in your browser to complete the **first-run administrator setup** (`POST /api/setup`). Once the first admin user is created, `/api/setup` locks permanently (`409 Conflict`).

---

## Reverse Proxy Configuration

When exposing Libris over HTTPS behind a reverse proxy:

1. Enable **HTTP/2** (recommended so browser `EventSource` SSE connections on `/api/events` multiplex cleanly without exhausting HTTP/1.1's 6-connection-per-origin limit).
2. Route all paths (`/`, `/api`, `/opds`, `/kosync`, `/config.json`) to `api:3000`.
3. Disable response buffering for `/api/events` (SSE) and set a generous read timeout.
4. Set large upload limits (at least `100m` for ebook uploads).
5. Set these environment variables in `.env`:

   ```dotenv
   APP_URL=https://books.example.com
   TRUST_PROXY_HEADERS=true
   # Or restrict to your proxy subnet:
   # TRUSTED_PROXIES=172.16.0.0/12
   ```

### Caddy

```caddyfile
books.example.com {
    @sse path /api/events
    reverse_proxy @sse api:3000 {
        flush_interval -1
    }

    reverse_proxy api:3000
}
```

### Nginx

```nginx
server {
    listen 443 ssl http2;
    server_name books.example.com;

    client_max_body_size 100m;

    location = /api/events {
        proxy_pass http://api:3000;
        proxy_http_version 1.1;
        proxy_buffering off;
        proxy_cache off;
        proxy_read_timeout 3600s;
        proxy_set_header Connection "";
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }

    location / {
        proxy_pass http://api:3000;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

### Traefik (Docker Labels)

Attach Traefik labels to `api` only:
- `api`: `PathPrefix(\`/\`)` -> port `3000` (Traefik streams `text/event-stream` responses without buffering by default)

---

## Client Integrations

### OPDS 1.2 Catalog

1. In Libris **Settings → App Passwords**, create an App Password.
2. Point your OPDS reader (KOReader, Thorium, Moon+ Reader, etc.) to:
   - Catalog URL: `https://books.example.com/opds`
   - Authentication: HTTP Basic Auth using your Libris email/username and the generated App Password.

### KOReader Progress Sync (KoSync)

1. In Libris **Settings → Credentials**, configure your KoSync username and password.
2. In KOReader (**Progress sync → Custom sync server**), set:
   - Sync server URL: `https://books.example.com/kosync`
   - Username / password: your Libris KoSync credentials.

Libris returns the newest nonzero save within one percentage point of the furthest current device save. For example, a newer 15.03% save wins over 15.16%, but a delayed offline upload at 5% does not. This allows for pagination differences between devices. It also means an intentional rewind of more than one percentage point won’t sync while another device still has a further save. If all current saves are at 0%, the newest wins.

### Hardcover Sync

1. In Libris **Settings → Credentials**, save your Hardcover API token.
2. Trigger sync manually from Settings or via the job queue (`hardcover-sync`).

---

## Backups & Upgrades

### Backups

Back up both the PostgreSQL database and your library/inbox volumes:

```bash
docker compose exec -T postgres pg_dump -U libris libris > libris-backup.sql
tar -czf libris-data-backup.tar.gz ./data/library ./data/inbox
```

> [!CAUTION]
> **Do not lose or casually rotate `APP_KEY`.** `APP_KEY` encrypts stored Hardcover tokens, session payloads (if `SESSION_ENCRYPT=true`), and acts as the KoSync password HMAC pepper. Rotating `APP_KEY` without migrating stored secrets will invalidate existing Hardcover credentials and KoSync passwords.

### Upgrades

```bash
docker compose pull
docker compose up -d
```

If you disable `LIBRIS_AUTO_MIGRATE`, run migrations manually before starting the updated `api` and `worker` containers:

```bash
docker compose run --rm api migrate --force
```

---

## Low-RAM & Constrained-Host Tuning

For small VPS instances (e.g. 512 MiB–1 GiB RAM):

```dotenv
DB_MAX_CONNECTIONS=10
TOKIO_WORKER_THREADS=2
MIMALLOC_PURGE_DELAY=100
```
