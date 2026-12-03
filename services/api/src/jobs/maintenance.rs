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
        sqlx::query("DELETE FROM upload_registry WHERE created_at < now() - interval '1 hour'")
            .execute(&ctx.pool)
            .await?;

        let rows = sqlx::query(
            "SELECT b.id, b.cover_path, bf.inbox_path
             FROM books b
             LEFT JOIN book_files bf ON bf.book_id = b.id
             WHERE b.status = 'inbox' AND b.updated_at < now() - interval '30 days'",
        )
        .fetch_all(&ctx.pool)
        .await?;

        if rows.is_empty() {
            return Ok(());
        }

        let mut book_ids: Vec<Uuid> = Vec::new();
        let mut paths_to_delete: Vec<String> = Vec::new();
        for row in rows {
            let id: Uuid = row.try_get("id")?;
            if !book_ids.contains(&id) {
                book_ids.push(id);
            }
            if let Ok(Some(cp)) = row.try_get::<Option<String>, _>("cover_path") {
                paths_to_delete.push(cp);
            }
            if let Ok(Some(ip)) = row.try_get::<Option<String>, _>("inbox_path") {
                paths_to_delete.push(ip);
            }
        }

        sqlx::query("DELETE FROM books WHERE id = ANY($1)")
            .bind(&book_ids)
            .execute(&ctx.pool)
            .await?;

        let inbox_root = Path::new(&ctx.config.inbox_path).to_path_buf();
        let _ = tokio::task::spawn_blocking(move || {
            for p in paths_to_delete {
                if let Ok(valid) = assert_path_within_root(&inbox_root, Path::new(&p)) {
                    let _ = std::fs::remove_file(valid);
                }
            }
        })
        .await;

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

        let rows = sqlx::query("SELECT id, storage_path FROM book_files WHERE storage_path IS NOT NULL")
            .fetch_all(&ctx.pool)
            .await?;

        for row in rows {
            let id: Uuid = row.try_get("id")?;
            let path: String = row.try_get("storage_path")?;
            if !tokio::fs::try_exists(Path::new(&path)).await.unwrap_or(true) {
                sqlx::query("DELETE FROM book_files WHERE id = $1")
                    .bind(id)
                    .execute(&ctx.pool)
                    .await?;
            }
        }
        Ok(())
    }
}
