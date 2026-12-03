use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgListener;
use tokio::sync::watch;
use uuid::Uuid;

use crate::db::models::JobRow;
use crate::error::{AppError, AppResult};
use crate::jobs;
use crate::queue::{JobContext, JobLease, wait_for_shutdown};
use crate::realtime::{self, RealtimeEvent};

pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
pub const STALE_RESERVATION_AGE: Duration = Duration::from_secs(300);

pub struct Worker {
    ctx: JobContext,
    heartbeat_interval: Duration,
}

impl Worker {
    pub fn new(ctx: JobContext) -> Self {
        Self {
            ctx,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
        }
    }

    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval;
        self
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
        let mut tx = pool.begin().await?;
        let del = sqlx::query("DELETE FROM jobs WHERE id = $1 AND lease_token = $2")
            .bind(job.id)
            .bind(lease_token)
            .execute(&mut *tx)
            .await?;
        if del.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO failed_jobs (queue, job_type, payload, error)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(&job.queue)
        .bind(&job.job_type)
        .bind(&job.payload)
        .bind(err_msg)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn run_with_lease<F, Fut>(&self, job_id: i64, lease_token: Uuid, f: F) -> Option<AppResult<()>>
    where
        F: FnOnce(JobContext) -> Fut,
        Fut: std::future::Future<Output = AppResult<()>>,
    {
        let pool_hb = self.ctx.pool.clone();
        let hb_interval = self.heartbeat_interval;
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let (lease_lost_tx, lease_lost_rx) = watch::channel(false);

        let hb_task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(hb_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate tick at t=0 since claim_next just set reserved_at = now().
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => break,
                    _ = ticker.tick() => {
                        match Worker::heartbeat_job(&pool_hb, job_id, lease_token).await {
                            Ok(true) => {}
                            Ok(false) => {
                                tracing::warn!(job_id, "Heartbeat lost job lease; cancelling job execution");
                                let _ = lease_lost_tx.send(true);
                                break;
                            }
                            Err(err) => {
                                tracing::warn!(job_id, error = %err, "Heartbeat renewal failed");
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
        let _ = hb_task.await;
        exec_res
    }

    pub async fn process_one(&self, queues: &[String]) -> AppResult<bool> {
        let Some(job) = self.claim_next(queues).await? else {
            return Ok(false);
        };

        let job_id = job.id;
        let lease_token = job
            .lease_token
            .ok_or_else(|| AppError::msg("Claimed job missing lease_token"))?;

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
                if !Self::complete_job(&self.ctx.pool, job_id, lease_token).await? {
                    tracing::warn!(job_id, "Skipped job completion: lease lost to another worker");
                }
            }
            Err(err) => {
                let err_msg = err.to_string();
                tracing::warn!(job_id, queue = %job.queue, job_type = %job.job_type, attempts = job.attempts, error = %err_msg, "Job failed");
                if job.attempts < job.max_attempts {
                    let shift = (job.attempts.saturating_sub(1)).min(10) as u32;
                    let backoff_secs = 10_i64.saturating_mul(1_i64 << shift) as f64;
                    if !Self::retry_job(&self.ctx.pool, job_id, lease_token, backoff_secs).await? {
                        tracing::warn!(job_id, "Skipped job retry reschedule: lease lost to another worker");
                    }
                } else {
                    let recorded = Self::fail_job(&self.ctx.pool, &job, lease_token, &err_msg).await?;
                    if !recorded {
                        tracing::warn!(job_id, "Skipped failed_jobs archival: lease lost to another worker");
                        return Ok(true);
                    }

                    let user_id = job.payload.get("user_id").and_then(|v| v.as_i64()).unwrap_or(0);
                    let book_id = job
                        .payload
                        .get("book_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    if user_id > 0 || !book_id.is_empty() {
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
                }
            }
        }

        Ok(true)
    }

    pub async fn run(&self, queues: Vec<String>, mut shutdown: watch::Receiver<bool>) -> AppResult<()> {
        tracing::info!(queues = ?queues, "Starting Libris worker");
        let mut fallback = tokio::time::interval(Duration::from_secs(2));
        fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let reaper_queue = self.ctx.queue.clone();
        let mut reaper_shutdown = shutdown.clone();
        let reaper_handle = tokio::spawn(async move {
            let mut reaper = tokio::time::interval(Duration::from_secs(60));
            reaper.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = wait_for_shutdown(&mut reaper_shutdown) => break,
                    _ = reaper.tick() => {
                        if let Ok(reclaimed) = reaper_queue.reclaim_stale_reservations(STALE_RESERVATION_AGE).await
                            && reclaimed > 0
                        {
                            tracing::warn!(reclaimed, "Reclaimed stale reserved jobs");
                        }
                    }
                }
            }
        });

        let mut listener = PgListener::connect_with(&self.ctx.pool).await.ok();
        if let Some(ref mut l) = listener
            && let Err(err) = l.listen("libris_jobs").await
        {
            tracing::warn!(error = %err, "Failed to listen on libris_jobs; using fallback poll");
            listener = None;
        }

        loop {
            while !*shutdown.borrow() && self.process_one(&queues).await? {}
            if *shutdown.borrow() {
                tracing::info!("Worker shutting down");
                break;
            }

            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown) => {
                    tracing::info!("Worker shutting down");
                    break;
                }
                _ = fallback.tick() => {}
                msg = async {
                    match listener.as_mut() {
                        Some(l) => Some(l.recv().await),
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(Err(err)) = msg {
                        tracing::warn!(error = %err, "Worker PgListener disconnected; reconnecting");
                        listener = None;
                        if let Ok(mut new_l) = PgListener::connect_with(&self.ctx.pool).await
                            && new_l.listen("libris_jobs").await.is_ok()
                        {
                            listener = Some(new_l);
                        }
                    }
                }
            }
        }

        let _ = reaper_handle.await;
        Ok(())
    }
}
