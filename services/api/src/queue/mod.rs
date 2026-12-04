pub mod scheduler;
pub mod worker;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::{PgPool, Postgres, Transaction};

use crate::config::AppConfig;
use crate::crypto::AppKeys;
use crate::db::repos::books as books_repo;
use crate::error::{AppError, AppResult};
use crate::realtime::{self, RealtimeEvent};

pub const DEFAULT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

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

async fn run_service_with_shutdown<F>(
    name: &'static str,
    fut: F,
    shutdown_tx: &tokio::sync::watch::Sender<bool>,
) -> AppResult<()>
where
    F: std::future::Future<Output = AppResult<()>>,
{
    let res = fut.await;
    match &res {
        Ok(()) => {
            if !*shutdown_tx.borrow() {
                tracing::warn!(
                    service = name,
                    "Service exited unexpectedly; signalling coordinated shutdown"
                );
                let _ = shutdown_tx.send(true);
                return Err(AppError::Internal(format!("Service {name} exited unexpectedly")));
            }
        }
        Err(err) => {
            tracing::error!(service = name, error = %err, "Service failed; signalling coordinated shutdown");
            let _ = shutdown_tx.send(true);
        }
    }
    res
}

/// Runs all sibling services concurrently and coordinates graceful shutdown if
/// any service fails or exits unexpectedly, bounding the post-shutdown drain
/// period to `drain_timeout`.
pub async fn run_coordinated<F1, F2, F3, F4>(
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    s1: (&'static str, F1),
    s2: (&'static str, F2),
    s3: (&'static str, F3),
    s4: (&'static str, F4),
) -> AppResult<()>
where
    F1: std::future::Future<Output = AppResult<()>>,
    F2: std::future::Future<Output = AppResult<()>>,
    F3: std::future::Future<Output = AppResult<()>>,
    F4: std::future::Future<Output = AppResult<()>>,
{
    run_coordinated_with_timeout(shutdown_tx, DEFAULT_SHUTDOWN_DRAIN_TIMEOUT, s1, s2, s3, s4).await
}

pub async fn run_coordinated_with_timeout<F1, F2, F3, F4>(
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    drain_timeout: Duration,
    s1: (&'static str, F1),
    s2: (&'static str, F2),
    s3: (&'static str, F3),
    s4: (&'static str, F4),
) -> AppResult<()>
where
    F1: std::future::Future<Output = AppResult<()>>,
    F2: std::future::Future<Output = AppResult<()>>,
    F3: std::future::Future<Output = AppResult<()>>,
    F4: std::future::Future<Output = AppResult<()>>,
{
    let first_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let mut shutdown_watch = shutdown_tx.subscribe();

    async fn run_one<F: std::future::Future<Output = AppResult<()>>>(
        name: &'static str,
        fut: F,
        tx: tokio::sync::watch::Sender<bool>,
        err_slot: Arc<Mutex<Option<String>>>,
    ) -> AppResult<()> {
        let res = run_service_with_shutdown(name, fut, &tx).await;
        if let Err(ref e) = res {
            let mut guard = err_slot.lock().unwrap_or_else(|x| x.into_inner());
            if guard.is_none() {
                *guard = Some(e.to_string());
            }
        }
        res
    }

    let all_services = async {
        let (r1, r2, r3, r4) = tokio::join!(
            run_one(s1.0, s1.1, shutdown_tx.clone(), Arc::clone(&first_error)),
            run_one(s2.0, s2.1, shutdown_tx.clone(), Arc::clone(&first_error)),
            run_one(s3.0, s3.1, shutdown_tx.clone(), Arc::clone(&first_error)),
            run_one(s4.0, s4.1, shutdown_tx.clone(), Arc::clone(&first_error)),
        );
        r1?;
        r2?;
        r3?;
        r4?;
        Ok::<(), AppError>(())
    };

    let drain_deadline = async move {
        wait_for_shutdown(&mut shutdown_watch).await;
        tokio::time::sleep(drain_timeout).await;
    };

    tokio::select! {
        res = all_services => res,
        _ = drain_deadline => {
            tracing::warn!(
                drain_timeout_secs = drain_timeout.as_secs(),
                "Shutdown drain deadline exceeded; aborting remaining service tasks"
            );
            if let Some(msg) = first_error.lock().unwrap_or_else(|x| x.into_inner()).take() {
                Err(AppError::Internal(msg))
            } else {
                Ok(())
            }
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
            sqlx::query("SELECT pg_notify('libris_jobs', $1)")
                .bind(queue)
                .execute(&mut **tx)
                .await?;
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
        #[derive(sqlx::FromRow)]
        struct ExhaustedRow {
            id: i64,
            queue: String,
            job_type: String,
            payload: serde_json::Value,
        }

        let secs = stale_after.as_secs_f64();
        let err_msg = "Job lease expired after reaching maximum attempts";
        let mut tx = self.pool.begin().await?;

        let archived: Vec<ExhaustedRow> = sqlx::query_as(
            "WITH stale_exhausted AS (
                SELECT id
                FROM jobs
                WHERE reserved_at IS NOT NULL
                  AND reserved_at < now() - ($1 * interval '1 second')
                  AND attempts >= max_attempts
                FOR UPDATE SKIP LOCKED
            ),
            deleted AS (
                DELETE FROM jobs j
                USING stale_exhausted
                WHERE j.id = stale_exhausted.id
                RETURNING j.queue, j.job_type, j.payload
            )
            INSERT INTO failed_jobs (queue, job_type, payload, error)
            SELECT queue, job_type, payload, $2
            FROM deleted
            RETURNING id, queue, job_type, payload",
        )
        .bind(secs)
        .bind(err_msg)
        .fetch_all(&mut *tx)
        .await?;

        let mut archived_owners: Vec<Option<i64>> = Vec::with_capacity(archived.len());
        for row in &archived {
            let resolved_owner = if row.job_type == "book_detected"
                && let Some(file_path) = row.payload.get("file_path").and_then(|v| v.as_str())
            {
                books_repo::mark_inbox_file_failed_tx(&mut tx, file_path, &row.payload, err_msg, row.id).await?
            } else {
                None
            };
            archived_owners.push(resolved_owner);
        }

        let released = sqlx::query(
            "WITH stale AS (
                SELECT id
                FROM jobs
                WHERE reserved_at IS NOT NULL
                  AND reserved_at < now() - ($1 * interval '1 second')
                  AND attempts < max_attempts
                FOR UPDATE SKIP LOCKED
            )
            UPDATE jobs j
            SET reserved_at = NULL,
                lease_token = NULL
            FROM stale
            WHERE j.id = stale.id",
        )
        .bind(secs)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        for (row, resolved_owner) in archived.iter().zip(archived_owners) {
            let user_id = row
                .payload
                .get("user_id")
                .and_then(|v| v.as_i64())
                .or(resolved_owner)
                .unwrap_or(0);
            let book_id = row
                .payload
                .get("book_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            if user_id > 0 || !book_id.is_empty() || row.job_type == "book_detected" {
                realtime::publish(
                    &self.pool,
                    &RealtimeEvent::JobFailed {
                        user_id,
                        book_id,
                        queue: row.queue.clone(),
                        error: err_msg.to_owned(),
                    },
                )
                .await;
            }
        }

        Ok(archived.len() as u64 + released.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::error::AppError;

    #[tokio::test]
    async fn run_coordinated_notifies_siblings_and_waits_for_cleanup() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let cleaned_clone = Arc::clone(&cleaned_up);
        let mut sibling_rx = rx.clone();

        let res = run_coordinated(
            tx,
            ("failing", async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Err(AppError::Internal("simulated failure".into()))
            }),
            ("sibling-1", async move {
                wait_for_shutdown(&mut sibling_rx).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                cleaned_clone.store(true, Ordering::Release);
                Ok(())
            }),
            ("sibling-2", {
                let mut rx2 = rx.clone();
                async move {
                    wait_for_shutdown(&mut rx2).await;
                    Ok(())
                }
            }),
            ("sibling-3", {
                let mut rx3 = rx;
                async move {
                    wait_for_shutdown(&mut rx3).await;
                    Ok(())
                }
            }),
        )
        .await;

        assert!(res.is_err());
        assert!(
            cleaned_up.load(Ordering::Acquire),
            "siblings must finish graceful cleanup before run_coordinated returns"
        );
    }

    #[tokio::test]
    async fn run_coordinated_with_timeout_bounds_stalled_service() {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        let started = std::time::Instant::now();

        let res = run_coordinated_with_timeout(
            tx,
            Duration::from_millis(50),
            ("failing", async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Err(AppError::Internal("boom".into()))
            }),
            ("stalled-1", std::future::pending::<AppResult<()>>()),
            ("stalled-2", std::future::pending::<AppResult<()>>()),
            ("stalled-3", std::future::pending::<AppResult<()>>()),
        )
        .await;

        assert!(res.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "stalled services must be bounded by drain_timeout"
        );
    }
}
