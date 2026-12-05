use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::domain::epub::compute_sha256;
use crate::error::{AppError, AppResult};
use crate::http::dto::book_dto::{BookDto, BookFileDto, CandidateDto};
use crate::queue::QueueClient;

pub const BOOK_SELECT_COLS: &str = "
    b.id,
    b.status::text AS status,
    b.title,
    b.author,
    b.isbn_10,
    b.isbn_13,
    b.publisher,
    b.published_year,
    b.language,
    b.description,
    b.cover_url,
    b.cover_path,
    b.page_count,
    b.series,
    b.series_index,
    b.genres,
    b.tags,
    b.hardcover_book_id,
    b.hardcover_edition_id,
    b.created_by,
    u.name AS uploader_name,
    to_char(b.approved_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS approved_at,
    to_char(b.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS created_at,
    to_char(b.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS updated_at
";

pub async fn fetch_book_by_id(pool: &PgPool, book_uuid: Uuid) -> AppResult<Option<(BookDto, i64, Option<Uuid>)>> {
    let sql = format!(
        "SELECT {BOOK_SELECT_COLS}, b.possible_duplicate_of
         FROM books b
         JOIN users u ON u.id = b.created_by
         WHERE b.id = $1
         LIMIT 1"
    );
    let row = sqlx::query(&sql).bind(book_uuid).fetch_optional(pool).await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let created_by: i64 = row.try_get("created_by")?;
    let dup_id: Option<Uuid> = row.try_get("possible_duplicate_of")?;
    Ok(Some((BookDto::from_row(&row)?, created_by, dup_id)))
}

pub async fn fetch_book_cover_path(pool: &PgPool, book_uuid: Uuid) -> AppResult<Option<String>> {
    let cover: Option<Option<String>> = sqlx::query_scalar("SELECT cover_path FROM books WHERE id = $1 LIMIT 1")
        .bind(book_uuid)
        .fetch_optional(pool)
        .await?;
    Ok(cover.flatten())
}

pub async fn replace_cover(pool: &PgPool, book_id: Uuid, path: &str) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(book_id.to_string())
        .execute(&mut *tx)
        .await?;
    let replaced = sqlx::query_scalar(
        "WITH previous AS (
            SELECT cover_path FROM books WHERE id = $1 FOR UPDATE
         ), updated AS (
            UPDATE books SET cover_path = $2, cover_url = NULL, updated_at = clock_timestamp()
            FROM previous WHERE id = $1 RETURNING id, previous.cover_path AS old_cover_path
         ), cleanup AS (
            INSERT INTO pending_file_cleanups (file_path, book_id, remove_empty_parent)
            SELECT old_cover_path, id, false FROM updated WHERE old_cover_path IS NOT NULL
            ON CONFLICT (file_path) DO NOTHING
         )
         SELECT EXISTS (SELECT 1 FROM updated)",
    )
    .bind(book_id)
    .bind(path)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(replaced)
}

pub async fn fetch_book_files(pool: &PgPool, book_uuid: Uuid) -> AppResult<Vec<BookFileDto>> {
    let rows = sqlx::query(
        "SELECT id, book_id, format, original_name, file_size, checksum, content_hash,
                to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS created_at
         FROM book_files WHERE book_id = $1 ORDER BY created_at ASC",
    )
    .bind(book_uuid)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(BookFileDto {
            id: row.try_get::<Uuid, _>("id")?.to_string(),
            book_id: row.try_get::<Uuid, _>("book_id")?.to_string(),
            format: row.try_get("format")?,
            original_name: row.try_get("original_name")?,
            file_size: row.try_get("file_size")?,
            checksum: row.try_get("checksum")?,
            content_hash: row.try_get("content_hash")?,
            created_at: row.try_get("created_at")?,
        });
    }
    Ok(out)
}

pub async fn attach_files_to_books(pool: &PgPool, books: &mut [BookDto]) -> AppResult<()> {
    if books.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = books.iter().filter_map(|b| Uuid::parse_str(&b.id).ok()).collect();
    if ids.is_empty() {
        return Ok(());
    }
    let rows = sqlx::query(
        "SELECT id, book_id, format, original_name, file_size, checksum, content_hash,
                to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS created_at
         FROM book_files
         WHERE book_id = ANY($1)
         ORDER BY created_at ASC",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;

    let mut map: HashMap<String, Vec<BookFileDto>> = HashMap::new();
    for row in rows {
        let book_id = row.try_get::<Uuid, _>("book_id")?.to_string();
        let dto = BookFileDto {
            id: row.try_get::<Uuid, _>("id")?.to_string(),
            book_id: book_id.clone(),
            format: row.try_get("format")?,
            original_name: row.try_get("original_name")?,
            file_size: row.try_get("file_size")?,
            checksum: row.try_get("checksum")?,
            content_hash: row.try_get("content_hash")?,
            created_at: row.try_get("created_at")?,
        };
        map.entry(book_id).or_default().push(dto);
    }
    for book in books.iter_mut() {
        if let Some(files) = map.remove(&book.id) {
            book.files = files;
        }
    }
    Ok(())
}

pub async fn fetch_book_candidates(pool: &PgPool, book_uuid: Uuid) -> AppResult<Vec<CandidateDto>> {
    let rows = sqlx::query(
        "SELECT id, book_id, source, normalized, confidence::text AS confidence, selected_fields
         FROM book_metadata_candidates WHERE book_id = $1 ORDER BY confidence DESC",
    )
    .bind(book_uuid)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(CandidateDto {
            id: row.try_get::<Uuid, _>("id")?.to_string(),
            book_id: row.try_get::<Uuid, _>("book_id")?.to_string(),
            source: row.try_get("source")?,
            normalized: row.try_get("normalized")?,
            confidence: row.try_get("confidence")?,
            selected_fields: row.try_get("selected_fields")?,
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, Default)]
pub enum PatchField<T> {
    #[default]
    Unchanged,
    Clear,
    Set(T),
}

impl<T> From<Option<T>> for PatchField<T> {
    fn from(v: Option<T>) -> Self {
        match v {
            Some(val) => Self::Set(val),
            None => Self::Unchanged,
        }
    }
}

impl<T> From<Option<Option<T>>> for PatchField<T> {
    fn from(v: Option<Option<T>>) -> Self {
        match v {
            Some(Some(val)) => Self::Set(val),
            Some(None) => Self::Clear,
            None => Self::Unchanged,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct BookMetadataPatch {
    pub title: PatchField<String>,
    pub author: PatchField<String>,
    pub isbn_10: PatchField<String>,
    pub isbn_13: PatchField<String>,
    pub publisher: PatchField<String>,
    pub published_year: PatchField<i32>,
    pub language: PatchField<String>,
    pub description: PatchField<String>,
    pub cover_url: PatchField<String>,
    pub page_count: PatchField<i32>,
    pub series: PatchField<String>,
    pub series_index: PatchField<f32>,
    pub genres: PatchField<Vec<String>>,
    pub tags: PatchField<Vec<String>>,
}

fn push_patch_str<'a>(qb: &mut sqlx::QueryBuilder<'a, Postgres>, col: &str, field: PatchField<String>) {
    match field {
        PatchField::Unchanged => {}
        PatchField::Clear => {
            qb.push(", ").push(col).push(" = NULL");
        }
        PatchField::Set(v) => {
            qb.push(", ").push(col).push(" = ").push_bind(v);
        }
    }
}

fn push_patch_opt<'a, T>(qb: &mut sqlx::QueryBuilder<'a, Postgres>, col: &str, field: PatchField<T>)
where
    T: sqlx::Encode<'a, Postgres> + sqlx::Type<Postgres> + Send + 'a,
{
    match field {
        PatchField::Unchanged => {}
        PatchField::Clear => {
            qb.push(", ").push(col).push(" = NULL");
        }
        PatchField::Set(v) => {
            qb.push(", ").push(col).push(" = ").push_bind(v);
        }
    }
}

pub async fn update_book_metadata(
    pool: &PgPool,
    book_uuid: Uuid,
    patch: BookMetadataPatch,
    set_approved_at: bool,
) -> AppResult<bool> {
    let mut conn = pool.acquire().await?;
    update_book_metadata_tx(&mut conn, book_uuid, patch, set_approved_at).await
}

pub async fn update_book_metadata_tx(
    conn: &mut sqlx::PgConnection,
    book_uuid: Uuid,
    patch: BookMetadataPatch,
    set_approved_at: bool,
) -> AppResult<bool> {
    let mut qb: sqlx::QueryBuilder<'_, Postgres> = sqlx::QueryBuilder::new("UPDATE books SET updated_at = now()");
    if set_approved_at {
        qb.push(", approved_at = COALESCE(approved_at, now())");
    }
    push_patch_str(&mut qb, "title", patch.title);
    push_patch_str(&mut qb, "author", patch.author);
    push_patch_str(&mut qb, "isbn_10", patch.isbn_10);
    push_patch_str(&mut qb, "isbn_13", patch.isbn_13);
    push_patch_str(&mut qb, "publisher", patch.publisher);
    push_patch_opt(&mut qb, "published_year", patch.published_year);
    push_patch_str(&mut qb, "language", patch.language);
    push_patch_str(&mut qb, "description", patch.description);
    push_patch_str(&mut qb, "cover_url", patch.cover_url);
    push_patch_opt(&mut qb, "page_count", patch.page_count);
    push_patch_str(&mut qb, "series", patch.series);
    push_patch_opt(&mut qb, "series_index", patch.series_index);
    push_patch_opt(&mut qb, "genres", patch.genres);
    push_patch_opt(&mut qb, "tags", patch.tags);
    qb.push(" WHERE id = ").push_bind(book_uuid);

    let res = qb.build().execute(conn).await?;
    Ok(res.rows_affected() > 0)
}

pub async fn delete_book_and_collect_paths(pool: &PgPool, book_uuid: Uuid) -> AppResult<Vec<String>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(book_uuid.to_string())
        .execute(&mut *tx)
        .await?;

    let cover_row = sqlx::query("SELECT cover_path FROM books WHERE id = $1 LIMIT 1 FOR UPDATE")
        .bind(book_uuid)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(cover_row) = cover_row else {
        tx.rollback().await?;
        return Ok(Vec::new());
    };

    let rows = sqlx::query("SELECT inbox_path, storage_path FROM book_files WHERE book_id = $1 FOR UPDATE")
        .bind(book_uuid)
        .fetch_all(&mut *tx)
        .await?;
    let mut paths = Vec::new();
    for row in rows {
        for col in ["inbox_path", "storage_path"] {
            if let Some(p) = row.try_get::<Option<String>, _>(col)? {
                paths.push(p);
            }
        }
    }
    if let Some(cp) = cover_row.try_get::<Option<String>, _>("cover_path")? {
        paths.push(cp);
    }

    sqlx::query("DELETE FROM books WHERE id = $1")
        .bind(book_uuid)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    Ok(paths)
}

pub async fn get_book_file_path(pool: &PgPool, book_uuid: Uuid) -> AppResult<Option<String>> {
    let row = sqlx::query(
        "SELECT inbox_path, storage_path FROM book_files WHERE book_id = $1 ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(book_uuid)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let inbox_path: Option<String> = row.try_get("inbox_path")?;
    let storage_path: Option<String> = row.try_get("storage_path")?;
    Ok(inbox_path.or(storage_path))
}

pub async fn is_checksum_uploaded(pool: &PgPool, checksum: &str) -> AppResult<bool> {
    let found: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM book_files WHERE checksum = $1
         UNION ALL
         SELECT 1 FROM upload_registry WHERE checksum = $1
         LIMIT 1",
    )
    .bind(checksum)
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

pub async fn register_upload(pool: &PgPool, checksum: &str, user_id: i64, filename: &str) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO upload_registry (checksum, user_id, filename, published_at)
         VALUES ($1, $2, $3, now())
         ON CONFLICT (checksum, user_id) DO UPDATE
         SET published_at = COALESCE(upload_registry.published_at, now())",
    )
    .bind(checksum)
    .bind(user_id)
    .bind(filename)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, Clone)]
struct ScannedInboxEpub {
    path: String,
    filename: String,
    fp: InboxFileFingerprint,
}

async fn scan_inbox_epub_checksums(inbox_dir: &Path) -> Result<HashMap<String, ScannedInboxEpub>, std::io::Error> {
    let dir = inbox_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut map = HashMap::new();
        let canonical_dir = match std::fs::canonicalize(&dir) {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(map),
            Err(e) => return Err(e),
        };
        let entries = match std::fs::read_dir(&canonical_dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(map),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let ext_ok = path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("epub"));
            if !ext_ok {
                continue;
            }
            let meta = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if !meta.is_file() {
                continue;
            }
            let checksum = match compute_sha256(&path) {
                Ok(c) => c,
                Err(AppError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(AppError::Io(e)) => return Err(e),
                Err(e) => return Err(std::io::Error::other(e.to_string())),
            };
            let path_str = path.to_string_lossy().to_string();
            let fp = fingerprint_from_metadata(&meta);
            map.entry(checksum).or_insert(ScannedInboxEpub {
                path: path_str,
                filename: name.to_owned(),
                fp,
            });
        }
        Ok(map)
    })
    .await
    .map_err(|e| std::io::Error::other(format!("Inbox scan panicked: {e}")))?
}

/// Atomically claims upload ownership for `checksum` before the EPUB becomes
/// visible in the inbox directory, returning `None` if already present in
/// `book_files` or `upload_registry`.
pub async fn claim_upload_registration(
    pool: &PgPool,
    inbox_dir: &Path,
    checksum: &str,
    user_id: i64,
    filename: &str,
) -> AppResult<Option<Uuid>> {
    let has_stale: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM upload_registry
            WHERE checksum = $1
              AND published_at IS NULL
              AND created_at < now() - interval '1 hour'
        )",
    )
    .bind(checksum)
    .fetch_one(pool)
    .await?;

    let disk_scan = if has_stale {
        Some(scan_inbox_epub_checksums(inbox_dir).await)
    } else {
        None
    };

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(checksum)
        .execute(&mut *tx)
        .await?;

    if let Some(scan_res) = disk_scan {
        match scan_res {
            Ok(disk_files) => {
                if let Some(scanned) = disk_files.get(checksum) {
                    let already_in_books: bool =
                        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM book_files WHERE checksum = $1)")
                            .bind(checksum)
                            .fetch_one(&mut *tx)
                            .await?;
                    if !already_in_books {
                        let healed: Option<(Uuid, i64)> = sqlx::query_as(
                            "UPDATE upload_registry
                             SET filename = $1, published_at = COALESCE(published_at, now())
                             WHERE id = (
                                 SELECT id FROM upload_registry
                                 WHERE checksum = $2
                                   AND published_at IS NULL
                                   AND created_at < now() - interval '1 hour'
                                 ORDER BY created_at ASC
                                 LIMIT 1
                             )
                             RETURNING id, user_id",
                        )
                        .bind(&scanned.filename)
                        .bind(checksum)
                        .fetch_optional(&mut *tx)
                        .await?;
                        if let Some((reg_id, owner_uid)) = healed {
                            let dedup = format!("book_detected:{}", scanned.path);
                            let enq = QueueClient::enqueue_tx(
                                &mut tx,
                                "book-detected",
                                "book_detected",
                                json!({
                                    "file_path": scanned.path,
                                    "fingerprint": scanned.fp,
                                    "owner_user_id": owner_uid,
                                    "upload_reg_id": reg_id,
                                }),
                                Some(&dedup),
                                3,
                            )
                            .await?;
                            if enq.is_none() {
                                attach_upload_metadata_to_pending_job_tx(
                                    &mut tx, &dedup, scanned.fp, owner_uid, reg_id,
                                )
                                .await?;
                            }
                            record_inbox_file_pending_tx(
                                &mut tx,
                                &scanned.path,
                                scanned.fp,
                                Some(owner_uid),
                                enq.is_some(),
                            )
                            .await?;
                            tx.commit().await?;
                            return Ok(None);
                        }
                    }
                } else {
                    // Safe to prune stale unpublished reservation: no matching file on disk.
                    sqlx::query(
                        "DELETE FROM upload_registry
                         WHERE checksum = $1
                           AND published_at IS NULL
                           AND created_at < now() - interval '1 hour'",
                    )
                    .bind(checksum)
                    .execute(&mut *tx)
                    .await?;
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "Failed to scan inbox before pruning stale upload reservation; keeping reservation");
            }
        }
    }

    let existing: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM book_files WHERE checksum = $1
         UNION ALL
         SELECT 1 FROM upload_registry WHERE checksum = $1
         LIMIT 1",
    )
    .bind(checksum)
    .fetch_optional(&mut *tx)
    .await?;
    if existing.is_some() {
        tx.rollback().await?;
        return Ok(None);
    }

    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO upload_registry (checksum, user_id, filename, published_at)
         VALUES ($1, $2, $3, NULL)
         RETURNING id",
    )
    .bind(checksum)
    .bind(user_id)
    .bind(filename)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(id))
}

pub async fn mark_upload_published(pool: &PgPool, reg_id: Uuid, filename: &str) -> AppResult<()> {
    sqlx::query("UPDATE upload_registry SET filename = $1, published_at = COALESCE(published_at, now()) WHERE id = $2")
        .bind(filename)
        .bind(reg_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn mark_upload_published_tx(
    tx: &mut Transaction<'_, Postgres>,
    reg_id: Uuid,
    filename: &str,
) -> AppResult<u64> {
    let res = sqlx::query(
        "UPDATE upload_registry
         SET filename = $1, published_at = COALESCE(published_at, now())
         WHERE id = $2",
    )
    .bind(filename)
    .bind(reg_id)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxFileFingerprint {
    pub file_size: i64,
    pub mtime_secs: Option<i64>,
    pub mtime_nanos: Option<i32>,
    pub dev: Option<i64>,
    pub ino: Option<i64>,
}

pub fn fingerprint_from_metadata(meta: &std::fs::Metadata) -> InboxFileFingerprint {
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| {
            let secs = i64::try_from(d.as_secs()).ok()?;
            let nanos = i32::try_from(d.subsec_nanos()).ok()?;
            Some((secs, nanos))
        })
        .map_or((None, None), |(s, n)| (Some(s), Some(n)));

    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (
            Some(i64::from_ne_bytes(meta.dev().to_ne_bytes())),
            Some(i64::from_ne_bytes(meta.ino().to_ne_bytes())),
        )
    };
    #[cfg(not(unix))]
    let (dev, ino) = (None, None);

    InboxFileFingerprint {
        file_size: i64::try_from(meta.len()).unwrap_or(i64::MAX),
        mtime_secs,
        mtime_nanos,
        dev,
        ino,
    }
}

#[derive(Debug, Clone)]
pub struct InboxFailedFileRow {
    pub filename: String,
    pub error: String,
    pub failed_job_id: i64,
    pub updated_at: String,
}

async fn attach_upload_metadata_to_pending_job_tx(
    tx: &mut Transaction<'_, Postgres>,
    dedup_key: &str,
    fp: InboxFileFingerprint,
    owner_user_id: i64,
    upload_reg_id: Uuid,
) -> AppResult<()> {
    let fp_json = serde_json::to_value(fp).map_err(|e| AppError::msg(e.to_string()))?;
    sqlx::query(
        "UPDATE jobs
         SET payload = payload || jsonb_build_object(
             'owner_user_id', $2,
             'upload_reg_id', $3::text,
             'fingerprint', CASE
                 WHEN payload->'fingerprint' IS NULL OR payload->'fingerprint' = 'null'::jsonb
                 THEN $4::jsonb
                 ELSE payload->'fingerprint'
             END
         )
         WHERE queue = 'book-detected'
           AND dedup_key = $1
           AND reserved_at IS NULL
           AND (
               NOT (payload ? 'fingerprint')
               OR (payload->'fingerprint') = 'null'::jsonb
               OR (payload->'fingerprint') = $4::jsonb
           )",
    )
    .bind(dedup_key)
    .bind(owner_user_id)
    .bind(upload_reg_id.to_string())
    .bind(fp_json)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn record_inbox_file_pending_tx(
    tx: &mut Transaction<'_, Postgres>,
    file_path: &str,
    fp: InboxFileFingerprint,
    owner_user_id: Option<i64>,
    enqueued_new_job: bool,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO inbox_files (
            file_path, file_size, mtime_secs, mtime_nanos, dev, ino,
            status, last_error, failed_job_id, owner_user_id, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, 'pending', NULL, NULL, $7, now())
         ON CONFLICT (file_path) DO UPDATE
         SET file_size = CASE
                 WHEN $8 OR (
                     inbox_files.file_size = EXCLUDED.file_size
                     AND inbox_files.mtime_secs IS NOT DISTINCT FROM EXCLUDED.mtime_secs
                     AND inbox_files.mtime_nanos IS NOT DISTINCT FROM EXCLUDED.mtime_nanos
                     AND inbox_files.dev IS NOT DISTINCT FROM EXCLUDED.dev
                     AND inbox_files.ino IS NOT DISTINCT FROM EXCLUDED.ino
                 )
                 THEN EXCLUDED.file_size
                 ELSE inbox_files.file_size
             END,
             mtime_secs = CASE
                 WHEN $8 OR (
                     inbox_files.file_size = EXCLUDED.file_size
                     AND inbox_files.mtime_secs IS NOT DISTINCT FROM EXCLUDED.mtime_secs
                     AND inbox_files.mtime_nanos IS NOT DISTINCT FROM EXCLUDED.mtime_nanos
                     AND inbox_files.dev IS NOT DISTINCT FROM EXCLUDED.dev
                     AND inbox_files.ino IS NOT DISTINCT FROM EXCLUDED.ino
                 )
                 THEN EXCLUDED.mtime_secs
                 ELSE inbox_files.mtime_secs
             END,
             mtime_nanos = CASE
                 WHEN $8 OR (
                     inbox_files.file_size = EXCLUDED.file_size
                     AND inbox_files.mtime_secs IS NOT DISTINCT FROM EXCLUDED.mtime_secs
                     AND inbox_files.mtime_nanos IS NOT DISTINCT FROM EXCLUDED.mtime_nanos
                     AND inbox_files.dev IS NOT DISTINCT FROM EXCLUDED.dev
                     AND inbox_files.ino IS NOT DISTINCT FROM EXCLUDED.ino
                 )
                 THEN EXCLUDED.mtime_nanos
                 ELSE inbox_files.mtime_nanos
             END,
             dev = CASE
                 WHEN $8 OR (
                     inbox_files.file_size = EXCLUDED.file_size
                     AND inbox_files.mtime_secs IS NOT DISTINCT FROM EXCLUDED.mtime_secs
                     AND inbox_files.mtime_nanos IS NOT DISTINCT FROM EXCLUDED.mtime_nanos
                     AND inbox_files.dev IS NOT DISTINCT FROM EXCLUDED.dev
                     AND inbox_files.ino IS NOT DISTINCT FROM EXCLUDED.ino
                 )
                 THEN EXCLUDED.dev
                 ELSE inbox_files.dev
             END,
             ino = CASE
                 WHEN $8 OR (
                     inbox_files.file_size = EXCLUDED.file_size
                     AND inbox_files.mtime_secs IS NOT DISTINCT FROM EXCLUDED.mtime_secs
                     AND inbox_files.mtime_nanos IS NOT DISTINCT FROM EXCLUDED.mtime_nanos
                     AND inbox_files.dev IS NOT DISTINCT FROM EXCLUDED.dev
                     AND inbox_files.ino IS NOT DISTINCT FROM EXCLUDED.ino
                 )
                 THEN EXCLUDED.ino
                 ELSE inbox_files.ino
             END,
             status = CASE
                 WHEN $8 THEN 'pending'
                 ELSE inbox_files.status
             END,
             last_error = CASE
                 WHEN $8 THEN NULL
                 ELSE inbox_files.last_error
             END,
             failed_job_id = CASE
                 WHEN $8 THEN NULL
                 ELSE inbox_files.failed_job_id
             END,
             owner_user_id = CASE
                 WHEN inbox_files.file_size = EXCLUDED.file_size
                      AND inbox_files.mtime_secs IS NOT DISTINCT FROM EXCLUDED.mtime_secs
                      AND inbox_files.mtime_nanos IS NOT DISTINCT FROM EXCLUDED.mtime_nanos
                      AND inbox_files.dev IS NOT DISTINCT FROM EXCLUDED.dev
                      AND inbox_files.ino IS NOT DISTINCT FROM EXCLUDED.ino
                 THEN COALESCE(EXCLUDED.owner_user_id, inbox_files.owner_user_id)
                 WHEN $8 THEN EXCLUDED.owner_user_id
                 ELSE inbox_files.owner_user_id
             END,
             updated_at = now()",
    )
    .bind(file_path)
    .bind(fp.file_size)
    .bind(fp.mtime_secs)
    .bind(fp.mtime_nanos)
    .bind(fp.dev)
    .bind(fp.ino)
    .bind(owner_user_id)
    .bind(enqueued_new_job)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn record_inbox_file_outcome_tx(
    tx: &mut Transaction<'_, Postgres>,
    file_path: &str,
    expected_fp: Option<InboxFileFingerprint>,
    handled_fp: InboxFileFingerprint,
    status: &str,
    last_error: Option<&str>,
    owner_user_id: Option<i64>,
) -> AppResult<()> {
    let expected_present = expected_fp.is_some();
    let exp_size = expected_fp.map(|f| f.file_size).unwrap_or(0);
    let exp_mtime_secs = expected_fp.and_then(|f| f.mtime_secs);
    let exp_mtime_nanos = expected_fp.and_then(|f| f.mtime_nanos);
    let exp_dev = expected_fp.and_then(|f| f.dev);
    let exp_ino = expected_fp.and_then(|f| f.ino);

    sqlx::query(
        "INSERT INTO inbox_files (
            file_path, file_size, mtime_secs, mtime_nanos, dev, ino,
            status, last_error, failed_job_id, owner_user_id, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NULL, $9, now())
         ON CONFLICT (file_path) DO UPDATE
         SET file_size = EXCLUDED.file_size,
             mtime_secs = EXCLUDED.mtime_secs,
             mtime_nanos = EXCLUDED.mtime_nanos,
             dev = EXCLUDED.dev,
             ino = EXCLUDED.ino,
             status = EXCLUDED.status,
             last_error = EXCLUDED.last_error,
             failed_job_id = NULL,
             owner_user_id = CASE
                 WHEN inbox_files.file_size = EXCLUDED.file_size
                      AND inbox_files.mtime_secs IS NOT DISTINCT FROM EXCLUDED.mtime_secs
                      AND inbox_files.mtime_nanos IS NOT DISTINCT FROM EXCLUDED.mtime_nanos
                      AND inbox_files.dev IS NOT DISTINCT FROM EXCLUDED.dev
                      AND inbox_files.ino IS NOT DISTINCT FROM EXCLUDED.ino
                 THEN COALESCE(EXCLUDED.owner_user_id, inbox_files.owner_user_id)
                 ELSE EXCLUDED.owner_user_id
             END,
             updated_at = now()
         WHERE (
             inbox_files.file_size = EXCLUDED.file_size
             AND inbox_files.mtime_secs IS NOT DISTINCT FROM EXCLUDED.mtime_secs
             AND inbox_files.mtime_nanos IS NOT DISTINCT FROM EXCLUDED.mtime_nanos
             AND inbox_files.dev IS NOT DISTINCT FROM EXCLUDED.dev
             AND inbox_files.ino IS NOT DISTINCT FROM EXCLUDED.ino
         ) OR (
             $10
             AND inbox_files.file_size = $11
             AND inbox_files.mtime_secs IS NOT DISTINCT FROM $12
             AND inbox_files.mtime_nanos IS NOT DISTINCT FROM $13
             AND inbox_files.dev IS NOT DISTINCT FROM $14
             AND inbox_files.ino IS NOT DISTINCT FROM $15
         )",
    )
    .bind(file_path)
    .bind(handled_fp.file_size)
    .bind(handled_fp.mtime_secs)
    .bind(handled_fp.mtime_nanos)
    .bind(handled_fp.dev)
    .bind(handled_fp.ino)
    .bind(status)
    .bind(last_error)
    .bind(owner_user_id)
    .bind(expected_present)
    .bind(exp_size)
    .bind(exp_mtime_secs)
    .bind(exp_mtime_nanos)
    .bind(exp_dev)
    .bind(exp_ino)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn mark_inbox_file_failed_tx(
    tx: &mut Transaction<'_, Postgres>,
    file_path: &str,
    job_payload: &serde_json::Value,
    err_msg: &str,
    failed_job_id: i64,
) -> AppResult<Option<i64>> {
    let job_fp: Option<InboxFileFingerprint> = job_payload
        .get("fingerprint")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let job_owner_id: Option<i64> = job_payload.get("owner_user_id").and_then(|v| v.as_i64());
    let job_upload_reg_id: Option<Uuid> = job_payload
        .get("upload_reg_id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok());

    let owner_user_id = if let Some(reg_id) = job_upload_reg_id {
        let reg_owner: Option<i64> = sqlx::query_scalar("SELECT user_id FROM upload_registry WHERE id = $1 LIMIT 1")
            .bind(reg_id)
            .fetch_optional(&mut **tx)
            .await?;
        reg_owner.or(job_owner_id)
    } else if job_owner_id.is_some() {
        job_owner_id
    } else if let Some(fp) = job_fp {
        sqlx::query_scalar(
            "SELECT owner_user_id
             FROM inbox_files
             WHERE file_path = $1
               AND file_size = $2
               AND mtime_secs IS NOT DISTINCT FROM $3
               AND mtime_nanos IS NOT DISTINCT FROM $4
               AND dev IS NOT DISTINCT FROM $5
               AND ino IS NOT DISTINCT FROM $6
             LIMIT 1",
        )
        .bind(file_path)
        .bind(fp.file_size)
        .bind(fp.mtime_secs)
        .bind(fp.mtime_nanos)
        .bind(fp.dev)
        .bind(fp.ino)
        .fetch_optional(&mut **tx)
        .await?
        .flatten()
    } else {
        None
    };

    if let Some(fp) = job_fp {
        sqlx::query(
            "INSERT INTO inbox_files (
                file_path, file_size, mtime_secs, mtime_nanos, dev, ino,
                status, last_error, failed_job_id, owner_user_id, updated_at
             )
             VALUES ($1, $2, $3, $4, $5, $6, 'failed', $7, $8, $9, now())
             ON CONFLICT (file_path) DO UPDATE
             SET status = 'failed',
                 last_error = EXCLUDED.last_error,
                 failed_job_id = EXCLUDED.failed_job_id,
                 owner_user_id = EXCLUDED.owner_user_id,
                 updated_at = now()
             WHERE inbox_files.file_size = EXCLUDED.file_size
               AND inbox_files.mtime_secs IS NOT DISTINCT FROM EXCLUDED.mtime_secs
               AND inbox_files.mtime_nanos IS NOT DISTINCT FROM EXCLUDED.mtime_nanos
               AND inbox_files.dev IS NOT DISTINCT FROM EXCLUDED.dev
               AND inbox_files.ino IS NOT DISTINCT FROM EXCLUDED.ino",
        )
        .bind(file_path)
        .bind(fp.file_size)
        .bind(fp.mtime_secs)
        .bind(fp.mtime_nanos)
        .bind(fp.dev)
        .bind(fp.ino)
        .bind(err_msg)
        .bind(failed_job_id)
        .bind(owner_user_id)
        .execute(&mut **tx)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO inbox_files (
                file_path, file_size, mtime_secs, mtime_nanos, dev, ino,
                status, last_error, failed_job_id, owner_user_id, updated_at
             )
             VALUES ($1, 0, NULL, NULL, NULL, NULL, 'failed', $2, $3, $4, now())
             ON CONFLICT (file_path) DO UPDATE
             SET status = 'failed',
                 last_error = EXCLUDED.last_error,
                 failed_job_id = EXCLUDED.failed_job_id,
                 owner_user_id = EXCLUDED.owner_user_id,
                 updated_at = now()
             WHERE inbox_files.status = 'pending'
               AND inbox_files.mtime_secs IS NULL
               AND inbox_files.ino IS NULL",
        )
        .bind(file_path)
        .bind(err_msg)
        .bind(failed_job_id)
        .bind(owner_user_id)
        .execute(&mut **tx)
        .await?;
    }

    Ok(owner_user_id)
}

pub async fn list_failed_inbox_files(
    pool: &PgPool,
    is_admin: bool,
    user_id: i64,
) -> AppResult<Vec<InboxFailedFileRow>> {
    let rows = sqlx::query(
        "SELECT file_path,
                COALESCE(last_error, 'Book detection failed') AS last_error,
                failed_job_id,
                to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS updated_at
         FROM inbox_files
         WHERE status = 'failed'
           AND failed_job_id IS NOT NULL
           AND ($1 OR owner_user_id = $2)
         ORDER BY updated_at DESC
         LIMIT 50",
    )
    .bind(is_admin)
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let file_path: String = row.try_get("file_path")?;
        let filename = Path::new(&file_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("book.epub")
            .to_owned();
        out.push(InboxFailedFileRow {
            filename,
            error: row.try_get("last_error")?,
            failed_job_id: row.try_get("failed_job_id")?,
            updated_at: row.try_get("updated_at")?,
        });
    }
    Ok(out)
}

/// Atomically marks an upload reservation as published and enqueues the
/// `book_detected` job in a single database transaction. Idempotent if
/// `BookDetectedJob` already consumed the reservation and ingested the
/// matching file for `user_id`.
pub async fn finalize_published_upload(
    pool: &PgPool,
    reg_id: Uuid,
    checksum: &str,
    user_id: i64,
    dest_filename: &str,
    dest_path: &str,
    fp: Option<InboxFileFingerprint>,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(checksum)
        .execute(&mut *tx)
        .await?;

    let updated = mark_upload_published_tx(&mut tx, reg_id, dest_filename).await?;
    if updated == 0 {
        let already_ingested: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1
                FROM book_files bf
                JOIN books b ON b.id = bf.book_id
                WHERE bf.checksum = $1 AND b.created_by = $2
            )",
        )
        .bind(checksum)
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
        if already_ingested {
            tx.commit().await?;
            return Ok(());
        }
        tx.rollback().await?;
        return Err(AppError::Internal(format!(
            "Upload registration {reg_id} missing during finalization"
        )));
    }
    let dedup = format!("book_detected:{dest_path}");
    let enq = QueueClient::enqueue_tx(
        &mut tx,
        "book-detected",
        "book_detected",
        json!({
            "file_path": dest_path,
            "fingerprint": fp,
            "owner_user_id": user_id,
            "upload_reg_id": reg_id,
        }),
        Some(&dedup),
        3,
    )
    .await?;
    if let Some(fp) = fp {
        if enq.is_none() {
            attach_upload_metadata_to_pending_job_tx(&mut tx, &dedup, fp, user_id, reg_id).await?;
        }
        record_inbox_file_pending_tx(&mut tx, dest_path, fp, Some(user_id), enq.is_some()).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Reconciles stale unpublished upload reservations against files currently on
/// disk in `inbox_dir`. Reservations whose EPUB is already on disk are healed
/// (`published_at` set and `book_detected` enqueued) instead of expired.
pub async fn reconcile_and_expire_upload_reservations(pool: &PgPool, inbox_dir: &Path) -> AppResult<u64> {
    let stale_rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, checksum
         FROM upload_registry
         WHERE published_at IS NULL
           AND created_at < now() - interval '1 hour'",
    )
    .fetch_all(pool)
    .await?;

    if stale_rows.is_empty() {
        return Ok(0);
    }

    let disk_files = match scan_inbox_epub_checksums(inbox_dir).await {
        Ok(map) => map,
        Err(err) => {
            tracing::warn!(error = %err, "Skipping upload reservation cleanup: inbox_path is not readable");
            return Ok(0);
        }
    };

    let mut expired = 0u64;
    for (reg_id, checksum) in stale_rows {
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(&checksum)
            .execute(&mut *tx)
            .await?;

        let in_books: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM book_files WHERE checksum = $1)")
            .bind(&checksum)
            .fetch_one(&mut *tx)
            .await?;
        if in_books {
            let del = sqlx::query("DELETE FROM upload_registry WHERE id = $1 AND published_at IS NULL")
                .bind(reg_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            expired += del.rows_affected();
            continue;
        }

        if let Some(scanned) = disk_files.get(&checksum) {
            let healed: Option<(Uuid, i64)> = sqlx::query_as(
                "UPDATE upload_registry
                 SET filename = $1, published_at = COALESCE(published_at, now())
                 WHERE id = $2 AND published_at IS NULL
                 RETURNING id, user_id",
            )
            .bind(&scanned.filename)
            .bind(reg_id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((reg_id, owner_uid)) = healed {
                let dedup = format!("book_detected:{}", scanned.path);
                let enq = QueueClient::enqueue_tx(
                    &mut tx,
                    "book-detected",
                    "book_detected",
                    json!({
                        "file_path": scanned.path,
                        "fingerprint": scanned.fp,
                        "owner_user_id": owner_uid,
                        "upload_reg_id": reg_id,
                    }),
                    Some(&dedup),
                    3,
                )
                .await?;
                if enq.is_none() {
                    attach_upload_metadata_to_pending_job_tx(&mut tx, &dedup, scanned.fp, owner_uid, reg_id).await?;
                }
                record_inbox_file_pending_tx(&mut tx, &scanned.path, scanned.fp, Some(owner_uid), enq.is_some())
                    .await?;
            }
            tx.commit().await?;
        } else {
            let del = sqlx::query(
                "DELETE FROM upload_registry
                 WHERE id = $1
                   AND published_at IS NULL
                   AND created_at < now() - interval '1 hour'",
            )
            .bind(reg_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            expired += del.rows_affected();
        }
    }

    Ok(expired)
}

pub async fn unregister_upload(pool: &PgPool, reg_id: Uuid) -> AppResult<()> {
    sqlx::query("DELETE FROM upload_registry WHERE id = $1")
        .bind(reg_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn get_organized_file_for_download(
    pool: &PgPool,
    file_uuid: Uuid,
    book_uuid: Option<Uuid>,
) -> AppResult<Option<(Option<String>, String)>> {
    let row = if let Some(bid) = book_uuid {
        sqlx::query(
            "SELECT bf.storage_path, bf.original_name
             FROM book_files bf
             JOIN books b ON b.id = bf.book_id
             WHERE bf.id = $1 AND bf.book_id = $2 AND b.status = 'organized'
             LIMIT 1",
        )
        .bind(file_uuid)
        .bind(bid)
        .fetch_optional(pool)
        .await?
    } else {
        sqlx::query(
            "SELECT bf.storage_path, bf.original_name
             FROM book_files bf
             JOIN books b ON b.id = bf.book_id
             WHERE bf.id = $1 AND b.status = 'organized'
             LIMIT 1",
        )
        .bind(file_uuid)
        .fetch_optional(pool)
        .await?
    };

    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some((row.try_get("storage_path")?, row.try_get("original_name")?)))
}
