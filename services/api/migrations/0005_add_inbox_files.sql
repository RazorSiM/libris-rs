CREATE TABLE IF NOT EXISTS inbox_files (
    file_path TEXT PRIMARY KEY,
    file_size BIGINT NOT NULL DEFAULT 0,
    mtime_secs BIGINT,
    mtime_nanos INTEGER,
    dev BIGINT,
    ino BIGINT,
    status TEXT NOT NULL,
    last_error TEXT,
    failed_job_id BIGINT REFERENCES failed_jobs(id) ON DELETE SET NULL,
    owner_user_id BIGINT REFERENCES users(id) ON DELETE SET NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS inbox_files_status_idx ON inbox_files(status);
