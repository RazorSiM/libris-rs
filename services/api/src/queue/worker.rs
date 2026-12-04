use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::PgPool;
use tokio::sync::watch;
use uuid::Uuid;

use crate::db::models::JobRow;
use crate::db::repos::books as books_repo;
use crate::error::{AppError, AppResult};
use crate::jobs;
use crate::queue::{JobContext, JobLease, wait_for_shutdown};
use crate::realtime::{self, RealtimeEvent};

pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
pub const STALE_RESERVATION_AGE: Duration = Duration::from_secs(300);
pub const DEFAULT_ERROR_BACKOFF_BASE: Duration = Duration::from_millis(250);
pub const DEFAULT_ERROR_BACKOFF_MAX: Duration = Duration::from_secs(15);

/// Returns `true` for transient PostgreSQL / pool errors (timeouts, locks,
/// connection resets, serialization failures) that should be retried with
/// backoff rather than crashing the worker process.
pub fn is_transient_db_error(err: &AppError) -> bool {
    let AppError::Sqlx(sqlx_err) = err else {
        return false;
    };
    match sqlx_err {
        sqlx::Error::PoolTimedOut
        | sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::WorkerCrashed
        | sqlx::Error::Protocol(_) => true,
        sqlx::Error::Database(db_err) => db_err.code().as_deref().is_some_and(|code| {
            code.starts_with("08")
                || code.starts_with("40")
                || code.starts_with("53")
                || code.starts_with("55")
                || code.starts_with("57")
                || code.starts_with("58")
        }),
        _ => false,
    }
}

#[derive(Clone)]
pub struct WorkerLeaseHandle {
    pool: PgPool,
    active_lease: Arc<Mutex<Option<(i64, Uuid)>>>,
}

impl WorkerLeaseHandle {
    pub fn set(&self, job_id: i64, lease_token: Uuid) {
        *self.active_lease.lock().unwrap_or_else(|e| e.into_inner()) = Some((job_id, lease_token));
    }

    pub fn clear(&self) {
        *self.active_lease.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Releases or archives any in-flight job lease held when shutdown cuts off
    /// the worker past its drain deadline.
    pub async fn release_active_lease(&self) {
        let Some((job_id, lease_token)) = self.active_lease.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let pool = self.pool.clone();
        let res = tokio::time::timeout(Duration::from_secs(2), async move {
            let mut tx = pool.begin().await?;
            let row = sqlx::query_as::<_, JobRow>("SELECT * FROM jobs WHERE id = $1 AND lease_token = $2 FOR UPDATE")
                .bind(job_id)
                .bind(lease_token)
                .fetch_optional(&mut *tx)
                .await?;

            let Some(job) = row else {
                tx.rollback().await?;
                return Ok::<_, AppError>(());
            };

            let mut archived_owner: Option<i64> = None;
            let mut is_archived = false;
            let mut archived_book_id = String::new();
            let mut archived_queue = String::new();
            if job.attempts >= job.max_attempts {
                let err_msg = "Worker shutdown interrupted job after reaching maximum attempts";
                sqlx::query("DELETE FROM jobs WHERE id = $1 AND lease_token = $2")
                    .bind(job.id)
                    .bind(lease_token)
                    .execute(&mut *tx)
                    .await?;
                let failed_id: i64 = sqlx::query_scalar(
                    "INSERT INTO failed_jobs (queue, job_type, payload, error)
                     VALUES ($1, $2, $3, $4)
                     RETURNING id",
                )
                .bind(&job.queue)
                .bind(&job.job_type)
                .bind(&job.payload)
                .bind(err_msg)
                .fetch_one(&mut *tx)
                .await?;
                if job.job_type == "book_detected"
                    && let Some(file_path) = job.payload.get("file_path").and_then(|v| v.as_str())
                {
                    archived_owner =
                        books_repo::mark_inbox_file_failed_tx(&mut tx, file_path, &job.payload, err_msg, failed_id)
                            .await?;
                }
                is_archived = true;
                archived_book_id = job
                    .payload
                    .get("book_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                archived_queue = job.queue.clone();
                if archived_owner.is_none() {
                    archived_owner = job.payload.get("user_id").and_then(|v| v.as_i64());
                }
            } else {
                sqlx::query(
                    "UPDATE jobs
                     SET reserved_at = NULL, lease_token = NULL
                     WHERE id = $1 AND lease_token = $2",
                )
                .bind(job.id)
                .bind(lease_token)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            if is_archived {
                let user_id = archived_owner.unwrap_or(0);
                if user_id > 0 || !archived_book_id.is_empty() || job.job_type == "book_detected" {
                    crate::realtime::publish(
                        &pool,
                        &RealtimeEvent::JobFailed {
                            user_id,
                            book_id: archived_book_id,
                            queue: archived_queue,
                            error: "Worker shutdown interrupted job after reaching maximum attempts".to_owned(),
                        },
                    )
                    .await;
                }
            }
            Ok(())
        })
        .await;

        match res {
            Ok(Ok(())) => {
                tracing::warn!(job_id, "Released active job lease after shutdown drain timeout");
            }
            Ok(Err(err)) => {
                tracing::warn!(job_id, error = %err, "Failed to release active job lease on shutdown");
            }
            Err(_) => {
                tracing::warn!(job_id, "Timed out releasing active job lease on shutdown");
            }
        }
    }
}

pub struct Worker {
    ctx: JobContext,
    heartbeat_interval: Duration,
    error_backoff_base: Duration,
    error_backoff_max: Duration,
    lease_handle: WorkerLeaseHandle,
}

impl Worker {
    pub fn new(ctx: JobContext) -> Self {
        let lease_handle = WorkerLeaseHandle {
            pool: ctx.pool.clone(),
            active_lease: Arc::new(Mutex::new(None)),
        };
        Self {
            ctx,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            error_backoff_base: DEFAULT_ERROR_BACKOFF_BASE,
            error_backoff_max: DEFAULT_ERROR_BACKOFF_MAX,
            lease_handle,
        }
    }

    pub fn active_lease_handle(&self) -> WorkerLeaseHandle {
        self.lease_handle.clone()
    }

    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval;
        self
    }

    pub fn with_error_backoff(mut self, base: Duration, max: Duration) -> Self {
        self.error_backoff_base = base;
        self.error_backoff_max = max.max(base);
        self
    }

    fn transient_backoff(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(10);
        let mult = 1u32 << shift;
        self.error_backoff_base.saturating_mul(mult).min(self.error_backoff_max)
    }

    async fn retry_ack<F, Fut>(&self, mut op: F) -> AppResult<bool>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = AppResult<bool>>,
    {
        const MAX_ACK_RETRIES: u32 = 3;
        let mut attempt = 0u32;
        loop {
            match op().await {
                Ok(val) => return Ok(val),
                Err(err) if is_transient_db_error(&err) && attempt < MAX_ACK_RETRIES => {
                    attempt += 1;
                    let delay = self.error_backoff_base;
                    tracing::warn!(attempt, error = %err, "Transient DB error during job acknowledgement; retrying");
                    tokio::time::sleep(delay).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    pub async fn claim_next(&self, queues: &[String]) -> AppResult<Option<JobRow>> {
        let lease_token = Uuid::new_v4();
        let job = sqlx::query_as::<_, JobRow>(
            "WITH next_job AS (
                SELECT j.id
                FROM jobs j
                LEFT JOIN queue_state qs ON qs.queue = j.queue
                WHERE j.queue = ANY($1)
                  AND j.reserved_at IS NULL
                  AND j.available_at <= now()
                  AND j.attempts < j.max_attempts
                  AND COALESCE(qs.paused, false) = false
                ORDER BY j.available_at ASC, j.id ASC
                LIMIT 1
                FOR UPDATE OF j SKIP LOCKED
            )
            UPDATE jobs j
            SET reserved_at = now(), lease_token = $2, attempts = j.attempts + 1
            FROM next_job
            WHERE j.id = next_job.id
            RETURNING j.*",
        )
        .bind(queues)
        .bind(lease_token)
        .fetch_optional(&self.ctx.pool)
        .await?;

        Ok(job)
    }

    pub async fn heartbeat_job(pool: &PgPool, job_id: i64, lease_token: Uuid) -> AppResult<bool> {
        let res = sqlx::query("UPDATE jobs SET reserved_at = now() WHERE id = $1 AND lease_token = $2")
            .bind(job_id)
            .bind(lease_token)
            .execute(pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn complete_job(pool: &PgPool, job_id: i64, lease_token: Uuid) -> AppResult<bool> {
        let res = sqlx::query("DELETE FROM jobs WHERE id = $1 AND lease_token = $2")
            .bind(job_id)
            .bind(lease_token)
            .execute(pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn retry_job(pool: &PgPool, job_id: i64, lease_token: Uuid, backoff_secs: f64) -> AppResult<bool> {
        let res = sqlx::query(
            "UPDATE jobs
             SET reserved_at = NULL,
                 lease_token = NULL,
                 available_at = now() + ($3 * interval '1 second')
             WHERE id = $1 AND lease_token = $2",
        )
        .bind(job_id)
        .bind(lease_token)
        .bind(backoff_secs)
        .execute(pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn fail_job(pool: &PgPool, job: &JobRow, lease_token: Uuid, err_msg: &str) -> AppResult<bool> {
        Ok(Self::fail_job_returning_owner(pool, job, lease_token, err_msg)
            .await?
            .is_some())
    }

    async fn fail_job_returning_owner(
        pool: &PgPool,
        job: &JobRow,
        lease_token: Uuid,
        err_msg: &str,
    ) -> AppResult<Option<Option<i64>>> {
        let mut tx = pool.begin().await?;
        let del = sqlx::query("DELETE FROM jobs WHERE id = $1 AND lease_token = $2")
            .bind(job.id)
            .bind(lease_token)
            .execute(&mut *tx)
            .await?;
        if del.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(None);
        }
        let failed_id: i64 = sqlx::query_scalar(
            "INSERT INTO failed_jobs (queue, job_type, payload, error)
             VALUES ($1, $2, $3, $4)
             RETURNING id",
        )
        .bind(&job.queue)
        .bind(&job.job_type)
        .bind(&job.payload)
        .bind(err_msg)
        .fetch_one(&mut *tx)
        .await?;

        let resolved_owner = if job.job_type == "book_detected"
            && let Some(file_path) = job.payload.get("file_path").and_then(|v| v.as_str())
        {
            books_repo::mark_inbox_file_failed_tx(&mut tx, file_path, &job.payload, err_msg, failed_id).await?
        } else {
            None
        };

        tx.commit().await?;
        Ok(Some(resolved_owner))
    }

    pub async fn run_with_lease<F, Fut>(&self, job_id: i64, lease_token: Uuid, f: F) -> Option<AppResult<()>>
    where
        F: FnOnce(JobContext) -> Fut,
        Fut: std::future::Future<Output = AppResult<()>>,
    {
        let pool_hb = self.ctx.pool.clone();
        let hb_interval = self.heartbeat_interval;
        let hb_timeout = hb_interval.clamp(Duration::from_secs(1), Duration::from_secs(10));
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let (lease_lost_tx, lease_lost_rx) = watch::channel(false);

        let mut hb_task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(hb_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate tick at t=0 since claim_next just set reserved_at = now().
            ticker.tick().await;
            let mut last_renewed = tokio::time::Instant::now();
            let max_unrenewed = STALE_RESERVATION_AGE.saturating_sub(hb_timeout);
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => break,
                    _ = ticker.tick() => {
                        let hb_res = tokio::select! {
                            _ = &mut cancel_rx => break,
                            res = tokio::time::timeout(hb_timeout, Worker::heartbeat_job(&pool_hb, job_id, lease_token)) => res,
                        };
                        match hb_res {
                            Ok(Ok(true)) => {
                                last_renewed = tokio::time::Instant::now();
                            }
                            Ok(Ok(false)) => {
                                tracing::warn!(job_id, "Heartbeat lost job lease; cancelling job execution");
                                let _ = lease_lost_tx.send(true);
                                break;
                            }
                            Ok(Err(err)) => {
                                tracing::warn!(job_id, error = %err, "Heartbeat renewal failed");
                                if last_renewed.elapsed() >= max_unrenewed {
                                    tracing::error!(job_id, "Heartbeat renewal exceeded lease TTL; signalling lease loss");
                                    let _ = lease_lost_tx.send(true);
                                    break;
                                }
                            }
                            Err(_) => {
                                tracing::warn!(job_id, "Heartbeat renewal timed out");
                                if last_renewed.elapsed() >= max_unrenewed {
                                    tracing::error!(job_id, "Heartbeat renewal timed out past lease TTL; signalling lease loss");
                                    let _ = lease_lost_tx.send(true);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });

        let job_ctx = self.ctx.clone().with_lease(JobLease {
            job_id,
            lease_token,
            lost: lease_lost_rx.clone(),
        });
        let mut lease_lost_wait = lease_lost_rx;
        let exec_res = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut lease_lost_wait) => None,
            res = f(job_ctx) => Some(res),
        };
        let _ = cancel_tx.send(());
        if tokio::time::timeout(Duration::from_secs(1), &mut hb_task)
            .await
            .is_err()
        {
            hb_task.abort();
            let _ = hb_task.await;
        }
        exec_res
    }

    pub async fn process_one(&self, queues: &[String]) -> AppResult<bool> {
        let Some(job) = self.claim_next(queues).await? else {
            return Ok(false);
        };

        struct ActiveLeaseGuard<'a>(&'a WorkerLeaseHandle);
        impl Drop for ActiveLeaseGuard<'_> {
            fn drop(&mut self) {
                self.0.clear();
            }
        }

        let job_id = job.id;
        let lease_token = job
            .lease_token
            .ok_or_else(|| AppError::msg("Claimed job missing lease_token"))?;
        self.lease_handle.set(job_id, lease_token);
        let _lease_guard = ActiveLeaseGuard(&self.lease_handle);

        let Some(exec_res) = self
            .run_with_lease(job_id, lease_token, |job_ctx| {
                let job_type = job.job_type.clone();
                let payload = job.payload.clone();
                async move { jobs::dispatch_job(&job_ctx, &job_type, payload).await }
            })
            .await
        else {
            tracing::warn!(job_id, "Aborted running job after lease loss");
            return Ok(true);
        };

        match exec_res {
            Ok(()) => {
                if !self
                    .retry_ack(|| Self::complete_job(&self.ctx.pool, job_id, lease_token))
                    .await?
                {
                    tracing::warn!(job_id, "Skipped job completion: lease lost to another worker");
                }
                Ok(true)
            }
            Err(err) => {
                let err_msg = err.to_string();
                tracing::warn!(job_id, queue = %job.queue, job_type = %job.job_type, attempts = job.attempts, error = %err_msg, "Job failed");
                if job.attempts < job.max_attempts {
                    let shift = (job.attempts.saturating_sub(1)).clamp(0, 10) as u32;
                    let backoff_secs = 10_i64.saturating_mul(1_i64 << shift) as f64;
                    if !self
                        .retry_ack(|| Self::retry_job(&self.ctx.pool, job_id, lease_token, backoff_secs))
                        .await?
                    {
                        tracing::warn!(job_id, "Skipped job retry reschedule: lease lost to another worker");
                    }
                    Ok(true)
                } else {
                    const MAX_FAIL_RETRIES: u32 = 3;
                    let mut attempt = 0u32;
                    let fail_outcome = loop {
                        match Self::fail_job_returning_owner(&self.ctx.pool, &job, lease_token, &err_msg).await {
                            Ok(val) => break Ok(val),
                            Err(e) if is_transient_db_error(&e) && attempt < MAX_FAIL_RETRIES => {
                                attempt += 1;
                                tracing::warn!(attempt, error = %e, "Transient DB error during fail_job; retrying");
                                tokio::time::sleep(self.error_backoff_base).await;
                            }
                            Err(e) => break Err(e),
                        }
                    }?;

                    let Some(resolved_owner) = fail_outcome else {
                        tracing::warn!(job_id, "Skipped failed_jobs archival: lease lost to another worker");
                        return Ok(true);
                    };

                    let user_id = job
                        .payload
                        .get("user_id")
                        .and_then(|v| v.as_i64())
                        .or(resolved_owner)
                        .unwrap_or(0);
                    let book_id = job
                        .payload
                        .get("book_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    if user_id > 0 || !book_id.is_empty() || job.job_type == "book_detected" {
                        realtime::publish(
                            &self.ctx.pool,
                            &RealtimeEvent::JobFailed {
                                user_id,
                                book_id,
                                queue: job.queue.clone(),
                                error: err_msg,
                            },
                        )
                        .await;
                    }
                    Ok(true)
                }
            }
        }
    }

    pub async fn run(&self, queues: Vec<String>, mut shutdown: watch::Receiver<bool>) -> AppResult<()> {
        tracing::info!(queues = ?queues, "Starting Libris worker");
        let mut fallback = tokio::time::interval(Duration::from_secs(2));
        fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let reaper_queue = self.ctx.queue.clone();
        let reaper_pool = self.ctx.pool.clone();
        let reaper_inbox = self.ctx.config.inbox_path.clone();
        let reaper_library = self.ctx.config.library_path.clone();
        let reaper_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reaper_stop_flag = Arc::clone(&reaper_stop);
        let mut reaper_shutdown = shutdown.clone();
        let reaper_handle = tokio::spawn(async move {
            let mut reaper = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(60),
                Duration::from_secs(60),
            );
            reaper.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = wait_for_shutdown(&mut reaper_shutdown) => {
                        reaper_stop_flag.store(true, std::sync::atomic::Ordering::Release);
                        break;
                    }
                    _ = reaper.tick() => {
                        match reaper_queue.reclaim_stale_reservations(STALE_RESERVATION_AGE).await {
                            Ok(reclaimed) if reclaimed > 0 => {
                                tracing::warn!(reclaimed, "Reclaimed stale reserved jobs");
                            }
                            Ok(_) => {}
                            Err(err) => {
                                tracing::warn!(error = %err, "Job reaper failed");
                            }
                        }
                        let inbox_p = std::path::Path::new(&reaper_inbox);
                        let library_p = std::path::Path::new(&reaper_library);
                        if let Err(err) = crate::jobs::maintenance::reconcile_pending_file_cleanups(
                            &reaper_pool,
                            inbox_p,
                            library_p,
                        )
                        .await
                        {
                            tracing::warn!(error = %err, "Pending file cleanup reconciliation failed");
                        }
                        let _ = crate::jobs::maintenance::cleanup_stale_inbox_temp_files(
                            inbox_p,
                            crate::jobs::maintenance::STALE_TEMP_FILE_AGE,
                            Some(Arc::clone(&reaper_stop_flag)),
                        )
                        .await;
                    }
                }
            }
        });

        let mut listener = crate::db::connect_listener(&self.ctx.pool).await.ok();
        if let Some(ref mut l) = listener
            && let Err(err) = l.listen("libris_jobs").await
        {
            tracing::warn!(error = %err, "Failed to listen on libris_jobs; using fallback poll");
            listener = None;
        }
        let mut last_listener_attempt = tokio::time::Instant::now();

        let mut consecutive_errors = 0u32;
        loop {
            let mut hit_transient_error = false;
            while !*shutdown.borrow() {
                match self.process_one(&queues).await {
                    Ok(true) => {
                        consecutive_errors = 0;
                    }
                    Ok(false) => {
                        consecutive_errors = 0;
                        break;
                    }
                    Err(err) if is_transient_db_error(&err) => {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        let delay = self.transient_backoff(consecutive_errors);
                        tracing::warn!(
                            attempt = consecutive_errors,
                            backoff_ms = delay.as_millis() as u64,
                            error = %err,
                            "Transient database error in worker loop; backing off"
                        );
                        tokio::select! {
                            _ = wait_for_shutdown(&mut shutdown) => {}
                            _ = tokio::time::sleep(delay) => {}
                        }
                        hit_transient_error = true;
                        break;
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "Fatal error in worker loop");
                        reaper_handle.abort();
                        let _ = reaper_handle.await;
                        return Err(err);
                    }
                }
            }
            if *shutdown.borrow() {
                tracing::info!("Worker shutting down");
                break;
            }
            if hit_transient_error {
                continue;
            }

            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown) => {
                    tracing::info!("Worker shutting down");
                    break;
                }
                _ = fallback.tick() => {
                    if listener.is_none() && last_listener_attempt.elapsed() >= Duration::from_secs(10) {
                        last_listener_attempt = tokio::time::Instant::now();
                        if let Ok(mut new_l) = crate::db::connect_listener(&self.ctx.pool).await
                            && new_l.listen("libris_jobs").await.is_ok()
                        {
                            listener = Some(new_l);
                        }
                    }
                }
                msg = async {
                    match listener.as_mut() {
                        Some(l) => Some(l.recv().await),
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(Err(err)) = msg {
                        tracing::warn!(error = %err, "Worker PgListener disconnected; reconnecting");
                        listener = None;
                        last_listener_attempt = tokio::time::Instant::now();
                        if let Ok(mut new_l) = crate::db::connect_listener(&self.ctx.pool).await
                            && new_l.listen("libris_jobs").await.is_ok()
                        {
                            listener = Some(new_l);
                        }
                    }
                }
            }
        }

        reaper_stop.store(true, std::sync::atomic::Ordering::Release);
        reaper_handle.abort();
        let _ = reaper_handle.await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_db_error_classification() {
        assert!(is_transient_db_error(&AppError::Sqlx(sqlx::Error::PoolTimedOut)));
        assert!(is_transient_db_error(&AppError::Sqlx(sqlx::Error::WorkerCrashed)));
        assert!(is_transient_db_error(&AppError::Sqlx(sqlx::Error::Io(
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset"),
        ))));
        assert!(!is_transient_db_error(&AppError::Sqlx(sqlx::Error::PoolClosed)));
        assert!(!is_transient_db_error(&AppError::Sqlx(sqlx::Error::RowNotFound)));
        assert!(!is_transient_db_error(&AppError::Internal("boom".into())));
    }
}
