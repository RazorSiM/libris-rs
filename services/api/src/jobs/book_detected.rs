use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::domain::epub::{compute_sha256, is_valid_epub};
use crate::domain::paths::assert_path_within_root;
use crate::error::{AppError, AppResult};
use crate::queue::JobContext;
use crate::realtime::{self, RealtimeEvent};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookDetectedJob {
    pub file_path: String,
}

impl BookDetectedJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        let inbox_path = ctx.config.inbox_path.clone();
        let raw_file_path = self.file_path.clone();

        let Some((canonical_str, checksum, file_size, original_name)) =
            tokio::task::spawn_blocking(move || -> AppResult<Option<_>> {
                let inbox_root = Path::new(&inbox_path);
                let file_path = Path::new(&raw_file_path);
                let canonical = assert_path_within_root(inbox_root, file_path)?;
                if !canonical.is_file() {
                    return Ok(None);
                }
                let fname = canonical
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("book.epub")
                    .to_owned();
                if fname.starts_with('.') {
                    return Ok(None);
                }
                let ext = canonical
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_lowercase())
                    .unwrap_or_default();
                if ext != "epub" || !is_valid_epub(&canonical) {
                    return Ok(None);
                }
                let checksum = compute_sha256(&canonical)?;
                let file_size = std::fs::metadata(&canonical)?.len() as i64;
                let canonical_str = canonical.to_string_lossy().to_string();
                Ok(Some((canonical_str, checksum, file_size, fname)))
            })
            .await
            .map_err(|e| AppError::msg(format!("BookDetected task panicked: {e}")))??
        else {
            return Ok(());
        };

        let mut tx = ctx.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(&checksum)
            .execute(&mut *tx)
            .await?;

        let existing: Option<Uuid> = sqlx::query_scalar("SELECT book_id FROM book_files WHERE checksum = $1 LIMIT 1")
            .bind(&checksum)
            .fetch_optional(&mut *tx)
            .await?;
        if existing.is_some() {
            tx.rollback().await?;
            return Ok(());
        }

        let reg: Option<(Uuid, i64)> = sqlx::query_as(
            "SELECT id, user_id FROM upload_registry
             WHERE checksum = $1
             ORDER BY (filename = $2) DESC, created_at ASC
             LIMIT 1",
        )
        .bind(&checksum)
        .bind(&original_name)
        .fetch_optional(&mut *tx)
        .await?;

        let owner_id: i64 = if let Some((reg_id, uid)) = reg {
            sqlx::query("DELETE FROM upload_registry WHERE id = $1")
                .bind(reg_id)
                .execute(&mut *tx)
                .await?;
            uid
        } else {
            let admin_id: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM users WHERE role = 'admin' AND banned = false ORDER BY id ASC LIMIT 1",
            )
            .fetch_optional(&mut *tx)
            .await?;
            admin_id.ok_or_else(|| AppError::msg("No active admin user exists to own inbox book"))?
        };

        let book_id: Uuid = sqlx::query_scalar(
            "INSERT INTO books (status, created_by)
             VALUES ('inbox', $1)
             RETURNING id",
        )
        .bind(owner_id)
        .fetch_one(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO book_files (book_id, format, original_name, inbox_path, file_size, checksum)
             VALUES ($1, 'epub', $2, $3, $4, $5)",
        )
        .bind(book_id)
        .bind(&original_name)
        .bind(&canonical_str)
        .bind(file_size)
        .bind(&checksum)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        realtime::publish(
            &ctx.pool,
            &RealtimeEvent::BookDetected {
                user_id: owner_id,
                book_id: book_id.to_string(),
            },
        )
        .await;

        let dedup = format!("book_parse_file:{book_id}:{checksum}");
        if let Err(err) = ctx
            .queue
            .enqueue(
                "book-parse-file",
                "book_parse_file",
                json!({
                    "book_id": book_id.to_string(),
                    "file_path": canonical_str,
                    "user_id": owner_id,
                }),
                Some(&dedup),
                3,
            )
            .await
        {
            realtime::publish(
                &ctx.pool,
                &RealtimeEvent::JobFailed {
                    user_id: owner_id,
                    book_id: book_id.to_string(),
                    queue: "book-parse-file".to_owned(),
                    error: err.to_string(),
                },
            )
            .await;
            return Err(err);
        }

        Ok(())
    }
}
