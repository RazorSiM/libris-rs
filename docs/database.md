# Libris Database & Query Guide

## Schema Overview

Defined in [0001_initial_schema.sql](../services/api/migrations/0001_initial_schema.sql) (managed via SQLx `_sqlx_migrations`):

- **Users & Auth**: `users` (with `role`, `banned`, `ban_reason`, `ban_expires`), `sessions`, `api_keys`, `kosync_credentials`, `service_credentials`.
- **Queue, Cache & Scheduler**: `jobs`, `failed_jobs`, `queue_state`, `cache_epochs`, `scheduled_runs`.
- **Library**: `books` (`status`: `inbox | review | organized`, `genres text[]`, `tags text[]`, `search_vector tsvector`), `book_files`, `book_metadata_candidates`, `upload_registry`.
- **Reading & Sync**: `reading_progress`, `reading_progress_history`, `reading_aggregate` (`manual_status`: `unread | reading | finished | paused`), `hardcover_sync_log`.
- **Config**: `app_settings`.

`books_search_vector_trigger` (`BEFORE INSERT OR UPDATE ON books`) maintains weighted `tsvector` values across `title`/`author` (`A`), `series`/`description` (`B`), and `genres` (`C`).

## Key Indexes (Validated at 100,000 Books)

| Index | Purpose |
|---|---|
| `books_status_created_at_idx` | Default organized/inbox listing sorted by `created_at` |
| `books_organized_title_idx` | Partial covering sort index (`title ASC NULLS LAST, created_at DESC WHERE status = 'organized'`) |
| `books_organized_author_idx` | Partial covering sort index (`author ASC NULLS LAST, created_at DESC WHERE status = 'organized'`) |
| `books_lower_title_c_idx` | Partial `COLLATE "C"` B-tree index on `lower(title)` for sub-ms Stage 1 autocomplete |
| `books_search_vector_idx` | GIN index on `search_vector` for Stage 2 FTS & `/api/library?q=` |
| `books_title_trgm_idx`, `books_author_trgm_idx` | `pg_trgm` GIN indexes for substring `ILIKE` filtering |
| `books_series_series_index_uniq` | Partial unique index preventing duplicate series ordering |
| `reading_progress_history_user_stream_created_at_idx` | Fast per-user history lookups |

## Query & Pool Guidelines

- **Pool Size**: Set `DB_MAX_CONNECTIONS=20` in production (matches benchmarked pool size).
- **Prepared FTS Queries**: Wrap `to_tsquery('english', $1)` in `WITH q AS MATERIALIZED (SELECT to_tsquery('english', $1) AS tsq)` so Postgres does not inline and re-parse the query for every matched row in generic prepared plans.
- **Prepared Prefix Queries**: Use `lower(title) COLLATE "C" >= $1 AND lower(title) COLLATE "C" < $2` with an incremented upper bound rather than `LIKE $1`, ensuring Postgres uses `books_lower_title_c_idx` in generic plans.
- **Parallel Independent Reads**: Combine independent queries (e.g., `COUNT(*)` + paginated `SELECT` in `library::index`, or the 5 distinct facet queries on cache miss) with `tokio::try_join!`.
- **Write Contention**: Keep read-path handlers free of synchronous `UPDATE` locks (`SmartPgSessionStore` debounces unchanged session writes; `OpdsBasicAuth` defers `last_used_at` updates to >60s intervals via `tokio::spawn`).
