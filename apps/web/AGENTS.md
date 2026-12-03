# `apps/web` — Vue 3 SPA

- Plain Vue 3 SPA (no Inertia), built and served with Vite+ (`pnpm --filter @libris/web dev` runs `vp dev`, `build` runs `vp build`, `typecheck` runs `vue-tsc --noEmit`).
- Vite dev server proxies `/api`, `/config.json`, `/_docs`, `/opds`, and `/kosync` to `127.0.0.1:3000`.

## API & Auth Wiring

- Call endpoints through `@libris/api-client` SDK functions paired with `ensureApiClientConfigured()` and `unwrapApiResult()` from `src/composables/useApiClient.ts` (`credentials: "include"`, 401 calls `reportSessionInvalidated()` except `/api/auth/{sign-in,sign-out,session}`).
- Keep auth, profile, session-list, and admin user mutations routed through `src/lib/auth-client.ts` (backed by `@libris/api-client`).
- Shared book types and language helpers live locally in `src/types/book.ts` and `src/utils/languages.ts`.

## Realtime (`src/plugins/server-events.ts`)

- Uses native `EventSource("/api/events", { withCredentials: true })`.
- Subscribes to server-sent events (`book.*`, `job.failed`, `hardcover.*`, `session.closed`) and invalidates `@pinia/colada` queries (`jobs`, `books`, `inbox`) on SSE reconnect.

## Simplified Jobs UI (`src/components/settings/`)

- `SettingsJobsBrowser.vue`, `SettingsJobDetail.vue`, and `SettingsQueueManagement.vue` target the Postgres-backed `/api/jobs` endpoints (pending/active/delayed list, failed jobs, retry/forget, queue pause/resume/clear) without live log streaming or completed-job history.
