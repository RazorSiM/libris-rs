use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};

use crate::db::models::QueueCountsRow;
use crate::error::AppResult;

pub const ALL_QUEUES: &[&str] = &[
    "default",
    "book-detected",
    "book-parse-file",
    "book-fetch-metadata",
    "book-organize",
    "hardcover-sync",
    "db-maintenance",
];

pub fn is_valid_queue(name: &str) -> bool {
    ALL_QUEUES.contains(&name)
}

pub struct QueueStatusSummary {
    pub waiting: u64,
    pub active: u64,
    pub failed: i64,
    pub delayed: u64,
    pub is_paused: bool,
}

pub struct FailedJobSummary {
    pub id: i64,
    pub queue: String,
    pub error: String,
    pub payload: serde_json::Value,
    pub failed_at: DateTime<Utc>,
}

pub struct JobListItem {
    pub id: i64,
    pub queue: String,
    pub status: String,
    pub attempts: i32,
    pub payload: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

pub async fn get_status(pool: &PgPool) -> AppResult<HashMap<String, QueueStatusSummary>> {
    let (job_rows, failed_rows, paused_rows) = tokio::try_join!(
        sqlx::query_as::<_, QueueCountsRow>(
            "SELECT queue,
                    count(*) FILTER (WHERE reserved_at IS NULL AND available_at <= now()) AS waiting,
                    count(*) FILTER (WHERE reserved_at IS NOT NULL) AS active,
                    count(*) FILTER (WHERE reserved_at IS NULL AND available_at > now()) AS delayed
             FROM jobs
             GROUP BY queue",
        )
        .fetch_all(pool),
        sqlx::query_as::<_, (String, i64)>("SELECT queue, count(*) FROM failed_jobs GROUP BY queue").fetch_all(pool),
        sqlx::query_as::<_, (String, bool)>("SELECT queue, paused FROM queue_state").fetch_all(pool),
    )?;

    let mut counts_map: HashMap<String, (u64, u64, u64)> = HashMap::new();
    for r in job_rows {
        counts_map.insert(
            r.queue,
            (r.waiting.max(0) as u64, r.active.max(0) as u64, r.delayed.max(0) as u64),
        );
    }

    let failed_map: HashMap<String, i64> = failed_rows.into_iter().collect();
    let paused_map: HashMap<String, bool> = paused_rows.into_iter().collect();

    let mut out = HashMap::with_capacity(ALL_QUEUES.len());
    for &q in ALL_QUEUES {
        let (waiting, active, delayed) = counts_map.get(q).copied().unwrap_or((0, 0, 0));
        out.insert(
            q.to_owned(),
            QueueStatusSummary {
                waiting,
                active,
                delayed,
                failed: *failed_map.get(q).unwrap_or(&0),
                is_paused: *paused_map.get(q).unwrap_or(&false),
            },
        );
    }
    Ok(out)
}

pub async fn list_failed(pool: &PgPool) -> AppResult<Vec<FailedJobSummary>> {
    let rows = sqlx::query(
        "SELECT id, queue, error, payload, failed_at
         FROM failed_jobs
         ORDER BY failed_at DESC
         LIMIT 200",
    )
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(FailedJobSummary {
            id: row.try_get("id")?,
            queue: row.try_get("queue")?,
            error: row.try_get("error")?,
            payload: row.try_get("payload")?,
            failed_at: row.try_get("failed_at")?,
        });
    }
    Ok(out)
}

pub async fn list_jobs(
    pool: &PgPool,
    queue_filter: Option<&str>,
    status_filter: Option<&str>,
    limit: i64,
    offset: i64,
) -> AppResult<(Vec<JobListItem>, i64)> {
    let status_sql = match status_filter {
        Some("active") => "AND reserved_at IS NOT NULL",
        Some("delayed") => "AND reserved_at IS NULL AND available_at > now()",
        Some("waiting") => "AND reserved_at IS NULL AND available_at <= now()",
        _ => "",
    };

    let count_sql = format!("SELECT count(*) FROM jobs WHERE ($1::text IS NULL OR queue = $1) {status_sql}");
    let total: i64 = sqlx::query_scalar(&count_sql)
        .bind(queue_filter)
        .fetch_one(pool)
        .await?;

    let list_sql = format!(
        "SELECT id, queue,
                CASE WHEN reserved_at IS NOT NULL THEN 'active'
                     WHEN available_at > now() THEN 'delayed'
                     ELSE 'waiting' END AS status,
                attempts, payload, created_at
         FROM jobs
         WHERE ($1::text IS NULL OR queue = $1) {status_sql}
         ORDER BY created_at DESC, id DESC
         LIMIT $2 OFFSET $3"
    );
    let rows = sqlx::query(&list_sql)
        .bind(queue_filter)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;

    let mut jobs = Vec::with_capacity(rows.len());
    for row in rows {
        jobs.push(JobListItem {
            id: row.try_get("id")?,
            queue: row.try_get("queue")?,
            status: row.try_get("status")?,
            attempts: row.try_get("attempts")?,
            payload: row.try_get("payload")?,
            created_at: row.try_get("created_at")?,
        });
    }
    Ok((jobs, total))
}

pub async fn retry_failed(pool: &PgPool, id: i64) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        "SELECT id, queue, job_type, payload
         FROM failed_jobs
         WHERE id = $1
         LIMIT 1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(false);
    };

    let queue: String = row.try_get("queue")?;
    let job_type: String = row.try_get("job_type")?;
    let payload: serde_json::Value = row.try_get("payload")?;

    let dedup_key = match job_type.as_str() {
        "book_detected" => payload
            .get("file_path")
            .and_then(|v| v.as_str())
            .map(|p| format!("book_detected:{p}")),
        "book_parse_file" | "book_fetch_metadata" | "book_organize" => payload
            .get("book_id")
            .and_then(|v| v.as_str())
            .map(|id| format!("{job_type}:{id}")),
        _ => None,
    };

    sqlx::query(
        "INSERT INTO jobs (queue, job_type, payload, dedup_key, attempts, max_attempts, available_at, created_at)
         VALUES ($1, $2, $3, $4, 0, 3, now(), now())
         ON CONFLICT (queue, dedup_key) WHERE dedup_key IS NOT NULL DO NOTHING",
    )
    .bind(&queue)
    .bind(&job_type)
    .bind(&payload)
    .bind(dedup_key.as_deref())
    .execute(&mut *tx)
    .await?;

    if job_type == "book_detected"
        && let Some(file_path) = payload.get("file_path").and_then(|v| v.as_str())
    {
        sqlx::query(
            "UPDATE inbox_files
             SET status = 'pending', last_error = NULL, failed_job_id = NULL, updated_at = now()
             WHERE file_path = $1 AND failed_job_id = $2",
        )
        .bind(file_path)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }

    sqlx::query("DELETE FROM failed_jobs WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;

    let _ = sqlx::query("SELECT pg_notify('libris_jobs', $1)")
        .bind(&queue)
        .execute(pool)
        .await;

    Ok(true)
}

pub async fn forget_failed(pool: &PgPool, id: i64) -> AppResult<bool> {
    let res = sqlx::query("DELETE FROM failed_jobs WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn set_queue_paused(pool: &PgPool, queue: &str, paused: bool) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO queue_state (queue, paused, updated_at)
         VALUES ($1, $2, now())
         ON CONFLICT (queue) DO UPDATE SET paused = EXCLUDED.paused, updated_at = now()",
    )
    .bind(queue)
    .bind(paused)
    .execute(pool)
    .await?;
    if !paused {
        let _ = sqlx::query("SELECT pg_notify('libris_jobs', $1)")
            .bind(queue)
            .execute(pool)
            .await;
    }
    Ok(())
}

pub async fn clear_queue(pool: &PgPool, queue: &str) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM jobs WHERE queue = $1 AND reserved_at IS NULL")
        .bind(queue)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM failed_jobs WHERE queue = $1")
        .bind(queue)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
