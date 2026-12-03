pub mod scheduler;
pub mod worker;

use std::time::Duration;

use sqlx::{PgPool, Postgres, Transaction};

use crate::config::AppConfig;
use crate::crypto::AppKeys;
use crate::error::AppResult;

pub async fn wait_for_shutdown(rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

#[derive(Clone)]
pub struct JobLease {
    pub job_id: i64,
    pub lease_token: uuid::Uuid,
    pub lost: tokio::sync::watch::Receiver<bool>,
}

#[derive(Clone)]
pub struct JobContext {
    pub pool: PgPool,
    pub config: AppConfig,
    pub keys: AppKeys,
    pub queue: QueueClient,
    pub lease: Option<JobLease>,
}

impl JobContext {
    pub fn with_lease(mut self, lease: JobLease) -> Self {
        self.lease = Some(lease);
        self
    }

    pub fn is_lease_lost(&self) -> bool {
        self.lease.as_ref().is_some_and(|l| *l.lost.borrow())
    }

    pub fn lease_lost_rx(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        self.lease.as_ref().map(|l| l.lost.clone())
    }

    /// Read-only check that the worker still owns the job lease (acquires no row lock).
    pub async fn is_lease_valid_in_db(&self) -> AppResult<bool> {
        let Some(lease) = &self.lease else {
            return Ok(true);
        };
        if *lease.lost.borrow() {
            return Ok(false);
        }
        let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND lease_token = $2)")
            .bind(lease.job_id)
            .bind(lease.lease_token)
            .fetch_one(&self.pool)
            .await?;
        Ok(exists)
    }

    /// Verifies that the worker still owns the job lease and refreshes `reserved_at`
    /// inside `tx`, holding a row lock on `jobs(id)` until `tx` commits or rolls back.
    pub async fn verify_lease_tx(&self, tx: &mut Transaction<'_, Postgres>) -> AppResult<bool> {
        let Some(lease) = &self.lease else {
            return Ok(true);
        };
        if *lease.lost.borrow() {
            return Ok(false);
        }
        let res = sqlx::query("UPDATE jobs SET reserved_at = now() WHERE id = $1 AND lease_token = $2")
            .bind(lease.job_id)
            .bind(lease.lease_token)
            .execute(&mut **tx)
            .await?;
        Ok(res.rows_affected() > 0)
    }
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

    pub async fn enqueue_tx(
        tx: &mut Transaction<'_, Postgres>,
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
        .fetch_optional(&mut **tx)
        .await?;

        if id.is_some() {
            let _ = sqlx::query("SELECT pg_notify('libris_jobs', $1)")
                .bind(queue)
                .execute(&mut **tx)
                .await;
        }

        Ok(id)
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
            "WITH stale AS (
                SELECT id
                FROM jobs
                WHERE reserved_at IS NOT NULL
                  AND reserved_at < now() - ($1 * interval '1 second')
                FOR UPDATE SKIP LOCKED
            )
            UPDATE jobs j
            SET reserved_at = NULL,
                lease_token = NULL
            FROM stale
            WHERE j.id = stale.id",
        )
        .bind(secs)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }
}
