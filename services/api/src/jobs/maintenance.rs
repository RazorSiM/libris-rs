use std::path::Path;

use sqlx::Row;
use uuid::Uuid;

use crate::domain::paths::assert_path_within_root;
use crate::error::AppResult;
use crate::queue::JobContext;

pub struct ProgressHistoryCleanupJob;

impl ProgressHistoryCleanupJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        sqlx::query(
            "DELETE FROM reading_progress_history
             WHERE created_at < now() - interval '1 year'",
        )
        .execute(&ctx.pool)
        .await?;
        Ok(())
    }
}

pub struct CleanupStaleInboxJob;

impl CleanupStaleInboxJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        sqlx::query(
            "DELETE FROM upload_registry
             WHERE published_at IS NULL
               AND created_at < now() - interval '1 hour'",
        )
        .execute(&ctx.pool)
        .await?;

        let candidate_ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id
             FROM books
             WHERE status = 'inbox' AND updated_at < now() - interval '30 days'",
        )
        .fetch_all(&ctx.pool)
        .await?;

        if candidate_ids.is_empty() {
            return Ok(());
        }

        let mut paths_to_delete: Vec<String> = Vec::new();
        for book_id in candidate_ids {
            let mut tx = ctx.pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                .bind(book_id.to_string())
                .execute(&mut *tx)
                .await?;

            let book_row = sqlx::query(
                "SELECT cover_path
                 FROM books
                 WHERE id = $1 AND status = 'inbox' AND updated_at < now() - interval '30 days'
                 LIMIT 1
                 FOR UPDATE",
            )
            .bind(book_id)
            .fetch_optional(&mut *tx)
            .await?;

            let Some(book_row) = book_row else {
                tx.rollback().await?;
                continue;
            };

            let file_rows = sqlx::query("SELECT inbox_path FROM book_files WHERE book_id = $1 FOR UPDATE")
                .bind(book_id)
                .fetch_all(&mut *tx)
                .await?;

            let del = sqlx::query(
                "DELETE FROM books
                 WHERE id = $1 AND status = 'inbox' AND updated_at < now() - interval '30 days'",
            )
            .bind(book_id)
            .execute(&mut *tx)
            .await?;

            if del.rows_affected() != 1 {
                tx.rollback().await?;
                continue;
            }

            tx.commit().await?;

            if let Ok(Some(cp)) = book_row.try_get::<Option<String>, _>("cover_path") {
                paths_to_delete.push(cp);
            }
            for frow in file_rows {
                if let Ok(Some(ip)) = frow.try_get::<Option<String>, _>("inbox_path") {
                    paths_to_delete.push(ip);
                }
            }
        }

        if !paths_to_delete.is_empty() {
            let inbox_root = Path::new(&ctx.config.inbox_path).to_path_buf();
            let _ = tokio::task::spawn_blocking(move || {
                for p in paths_to_delete {
                    if let Ok(valid) = assert_path_within_root(&inbox_root, Path::new(&p)) {
                        let _ = std::fs::remove_file(valid);
                    }
                }
            })
            .await;
        }

        Ok(())
    }
}

pub struct CleanupOrphanedFilesJob;

impl CleanupOrphanedFilesJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        let lib_root = Path::new(&ctx.config.library_path);
        // Guard against transient volume unmounts wiping the book_files table.
        let Ok(mut dir) = tokio::fs::read_dir(lib_root).await else {
            tracing::warn!("Skipping CleanupOrphanedFilesJob: library_path is not readable");
            return Ok(());
        };
        if dir.next_entry().await.ok().flatten().is_none() {
            tracing::warn!("Skipping CleanupOrphanedFilesJob: library_path is empty");
            return Ok(());
        }

        let rows = sqlx::query("SELECT id, book_id, storage_path FROM book_files WHERE storage_path IS NOT NULL")
            .fetch_all(&ctx.pool)
            .await?;

        for row in rows {
            let id: Uuid = row.try_get("id")?;
            let book_id: Uuid = row.try_get("book_id")?;
            let path: String = row.try_get("storage_path")?;
            if !tokio::fs::try_exists(Path::new(&path)).await.unwrap_or(true) {
                let mut tx = ctx.pool.begin().await?;
                sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                    .bind(book_id.to_string())
                    .execute(&mut *tx)
                    .await?;

                if !tokio::fs::try_exists(Path::new(&path)).await.unwrap_or(true) {
                    sqlx::query("DELETE FROM book_files WHERE id = $1 AND storage_path = $2")
                        .bind(id)
                        .bind(&path)
                        .execute(&mut *tx)
                        .await?;
                }
                tx.commit().await?;
            }
        }
        Ok(())
    }
}
