use std::collections::HashMap;

use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::AppResult;
use crate::http::dto::book_dto::{BookDto, BookFileDto, CandidateDto};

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

pub struct BookMetadataPatch {
    pub title: Option<String>,
    pub author: Option<String>,
    pub isbn_10: Option<String>,
    pub isbn_13: Option<String>,
    pub publisher: Option<String>,
    pub published_year: Option<i32>,
    pub language: Option<String>,
    pub description: Option<String>,
    pub cover_url: Option<String>,
    pub page_count: Option<i32>,
    pub series: Option<String>,
    pub series_index: Option<f32>,
    pub genres: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
}

pub async fn update_book_metadata(
    pool: &PgPool,
    book_uuid: Uuid,
    patch: BookMetadataPatch,
    set_approved_at: bool,
) -> AppResult<()> {
    let sql = if set_approved_at {
        "UPDATE books SET
            title = COALESCE($1, title),
            author = COALESCE($2, author),
            isbn_10 = COALESCE($3, isbn_10),
            isbn_13 = COALESCE($4, isbn_13),
            publisher = COALESCE($5, publisher),
            published_year = COALESCE($6, published_year),
            language = COALESCE($7, language),
            description = COALESCE($8, description),
            cover_url = COALESCE($9, cover_url),
            page_count = COALESCE($10, page_count),
            series = COALESCE($11, series),
            series_index = COALESCE($12, series_index),
            genres = COALESCE($13, genres),
            tags = COALESCE($14, tags),
            approved_at = now(),
            updated_at = now()
         WHERE id = $15"
    } else {
        "UPDATE books SET
            title = COALESCE($1, title),
            author = COALESCE($2, author),
            isbn_10 = COALESCE($3, isbn_10),
            isbn_13 = COALESCE($4, isbn_13),
            publisher = COALESCE($5, publisher),
            published_year = COALESCE($6, published_year),
            language = COALESCE($7, language),
            description = COALESCE($8, description),
            cover_url = COALESCE($9, cover_url),
            page_count = COALESCE($10, page_count),
            series = COALESCE($11, series),
            series_index = COALESCE($12, series_index),
            genres = COALESCE($13, genres),
            tags = COALESCE($14, tags),
            updated_at = now()
         WHERE id = $15"
    };

    sqlx::query(sql)
        .bind(patch.title)
        .bind(patch.author)
        .bind(patch.isbn_10)
        .bind(patch.isbn_13)
        .bind(patch.publisher)
        .bind(patch.published_year)
        .bind(patch.language)
        .bind(patch.description)
        .bind(patch.cover_url)
        .bind(patch.page_count)
        .bind(patch.series)
        .bind(patch.series_index)
        .bind(patch.genres)
        .bind(patch.tags)
        .bind(book_uuid)
        .execute(pool)
        .await?;
    Ok(())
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
            if let Ok(Some(p)) = row.try_get::<Option<String>, _>(col) {
                paths.push(p);
            }
        }
    }
    if let Ok(Some(cp)) = cover_row.try_get::<Option<String>, _>("cover_path") {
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
    let row = sqlx::query("SELECT inbox_path, storage_path FROM book_files WHERE book_id = $1 LIMIT 1")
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

/// Atomically claims upload ownership for `checksum` before the EPUB becomes
/// visible in the inbox directory, returning `None` if already present in
/// `book_files` or `upload_registry`.
pub async fn claim_upload_registration(
    pool: &PgPool,
    checksum: &str,
    user_id: i64,
    filename: &str,
) -> AppResult<Option<Uuid>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(checksum)
        .execute(&mut *tx)
        .await?;

    // Prune abandoned unpublished reservations for this checksum before checking duplicates.
    sqlx::query(
        "DELETE FROM upload_registry
         WHERE checksum = $1
           AND published_at IS NULL
           AND created_at < now() - interval '1 hour'",
    )
    .bind(checksum)
    .execute(&mut *tx)
    .await?;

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
