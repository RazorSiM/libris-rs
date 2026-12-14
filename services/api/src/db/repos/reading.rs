use chrono::{DateTime, Duration, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::db::repos::books::BOOK_SELECT_COLS;
use crate::db::repos::escape_like;
use crate::domain::reading::{FINISHED_THRESHOLD, compute_reading_status};
use crate::error::AppResult;
use crate::http::dto::book_dto::BookDto;

pub struct BookProgressSummary {
    pub status: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub paused_at: Option<String>,
    pub manually_set: bool,
    pub externally_set: bool,
    pub percentage: f64,
    pub last_device: Option<String>,
    pub last_timestamp: Option<i64>,
}

pub struct DeviceProgressRow {
    pub id: String,
    pub document: String,
    pub device: String,
    pub progress: String,
    pub percentage: f64,
    pub timestamp: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy)]
pub enum ReadingSortField {
    Recent,
    Title,
    Author,
    Progress,
}

#[derive(Debug, Clone, Copy)]
pub struct ReadingSort {
    pub field: ReadingSortField,
    pub asc: bool,
}

impl ReadingSort {
    fn order_sql(self) -> &'static str {
        match (self.field, self.asc) {
            (ReadingSortField::Recent, false) => "last_activity DESC NULLS LAST",
            (ReadingSortField::Recent, true) => "last_activity ASC NULLS LAST",
            (ReadingSortField::Title, true) => "title ASC NULLS LAST, created_at DESC",
            (ReadingSortField::Title, false) => "title DESC NULLS LAST, created_at DESC",
            (ReadingSortField::Author, true) => "author ASC NULLS LAST, created_at DESC",
            (ReadingSortField::Author, false) => "author DESC NULLS LAST, created_at DESC",
            (ReadingSortField::Progress, false) => "max_pct DESC, created_at DESC",
            (ReadingSortField::Progress, true) => "max_pct ASC, created_at DESC",
        }
    }
}

pub async fn get_book_progress_summary(pool: &PgPool, user_id: i64, book_uuid: Uuid) -> AppResult<BookProgressSummary> {
    let (agg_row, prog_row) = tokio::try_join!(
        sqlx::query(
            "SELECT manual_status::text AS manual_status,
                    external_status::text AS external_status,
                    to_char(COALESCE(manual_started_at, started_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS started_at,
                    to_char(COALESCE(manual_finished_at, finished_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS finished_at,
                    to_char(manual_paused_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS paused_at
             FROM reading_aggregate WHERE user_id = $1 AND book_id = $2 LIMIT 1",
        )
        .bind(user_id)
        .bind(book_uuid)
        .fetch_optional(pool),
        sqlx::query(
            "SELECT COALESCE(MAX(rp.percentage::float8), 0) AS pct,
                    (MAX(rp.updated_at) IS NOT NULL AND MAX(rp.updated_at) < now() - interval '30 days') AS is_stale,
                    MAX(latest.device) AS last_device,
                    MAX(latest.timestamp) AS last_timestamp
             FROM reading_progress rp
             LEFT JOIN LATERAL (
                 SELECT device, timestamp
                 FROM reading_progress
                 WHERE user_id = $1 AND book_id = $2
                 ORDER BY updated_at DESC, id DESC
                 LIMIT 1
             ) latest ON true
             WHERE rp.user_id = $1 AND rp.book_id = $2",
        )
        .bind(user_id)
        .bind(book_uuid)
        .fetch_optional(pool),
    )?;

    let manual_status: Option<String> = match agg_row.as_ref() {
        Some(r) => r.try_get("manual_status")?,
        None => None,
    };
    let external_status: Option<String> = match agg_row.as_ref() {
        Some(r) => r.try_get("external_status")?,
        None => None,
    };
    let started_at: Option<String> = match agg_row.as_ref() {
        Some(r) => r.try_get("started_at")?,
        None => None,
    };
    let finished_at: Option<String> = match agg_row.as_ref() {
        Some(r) => r.try_get("finished_at")?,
        None => None,
    };
    let paused_at: Option<String> = match agg_row.as_ref() {
        Some(r) => r.try_get("paused_at")?,
        None => None,
    };

    let percentage: f64 = match prog_row.as_ref() {
        Some(r) => r.try_get("pct")?,
        None => 0.0,
    };
    let is_stale: Option<bool> = match prog_row.as_ref() {
        Some(r) => r.try_get("is_stale")?,
        None => None,
    };
    let last_device: Option<String> = match prog_row.as_ref() {
        Some(r) => r.try_get("last_device")?,
        None => None,
    };
    let last_timestamp: Option<i64> = match prog_row.as_ref() {
        Some(r) => r.try_get("last_timestamp")?,
        None => None,
    };

    let last_updated = is_stale.map(|stale| {
        if stale {
            Utc::now() - Duration::days(31)
        } else {
            Utc::now()
        }
    });

    let status = compute_reading_status(
        manual_status.as_deref(),
        external_status.as_deref(),
        percentage,
        last_updated,
    );

    Ok(BookProgressSummary {
        status,
        started_at,
        finished_at,
        paused_at,
        manually_set: manual_status.is_some(),
        externally_set: manual_status.is_none() && external_status.is_some(),
        percentage,
        last_device,
        last_timestamp,
    })
}

pub async fn get_book_device_progress(
    pool: &PgPool,
    user_id: i64,
    book_uuid: Uuid,
) -> AppResult<Vec<DeviceProgressRow>> {
    let rows = sqlx::query(
        "SELECT id, document, device, progress, percentage::float8 AS percentage, timestamp,
                to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS updated_at
         FROM reading_progress
         WHERE user_id = $1 AND book_id = $2
         ORDER BY updated_at DESC",
    )
    .bind(user_id)
    .bind(book_uuid)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(DeviceProgressRow {
            id: r.try_get::<Uuid, _>("id")?.to_string(),
            document: r.try_get("document")?,
            device: r.try_get("device")?,
            progress: r.try_get("progress")?,
            percentage: r.try_get("percentage")?,
            timestamp: r.try_get("timestamp")?,
            updated_at: r.try_get("updated_at")?,
        });
    }
    Ok(out)
}

pub async fn set_manual_reading_status(
    pool: &PgPool,
    user_id: i64,
    book_uuid: Uuid,
    status: &str,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    paused_at: Option<DateTime<Utc>>,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO reading_aggregate (
            user_id, book_id, manual_status,
            manual_started_at, manual_finished_at, manual_paused_at, manual_set_at
         )
         VALUES ($1, $2, $3::reading_status, $4, $5, $6, now())
         ON CONFLICT (user_id, book_id) DO UPDATE
         SET manual_status = EXCLUDED.manual_status,
             manual_started_at = EXCLUDED.manual_started_at,
             manual_finished_at = EXCLUDED.manual_finished_at,
             manual_paused_at = EXCLUDED.manual_paused_at,
             manual_set_at = now(),
             updated_at = now()",
    )
    .bind(user_id)
    .bind(book_uuid)
    .bind(status)
    .bind(started_at)
    .bind(finished_at)
    .bind(paused_at)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn clear_manual_reading_status(pool: &PgPool, user_id: i64, book_uuid: Uuid) -> AppResult<()> {
    sqlx::query(
        "UPDATE reading_aggregate
         SET manual_status = NULL, manual_started_at = NULL, manual_finished_at = NULL,
             manual_paused_at = NULL, manual_set_at = NULL, updated_at = now()
         WHERE user_id = $1 AND book_id = $2",
    )
    .bind(user_id)
    .bind(book_uuid)
    .execute(pool)
    .await?;
    Ok(())
}

pub const EFFECTIVE_STATUS_EXPR: &str = "
    COALESCE(
        ra.manual_status::text,
        CASE
            WHEN COALESCE(rp.max_pct, 0) >= 0.95 THEN 'finished'
            WHEN COALESCE(rp.max_pct, 0) > 0
                 AND rp.last_updated_at IS NOT NULL
                 AND rp.last_updated_at < now() - interval '30 days' THEN 'paused'
            WHEN COALESCE(rp.max_pct, 0) > 0 THEN 'reading'
            WHEN ra.external_status IS NOT NULL THEN ra.external_status::text
            ELSE 'unread'
        END
    )
";

pub async fn get_reading_status_counts(pool: &PgPool, user_id: i64) -> AppResult<(i64, i64, i64, i64)> {
    let sql = format!(
        "WITH user_prog AS (
             SELECT book_id, MAX(percentage) AS max_pct, MAX(updated_at) AS last_updated_at
             FROM reading_progress
             WHERE user_id = $1 AND book_id IS NOT NULL
             GROUP BY book_id
         ),
         statuses AS (
             SELECT {EFFECTIVE_STATUS_EXPR} AS effective_status
             FROM books b
             LEFT JOIN reading_aggregate ra ON ra.book_id = b.id AND ra.user_id = $1
             LEFT JOIN user_prog rp ON rp.book_id = b.id
             WHERE b.status = 'organized'
         )
         SELECT
             count(*) FILTER (WHERE effective_status = 'reading') AS reading,
             count(*) FILTER (WHERE effective_status = 'finished') AS finished,
             count(*) FILTER (WHERE effective_status = 'unread') AS unread,
             count(*) FILTER (WHERE effective_status = 'paused') AS paused
         FROM statuses"
    );
    let r = sqlx::query(&sql).bind(user_id).fetch_one(pool).await?;
    Ok((
        r.try_get("reading")?,
        r.try_get("finished")?,
        r.try_get("unread")?,
        r.try_get("paused")?,
    ))
}

pub struct ReadingShelfRow {
    pub book: BookDto,
    pub reading_status: String,
    pub percentage: f64,
    pub device: Option<String>,
    pub last_read_at: Option<String>,
}

pub async fn list_by_reading_status(
    pool: &PgPool,
    user_id: i64,
    status: &str,
    search: Option<&str>,
    sort: ReadingSort,
    limit: i64,
    offset: i64,
) -> AppResult<(Vec<ReadingShelfRow>, i64)> {
    let like_search = search.map(|s| format!("%{}%", escape_like(s)));
    let order_clause = sort.order_sql();
    let count_cte = format!(
        "WITH user_prog AS (
             SELECT book_id, MAX(percentage) AS max_pct, MAX(updated_at) AS last_updated_at
             FROM reading_progress
             WHERE user_id = $1 AND book_id IS NOT NULL
             GROUP BY book_id
         )
         SELECT count(*)
         FROM books b
         LEFT JOIN reading_aggregate ra ON ra.book_id = b.id AND ra.user_id = $1
         LEFT JOIN user_prog rp ON rp.book_id = b.id
         WHERE b.status = 'organized'
           AND ($3::text IS NULL OR b.title ILIKE $3 ESCAPE '\\' OR b.author ILIKE $3 ESCAPE '\\')
           AND ({EFFECTIVE_STATUS_EXPR}) = $2"
    );
    let list_cte = format!(
        "WITH user_prog AS (
             SELECT book_id, MAX(percentage) AS max_pct, MAX(updated_at) AS last_updated_at
             FROM reading_progress
             WHERE user_id = $1 AND book_id IS NOT NULL
             GROUP BY book_id
         ),
         latest_device AS (
             SELECT DISTINCT ON (book_id) book_id, device
             FROM reading_progress
             WHERE user_id = $1 AND book_id IS NOT NULL
             ORDER BY book_id, updated_at DESC, id DESC
         ),
         filtered AS (
             SELECT {BOOK_SELECT_COLS},
                    {EFFECTIVE_STATUS_EXPR} AS effective_status,
                    COALESCE(rp.max_pct, 0)::float8 AS max_pct,
                    ld.device,
                    COALESCE(rp.last_updated_at, b.updated_at) AS last_activity,
                    to_char(rp.last_updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS last_read_at
             FROM books b
             JOIN users u ON u.id = b.created_by
             LEFT JOIN reading_aggregate ra ON ra.book_id = b.id AND ra.user_id = $1
             LEFT JOIN user_prog rp ON rp.book_id = b.id
             LEFT JOIN latest_device ld ON ld.book_id = b.id
             WHERE b.status = 'organized'
               AND ($3::text IS NULL OR b.title ILIKE $3 ESCAPE '\\' OR b.author ILIKE $3 ESCAPE '\\')
         )"
    );

    let list_sql = format!(
        "{list_cte} SELECT * FROM filtered WHERE effective_status = $2 ORDER BY {order_clause} LIMIT $4 OFFSET $5"
    );

    let (total, rows) = tokio::try_join!(
        sqlx::query_scalar::<_, i64>(&count_cte)
            .bind(user_id)
            .bind(status)
            .bind(&like_search)
            .fetch_one(pool),
        sqlx::query(&list_sql)
            .bind(user_id)
            .bind(status)
            .bind(&like_search)
            .bind(limit)
            .bind(offset)
            .fetch_all(pool),
    )?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(ReadingShelfRow {
            book: BookDto::from_row(&row)?,
            reading_status: row.try_get("effective_status")?,
            percentage: row.try_get("max_pct")?,
            device: row.try_get("device")?,
            last_read_at: row.try_get("last_read_at")?,
        });
    }
    Ok((out, total))
}

pub async fn get_kosync_secret_hash(pool: &PgPool, username: &str) -> AppResult<Option<(String, bool)>> {
    let row = sqlx::query(
        "SELECT kc.secret_hash, u.banned
         FROM kosync_credentials kc
         JOIN users u ON u.id = kc.user_id
         WHERE kc.username = $1 LIMIT 1",
    )
    .bind(username)
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some((row.try_get("secret_hash")?, row.try_get("banned")?)))
}

pub struct KosyncProgressRow {
    pub document: String,
    pub progress: String,
    pub percentage: f64,
    pub device: String,
    pub device_id: Option<String>,
    pub timestamp: i64,
}

pub async fn get_kosync_progress(pool: &PgPool, user_id: i64, document: &str) -> AppResult<Option<KosyncProgressRow>> {
    let row = sqlx::query(
        "SELECT document, progress, percentage::float8 AS percentage, device, device_id, timestamp
         FROM reading_progress
         WHERE user_id = $1 AND document = $2
         -- Pagination varies by device, but a much earlier push may be an offline retry.
         ORDER BY (percentage > 0 AND percentage::numeric >= MAX(percentage) OVER ()::numeric - 0.01) DESC,
                  timestamp DESC, updated_at DESC
         LIMIT 1",
    )
    .bind(user_id)
    .bind(document)
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(KosyncProgressRow {
        document: row.try_get("document")?,
        progress: row.try_get("progress")?,
        percentage: row.try_get("percentage")?,
        device: row.try_get("device")?,
        device_id: row.try_get("device_id")?,
        timestamp: row.try_get("timestamp")?,
    }))
}

pub struct KosyncProgressUpdate<'a> {
    pub user_id: i64,
    pub document: &'a str,
    pub device: &'a str,
    pub device_id: Option<&'a str>,
    pub progress: &'a str,
    pub percentage: f64,
    pub ts: i64,
}

pub async fn upsert_kosync_progress(pool: &PgPool, upd: KosyncProgressUpdate<'_>) -> AppResult<()> {
    let mut tx = pool.begin().await?;

    let book_id: Option<Uuid> = sqlx::query_scalar(
        "WITH resolved AS (
            SELECT book_id
            FROM book_files
            WHERE content_hash = $1 OR original_content_hash = $1 OR checksum = $1
            ORDER BY created_at DESC, id DESC
            LIMIT 1
         )
         INSERT INTO reading_progress (book_id, user_id, document, device, device_id, progress, percentage, timestamp)
         VALUES ((SELECT book_id FROM resolved), $2, $1, $3, $4, $5, $6, $7)
         ON CONFLICT (user_id, document, device) DO UPDATE
         SET book_id = COALESCE(EXCLUDED.book_id, reading_progress.book_id),
             device_id = COALESCE(EXCLUDED.device_id, reading_progress.device_id),
             progress = EXCLUDED.progress,
             percentage = EXCLUDED.percentage,
             timestamp = EXCLUDED.timestamp,
             updated_at = now()
         RETURNING book_id",
    )
    .bind(upd.document)
    .bind(upd.user_id)
    .bind(upd.device)
    .bind(upd.device_id)
    .bind(upd.progress)
    .bind(upd.percentage)
    .bind(upd.ts)
    .fetch_one(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO reading_progress_history (book_id, user_id, document, device, progress, percentage, timestamp)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(book_id)
    .bind(upd.user_id)
    .bind(upd.document)
    .bind(upd.device)
    .bind(upd.progress)
    .bind(upd.percentage)
    .bind(upd.ts)
    .execute(&mut *tx)
    .await?;

    if let Some(bid) = book_id {
        let is_started = upd.percentage > 0.0;
        let is_finished = upd.percentage >= FINISHED_THRESHOLD;
        sqlx::query(
            "INSERT INTO reading_aggregate (user_id, book_id, started_at, finished_at)
             VALUES (
                 $1,
                 $2,
                 CASE WHEN $3 THEN now() ELSE NULL END,
                 CASE WHEN $4 THEN now() ELSE NULL END
             )
             ON CONFLICT (user_id, book_id) DO UPDATE
             SET started_at = COALESCE(reading_aggregate.started_at, EXCLUDED.started_at),
                 finished_at = COALESCE(reading_aggregate.finished_at, EXCLUDED.finished_at),
                 updated_at = now()",
        )
        .bind(upd.user_id)
        .bind(bid)
        .bind(is_started)
        .bind(is_finished)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

pub struct HardcoverSyncLogRow {
    pub id: String,
    pub book_id: String,
    pub book_title: String,
    pub status: Option<String>,
    pub progress: Option<f64>,
    pub synced_at: String,
}

pub async fn get_hardcover_last_sync(pool: &PgPool, user_id: i64) -> AppResult<Option<String>> {
    let val: Option<Option<String>> = sqlx::query_scalar(
        "SELECT to_char(MAX(last_synced_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
         FROM hardcover_sync_log WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(val.flatten())
}

pub async fn list_hardcover_sync_log(pool: &PgPool, user_id: i64, limit: i64) -> AppResult<Vec<HardcoverSyncLogRow>> {
    let rows = sqlx::query(
        "SELECT hsl.id, hsl.book_id, COALESCE(b.title, 'Untitled') AS book_title,
                hsl.last_status, hsl.last_progress::float8 AS last_progress,
                to_char(hsl.last_synced_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS synced_at
         FROM hardcover_sync_log hsl
         LEFT JOIN books b ON b.id = hsl.book_id
         WHERE hsl.user_id = $1
         ORDER BY hsl.last_synced_at DESC
         LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(HardcoverSyncLogRow {
            id: r.try_get::<Uuid, _>("id")?.to_string(),
            book_id: r.try_get::<Uuid, _>("book_id")?.to_string(),
            book_title: r.try_get("book_title")?,
            status: r.try_get("last_status")?,
            progress: r.try_get("last_progress")?,
            synced_at: r.try_get("synced_at")?,
        });
    }
    Ok(out)
}
