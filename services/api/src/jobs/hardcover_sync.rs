use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::crypto::AppKeys;
use crate::db::repos::settings as settings_repo;
use crate::domain::hardcover::{
    find_edition_exact, get_admin_hardcover_token, get_edition_pages, get_user_books, get_user_hardcover_token,
    update_user_book_read, upsert_user_book, upsert_user_book_read, verify_token,
};
use crate::error::AppResult;
use crate::queue::JobContext;
use crate::realtime::{self, RealtimeEvent};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardcoverSyncJob {
    pub user_id: Option<i64>,
}

fn hardcover_status_id(status: &str) -> Option<i32> {
    match status {
        "reading" => Some(2),
        "finished" => Some(3),
        "paused" => Some(4),
        // Never push "unread" so we don't clobber existing Hardcover state.
        _ => None,
    }
}

fn map_hardcover_status(status_id: i32) -> Option<&'static str> {
    match status_id {
        1 => Some("unread"),
        2 => Some("reading"),
        3 => Some("finished"),
        4 | 5 => Some("paused"),
        _ => None,
    }
}

async fn match_books_and_backfill_pages(pool: &PgPool, token: &str) -> AppResult<()> {
    let unmatched = sqlx::query(
        "SELECT id, isbn_13, isbn_10
         FROM books
         WHERE status = 'organized' AND hardcover_book_id IS NULL
           AND (isbn_13 IS NOT NULL OR isbn_10 IS NOT NULL)
         LIMIT 100",
    )
    .fetch_all(pool)
    .await?;

    for row in unmatched {
        let book_id: Uuid = row.try_get("id")?;
        let isbn_13: Option<String> = row.try_get("isbn_13")?;
        let isbn_10: Option<String> = row.try_get("isbn_10")?;
        if let Ok(Some(m)) = find_edition_exact(token, isbn_13.as_deref(), isbn_10.as_deref()).await {
            let _ = sqlx::query(
                "UPDATE books
                 SET hardcover_book_id = $1,
                     hardcover_edition_id = $2,
                     page_count = COALESCE(page_count, $3),
                     series = COALESCE(series, $4),
                     series_index = COALESCE(series_index, $5),
                     updated_at = now()
                 WHERE id = $6",
            )
            .bind(m.book_id)
            .bind(m.edition_id)
            .bind(m.pages)
            .bind(m.series)
            .bind(m.series_index)
            .bind(book_id)
            .execute(pool)
            .await;
        }
    }

    let missing_pages = sqlx::query(
        "SELECT id, hardcover_edition_id
         FROM books
         WHERE status = 'organized' AND hardcover_edition_id IS NOT NULL AND page_count IS NULL
         LIMIT 100",
    )
    .fetch_all(pool)
    .await?;

    for row in missing_pages {
        let book_id: Uuid = row.try_get("id")?;
        let edition_id: i32 = row.try_get("hardcover_edition_id")?;
        if let Ok(Some(pages)) = get_edition_pages(token, edition_id).await {
            let _ = sqlx::query("UPDATE books SET page_count = $1, updated_at = now() WHERE id = $2")
                .bind(pages)
                .bind(book_id)
                .execute(pool)
                .await;
        }
    }

    Ok(())
}

impl HardcoverSyncJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        self.handle_with_pool(&ctx.pool, &ctx.keys).await
    }

    pub async fn handle_with_pool(self, pool: &PgPool, keys: &AppKeys) -> AppResult<()> {
        let is_manual = self.user_id.is_some();
        let metadata_enabled = settings_repo::get_bool(pool, "hardcover.metadataEnabled", true).await?;
        let sync_enabled = settings_repo::get_bool(pool, "hardcover.syncEnabled", false).await?;

        if !is_manual
            && metadata_enabled
            && let Some((_, admin_token)) = get_admin_hardcover_token(pool, keys).await?
            && verify_token(&admin_token).await.is_ok()
        {
            let _ = match_books_and_backfill_pages(pool, &admin_token).await;
        }

        if !is_manual && !sync_enabled {
            return Ok(());
        }

        let user_ids: Vec<i64> = if let Some(uid) = self.user_id {
            vec![uid]
        } else {
            sqlx::query_scalar(
                "SELECT DISTINCT sc.user_id
                 FROM service_credentials sc
                 JOIN users u ON u.id = sc.user_id
                 WHERE sc.service = 'hardcover' AND u.banned = false",
            )
            .fetch_all(pool)
            .await?
        };

        for uid in user_ids {
            let Some(token) = get_user_hardcover_token(pool, keys, uid).await? else {
                continue;
            };
            if let Err(err) = verify_token(&token).await {
                tracing::warn!("Hardcover token verification failed for user {uid}: {err}");
                realtime::publish(
                    pool,
                    &RealtimeEvent::HardcoverSyncComplete {
                        user_id: uid,
                        synced: 0,
                        failed: 0,
                    },
                )
                .await;
                continue;
            }

            if let Ok(remote_books) = get_user_books(&token).await {
                let mut status_by_hc_id: HashMap<i32, &'static str> = HashMap::new();
                for ub in remote_books {
                    if let Some(mapped) = map_hardcover_status(ub.status_id) {
                        status_by_hc_id.insert(ub.book_id, mapped);
                    }
                }
                if !status_by_hc_id.is_empty() {
                    let hc_ids: Vec<i32> = status_by_hc_id.keys().copied().collect();
                    let local_rows = sqlx::query(
                        "SELECT id, hardcover_book_id FROM books
                         WHERE status = 'organized' AND hardcover_book_id = ANY($1)",
                    )
                    .bind(&hc_ids)
                    .fetch_all(pool)
                    .await?;
                    for lr in local_rows {
                        let book_id: Uuid = lr.try_get("id")?;
                        let hc_id: i32 = lr.try_get("hardcover_book_id")?;
                        if let Some(ext_status) = status_by_hc_id.get(&hc_id) {
                            let _ = sqlx::query(
                                "INSERT INTO reading_aggregate (user_id, book_id, external_status, external_status_synced_at)
                                 VALUES ($1, $2, $3::reading_status, now())
                                 ON CONFLICT (user_id, book_id) DO UPDATE
                                 SET external_status = EXCLUDED.external_status,
                                     external_status_synced_at = now(),
                                     updated_at = now()",
                            )
                            .bind(uid)
                            .bind(book_id)
                            .bind(*ext_status)
                            .execute(pool)
                            .await;
                        }
                    }
                }
            }

            let books = sqlx::query(
                "SELECT b.id, b.hardcover_book_id, b.hardcover_edition_id, b.page_count,
                        ra.manual_status::text AS manual_status,
                        COALESCE(rp.max_pct, 0)::float8 AS max_pct,
                        (rp.last_updated_at IS NOT NULL AND rp.last_updated_at < now() - interval '30 days') AS is_stale,
                        to_char(COALESCE(ra.manual_started_at, rp.first_updated_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS started_at,
                        to_char(ra.manual_finished_at AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS finished_at,
                        hsl.hardcover_read_id,
                        hsl.last_status AS synced_status,
                        hsl.last_progress::float8 AS synced_progress
                 FROM books b
                 LEFT JOIN reading_aggregate ra ON ra.book_id = b.id AND ra.user_id = $1
                 LEFT JOIN (
                     SELECT book_id, MAX(percentage) AS max_pct,
                            MIN(updated_at) AS first_updated_at, MAX(updated_at) AS last_updated_at
                     FROM reading_progress
                     WHERE user_id = $1 AND book_id IS NOT NULL
                     GROUP BY book_id
                 ) rp ON rp.book_id = b.id
                 LEFT JOIN hardcover_sync_log hsl ON hsl.book_id = b.id AND hsl.user_id = $1
                 WHERE b.status = 'organized'
                   AND b.hardcover_book_id IS NOT NULL
                   AND (COALESCE(rp.max_pct, 0) > 0 OR ra.manual_status IS NOT NULL)",
            )
            .bind(uid)
            .fetch_all(pool)
            .await?;

            let mut to_sync = Vec::new();
            for row in books {
                let manual_status: Option<String> = row.try_get("manual_status")?;
                let max_pct: f64 = row.try_get("max_pct")?;
                let is_stale: Option<bool> = row.try_get("is_stale").ok();
                let effective = if let Some(m) = manual_status.as_deref() {
                    m.to_owned()
                } else if max_pct >= 0.95 {
                    "finished".to_owned()
                } else if is_stale == Some(true) {
                    "paused".to_owned()
                } else if max_pct > 0.0 {
                    "reading".to_owned()
                } else {
                    "unread".to_owned()
                };

                let Some(status_id) = hardcover_status_id(&effective) else {
                    continue;
                };

                let synced_status: Option<String> = row.try_get("synced_status")?;
                let synced_progress: Option<f64> = row.try_get("synced_progress")?;
                let dirty = synced_status.as_deref() != Some(effective.as_str())
                    || synced_progress.is_none_or(|p| (p - max_pct).abs() > 0.001);
                if dirty {
                    to_sync.push((row, effective, status_id, max_pct));
                }
            }

            let total = to_sync.len();
            let mut synced = 0usize;
            let mut failed = 0usize;

            for (idx, (row, effective, status_id, max_pct)) in to_sync.into_iter().enumerate() {
                let book_id: Uuid = row.try_get("id")?;
                let hc_book_id: i32 = row.try_get("hardcover_book_id")?;
                let hc_edition_id: Option<i32> = row.try_get("hardcover_edition_id")?;
                let page_count: Option<i32> = row.try_get("page_count")?;
                let started_at: Option<String> = row.try_get("started_at")?;
                let finished_at: Option<String> = row.try_get("finished_at")?;
                let mut read_id: Option<i32> = row.try_get("hardcover_read_id")?;

                match upsert_user_book(&token, hc_book_id, status_id).await {
                    Ok(user_book_id) => {
                        let mut progress_synced = true;
                        if max_pct > 0.0
                            && let Some(ed_id) = hc_edition_id
                        {
                            let pages = match page_count {
                                Some(p) => Some(p),
                                None => get_edition_pages(&token, ed_id).await.ok().flatten(),
                            };
                            let progress_pages = pages.map(|p| (max_pct * (p as f64)).round() as i32);
                            let res = if let Some(rid) = read_id {
                                update_user_book_read(
                                    &token,
                                    rid,
                                    Some(ed_id),
                                    progress_pages,
                                    started_at.as_deref(),
                                    finished_at.as_deref(),
                                )
                                .await
                                .map(|()| rid)
                            } else {
                                upsert_user_book_read(
                                    &token,
                                    user_book_id,
                                    Some(ed_id),
                                    progress_pages,
                                    started_at.as_deref(),
                                    finished_at.as_deref(),
                                )
                                .await
                            };
                            match res {
                                Ok(rid) => read_id = Some(rid),
                                Err(err) => {
                                    tracing::warn!("Hardcover read sync failed for {book_id}: {err}");
                                    progress_synced = false;
                                }
                            }
                        }

                        let logged_progress = if progress_synced { Some(max_pct) } else { None };
                        let _ = sqlx::query(
                            "INSERT INTO hardcover_sync_log (
                                book_id, user_id, hardcover_user_book_id, hardcover_read_id,
                                last_status, last_progress, last_synced_at
                             )
                             VALUES ($1, $2, $3, $4, $5, $6, now())
                             ON CONFLICT (user_id, book_id) DO UPDATE
                             SET hardcover_user_book_id = EXCLUDED.hardcover_user_book_id,
                                 hardcover_read_id = COALESCE(EXCLUDED.hardcover_read_id, hardcover_sync_log.hardcover_read_id),
                                 last_status = EXCLUDED.last_status,
                                 last_progress = COALESCE(EXCLUDED.last_progress, hardcover_sync_log.last_progress),
                                 last_synced_at = now(),
                                 updated_at = now()",
                        )
                        .bind(book_id)
                        .bind(uid)
                        .bind(user_book_id)
                        .bind(read_id)
                        .bind(&effective)
                        .bind(logged_progress)
                        .execute(pool)
                        .await;
                        synced += 1;
                    }
                    Err(err) => {
                        tracing::warn!("Hardcover sync failed for book {book_id}: {err}");
                        failed += 1;
                    }
                }

                realtime::publish(
                    pool,
                    &RealtimeEvent::HardcoverSyncProgress {
                        user_id: uid,
                        phase: "syncing".to_owned(),
                        current: idx + 1,
                        total,
                    },
                )
                .await;
            }

            realtime::publish(
                pool,
                &RealtimeEvent::HardcoverSyncComplete {
                    user_id: uid,
                    synced,
                    failed,
                },
            )
            .await;
        }

        Ok(())
    }
}
