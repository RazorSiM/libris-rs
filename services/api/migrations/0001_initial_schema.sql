-- Libris Pure Rust v1 Initial Schema

CREATE EXTENSION IF NOT EXISTS pg_trgm;

DO $$ BEGIN
    CREATE TYPE book_status AS ENUM ('inbox', 'review', 'organized');
EXCEPTION
    WHEN duplicate_object THEN null;
END $$;

DO $$ BEGIN
    CREATE TYPE reading_status AS ENUM ('unread', 'reading', 'finished', 'paused');
EXCEPTION
    WHEN duplicate_object THEN null;
END $$;

-- ---------------------------------------------------------------------------
-- Users & Sessions
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS users (
    id BIGSERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    email TEXT NOT NULL UNIQUE,
    password TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'user',
    banned BOOLEAN NOT NULL DEFAULT false,
    ban_reason TEXT,
    ban_expires TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    user_id BIGINT REFERENCES users(id) ON DELETE CASCADE,
    ip_address TEXT,
    user_agent TEXT,
    payload JSONB NOT NULL DEFAULT '{}'::jsonb,
    last_activity TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS sessions_user_id_idx ON sessions(user_id);
CREATE INDEX IF NOT EXISTS sessions_expires_at_idx ON sessions(expires_at);

-- ---------------------------------------------------------------------------
-- Job Queue, Scheduler & Cache Infrastructure
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS jobs (
    id BIGSERIAL PRIMARY KEY,
    queue TEXT NOT NULL,
    job_type TEXT NOT NULL,
    payload JSONB NOT NULL,
    dedup_key TEXT,
    attempts INT NOT NULL DEFAULT 0,
    max_attempts INT NOT NULL DEFAULT 3,
    available_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    reserved_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS jobs_queue_dedup_uniq ON jobs(queue, dedup_key) WHERE dedup_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS jobs_dequeue_idx ON jobs(queue, available_at, id) WHERE reserved_at IS NULL;

CREATE TABLE IF NOT EXISTS failed_jobs (
    id BIGSERIAL PRIMARY KEY,
    queue TEXT NOT NULL,
    job_type TEXT NOT NULL,
    payload JSONB NOT NULL,
    error TEXT NOT NULL,
    failed_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS failed_jobs_queue_idx ON failed_jobs(queue);
CREATE INDEX IF NOT EXISTS failed_jobs_failed_at_idx ON failed_jobs(failed_at DESC);

CREATE TABLE IF NOT EXISTS queue_state (
    queue TEXT PRIMARY KEY,
    paused BOOLEAN NOT NULL DEFAULT false,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS cache_epochs (
    namespace TEXT PRIMARY KEY,
    epoch BIGINT NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS scheduled_runs (
    task TEXT NOT NULL,
    slot_at TIMESTAMPTZ NOT NULL,
    started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (task, slot_at)
);

-- ---------------------------------------------------------------------------
-- API Keys & External Credentials
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS api_keys (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    key_hash TEXT NOT NULL UNIQUE,
    prefix TEXT NOT NULL,
    enabled BOOLEAN NOT NULL DEFAULT true,
    last_used_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS api_keys_user_id_idx ON api_keys(user_id);

CREATE TABLE IF NOT EXISTS service_credentials (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    service TEXT NOT NULL,
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    username TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (service, user_id)
);
CREATE INDEX IF NOT EXISTS service_credentials_user_id_idx ON service_credentials(user_id);

CREATE TABLE IF NOT EXISTS kosync_credentials (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id BIGINT NOT NULL UNIQUE REFERENCES users(id) ON DELETE CASCADE,
    username TEXT NOT NULL UNIQUE,
    secret_hash TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS app_settings (
    key TEXT PRIMARY KEY,
    value JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- ---------------------------------------------------------------------------
-- Library Domain Tables (100k-book indexed)
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS books (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    status book_status NOT NULL DEFAULT 'inbox',
    title TEXT,
    author TEXT,
    isbn_10 TEXT,
    isbn_13 TEXT,
    publisher TEXT,
    published_year INTEGER,
    language TEXT,
    description TEXT,
    cover_url TEXT,
    cover_path TEXT,
    page_count INTEGER,
    series TEXT,
    series_index REAL,
    genres TEXT[] NOT NULL DEFAULT '{}',
    tags TEXT[] NOT NULL DEFAULT '{}',
    hardcover_book_id INTEGER,
    hardcover_edition_id INTEGER,
    created_by BIGINT NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    possible_duplicate_of UUID REFERENCES books(id) ON DELETE SET NULL,
    approved_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    search_vector tsvector
);
CREATE INDEX IF NOT EXISTS books_status_created_at_idx ON books(status, created_at);
CREATE INDEX IF NOT EXISTS books_organized_title_idx ON books(title ASC NULLS LAST, created_at DESC) WHERE status = 'organized';
CREATE INDEX IF NOT EXISTS books_organized_author_idx ON books(author ASC NULLS LAST, created_at DESC) WHERE status = 'organized';
CREATE INDEX IF NOT EXISTS books_lower_title_c_idx ON books (lower(title) COLLATE "C") WHERE status IN ('organized', 'review');
CREATE INDEX IF NOT EXISTS books_isbn13_idx ON books(isbn_13);
CREATE INDEX IF NOT EXISTS books_search_vector_idx ON books USING gin(search_vector);
CREATE INDEX IF NOT EXISTS books_title_trgm_idx ON books USING gin(title gin_trgm_ops);
CREATE INDEX IF NOT EXISTS books_author_trgm_idx ON books USING gin(author gin_trgm_ops);
CREATE INDEX IF NOT EXISTS books_series_idx ON books(series) WHERE series IS NOT NULL;
CREATE INDEX IF NOT EXISTS books_possible_duplicate_of_idx ON books(possible_duplicate_of) WHERE possible_duplicate_of IS NOT NULL;
CREATE INDEX IF NOT EXISTS books_created_by_idx ON books(created_by);
CREATE INDEX IF NOT EXISTS books_hardcover_book_id_idx ON books(hardcover_book_id) WHERE hardcover_book_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS books_series_series_index_uniq ON books(series, series_index) WHERE series IS NOT NULL AND series_index IS NOT NULL;

CREATE OR REPLACE FUNCTION books_search_vector_update() RETURNS trigger AS $fn$
BEGIN
  NEW.search_vector :=
    setweight(to_tsvector('english', coalesce(NEW.title, '')), 'A') ||
    setweight(to_tsvector('english', coalesce(NEW.author, '')), 'A') ||
    setweight(to_tsvector('english', coalesce(NEW.series, '')), 'B') ||
    setweight(to_tsvector('english', coalesce(NEW.description, '')), 'B') ||
    setweight(to_tsvector('english', coalesce(array_to_string(NEW.genres, ' '), '')), 'C');
  RETURN NEW;
END;
$fn$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER books_search_vector_trigger
  BEFORE INSERT OR UPDATE ON books
  FOR EACH ROW EXECUTE FUNCTION books_search_vector_update();

CREATE TABLE IF NOT EXISTS book_files (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    book_id UUID NOT NULL REFERENCES books(id) ON DELETE CASCADE,
    format TEXT NOT NULL,
    original_name TEXT NOT NULL,
    storage_path TEXT,
    inbox_path TEXT,
    file_size BIGINT NOT NULL DEFAULT 0,
    checksum TEXT,
    content_hash TEXT,
    original_content_hash TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS book_files_book_id_idx ON book_files(book_id);
CREATE INDEX IF NOT EXISTS book_files_checksum_idx ON book_files(checksum);
CREATE INDEX IF NOT EXISTS book_files_content_hash_idx ON book_files(content_hash);
CREATE INDEX IF NOT EXISTS book_files_original_content_hash_idx ON book_files(original_content_hash);

CREATE TABLE IF NOT EXISTS book_metadata_candidates (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    book_id UUID NOT NULL REFERENCES books(id) ON DELETE CASCADE,
    source TEXT NOT NULL,
    raw_response JSONB,
    normalized JSONB NOT NULL DEFAULT '{}'::jsonb,
    confidence DOUBLE PRECISION NOT NULL DEFAULT 0,
    selected_fields TEXT[] NOT NULL DEFAULT '{}',
    UNIQUE (book_id, source)
);
CREATE INDEX IF NOT EXISTS book_metadata_candidates_book_id_idx ON book_metadata_candidates(book_id);

CREATE TABLE IF NOT EXISTS reading_progress (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    book_id UUID REFERENCES books(id) ON DELETE SET NULL,
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    document TEXT NOT NULL,
    device TEXT NOT NULL,
    device_id TEXT,
    progress TEXT NOT NULL,
    percentage DOUBLE PRECISION NOT NULL DEFAULT 0,
    timestamp BIGINT NOT NULL DEFAULT 0,
    raw_payload JSONB,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (user_id, document, device)
);
CREATE INDEX IF NOT EXISTS reading_progress_device_idx ON reading_progress(device);
CREATE INDEX IF NOT EXISTS reading_progress_book_id_idx ON reading_progress(book_id);
CREATE INDEX IF NOT EXISTS reading_progress_user_id_idx ON reading_progress(user_id);

CREATE TABLE IF NOT EXISTS reading_progress_history (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    book_id UUID REFERENCES books(id) ON DELETE SET NULL,
    user_id BIGINT REFERENCES users(id) ON DELETE SET NULL,
    document TEXT NOT NULL,
    device TEXT NOT NULL,
    progress TEXT NOT NULL,
    percentage DOUBLE PRECISION NOT NULL DEFAULT 0,
    timestamp BIGINT NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS reading_progress_history_document_created_at_idx ON reading_progress_history(document, created_at);
CREATE INDEX IF NOT EXISTS reading_progress_history_created_at_idx ON reading_progress_history(created_at);
CREATE INDEX IF NOT EXISTS reading_progress_history_book_id_idx ON reading_progress_history(book_id);
CREATE INDEX IF NOT EXISTS reading_progress_history_user_id_idx ON reading_progress_history(user_id);
CREATE INDEX IF NOT EXISTS reading_progress_history_user_stream_created_at_idx ON reading_progress_history(user_id, document, device, created_at DESC);

CREATE TABLE IF NOT EXISTS reading_aggregate (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    book_id UUID REFERENCES books(id) ON DELETE SET NULL,
    started_at TIMESTAMPTZ,
    finished_at TIMESTAMPTZ,
    manual_status reading_status,
    manual_started_at TIMESTAMPTZ,
    manual_finished_at TIMESTAMPTZ,
    manual_paused_at TIMESTAMPTZ,
    manual_set_at TIMESTAMPTZ,
    external_status reading_status,
    external_status_synced_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (user_id, book_id)
);
CREATE INDEX IF NOT EXISTS reading_aggregate_book_id_idx ON reading_aggregate(book_id);
CREATE INDEX IF NOT EXISTS reading_aggregate_user_id_idx ON reading_aggregate(user_id);

CREATE TABLE IF NOT EXISTS upload_registry (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    checksum TEXT NOT NULL,
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    filename TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (checksum, user_id)
);

CREATE TABLE IF NOT EXISTS hardcover_sync_log (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    book_id UUID NOT NULL REFERENCES books(id) ON DELETE CASCADE,
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    hardcover_user_book_id INTEGER,
    hardcover_read_id INTEGER,
    last_status TEXT,
    last_progress DOUBLE PRECISION,
    last_rating DOUBLE PRECISION,
    last_synced_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (user_id, book_id)
);
CREATE INDEX IF NOT EXISTS hardcover_sync_log_status_idx ON hardcover_sync_log(last_status);
CREATE INDEX IF NOT EXISTS hardcover_sync_log_last_synced_at_idx ON hardcover_sync_log(last_synced_at);
CREATE INDEX IF NOT EXISTS hardcover_sync_log_user_id_idx ON hardcover_sync_log(user_id);
