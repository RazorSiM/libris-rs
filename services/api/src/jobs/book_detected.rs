use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::db::repos::books::{self as books_repo, InboxFileFingerprint};
use crate::domain::epub::{compute_sha256, is_valid_epub};
use crate::domain::paths::assert_path_within_root;
use crate::error::{AppError, AppResult};
use crate::queue::{JobContext, QueueClient};
use crate::realtime::{self, RealtimeEvent};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookDetectedJob {
    pub file_path: String,
    #[serde(default)]
    pub fingerprint: Option<InboxFileFingerprint>,
    #[serde(default)]
    pub owner_user_id: Option<i64>,
    #[serde(default)]
    pub upload_reg_id: Option<Uuid>,
}

impl BookDetectedJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        if ctx.is_lease_lost() {
            return Ok(());
        }

        let expected_fp = self.fingerprint;
        let payload_owner_id = self.owner_user_id;
        let inbox_path = ctx.config.inbox_path.clone();
        let raw_file_path = self.file_path.clone();

        enum DetectProbe {
            Ignore,
            SkipInvalid {
                canonical_str: String,
                fp: InboxFileFingerprint,
            },
            Valid {
                canonical_str: String,
                checksum: String,
                file_size: i64,
                original_name: String,
                fp: InboxFileFingerprint,
            },
        }

        let probe = tokio::task::spawn_blocking(move || -> AppResult<DetectProbe> {
            let inbox_root = Path::new(&inbox_path);
            let file_path = Path::new(&raw_file_path);
            match std::fs::symlink_metadata(file_path) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(DetectProbe::Ignore),
                Err(e) => return Err(e.into()),
            }
            let canonical = assert_path_within_root(inbox_root, file_path)?;
            if !canonical.is_file() {
                return Ok(DetectProbe::Ignore);
            }
            let fname = canonical
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("book.epub")
                .to_owned();
            if fname.starts_with('.') {
                return Ok(DetectProbe::Ignore);
            }
            let meta = std::fs::metadata(&canonical)?;
            let fp = books_repo::fingerprint_from_metadata(&meta);
            let canonical_str = canonical.to_string_lossy().to_string();
            let ext = canonical
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            if ext != "epub" || !is_valid_epub(&canonical) {
                return Ok(DetectProbe::SkipInvalid { canonical_str, fp });
            }
            let checksum = compute_sha256(&canonical)?;
            let file_size = i64::try_from(meta.len())
                .map_err(|_| AppError::msg("Detected EPUB size exceeds i64::MAX"))?;
            Ok(DetectProbe::Valid {
                canonical_str,
                checksum,
                file_size,
                original_name: fname,
                fp,
            })
        })
        .await
        .map_err(|e| AppError::msg(format!("BookDetected task panicked: {e}")))??;

        let (canonical_str, checksum, file_size, original_name, fp) = match probe {
            DetectProbe::Ignore => return Ok(()),
            DetectProbe::SkipInvalid { canonical_str, fp } => {
                let mut tx = ctx.pool.begin().await?;
                if !ctx.verify_lease_tx(&mut tx).await? {
                    let _ = tx.rollback().await;
                    return Ok(());
                }
                books_repo::record_inbox_file_outcome_tx(
                    &mut tx,
                    &canonical_str,
                    expected_fp,
                    fp,
                    "skipped",
                    Some("Invalid EPUB file"),
                    payload_owner_id,
                )
                .await?;
                tx.commit().await?;
                return Ok(());
            }
            DetectProbe::Valid {
                canonical_str,
                checksum,
                file_size,
                original_name,
                fp,
            } => (canonical_str, checksum, file_size, original_name, fp),
        };

        let mut tx = ctx.pool.begin().await?;
        if !ctx.verify_lease_tx(&mut tx).await? {
            let _ = tx.rollback().await;
            return Ok(());
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(&checksum)
            .execute(&mut *tx)
            .await?;

        let existing: Option<Uuid> = sqlx::query_scalar("SELECT book_id FROM book_files WHERE checksum = $1 LIMIT 1")
            .bind(&checksum)
            .fetch_optional(&mut *tx)
            .await?;
        if existing.is_some() {
            books_repo::record_inbox_file_outcome_tx(
                &mut tx,
                &canonical_str,
                expected_fp,
                fp,
                "skipped",
                Some("Duplicate file already in library"),
                payload_owner_id,
            )
            .await?;
            tx.commit().await?;
            return Ok(());
        }

        let reg: Option<(Uuid, i64)> = sqlx::query_as(
            "SELECT id, user_id FROM upload_registry
             WHERE checksum = $1
             ORDER BY (published_at IS NOT NULL) DESC, (filename = $2) DESC, created_at ASC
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
        } else if let Some(uid) = payload_owner_id {
            uid
        } else {
            let admin_id: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM users
                 WHERE banned = false
                   AND EXISTS (
                       SELECT 1 FROM unnest(string_to_array(lower(role), ',')) AS r WHERE btrim(r) = 'admin'
                   )
                 ORDER BY id ASC LIMIT 1",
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

        let dedup = format!("book_parse_file:{book_id}:{checksum}");
        QueueClient::enqueue_tx(
            &mut tx,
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
        .await?;

        books_repo::record_inbox_file_outcome_tx(
            &mut tx,
            &canonical_str,
            expected_fp,
            fp,
            "ingested",
            None,
            Some(owner_id),
        )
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

        Ok(())
    }
}
