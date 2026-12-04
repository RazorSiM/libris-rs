ALTER TABLE upload_registry ADD COLUMN IF NOT EXISTS published_at TIMESTAMPTZ;
UPDATE upload_registry SET published_at = created_at WHERE published_at IS NULL;
