use std::time::Duration;

use sqlx::postgres::PgListener;

use crate::db::models::JobRow;
use crate::error::AppResult;
use crate::jobs;
use crate::queue::JobContext;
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
            SET reserved_at = now(), attempts = j.attempts + 1
            FROM next_job
            WHERE j.id = next_job.id
            RETURNING j.*",
        )
        .bind(queues)
        .fetch_optional(&self.ctx.pool)
        .await?;

        Ok(job)
    }

    pub async fn process_one(&self, queues: &[String]) -> AppResult<bool> {
        let Some(job) = self.claim_next(queues).await? else {
            return Ok(false);
        };

        let job_id = job.id;
        let pool_hb = self.ctx.pool.clone();
        let hb_interval = self.heartbeat_interval;
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();

        let hb_task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(hb_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate tick at t=0 since claim_next just set reserved_at = now().
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => break,
                    _ = ticker.tick() => {
                        let _ = sqlx::query("UPDATE jobs SET reserved_at = now() WHERE id = $1")
                            .bind(job_id)
                            .execute(&pool_hb)
                            .await;
                    }
                }
            }
        });

        let exec_res = jobs::dispatch_job(&self.ctx, &job.job_type, job.payload.clone()).await;
        let _ = cancel_tx.send(());
        let _ = hb_task.await;

        match exec_res {
            Ok(()) => {
                sqlx::query("DELETE FROM jobs WHERE id = $1")
                    .bind(job_id)
                    .execute(&self.ctx.pool)
                    .await?;
            }
            Err(err) => {
                let err_msg = err.to_string();
                tracing::warn!(job_id, queue = %job.queue, job_type = %job.job_type, attempts = job.attempts, error = %err_msg, "Job failed");
                if job.attempts < job.max_attempts {
                    let shift = (job.attempts.saturating_sub(1)).min(10) as u32;
                    let backoff_secs = 10_i64.saturating_mul(1_i64 << shift) as f64;
                    sqlx::query(
                        "UPDATE jobs
                         SET reserved_at = NULL,
                             available_at = now() + ($2 * interval '1 second')
                         WHERE id = $1",
                    )
                    .bind(job_id)
                    .bind(backoff_secs)
                    .execute(&self.ctx.pool)
                    .await?;
                } else {
                    let mut tx = self.ctx.pool.begin().await?;
                    sqlx::query(
                        "INSERT INTO failed_jobs (queue, job_type, payload, error)
                         VALUES ($1, $2, $3, $4)",
                    )
                    .bind(&job.queue)
                    .bind(&job.job_type)
                    .bind(&job.payload)
                    .bind(&err_msg)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query("DELETE FROM jobs WHERE id = $1")
                        .bind(job_id)
                        .execute(&mut *tx)
                        .await?;
                    tx.commit().await?;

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

    pub async fn run(&self, queues: Vec<String>) -> AppResult<()> {
        tracing::info!(queues = ?queues, "Starting Libris worker");
        let mut fallback = tokio::time::interval(Duration::from_secs(2));
        fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut reaper = tokio::time::interval(Duration::from_secs(60));
        reaper.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut listener = PgListener::connect_with(&self.ctx.pool).await.ok();
        if let Some(ref mut l) = listener
            && let Err(err) = l.listen("libris_jobs").await
        {
            tracing::warn!(error = %err, "Failed to listen on libris_jobs; using fallback poll");
            listener = None;
        }

        loop {
            while self.process_one(&queues).await? {}

            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    tracing::info!("Worker shutting down");
                    break;
                }
                _ = fallback.tick() => {}
                _ = reaper.tick() => {
                    if let Ok(reclaimed) = self.ctx.queue.reclaim_stale_reservations(STALE_RESERVATION_AGE).await
                        && reclaimed > 0
                    {
                        tracing::warn!(reclaimed, "Reclaimed stale reserved jobs");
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
                        if let Ok(mut new_l) = PgListener::connect_with(&self.ctx.pool).await
                            && new_l.listen("libris_jobs").await.is_ok()
                        {
                            listener = Some(new_l);
                        }
                    }
                }
            }
        }

        Ok(())
    }
}
