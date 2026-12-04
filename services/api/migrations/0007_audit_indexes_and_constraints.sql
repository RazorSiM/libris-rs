-- Migration 0007: Enforce reading_aggregate.book_id NOT NULL ON DELETE CASCADE,
-- add missing 100k-book query indexes, and skip no-op search_vector recomputation.

DELETE FROM reading_aggregate WHERE book_id IS NULL;

ALTER TABLE reading_aggregate
    DROP CONSTRAINT IF EXISTS reading_aggregate_book_id_fkey;

ALTER TABLE reading_aggregate
    ALTER COLUMN book_id SET NOT NULL;

ALTER TABLE reading_aggregate
    ADD CONSTRAINT reading_aggregate_book_id_fkey
    FOREIGN KEY (book_id) REFERENCES books(id) ON DELETE CASCADE;

CREATE INDEX IF NOT EXISTS books_organized_updated_at_id_idx
    ON books (updated_at DESC, id DESC)
    WHERE status = 'organized';

CREATE INDEX IF NOT EXISTS books_organized_approved_created_idx
    ON books (approved_at DESC NULLS LAST, created_at DESC)
    WHERE status = 'organized';

CREATE INDEX IF NOT EXISTS books_genres_gin_idx
    ON books USING gin (genres)
    WHERE status = 'organized';

CREATE INDEX IF NOT EXISTS books_organized_language_idx
    ON books (language)
    WHERE status = 'organized';

CREATE INDEX IF NOT EXISTS books_cover_path_idx
    ON books (cover_path)
    WHERE cover_path IS NOT NULL;

CREATE INDEX IF NOT EXISTS book_files_inbox_path_idx
    ON book_files (inbox_path)
    WHERE inbox_path IS NOT NULL;

CREATE INDEX IF NOT EXISTS book_files_storage_path_idx
    ON book_files (storage_path)
    WHERE storage_path IS NOT NULL;

CREATE INDEX IF NOT EXISTS reading_progress_user_book_updated_idx
    ON reading_progress (user_id, book_id, updated_at DESC);

CREATE OR REPLACE FUNCTION books_search_vector_update() RETURNS trigger AS $fn$
BEGIN
  IF TG_OP = 'UPDATE'
     AND NEW.title IS NOT DISTINCT FROM OLD.title
     AND NEW.author IS NOT DISTINCT FROM OLD.author
     AND NEW.series IS NOT DISTINCT FROM OLD.series
     AND NEW.description IS NOT DISTINCT FROM OLD.description
     AND NEW.genres IS NOT DISTINCT FROM OLD.genres THEN
    RETURN NEW;
  END IF;

  NEW.search_vector :=
    setweight(to_tsvector('english', coalesce(NEW.title, '')), 'A') ||
    setweight(to_tsvector('english', coalesce(NEW.author, '')), 'A') ||
    setweight(to_tsvector('english', coalesce(NEW.series, '')), 'B') ||
    setweight(to_tsvector('english', coalesce(NEW.description, '')), 'B') ||
    setweight(to_tsvector('english', coalesce(array_to_string(NEW.genres, ' '), '')), 'C');
  RETURN NEW;
END;
$fn$ LANGUAGE plpgsql;
