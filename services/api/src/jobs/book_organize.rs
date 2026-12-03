use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

use crate::cache::RouteCache;
use crate::domain::epub::{NormalizedMetadata, compute_partial_md5, embed_metadata};
use crate::domain::paths::{assert_path_within_root, next_available_path, organized_book_dir};
use crate::domain::ssrf::fetch_cover_image;
use crate::error::{AppError, AppResult};
use crate::queue::JobContext;
use crate::realtime::{self, RealtimeEvent};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookOrganizeJob {
    pub book_id: String,
    #[serde(default)]
    pub user_id: Option<i64>,
}

impl BookOrganizeJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        let book_uuid = Uuid::parse_str(&self.book_id).map_err(|e| AppError::msg(format!("Invalid book_id: {e}")))?;

        let row = sqlx::query(
            "SELECT id, title, author, isbn_10, isbn_13, publisher, published_year,
                    language, description, cover_url, cover_path, page_count,
                    series, series_index, genres, tags,
                    hardcover_book_id, hardcover_edition_id, created_by
             FROM books WHERE id = $1 LIMIT 1",
        )
        .bind(book_uuid)
        .fetch_optional(&ctx.pool)
        .await?;

        let Some(row) = row else {
            return Ok(());
        };

        let owner_id: i64 = row.try_get("created_by")?;
        let title: Option<String> = row.try_get("title")?;
        let author: Option<String> = row.try_get("author")?;
        let cover_url: Option<String> = row.try_get("cover_url")?;
        let existing_cover_path: Option<String> = row.try_get("cover_path")?;

        let meta = NormalizedMetadata {
            title: title.clone(),
            author: author.clone(),
            isbn_10: row.try_get("isbn_10")?,
            isbn_13: row.try_get("isbn_13")?,
            publisher: row.try_get("publisher")?,
            published_year: row.try_get("published_year")?,
            language: row.try_get("language")?,
            description: row.try_get("description")?,
            cover_url: cover_url.clone(),
            page_count: row.try_get("page_count")?,
            series: row.try_get("series")?,
            series_index: row.try_get("series_index")?,
            genres: row.try_get("genres")?,
            tags: row.try_get("tags")?,
            hardcover_book_id: row.try_get("hardcover_book_id")?,
            hardcover_edition_id: row.try_get("hardcover_edition_id")?,
        };

        let file_row = sqlx::query(
            "SELECT id, storage_path, inbox_path FROM book_files
             WHERE book_id = $1 ORDER BY created_at ASC LIMIT 1",
        )
        .bind(book_uuid)
        .fetch_optional(&ctx.pool)
        .await?;

        let Some(file_row) = file_row else {
            return Err(AppError::msg("Book has no associated file"));
        };
        let file_id: Uuid = file_row.try_get("id")?;
        let storage_path: Option<String> = file_row.try_get("storage_path")?;
        let inbox_path: Option<String> = file_row.try_get("inbox_path")?;

        let source_path = storage_path
            .clone()
            .or_else(|| inbox_path.clone())
            .ok_or_else(|| AppError::msg("Book file has neither storage_path nor inbox_path"))?;

        let downloaded_cover = match cover_url.as_deref() {
            Some(url) => match fetch_cover_image(url, &ctx.config.cover_fetch_allowlist).await {
                Ok(res) => Some(res),
                Err(err) => {
                    tracing::warn!("Failed to fetch remote cover for {}: {err}", self.book_id);
                    None
                }
            },
            None => None,
        };

        let book_id_clone = self.book_id.clone();
        let lib_path = ctx.config.library_path.clone();
        let inb_path = ctx.config.inbox_path.clone();
        let title_clone = title.clone();
        let author_clone = author.clone();
        let existing_storage_clone = storage_path.clone();
        let existing_cover_clone = existing_cover_path.clone();

        let (dest_epub, content_hash, file_size, final_cover_path, old_storage_to_remove) =
            tokio::task::spawn_blocking(move || -> AppResult<_> {
                let library_root = Path::new(&lib_path);
                let inbox_root = Path::new(&inb_path);
                std::fs::create_dir_all(library_root)?;

                let valid_source = assert_path_within_root(library_root, Path::new(&source_path))
                    .or_else(|_| assert_path_within_root(inbox_root, Path::new(&source_path)))?;

                let dest_dir = organized_book_dir(
                    library_root,
                    author_clone.as_deref(),
                    title_clone.as_deref(),
                    &book_id_clone,
                );
                std::fs::create_dir_all(&dest_dir)?;
                let canonical_dest_dir = std::fs::canonicalize(&dest_dir)?;

                let mut old_storage_to_remove: Option<PathBuf> = None;
                let dest_epub = if let Some(existing_storage) = &existing_storage_clone
                    && let Ok(valid_existing) = assert_path_within_root(library_root, Path::new(existing_storage))
                {
                    if valid_existing.parent() == Some(canonical_dest_dir.as_path()) {
                        valid_existing
                    } else {
                        let target =
                            next_available_path(&canonical_dest_dir, title_clone.as_deref().unwrap_or("book"), "epub");
                        std::fs::copy(&valid_existing, &target)?;
                        old_storage_to_remove = Some(valid_existing);
                        target
                    }
                } else {
                    let target =
                        next_available_path(&canonical_dest_dir, title_clone.as_deref().unwrap_or("book"), "epub");
                    std::fs::copy(&valid_source, &target)?;
                    target
                };

                if let Err(err) = embed_metadata(&dest_epub, &meta) {
                    tracing::warn!("Failed to embed EPUB metadata into {}: {err}", dest_epub.display());
                }
                let content_hash = compute_partial_md5(&dest_epub)?;
                let file_size = std::fs::metadata(&dest_epub)?.len() as i64;

                let mut final_cover_path = existing_cover_clone.clone();
                if let Some((bytes, ext)) = downloaded_cover {
                    let dest_cover = canonical_dest_dir.join(format!("cover.{ext}"));
                    std::fs::write(&dest_cover, bytes)?;
                    final_cover_path = Some(dest_cover.to_string_lossy().to_string());
                } else if let Some(old_cover) = &existing_cover_clone
                    && let Ok(valid_old_cover) = assert_path_within_root(library_root, Path::new(old_cover))
                        .or_else(|_| assert_path_within_root(inbox_root, Path::new(old_cover)))
                    && !valid_old_cover.starts_with(&canonical_dest_dir)
                {
                    let ext = valid_old_cover.extension().and_then(|s| s.to_str()).unwrap_or("jpg");
                    let dest_cover = canonical_dest_dir.join(format!("cover.{ext}"));
                    if std::fs::copy(&valid_old_cover, &dest_cover).is_ok() {
                        let _ = std::fs::remove_file(&valid_old_cover);
                        final_cover_path = Some(dest_cover.to_string_lossy().to_string());
                    }
                }

                Ok((
                    dest_epub,
                    content_hash,
                    file_size,
                    final_cover_path,
                    old_storage_to_remove,
                ))
            })
            .await
            .map_err(|e| AppError::msg(format!("Organize task panicked: {e}")))??;

        let dest_epub_str = dest_epub.to_string_lossy().to_string();
        let mut tx = ctx.pool.begin().await?;
        sqlx::query(
            "UPDATE book_files
             SET storage_path = $1, inbox_path = NULL, content_hash = $2, file_size = $3, updated_at = now()
             WHERE id = $4",
        )
        .bind(&dest_epub_str)
        .bind(&content_hash)
        .bind(file_size)
        .bind(file_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE books
             SET status = 'organized', cover_path = COALESCE($1, cover_path),
                 approved_at = COALESCE(approved_at, now()), updated_at = now()
             WHERE id = $2",
        )
        .bind(&final_cover_path)
        .bind(book_uuid)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let _ = tokio::task::spawn_blocking(move || {
            if let Some(inbox) = inbox_path {
                let inbox_p = Path::new(&inbox);
                if inbox_p.exists() && inbox_p != dest_epub {
                    let _ = std::fs::remove_file(inbox_p);
                }
            }
            if let Some(old_p) = old_storage_to_remove {
                let _ = std::fs::remove_file(&old_p);
                if let Some(parent) = old_p.parent() {
                    let _ = std::fs::remove_dir(parent);
                }
            }
        })
        .await;

        RouteCache::invalidate_opds_and_stats_in_db(&ctx.pool).await;

        realtime::publish(
            &ctx.pool,
            &RealtimeEvent::BookOrganized {
                user_id: owner_id,
                book_id: self.book_id,
            },
        )
        .await;

        Ok(())
    }
}
