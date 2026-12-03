use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::domain::epub::{compute_partial_md5, parse_epub};
use crate::domain::paths::assert_path_within_root;
use crate::error::{AppError, AppResult};
use crate::queue::JobContext;
use crate::realtime::{self, RealtimeEvent};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookParseFileJob {
    pub book_id: String,
    pub file_path: String,
    #[serde(default)]
    pub user_id: Option<i64>,
}

impl BookParseFileJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        let book_uuid = Uuid::parse_str(&self.book_id).map_err(|e| AppError::msg(format!("Invalid book_id: {e}")))?;

        let Some(owner_id) = sqlx::query_scalar::<_, i64>("SELECT created_by FROM books WHERE id = $1 LIMIT 1")
            .bind(book_uuid)
            .fetch_optional(&ctx.pool)
            .await?
        else {
            return Ok(());
        };

        let inbox_path = ctx.config.inbox_path.clone();
        let library_path = ctx.config.library_path.clone();
        let raw_file_path = self.file_path.clone();

        let (canonical_str, parsed, original_content_hash, cover_path) =
            tokio::task::spawn_blocking(move || -> AppResult<_> {
                let path = Path::new(&raw_file_path);
                let canonical = assert_path_within_root(Path::new(&inbox_path), path)
                    .or_else(|_| assert_path_within_root(Path::new(&library_path), path))?;

                let parsed = parse_epub(&canonical)?;
                let original_content_hash = compute_partial_md5(&canonical)?;

                let mut cover_path: Option<String> = None;
                if let Some(cover_bytes) = &parsed.cover_bytes {
                    let covers_dir = Path::new(&inbox_path).join(".covers");
                    std::fs::create_dir_all(&covers_dir)?;
                    let ext = parsed.cover_ext.as_deref().unwrap_or("jpg");
                    let dest = covers_dir.join(format!("{book_uuid}.{ext}"));
                    let tmp_dest = covers_dir.join(format!(".{book_uuid}-{}.tmp", Uuid::new_v4()));
                    std::fs::write(&tmp_dest, cover_bytes)?;
                    if let Err(err) = std::fs::rename(&tmp_dest, &dest) {
                        let _ = std::fs::remove_file(&tmp_dest);
                        return Err(err.into());
                    }
                    cover_path = Some(dest.to_string_lossy().to_string());
                }

                Ok((
                    canonical.to_string_lossy().to_string(),
                    parsed,
                    original_content_hash,
                    cover_path,
                ))
            })
            .await
            .map_err(|e| AppError::msg(format!("BookParseFile task panicked: {e}")))??;

        sqlx::query(
            "UPDATE book_files
             SET original_content_hash = $1, updated_at = now()
             WHERE book_id = $2 AND (inbox_path = $3 OR storage_path = $3)",
        )
        .bind(original_content_hash)
        .bind(book_uuid)
        .bind(&canonical_str)
        .execute(&ctx.pool)
        .await?;

        let meta = &parsed.metadata;
        let has_usable_metadata =
            meta.title.is_some() || meta.author.is_some() || meta.isbn_13.is_some() || meta.isbn_10.is_some();

        let normalized_json = serde_json::to_value(meta).map_err(|e| AppError::msg(e.to_string()))?;
        sqlx::query(
            "INSERT INTO book_metadata_candidates (book_id, source, normalized, confidence)
             VALUES ($1, 'file', $2, 0.7000)
             ON CONFLICT (book_id, source) DO UPDATE
             SET normalized = EXCLUDED.normalized",
        )
        .bind(book_uuid)
        .bind(normalized_json)
        .execute(&ctx.pool)
        .await?;

        let update_res = sqlx::query(
            "UPDATE books SET
                title = COALESCE($1, title),
                author = COALESCE($2, author),
                isbn_10 = COALESCE($3, isbn_10),
                isbn_13 = COALESCE($4, isbn_13),
                publisher = COALESCE($5, publisher),
                published_year = COALESCE($6, published_year),
                language = COALESCE($7, language),
                description = COALESCE($8, description),
                series = COALESCE($9, series),
                series_index = COALESCE($10, series_index),
                genres = CASE WHEN cardinality($11::text[]) > 0 THEN $11::text[] ELSE genres END,
                cover_path = COALESCE($12, cover_path),
                updated_at = now()
             WHERE id = $13",
        )
        .bind(&meta.title)
        .bind(&meta.author)
        .bind(&meta.isbn_10)
        .bind(&meta.isbn_13)
        .bind(&meta.publisher)
        .bind(meta.published_year)
        .bind(&meta.language)
        .bind(&meta.description)
        .bind(&meta.series)
        .bind(meta.series_index)
        .bind(&meta.genres)
        .bind(&cover_path)
        .bind(book_uuid)
        .execute(&ctx.pool)
        .await;

        if let Err(err) = update_res {
            let msg = err.to_string();
            if msg.contains("23505") || msg.contains("books_series_series_index_uniq") {
                tracing::warn!("Duplicate series_index for book {book_uuid}; clearing series_index");
                sqlx::query(
                    "UPDATE books SET
                        title = COALESCE($1, title),
                        author = COALESCE($2, author),
                        isbn_10 = COALESCE($3, isbn_10),
                        isbn_13 = COALESCE($4, isbn_13),
                        publisher = COALESCE($5, publisher),
                        published_year = COALESCE($6, published_year),
                        language = COALESCE($7, language),
                        description = COALESCE($8, description),
                        series = COALESCE($9, series),
                        genres = CASE WHEN cardinality($10::text[]) > 0 THEN $10::text[] ELSE genres END,
                        cover_path = COALESCE($11, cover_path),
                        updated_at = now()
                     WHERE id = $12",
                )
                .bind(&meta.title)
                .bind(&meta.author)
                .bind(&meta.isbn_10)
                .bind(&meta.isbn_13)
                .bind(&meta.publisher)
                .bind(meta.published_year)
                .bind(&meta.language)
                .bind(&meta.description)
                .bind(&meta.series)
                .bind(&meta.genres)
                .bind(&cover_path)
                .bind(book_uuid)
                .execute(&ctx.pool)
                .await?;
            } else {
                return Err(err.into());
            }
        }

        realtime::publish(
            &ctx.pool,
            &RealtimeEvent::BookParsed {
                user_id: owner_id,
                book_id: self.book_id.clone(),
            },
        )
        .await;

        if !has_usable_metadata {
            sqlx::query("UPDATE books SET status = 'review', updated_at = now() WHERE id = $1 AND status = 'inbox'")
                .bind(book_uuid)
                .execute(&ctx.pool)
                .await?;
            realtime::publish(
                &ctx.pool,
                &RealtimeEvent::BookMetadataReady {
                    user_id: owner_id,
                    book_id: self.book_id,
                },
            )
            .await;
            return Ok(());
        }

        let dedup = format!("book_fetch_metadata:{book_uuid}");
        if let Err(err) = ctx
            .queue
            .enqueue(
                "book-fetch-metadata",
                "book_fetch_metadata",
                json!({ "book_id": self.book_id, "user_id": owner_id }),
                Some(&dedup),
                3,
            )
            .await
        {
            realtime::publish(
                &ctx.pool,
                &RealtimeEvent::JobFailed {
                    user_id: owner_id,
                    book_id: book_uuid.to_string(),
                    queue: "book-fetch-metadata".to_owned(),
                    error: err.to_string(),
                },
            )
            .await;
            return Err(err);
        }

        Ok(())
    }
}
