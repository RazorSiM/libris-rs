use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

use crate::cache::RouteCache;
use crate::db::repos::settings as settings_repo;
use crate::domain::epub::NormalizedMetadata;
use crate::domain::hardcover::{find_edition_by_isbn, get_admin_hardcover_token, search_books};
use crate::error::{AppError, AppResult};
use crate::queue::JobContext;
use crate::realtime::{self, RealtimeEvent};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookFetchMetadataJob {
    pub book_id: String,
    #[serde(default)]
    pub user_id: Option<i64>,
}

impl BookFetchMetadataJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        if ctx.is_lease_lost() {
            return Ok(());
        }
        let book_uuid = Uuid::parse_str(&self.book_id).map_err(|e| AppError::msg(format!("Invalid book_id: {e}")))?;

        let row = sqlx::query(
            "SELECT id, status::text AS status, title, author, isbn_13, isbn_10, created_by
             FROM books WHERE id = $1 LIMIT 1",
        )
        .bind(book_uuid)
        .fetch_optional(&ctx.pool)
        .await?;

        let Some(row) = row else {
            return Ok(());
        };

        let title: Option<String> = row.try_get("title")?;
        let author: Option<String> = row.try_get("author")?;
        let isbn_13: Option<String> = row.try_get("isbn_13")?;
        let isbn_10: Option<String> = row.try_get("isbn_10")?;
        let owner_id: i64 = row.try_get("created_by")?;

        let metadata_enabled = settings_repo::get_bool(&ctx.pool, "hardcover.metadataEnabled", true).await?;
        let mut fetched_candidate: Option<NormalizedMetadata> = None;
        if metadata_enabled && let Some((_, token)) = get_admin_hardcover_token(&ctx.pool, &ctx.keys).await? {
            let mut hit = match find_edition_by_isbn(&token, isbn_13.as_deref(), isbn_10.as_deref()).await {
                Ok(h) => h,
                Err(err) => {
                    tracing::warn!(book_id = %book_uuid, error = %err, "Hardcover ISBN lookup failed");
                    None
                }
            };

            if hit.is_none()
                && let Some(t) = title.as_deref()
            {
                let query = match author.as_deref() {
                    Some(a) => format!("{t} {a}"),
                    None => t.to_owned(),
                };
                hit = match search_books(&token, &query, 1).await {
                    Ok(mut v) => v.drain(..).next(),
                    Err(err) => {
                        tracing::warn!(book_id = %book_uuid, error = %err, "Hardcover title search failed");
                        None
                    }
                };
            }

            if let Some(h) = hit {
                fetched_candidate = Some(NormalizedMetadata::from(h));
            }
        }

        if ctx.is_lease_lost() {
            return Ok(());
        }

        let mut tx = ctx.pool.begin().await?;
        if !ctx.verify_lease_tx(&mut tx).await? {
            let _ = tx.rollback().await;
            return Ok(());
        }

        let Some(current_status) =
            sqlx::query_scalar::<_, String>("SELECT status::text FROM books WHERE id = $1 FOR UPDATE")
                .bind(book_uuid)
                .fetch_optional(&mut *tx)
                .await?
        else {
            let _ = tx.rollback().await;
            return Ok(());
        };

        if let Some(normalized) = fetched_candidate {
            let normalized_json = serde_json::to_value(&normalized).map_err(|e| AppError::msg(e.to_string()))?;
            sqlx::query(
                "INSERT INTO book_metadata_candidates (book_id, source, normalized, confidence)
                 VALUES ($1, 'hardcover', $2, 0.9000)
                 ON CONFLICT (book_id, source) DO UPDATE
                 SET normalized = EXCLUDED.normalized",
            )
            .bind(book_uuid)
            .bind(normalized_json)
            .execute(&mut *tx)
            .await?;
        }

        let dup_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM books
             WHERE id <> $1 AND status = 'organized'
               AND (($2::text IS NOT NULL AND isbn_13 = $2)
                 OR ($3::text IS NOT NULL AND $4::text IS NOT NULL
                     AND lower(title) COLLATE \"C\" = lower($3) COLLATE \"C\"
                     AND lower(author) = lower($4)))
             LIMIT 1",
        )
        .bind(book_uuid)
        .bind(&isbn_13)
        .bind(&title)
        .bind(&author)
        .fetch_optional(&mut *tx)
        .await?;

        if current_status == "inbox" {
            sqlx::query(
                "UPDATE books
                 SET status = 'review', possible_duplicate_of = $1, updated_at = now()
                 WHERE id = $2 AND status = 'inbox'",
            )
            .bind(dup_id)
            .bind(book_uuid)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;

        if current_status == "organized" {
            RouteCache::invalidate_opds_and_stats_in_db(&ctx.pool).await;
        }

        realtime::publish(
            &ctx.pool,
            &RealtimeEvent::BookMetadataReady {
                user_id: owner_id,
                book_id: self.book_id,
            },
        )
        .await;

        Ok(())
    }
}
