use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use cron::Schedule;
use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};

use crate::error::AppResult;
use crate::queue::{QueueClient, wait_for_shutdown};

struct ScheduledTask {
    name: &'static str,
    cron_expr: &'static str,
    daily_catch_up: bool,
}

const TASKS: &[ScheduledTask] = &[
    ScheduledTask {
        name: "hardcover_sync",
        cron_expr: "0 0 2 * * *",
        daily_catch_up: true,
    },
    ScheduledTask {
        name: "progress_history_cleanup",
        cron_expr: "0 0 3 * * *",
        daily_catch_up: true,
    },
    ScheduledTask {
        name: "cleanup_stale_inbox",
        cron_expr: "0 5 3 * * *",
        daily_catch_up: true,
    },
    ScheduledTask {
        name: "cleanup_orphaned_files",
        cron_expr: "0 10 3 * * *",
        daily_catch_up: true,
    },
    ScheduledTask {
        name: "hourly_maintenance",
        cron_expr: "0 0 * * * *",
        daily_catch_up: false,
    },
];

pub async fn claim_slot_tx(tx: &mut Transaction<'_, Postgres>, task: &str, slot_at: DateTime<Utc>) -> AppResult<bool> {
    let res = sqlx::query(
        "INSERT INTO scheduled_runs (task, slot_at)
         VALUES ($1, $2)
         ON CONFLICT (task, slot_at) DO NOTHING",
    )
    .bind(task)
    .bind(slot_at)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() > 0)
}

async fn execute_task_tx(tx: &mut Transaction<'_, Postgres>, task: &str) -> AppResult<()> {
    match task {
        "hardcover_sync" => {
            QueueClient::enqueue_tx(
                tx,
                "hardcover-sync",
                "hardcover_sync",
                json!({ "user_id": null }),
                Some("hardcover_sync:scheduled"),
                3,
            )
            .await?;
        }
        "progress_history_cleanup" => {
            QueueClient::enqueue_tx(
                tx,
                "db-maintenance",
                "progress_history_cleanup",
                json!({}),
                Some("progress_history_cleanup"),
                3,
            )
            .await?;
        }
        "cleanup_stale_inbox" => {
            QueueClient::enqueue_tx(
                tx,
                "db-maintenance",
                "cleanup_stale_inbox",
                json!({}),
                Some("cleanup_stale_inbox"),
                3,
            )
            .await?;
        }
        "cleanup_orphaned_files" => {
            QueueClient::enqueue_tx(
                tx,
                "db-maintenance",
                "cleanup_orphaned_files",
                json!({}),
                Some("cleanup_orphaned_files"),
                3,
            )
            .await?;
        }
        "hourly_maintenance" => {
            QueueClient::enqueue_tx(
                tx,
                "db-maintenance",
                "cleanup_stale_uploads",
                json!({}),
                Some("cleanup_stale_uploads"),
                3,
            )
            .await?;
        }
        _ => {}
    }
    Ok(())
}

fn compiled_tasks() -> &'static Vec<(&'static ScheduledTask, Schedule)> {
    static COMPILED: std::sync::OnceLock<Vec<(&'static ScheduledTask, Schedule)>> = std::sync::OnceLock::new();
    COMPILED.get_or_init(|| {
        TASKS
            .iter()
            .map(|task| {
                let sched = Schedule::from_str(task.cron_expr).expect("valid cron expression");
                (task, sched)
            })
            .collect()
    })
}

async fn prune_hourly_tables(pool: &PgPool) -> AppResult<()> {
    loop {
        let deleted = sqlx::query(
            "DELETE FROM failed_jobs
             WHERE ctid IN (
                 SELECT ctid FROM failed_jobs
                 WHERE failed_at < now() - interval '168 hours'
                 LIMIT 10000
             )",
        )
        .execute(pool)
        .await?
        .rows_affected();
        if deleted < 10_000 {
            break;
        }
    }
    loop {
        let deleted = sqlx::query(
            "DELETE FROM sessions
             WHERE ctid IN (
                 SELECT ctid FROM sessions
                 WHERE expires_at < now()
                 LIMIT 10000
             )",
        )
        .execute(pool)
        .await?
        .rows_affected();
        if deleted < 10_000 {
            break;
        }
    }
    Ok(())
}

/// Evaluate all cron tasks within `[now - lookback, now]`, claiming and enqueueing each slot atomically.
pub async fn tick_window(
    pool: &PgPool,
    _queue: &QueueClient,
    now: DateTime<Utc>,
    daily_catch_up: bool,
) -> AppResult<usize> {
    let mut executed = 0usize;
    let mut ran_hourly_maintenance = false;

    for (task, sched) in compiled_tasks() {
        let lookback = if daily_catch_up && task.daily_catch_up {
            ChronoDuration::hours(24)
        } else {
            ChronoDuration::minutes(2)
        };
        let window_start = now - lookback;

        for slot in sched.after(&window_start) {
            if slot > now {
                break;
            }
            let mut tx = pool.begin().await?;
            if claim_slot_tx(&mut tx, task.name, slot).await? {
                if task.name == "hourly_maintenance" {
                    ran_hourly_maintenance = true;
                }
                execute_task_tx(&mut tx, task.name).await?;
                tx.commit().await?;
                executed += 1;
            } else {
                tx.rollback().await?;
            }
        }
    }

    if ran_hourly_maintenance {
        prune_hourly_tables(pool).await?;
    }

    Ok(executed)
}

pub struct SchedulerState {
    catch_up_pending: bool,
    last_success_at: Option<DateTime<Utc>>,
}

impl Default for SchedulerState {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedulerState {
    pub fn new() -> Self {
        Self {
            catch_up_pending: true,
            last_success_at: None,
        }
    }

    pub fn catch_up_pending(&self) -> bool {
        self.catch_up_pending
    }

    pub async fn step(&mut self, pool: &PgPool, queue: &QueueClient, now: DateTime<Utc>) -> AppResult<usize> {
        let daily_catch_up = self.catch_up_pending
            || self
                .last_success_at
                .is_none_or(|prev| now - prev >= ChronoDuration::minutes(2));
        match tick_window(pool, queue, now, daily_catch_up).await {
            Ok(executed) => {
                self.catch_up_pending = false;
                self.last_success_at = Some(now);
                Ok(executed)
            }
            Err(err) => {
                self.catch_up_pending = true;
                Err(err)
            }
        }
    }
}

pub async fn run(pool: PgPool, queue: QueueClient, mut shutdown: tokio::sync::watch::Receiver<bool>) -> AppResult<()> {
    tracing::info!("Starting Libris UTC scheduler");
    let mut state = SchedulerState::new();
    if !*shutdown.borrow()
        && let Err(err) = state.step(&pool, &queue, Utc::now()).await
    {
        tracing::warn!(error = %err, "Scheduler startup catch-up failed; retaining 24h catch-up window");
    }

    let mut interval = tokio::time::interval(Duration::from_secs(30));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Skip immediate t=0 tick since startup already ran above.
    interval.tick().await;

    loop {
        if *shutdown.borrow() {
            tracing::info!("Scheduler shutting down");
            break;
        }
        tokio::select! {
            _ = wait_for_shutdown(&mut shutdown) => {
                tracing::info!("Scheduler shutting down");
                break;
            }
            _ = interval.tick() => {
                if let Err(err) = state.step(&pool, &queue, Utc::now()).await {
                    tracing::warn!(error = %err, "Scheduler tick failed");
                }
            }
        }
    }

    Ok(())
}
