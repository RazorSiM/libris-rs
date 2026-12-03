mod common;

use std::time::Duration;

use app::queue::JobContext;
use app::queue::scheduler;
use app::queue::worker::Worker;
use chrono::{TimeZone, Utc};
use common::TestApp;
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test]
async fn admin_can_manage_jobs_retry_failed_and_pause_resume(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader = app.create_reader().await;

    app.get("/api/jobs/status")
        .acting_as(&reader)
        .send()
        .await
        .assert_forbidden();

    app.get("/api/jobs/status").acting_as(&admin).send().await.assert_ok();

    app.get("/api/jobs/failed").acting_as(&admin).send().await.assert_ok();

    app.get("/api/jobs").acting_as(&admin).send().await.assert_ok();

    app.post("/api/jobs/queues/book-detected/pause")
        .acting_as(&admin)
        .send()
        .await
        .assert_ok();

    let paused: bool = sqlx::query_scalar("SELECT paused FROM queue_state WHERE queue = 'book-detected'")
        .fetch_one(&app.pool)
        .await
        .expect("query queue_state");
    assert!(paused);

    // Enqueue a job while paused; worker should NOT claim it.
    app.state
        .queue
        .enqueue(
            "book-detected",
            "book_detected",
            json!({ "file_path": "/tmp/nonexistent.epub" }),
            None,
            3,
        )
        .await
        .expect("enqueue");

    let ctx = JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
    };
    let worker = Worker::new(ctx.clone());
    let claimed_while_paused = worker
        .claim_next(&["book-detected".to_owned()])
        .await
        .expect("claim_next");
    assert!(claimed_while_paused.is_none(), "paused queue must not yield jobs");

    app.post("/api/jobs/queues/book-detected/resume")
        .acting_as(&admin)
        .send()
        .await
        .assert_ok();

    let claimed_after_resume = worker
        .claim_next(&["book-detected".to_owned()])
        .await
        .expect("claim_next after resume");
    assert!(claimed_after_resume.is_some());

    // Insert a failed_jobs row and verify POST /api/jobs/{id}/retry requeues it cleanly
    let failed_id: i64 = sqlx::query_scalar(
        "INSERT INTO failed_jobs (queue, job_type, payload, error, failed_at)
         VALUES ('book-detected', 'book_detected', $1, 'boom', now())
         RETURNING id",
    )
    .bind(json!({ "file_path": "/tmp/x.epub" }))
    .fetch_one(&app.pool)
    .await
    .expect("insert failed_jobs");

    app.post(format!("/api/jobs/{failed_id}/retry"))
        .acting_as(&admin)
        .send()
        .await
        .assert_ok();

    let remaining_failed: i64 = sqlx::query_scalar("SELECT count(*) FROM failed_jobs WHERE id = $1")
        .bind(failed_id)
        .fetch_one(&app.pool)
        .await
        .expect("count failed");
    assert_eq!(remaining_failed, 0);

    let queued_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'book-detected'")
        .fetch_one(&app.pool)
        .await
        .expect("count jobs");
    assert!(queued_cnt >= 1);
}

#[sqlx::test]
async fn queue_dedup_backoff_and_failed_jobs(pool: PgPool) {
    let app = TestApp::new(pool);
    let ctx = JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
    };
    let worker = Worker::new(ctx);

    // Dedup drops duplicate enqueue
    let first = app
        .state
        .queue
        .enqueue(
            "default",
            "unknown_failing_job",
            json!({ "user_id": 1, "book_id": "b1" }),
            Some("dedup-1"),
            2,
        )
        .await
        .expect("first enqueue");
    assert!(first.is_some());

    let second = app
        .state
        .queue
        .enqueue(
            "default",
            "unknown_failing_job",
            json!({ "user_id": 1, "book_id": "b1" }),
            Some("dedup-1"),
            2,
        )
        .await
        .expect("dup enqueue");
    assert!(second.is_none());

    // Attempt 1 fails -> backoff (reserved_at = NULL, attempts = 1, available_at > now())
    assert!(worker.process_one(&["default".to_owned()]).await.expect("attempt 1"));
    let (attempts, available_in_future): (i32, bool) =
        sqlx::query_as("SELECT attempts, available_at > now() FROM jobs WHERE id = $1")
            .bind(first.unwrap())
            .fetch_one(&app.pool)
            .await
            .expect("check backoff");
    assert_eq!(attempts, 1);
    assert!(available_in_future);

    // Fast-forward available_at for attempt 2 -> moves to failed_jobs
    sqlx::query("UPDATE jobs SET available_at = now() - interval '1 second' WHERE id = $1")
        .bind(first.unwrap())
        .execute(&app.pool)
        .await
        .expect("make job ready");
    assert!(worker.process_one(&["default".to_owned()]).await.expect("attempt 2"));

    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE id = $1")
        .bind(first.unwrap())
        .fetch_one(&app.pool)
        .await
        .expect("count jobs");
    assert_eq!(remaining, 0);

    let failed: i64 = sqlx::query_scalar("SELECT count(*) FROM failed_jobs WHERE queue = 'default'")
        .fetch_one(&app.pool)
        .await
        .expect("count failed");
    assert_eq!(failed, 1);
}

#[sqlx::test]
async fn stale_lock_reclamation_and_heartbeat(pool: PgPool) {
    let app = TestApp::new(pool);

    // Stale reservation (> 5m old) is reclaimed
    let stale_id: i64 = sqlx::query_scalar(
        "INSERT INTO jobs (queue, job_type, payload, reserved_at)
         VALUES ('default', 'progress_history_cleanup', '{}'::jsonb, now() - interval '10 minutes')
         RETURNING id",
    )
    .fetch_one(&app.pool)
    .await
    .expect("insert stale job");

    // Fresh reservation (< 5m old) is kept reserved
    let fresh_id: i64 = sqlx::query_scalar(
        "INSERT INTO jobs (queue, job_type, payload, reserved_at)
         VALUES ('default', 'progress_history_cleanup', '{}'::jsonb, now() - interval '30 seconds')
         RETURNING id",
    )
    .fetch_one(&app.pool)
    .await
    .expect("insert fresh job");

    let reclaimed = app
        .state
        .queue
        .reclaim_stale_reservations(Duration::from_secs(300))
        .await
        .expect("reclaim");
    assert_eq!(reclaimed, 1);

    let stale_reserved: bool = sqlx::query_scalar("SELECT reserved_at IS NOT NULL FROM jobs WHERE id = $1")
        .bind(stale_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    let fresh_reserved: bool = sqlx::query_scalar("SELECT reserved_at IS NOT NULL FROM jobs WHERE id = $1")
        .bind(fresh_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert!(!stale_reserved);
    assert!(fresh_reserved);
}

#[sqlx::test]
async fn scheduler_claims_slot_once_across_concurrent_instances(pool: PgPool) {
    let app = TestApp::new(pool);
    // 02:00:30 UTC matches the 02:00:00 UTC hardcover_sync daily cron slot
    let now = Utc.with_ymd_and_hms(2026, 12, 3, 2, 0, 30).unwrap();

    let (r1, r2) = tokio::join!(
        scheduler::tick_window(&app.pool, &app.state.queue, now, false),
        scheduler::tick_window(&app.pool, &app.state.queue, now, false),
    );
    let total = r1.expect("s1") + r2.expect("s2");
    // At 02:00:30 UTC, both `hardcover_sync` (02:00) and `hourly_maintenance` (02:00) are due;
    // across two concurrent schedulers, each slot must be claimed exactly once (total = 2).
    assert_eq!(
        total, 2,
        "each due task slot should be claimed once across concurrent schedulers"
    );

    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM scheduled_runs WHERE task = 'hardcover_sync'")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(runs, 1);

    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'hardcover-sync'")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(jobs, 1);
}
