-- Deterministic 100,000-book benchmark seed compatible with both Node (text user_id)
-- and Rust (bigint user_id) schemas. Requires at least 1 row in `users`.

BEGIN;

WITH u AS (
  SELECT id FROM users ORDER BY id ASC LIMIT 1
)
INSERT INTO books (
  status,
  title,
  author,
  isbn_13,
  publisher,
  published_year,
  language,
  description,
  page_count,
  series,
  series_index,
  genres,
  tags,
  created_by,
  approved_at
)
SELECT
  'organized'::book_status,
  (ARRAY[
    'Dune Chronicle',
    'Foundation Archive',
    'Hyperion Cantos',
    'Culture Novel',
    'Expanse Orbit',
    'Mistborn Era',
    'Stormlight Tome',
    'Discworld Tale',
    'Neuromancer Shard',
    'Solaris Field'
  ])[1 + (i % 10)] || ' #' || i,
  'Author ' || (1 + ((i - 1) % 500)),
  '978' || lpad(i::text, 10, '0'),
  'Bench Press ' || (1 + (i % 25)),
  1950 + (i % 75),
  (ARRAY['en', 'it', 'fr', 'de', 'es', 'ja'])[1 + (i % 6)],
  'Benchmark book description for entry #' || i || ' covering science fiction, fantasy, and worldbuilding.',
  180 + (i % 720),
  CASE WHEN i <= 20000 THEN 'Series ' || (1 + ((i - 1) % 200)) ELSE NULL END,
  CASE WHEN i <= 20000 THEN (1 + ((i - 1) / 200))::real ELSE NULL END,
  ARRAY[
    (ARRAY[
      'Science Fiction', 'Fantasy', 'Mystery', 'Thriller', 'History',
      'Biography', 'Philosophy', 'Science', 'Technology', 'Classic',
      'Adventure', 'Horror', 'Drama', 'Poetry', 'Essays',
      'Cyberpunk', 'Space Opera', 'Urban Fantasy', 'Non-Fiction', 'Reference'
    ])[1 + (i % 20)],
    (ARRAY[
      'Science Fiction', 'Fantasy', 'Mystery', 'Thriller', 'History',
      'Biography', 'Philosophy', 'Science', 'Technology', 'Classic',
      'Adventure', 'Horror', 'Drama', 'Poetry', 'Essays',
      'Cyberpunk', 'Space Opera', 'Urban Fantasy', 'Non-Fiction', 'Reference'
    ])[1 + ((i + 7) % 20)]
  ],
  ARRAY['bench', 'seed'],
  u.id,
  now() - ((i % 365) || ' days')::interval
FROM generate_series(1, 100000) AS i
CROSS JOIN u;

INSERT INTO book_files (
  book_id,
  format,
  original_name,
  storage_path,
  file_size,
  checksum,
  content_hash,
  original_content_hash
)
SELECT
  b.id,
  'epub',
  'book-' || substr(b.isbn_13, 4)::bigint || '.epub',
  b.author || '/book-' || substr(b.isbn_13, 4)::bigint || '.epub',
  500000 + (substr(b.isbn_13, 4)::bigint % 2000000),
  md5('chk-' || substr(b.isbn_13, 4)::bigint),
  md5('doc-' || substr(b.isbn_13, 4)::bigint),
  md5('doc-' || substr(b.isbn_13, 4)::bigint)
FROM books b
WHERE b.isbn_13 LIKE '978%';

WITH u AS (
  SELECT id FROM users ORDER BY id ASC LIMIT 1
),
sample_books AS (
  SELECT b.id AS book_id, bf.content_hash AS document, row_number() OVER (ORDER BY b.isbn_13) AS rn
  FROM books b
  JOIN book_files bf ON bf.book_id = b.id
  WHERE b.isbn_13 LIKE '978%'
  ORDER BY b.isbn_13
  LIMIT 2000
)
INSERT INTO reading_progress (
  book_id,
  user_id,
  document,
  device,
  device_id,
  progress,
  percentage,
  timestamp
)
SELECT
  sb.book_id,
  u.id,
  sb.document,
  'KOReader-Bench',
  'bench-dev-1',
  '/body/DocFragment[1]/body/p[' || sb.rn || ']',
  round(((sb.rn % 100)::numeric / 100.0), 4),
  extract(epoch from now())::bigint - (sb.rn * 60)
FROM sample_books sb
CROSS JOIN u;

WITH u AS (
  SELECT id FROM users ORDER BY id ASC LIMIT 1
),
sample_books AS (
  SELECT b.id AS book_id, bf.content_hash AS document, row_number() OVER (ORDER BY b.isbn_13) AS rn
  FROM books b
  JOIN book_files bf ON bf.book_id = b.id
  WHERE b.isbn_13 LIKE '978%'
  ORDER BY b.isbn_13
  LIMIT 1000
)
INSERT INTO reading_progress_history (
  book_id,
  user_id,
  document,
  device,
  progress,
  percentage,
  timestamp,
  created_at
)
SELECT
  sb.book_id,
  u.id,
  sb.document,
  'KOReader-Bench',
  '/body/DocFragment[1]/body/p[' || ((g * 13) % 500 + 1) || ']',
  round((((g * 17) % 100)::numeric / 100.0), 4),
  extract(epoch from (now() - ((g % 180) || ' days')::interval))::bigint,
  now() - ((g % 180) || ' days')::interval
FROM generate_series(1, 5000) AS g
JOIN sample_books sb ON sb.rn = 1 + ((g - 1) % 1000)
CROSS JOIN u;

WITH u AS (
  SELECT id FROM users ORDER BY id ASC LIMIT 1
),
sample_books AS (
  SELECT b.id AS book_id, row_number() OVER (ORDER BY b.isbn_13) AS rn
  FROM books b
  WHERE b.isbn_13 LIKE '978%'
  ORDER BY b.isbn_13
  LIMIT 2000
)
INSERT INTO reading_aggregate (
  user_id,
  book_id,
  started_at,
  finished_at,
  manual_status
)
SELECT
  u.id,
  sb.book_id,
  now() - ((sb.rn % 180 + 5) || ' days')::interval,
  CASE WHEN sb.rn % 3 = 0 THEN now() - ((sb.rn % 180) || ' days')::interval ELSE NULL END,
  (ARRAY['finished', 'reading', 'paused'])[1 + (sb.rn % 3)]::reading_status
FROM sample_books sb
CROSS JOIN u;

COMMIT;

VACUUM ANALYZE;

SELECT
  (SELECT count(*) FROM books) AS books_count,
  (SELECT count(*) FROM books WHERE search_vector IS NOT NULL) AS search_vectors_count,
  (SELECT count(*) FROM book_files) AS book_files_count,
  (SELECT count(*) FROM reading_progress) AS reading_progress_count,
  (SELECT count(*) FROM reading_progress_history) AS history_count,
  (SELECT count(*) FROM reading_aggregate) AS aggregate_count;
