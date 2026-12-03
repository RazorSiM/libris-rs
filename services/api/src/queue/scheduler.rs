use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use cron::Schedule;
use serde_json::json;
use sqlx::PgPool;

use crate::error::AppResult;
use crate::queue::QueueClient;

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

pub async fn claim_slot(pool: &PgPool, task: &str, slot_at: DateTime<Utc>) -> AppResult<bool> {
    let res = sqlx::query(
        "INSERT INTO scheduled_runs (task, slot_at)
         VALUES ($1, $2)
         ON CONFLICT (task, slot_at) DO NOTHING",
    )
    .bind(task)
    .bind(slot_at)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

async fn execute_task(pool: &PgPool, queue: &QueueClient, task: &str) -> AppResult<()> {
    match task {
        "hardcover_sync" => {
            queue
                .enqueue(
                    "hardcover-sync",
                    "hardcover_sync",
                    json!({ "user_id": null }),
                    Some("hardcover_sync:scheduled"),
                    3,
                )
                .await?;
        }
        "progress_history_cleanup" => {
            queue
                .enqueue(
                    "db-maintenance",
                    "progress_history_cleanup",
                    json!({}),
                    Some("progress_history_cleanup"),
                    3,
                )
                .await?;
        }
        "cleanup_stale_inbox" => {
            queue
                .enqueue(
                    "db-maintenance",
                    "cleanup_stale_inbox",
                    json!({}),
                    Some("cleanup_stale_inbox"),
                    3,
                )
                .await?;
        }
        "cleanup_orphaned_files" => {
            queue
                .enqueue(
                    "db-maintenance",
                    "cleanup_orphaned_files",
                    json!({}),
                    Some("cleanup_orphaned_files"),
                    3,
                )
                .await?;
        }
        "hourly_maintenance" => {
            sqlx::query("DELETE FROM failed_jobs WHERE failed_at < now() - interval '168 hours'")
                .execute(pool)
                .await?;
            sqlx::query("DELETE FROM sessions WHERE expires_at < now()")
                .execute(pool)
                .await?;
        }
        _ => {}
    }
    Ok(())
}

/// Evaluate all cron tasks within `[now - lookback, now]`, claiming each slot at most once.
pub async fn tick_window(
    pool: &PgPool,
    queue: &QueueClient,
    now: DateTime<Utc>,
    daily_catch_up: bool,
) -> AppResult<usize> {
    let mut executed = 0usize;

    for task in TASKS {
        let sched = Schedule::from_str(task.cron_expr).expect("valid cron expression");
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
            if claim_slot(pool, task.name, slot).await? {
                execute_task(pool, queue, task.name).await?;
                executed += 1;
            }
        }
    }

    Ok(executed)
}

pub async fn run(pool: PgPool, queue: QueueClient) -> AppResult<()> {
    tracing::info!("Starting Libris UTC scheduler");
    if let Err(err) = tick_window(&pool, &queue, Utc::now(), true).await {
        tracing::warn!(error = %err, "Scheduler startup catch-up failed");
    }

    let mut interval = tokio::time::interval(Duration::from_secs(30));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Scheduler shutting down");
                break;
            }
            _ = interval.tick() => {
                if let Err(err) = tick_window(&pool, &queue, Utc::now(), false).await {
                    tracing::warn!(error = %err, "Scheduler tick failed");
                }
            }
        }
    }

    Ok(())
}
