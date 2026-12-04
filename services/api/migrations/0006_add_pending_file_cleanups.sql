CREATE TABLE IF NOT EXISTS pending_file_cleanups (
    file_path TEXT PRIMARY KEY,
    book_id UUID,
    remove_empty_parent BOOLEAN NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
