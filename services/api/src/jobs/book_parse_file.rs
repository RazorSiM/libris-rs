use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::domain::epub::{compute_partial_md5, parse_epub};
use crate::domain::paths::{assert_path_within_root, publish_file_no_overwrite};
use crate::error::{AppError, AppResult};
use crate::queue::{JobContext, QueueClient};
use crate::realtime::{self, RealtimeEvent};

struct TempCleanup(Option<PathBuf>);

impl TempCleanup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Default)]
struct CoverRollbackGuard {
    paths: Vec<PathBuf>,
}

impl CoverRollbackGuard {
    fn push(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    fn take_for_commit(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.paths)
    }
}

impl Drop for CoverRollbackGuard {
    fn drop(&mut self) {
        for path in std::mem::take(&mut self.paths) {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn reconcile_uncertain_commit_cover(pool: &PgPool, book_uuid: Uuid, published_paths: &[PathBuf]) {
    if published_paths.is_empty() {
        return;
    }
    let Ok(mut tx) = pool.begin().await else {
        tracing::warn!(book_id = %book_uuid, "Preserving cover after uncertain commit: failed to start tx");
        return;
    };
    if sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .is_err()
    {
        return;
    }
    if sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(book_uuid.to_string())
        .execute(&mut *tx)
        .await
        .is_err()
    {
        return;
    }
    let Ok(db_cover) = sqlx::query_scalar::<_, Option<String>>("SELECT cover_path FROM books WHERE id = $1 LIMIT 1")
        .bind(book_uuid)
        .fetch_optional(&mut *tx)
        .await
    else {
        return;
    };
    let _ = tx.rollback().await;
    let db_cover = db_cover.flatten();
    let to_remove: Vec<PathBuf> = published_paths
        .iter()
        .filter(|p| db_cover.as_deref() != Some(p.to_string_lossy().as_ref()))
        .cloned()
        .collect();
    if !to_remove.is_empty() {
        let _ = tokio::task::spawn_blocking(move || {
            for p in to_remove {
                let _ = std::fs::remove_file(p);
            }
        })
        .await;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookParseFileJob {
    pub book_id: String,
    pub file_path: String,
    #[serde(default)]
    pub user_id: Option<i64>,
}

impl BookParseFileJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        if ctx.is_lease_lost() || !ctx.is_lease_valid_in_db().await? {
            return Ok(());
        }

        let book_uuid = Uuid::parse_str(&self.book_id).map_err(|e| AppError::msg(format!("Invalid book_id: {e}")))?;

        let Some(_) = sqlx::query_scalar::<_, i64>("SELECT created_by FROM books WHERE id = $1 LIMIT 1")
            .bind(book_uuid)
            .fetch_optional(&ctx.pool)
            .await?
        else {
            return Ok(());
        };

        let inbox_path = ctx.config.inbox_path.clone();
        let library_path = ctx.config.library_path.clone();
        let raw_file_path = self.file_path.clone();

        let (canonical_str, parsed, original_content_hash, staged_cover) =
            tokio::task::spawn_blocking(move || -> AppResult<_> {
                let path = Path::new(&raw_file_path);
                let canonical = assert_path_within_root(Path::new(&inbox_path), path)
                    .or_else(|_| assert_path_within_root(Path::new(&library_path), path))?;

                let parsed = parse_epub(&canonical)?;
                let original_content_hash = compute_partial_md5(&canonical)?;

                let mut staged_cover: Option<(PathBuf, PathBuf, String, TempCleanup)> = None;
                if let Some(cover_bytes) = &parsed.cover_bytes {
                    let covers_dir = Path::new(&inbox_path).join(".covers");
                    std::fs::create_dir_all(&covers_dir)?;
                    let ext = parsed.cover_ext.as_deref().unwrap_or("jpg").to_owned();
                    let tmp_dest = covers_dir.join(format!(".{book_uuid}-{}.tmp", Uuid::new_v4()));
                    let guard = TempCleanup(Some(tmp_dest.clone()));
                    std::fs::write(&tmp_dest, cover_bytes)?;
                    staged_cover = Some((covers_dir, tmp_dest, ext, guard));
                }

                Ok((
                    canonical.to_string_lossy().to_string(),
                    parsed,
                    original_content_hash,
                    staged_cover,
                ))
            })
            .await
            .map_err(|e| AppError::msg(format!("BookParseFile task panicked: {e}")))??;

        let mut tx = ctx.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(book_uuid.to_string())
            .execute(&mut *tx)
            .await?;

        if !ctx.verify_lease_tx(&mut tx).await? {
            tx.rollback().await?;
            tracing::warn!(book_id = %self.book_id, "Skipping book parse finalization: worker lease lost");
            return Ok(());
        }

        let book_row = sqlx::query("SELECT created_by, cover_path FROM books WHERE id = $1 LIMIT 1 FOR UPDATE")
            .bind(book_uuid)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(book_row) = book_row else {
            tx.rollback().await?;
            return Ok(());
        };
        let owner_id: i64 = book_row.try_get("created_by")?;
        let old_cover_path: Option<String> = book_row.try_get("cover_path")?;

        let matched_file_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM book_files
             WHERE book_id = $1 AND (inbox_path = $2 OR storage_path = $2)
             LIMIT 1
             FOR UPDATE",
        )
        .bind(book_uuid)
        .bind(&canonical_str)
        .fetch_optional(&mut *tx)
        .await?;

        let Some(file_id) = matched_file_id else {
            tx.rollback().await?;
            drop(staged_cover);
            tracing::warn!(
                book_id = %self.book_id,
                source = %canonical_str,
                "Skipping book parse finalization: book file moved before finalization"
            );
            return Ok(());
        };

        let mut rollback_guard = CoverRollbackGuard::default();
        let cover_path: Option<String> = if let Some((covers_dir, tmp_dest, ext, tmp_guard)) = staged_cover {
            let book_stem = book_uuid.to_string();
            let dest = tokio::task::spawn_blocking(move || -> AppResult<PathBuf> {
                let mut guard = tmp_guard;
                let published = publish_file_no_overwrite(&tmp_dest, &covers_dir, &book_stem, &ext)?;
                guard.disarm();
                Ok(published)
            })
            .await
            .map_err(|e| AppError::msg(format!("BookParseFile cover publish panicked: {e}")))??;
            rollback_guard.push(dest.clone());
            Some(dest.to_string_lossy().to_string())
        } else {
            None
        };

        let file_res = sqlx::query(
            "UPDATE book_files
             SET original_content_hash = $1, updated_at = now()
             WHERE id = $2 AND (inbox_path = $3 OR storage_path = $3)",
        )
        .bind(original_content_hash)
        .bind(file_id)
        .bind(&canonical_str)
        .execute(&mut *tx)
        .await?;

        if file_res.rows_affected() != 1 {
            tx.rollback().await?;
            drop(rollback_guard);
            return Ok(());
        }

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
        .execute(&mut *tx)
        .await?;

        sqlx::query("SAVEPOINT sp_book_parse_update").execute(&mut *tx).await?;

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
        .execute(&mut *tx)
        .await;

        if let Err(err) = update_res {
            let msg = err.to_string();
            if msg.contains("23505") || msg.contains("books_series_series_index_uniq") {
                sqlx::query("ROLLBACK TO SAVEPOINT sp_book_parse_update")
                    .execute(&mut *tx)
                    .await?;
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
                .execute(&mut *tx)
                .await?;
            } else {
                return Err(err.into());
            }
        }
        sqlx::query("RELEASE SAVEPOINT sp_book_parse_update")
            .execute(&mut *tx)
            .await?;

        if !has_usable_metadata {
            sqlx::query("UPDATE books SET status = 'review', updated_at = now() WHERE id = $1 AND status = 'inbox'")
                .bind(book_uuid)
                .execute(&mut *tx)
                .await?;
        } else {
            let dedup = format!("book_fetch_metadata:{book_uuid}");
            if let Err(err) = QueueClient::enqueue_tx(
                &mut tx,
                "book-fetch-metadata",
                "book_fetch_metadata",
                json!({ "book_id": self.book_id, "user_id": owner_id }),
                Some(&dedup),
                3,
            )
            .await
            {
                tx.rollback().await?;
                drop(rollback_guard);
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
        }

        let published_paths = rollback_guard.take_for_commit();
        if let Err(commit_err) = tx.commit().await {
            reconcile_uncertain_commit_cover(&ctx.pool, book_uuid, &published_paths).await;
            return Err(commit_err.into());
        }

        if let Some(new_cp) = &cover_path
            && let Some(old_cp) = old_cover_path
            && old_cp != *new_cp
        {
            let covers_dir = Path::new(&ctx.config.inbox_path).join(".covers");
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(valid_old) = assert_path_within_root(&covers_dir, Path::new(&old_cp)) {
                    let _ = std::fs::remove_file(valid_old);
                }
            })
            .await;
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
            realtime::publish(
                &ctx.pool,
                &RealtimeEvent::BookMetadataReady {
                    user_id: owner_id,
                    book_id: self.book_id,
                },
            )
            .await;
        }

        Ok(())
    }
}
