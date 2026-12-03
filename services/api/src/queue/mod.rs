pub mod scheduler;
pub mod worker;

use std::time::Duration;

use sqlx::PgPool;

use crate::config::AppConfig;
use crate::crypto::AppKeys;
use crate::error::AppResult;

#[derive(Clone)]
pub struct JobContext {
    pub pool: PgPool,
    pub config: AppConfig,
    pub keys: AppKeys,
    pub queue: QueueClient,
}

#[derive(Clone)]
pub struct QueueClient {
    pool: PgPool,
}

impl QueueClient {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn enqueue(
        &self,
        queue: &str,
        job_type: &str,
        payload: serde_json::Value,
        dedup_key: Option<&str>,
        max_attempts: i32,
    ) -> AppResult<Option<i64>> {
        let id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO jobs (queue, job_type, payload, dedup_key, max_attempts)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (queue, dedup_key) WHERE dedup_key IS NOT NULL DO NOTHING
             RETURNING id",
        )
        .bind(queue)
        .bind(job_type)
        .bind(payload)
        .bind(dedup_key)
        .bind(max_attempts)
        .fetch_optional(&self.pool)
        .await?;

        if id.is_some() {
            let _ = sqlx::query("SELECT pg_notify('libris_jobs', $1)")
                .bind(queue)
                .execute(&self.pool)
                .await;
        }

        Ok(id)
    }

    pub async fn reclaim_stale_reservations(&self, stale_after: Duration) -> AppResult<u64> {
        let secs = stale_after.as_secs_f64();
        let res = sqlx::query(
            "UPDATE jobs
             SET reserved_at = NULL
             WHERE reserved_at IS NOT NULL
               AND reserved_at < now() - ($1 * interval '1 second')",
        )
        .bind(secs)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }
}
