ALTER TABLE book_files ADD COLUMN IF NOT EXISTS missing_since TIMESTAMPTZ;
CREATE INDEX IF NOT EXISTS book_files_missing_since_idx ON book_files(missing_since) WHERE missing_since IS NOT NULL;
