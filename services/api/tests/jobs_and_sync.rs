mod common;

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use app::jobs::{BookDetectedJob, BookOrganizeJob, BookParseFileJob, CleanupOrphanedFilesJob, CleanupStaleInboxJob};
use app::queue::scheduler::{self, SchedulerState};
use app::queue::worker::Worker;
use app::queue::{JobContext, JobLease};
use app::watcher::inbox_watch::InboxReconciler;
use chrono::{TimeZone, Utc};
use common::TestApp;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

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
        lease: None,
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
        lease: None,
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

    let missed_slot = Utc.with_ymd_and_hms(2026, 12, 3, 2, 0, 0).unwrap();
    let runs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM scheduled_runs WHERE task = 'hardcover_sync' AND slot_at = $1")
            .bind(missed_slot)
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

#[sqlx::test]
async fn stale_worker_cannot_ack_or_clobber_reclaimed_job(pool: PgPool) {
    let app = TestApp::new(pool);
    let ctx = JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    let worker = Worker::new(ctx);

    let job_id = app
        .state
        .queue
        .enqueue("default", "progress_history_cleanup", json!({}), None, 3)
        .await
        .expect("enqueue")
        .expect("job id");

    let job_a = worker
        .claim_next(&["default".to_owned()])
        .await
        .expect("claim A")
        .expect("job A");
    let lease_a = job_a.lease_token.expect("lease A");
    assert_eq!(job_a.id, job_id);

    // Simulate worker A stalling beyond STALE_RESERVATION_AGE and reaper reclaiming the job.
    sqlx::query("UPDATE jobs SET reserved_at = now() - interval '10 minutes' WHERE id = $1")
        .bind(job_id)
        .execute(&app.pool)
        .await
        .expect("age reservation");

    let reclaimed = app
        .state
        .queue
        .reclaim_stale_reservations(Duration::from_secs(300))
        .await
        .expect("reclaim");
    assert_eq!(reclaimed, 1);

    // Worker B claims the job and receives a new lease token.
    let job_b = worker
        .claim_next(&["default".to_owned()])
        .await
        .expect("claim B")
        .expect("job B");
    let lease_b = job_b.lease_token.expect("lease B");
    assert_eq!(job_b.id, job_id);
    assert_ne!(lease_a, lease_b);

    // Stale worker A cannot heartbeat, retry, complete, or dead-letter worker B's reservation.
    assert!(!Worker::heartbeat_job(&app.pool, job_id, lease_a).await.unwrap());
    assert!(!Worker::retry_job(&app.pool, job_id, lease_a, 10.0).await.unwrap());
    assert!(!Worker::complete_job(&app.pool, job_id, lease_a).await.unwrap());
    assert!(
        !Worker::fail_job(&app.pool, &job_a, lease_a, "stale failure")
            .await
            .unwrap()
    );

    let failed_count: i64 = sqlx::query_scalar("SELECT count(*) FROM failed_jobs")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(failed_count, 0);

    // Worker B still owns the lease and can complete it.
    assert!(Worker::complete_job(&app.pool, job_id, lease_b).await.unwrap());
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
}

fn minimal_test_epub(title: &str, author: &str) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default();

        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();

        zip.start_file("META-INF/container.xml", deflated).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#,
        )
        .unwrap();

        zip.start_file("OEBPS/content.opf", deflated).unwrap();
        let opf = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/dc/elements/1.1/" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>{title}</dc:title>
    <dc:creator>{author}</dc:creator>
    <dc:language>en</dc:language>
  </metadata>
  <manifest/>
  <spine/>
</package>"#
        );
        zip.write_all(opf.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

#[sqlx::test(migrations = false)]
async fn existing_v1_database_upgrades_cleanly(pool: PgPool) {
    let temp_dir = std::env::temp_dir().join(format!("libris-mig-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).expect("create temp migrations dir");

    let src_v1 = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/0001_initial_schema.sql");
    std::fs::copy(&src_v1, temp_dir.join("0001_initial_schema.sql")).expect("copy 0001");

    let v1_migrator = sqlx::migrate::Migrator::new(temp_dir.as_path())
        .await
        .expect("load v1 migrator");
    v1_migrator.run(&pool).await.expect("apply v1 schema");

    let has_col_before: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM information_schema.columns
            WHERE table_schema = 'public' AND table_name = 'jobs' AND column_name = 'lease_token'
        )",
    )
    .fetch_one(&pool)
    .await
    .expect("check lease_token before upgrade");
    assert!(!has_col_before, "v1 schema must not have lease_token yet");

    app::db::run_migrations(&pool)
        .await
        .expect("upgrade existing v1 database to current migrations");

    let has_col_after: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM information_schema.columns
            WHERE table_schema = 'public' AND table_name = 'jobs' AND column_name = 'lease_token'
        )",
    )
    .fetch_one(&pool)
    .await
    .expect("check lease_token after upgrade");
    assert!(has_col_after, "forward migration must add jobs.lease_token");

    let has_pub_at: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM information_schema.columns
            WHERE table_schema = 'public' AND table_name = 'upload_registry' AND column_name = 'published_at'
        )",
    )
    .fetch_one(&pool)
    .await
    .expect("check upload_registry.published_at after upgrade");
    assert!(has_pub_at, "forward migration must add upload_registry.published_at");

    let lease = Uuid::new_v4();
    let inserted_lease: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO jobs (queue, job_type, payload, lease_token)
         VALUES ('default', 'progress_history_cleanup', '{}'::jsonb, $1)
         RETURNING lease_token",
    )
    .bind(lease)
    .fetch_one(&pool)
    .await
    .expect("insert job with lease_token");
    assert_eq!(inserted_lease, Some(lease));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[sqlx::test]
async fn worker_cancels_running_job_when_heartbeat_detects_lease_loss(pool: PgPool) {
    let app = TestApp::new(pool);
    let ctx = JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    let worker = Worker::new(ctx).with_heartbeat_interval(Duration::from_millis(25));

    let job_id = app
        .state
        .queue
        .enqueue("default", "progress_history_cleanup", json!({}), None, 3)
        .await
        .expect("enqueue")
        .expect("job_id");
    let job = worker
        .claim_next(&["default".to_owned()])
        .await
        .expect("claim")
        .expect("job");
    let lease_a = job.lease_token.expect("lease_a");

    let completed = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();

    let completed_c = Arc::clone(&completed);
    let dropped_c = Arc::clone(&dropped);

    let run_fut = worker.run_with_lease(job_id, lease_a, move |_job_ctx| async move {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _guard = DropFlag(dropped_c);
        let _ = started_tx.send(());
        std::future::pending::<()>().await;
        completed_c.store(true, Ordering::Release);
        Ok(())
    });

    let steal_fut = async {
        started_rx.await.expect("job started");
        sqlx::query("UPDATE jobs SET lease_token = $1 WHERE id = $2")
            .bind(Uuid::new_v4())
            .bind(job_id)
            .execute(&app.pool)
            .await
            .expect("steal lease");
    };

    let (run_res, _) = tokio::join!(tokio::time::timeout(Duration::from_secs(2), run_fut), steal_fut);
    let inner = run_res.expect("run_with_lease must cancel promptly on lease loss");
    assert!(inner.is_none(), "aborted job must return None");
    assert!(
        dropped.load(Ordering::Acquire),
        "cancelled handler future must be dropped"
    );
    assert!(
        !completed.load(Ordering::Acquire),
        "cancelled handler must not complete"
    );
}

#[sqlx::test]
async fn stale_lease_organizer_does_not_write_library_files(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    let epub_path = app.inbox_dir.join("stale-lease.epub");
    std::fs::write(&epub_path, minimal_test_epub("Stale Book", "Author")).expect("write epub");

    let book_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO books (id, status, title, author, created_by) VALUES ($1, 'review', 'Stale Book', 'Author', $2)",
    )
    .bind(book_id)
    .bind(admin.id)
    .execute(&app.pool)
    .await
    .expect("insert book");
    sqlx::query(
        "INSERT INTO book_files (book_id, format, original_name, inbox_path, file_size)
         VALUES ($1, 'epub', 'stale-lease.epub', $2, 100)",
    )
    .bind(book_id)
    .bind(epub_path.to_string_lossy().to_string())
    .execute(&app.pool)
    .await
    .expect("insert book_file");

    let job_id = app
        .state
        .queue
        .enqueue(
            "book-organize",
            "book_organize",
            json!({ "book_id": book_id.to_string(), "user_id": admin.id }),
            None,
            3,
        )
        .await
        .expect("enqueue")
        .expect("job_id");

    let worker = Worker::new(JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
        lease: None,
    });
    let claimed = worker
        .claim_next(&["book-organize".to_owned()])
        .await
        .expect("claim")
        .expect("job");
    let lease_a = claimed.lease_token.expect("lease_a");

    // Another worker reclaims and takes lease_b before organize runs.
    sqlx::query("UPDATE jobs SET lease_token = $1 WHERE id = $2")
        .bind(Uuid::new_v4())
        .bind(job_id)
        .execute(&app.pool)
        .await
        .expect("overwrite lease");

    let (_tx, rx) = tokio::sync::watch::channel(false);
    let stale_ctx = JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
        lease: Some(JobLease {
            job_id,
            lease_token: lease_a,
            lost: rx,
        }),
    };

    BookOrganizeJob {
        book_id: book_id.to_string(),
        user_id: Some(admin.id),
    }
    .handle(&stale_ctx)
    .await
    .expect("stale handle returns Ok(()) without publishing");

    assert_eq!(
        std::fs::read_dir(&app.library_dir).expect("read library_dir").count(),
        0,
        "stale worker must not write any files into library_dir"
    );
    let storage_path: Option<String> = sqlx::query_scalar("SELECT storage_path FROM book_files WHERE book_id = $1")
        .bind(book_id)
        .fetch_one(&app.pool)
        .await
        .expect("query storage_path");
    assert!(storage_path.is_none());
}

#[sqlx::test]
async fn watcher_reconciliation_does_not_resubmit_skipped_files(pool: PgPool) {
    let app = TestApp::new(pool);
    let _admin = app.create_admin().await;

    let valid_bytes = minimal_test_epub("Original", "Author");
    let orig_path = app.inbox_dir.join("original.epub");
    std::fs::write(&orig_path, &valid_bytes).expect("write original");

    let ctx = JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    BookDetectedJob {
        file_path: orig_path.to_string_lossy().to_string(),
    }
    .handle(&ctx)
    .await
    .expect("ingest original");

    // Clear any downstream parse job so we only observe book-detected queue behavior.
    sqlx::query("DELETE FROM jobs")
        .execute(&app.pool)
        .await
        .expect("clear jobs");

    let corrupt_path = app.inbox_dir.join("corrupt.epub");
    std::fs::write(&corrupt_path, b"not-a-valid-epub").expect("write corrupt");

    let dup_path = app.inbox_dir.join("duplicate.epub");
    std::fs::write(&dup_path, &valid_bytes).expect("write duplicate");

    let mut reconciler = InboxReconciler::default();
    reconciler.reconcile(&app.inbox_dir, &app.state.queue).await;
    reconciler
        .flush_ready(&app.state.queue, tokio::time::Instant::now())
        .await;

    let worker = Worker::new(ctx);
    let queues = vec!["book-detected".to_owned()];
    while worker.process_one(&queues).await.expect("process detected") {}

    assert!(corrupt_path.exists());
    assert!(dup_path.exists());

    // Subsequent reconciliations must NOT re-enqueue unchanged skipped files.
    for _ in 0..2 {
        reconciler.reconcile(&app.inbox_dir, &app.state.queue).await;
        reconciler
            .flush_ready(&app.state.queue, tokio::time::Instant::now())
            .await;
    }

    let queued_count: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'book-detected'")
        .fetch_one(&app.pool)
        .await
        .expect("count jobs");
    assert_eq!(queued_count, 0, "skipped files must not be resubmitted");

    // Replacing corrupt.epub with a new valid EPUB changes its fingerprint and must enqueue once.
    let new_bytes = minimal_test_epub("Replacement Valid Book", "New Author");
    std::fs::write(&corrupt_path, &new_bytes).expect("overwrite corrupt with valid");

    reconciler.reconcile(&app.inbox_dir, &app.state.queue).await;
    reconciler
        .flush_ready(&app.state.queue, tokio::time::Instant::now())
        .await;

    let queued_after_change: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'book-detected'")
        .fetch_one(&app.pool)
        .await
        .expect("count jobs after change");
    assert_eq!(queued_after_change, 1, "modified file must be enqueued once");

    while worker.process_one(&queues).await.expect("process new detected") {}
    let book_files_count: i64 = sqlx::query_scalar("SELECT count(*) FROM book_files")
        .fetch_one(&app.pool)
        .await
        .expect("count book_files");
    assert_eq!(book_files_count, 2);
}

#[sqlx::test]
async fn reclaim_stale_reservations_skips_locked_jobs(pool: PgPool) {
    let app = TestApp::new(pool);

    let locked_job_id: i64 = sqlx::query_scalar(
        "INSERT INTO jobs (queue, job_type, payload, reserved_at, lease_token)
         VALUES ('default', 'progress_history_cleanup', '{}'::jsonb, now() - interval '10 minutes', $1)
         RETURNING id",
    )
    .bind(Uuid::new_v4())
    .fetch_one(&app.pool)
    .await
    .expect("insert locked stale job");

    let unlocked_job_id: i64 = sqlx::query_scalar(
        "INSERT INTO jobs (queue, job_type, payload, reserved_at, lease_token)
         VALUES ('default', 'progress_history_cleanup', '{}'::jsonb, now() - interval '10 minutes', $1)
         RETURNING id",
    )
    .bind(Uuid::new_v4())
    .fetch_one(&app.pool)
    .await
    .expect("insert unlocked stale job");

    let mut lock_tx = app.pool.begin().await.expect("begin lock tx");
    sqlx::query("SELECT id FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(locked_job_id)
        .fetch_one(&mut *lock_tx)
        .await
        .expect("lock job row");

    let reclaimed = tokio::time::timeout(
        Duration::from_secs(1),
        app.state.queue.reclaim_stale_reservations(Duration::from_secs(300)),
    )
    .await
    .expect("reaper must not block on locked row")
    .expect("reclaim succeeds");
    assert_eq!(reclaimed, 1, "reaper must reclaim the unlocked stale job");

    let unlocked_reserved: bool = sqlx::query_scalar("SELECT reserved_at IS NOT NULL FROM jobs WHERE id = $1")
        .bind(unlocked_job_id)
        .fetch_one(&app.pool)
        .await
        .expect("query unlocked job");
    assert!(!unlocked_reserved);

    lock_tx.rollback().await.expect("rollback lock tx");

    let reclaimed_after = app
        .state
        .queue
        .reclaim_stale_reservations(Duration::from_secs(300))
        .await
        .expect("reclaim previously locked job");
    assert_eq!(reclaimed_after, 1);
}

#[sqlx::test]
async fn watcher_retries_replacement_epub_when_dedup_key_held_by_in_flight_job(pool: PgPool) {
    let app = TestApp::new(pool);
    let _admin = app.create_admin().await;

    let epub_path = app.inbox_dir.join("replaceable.epub");
    std::fs::write(&epub_path, b"corrupt-v1").expect("write corrupt v1");

    let mut reconciler = InboxReconciler::default();
    reconciler.reconcile(&app.inbox_dir, &app.state.queue).await;
    reconciler
        .flush_ready(&app.state.queue, tokio::time::Instant::now())
        .await;

    let worker = Worker::new(JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
        lease: None,
    });
    let queues = vec!["book-detected".to_owned()];

    // Simulate an in-flight worker claiming the old job (holding the dedup_key).
    let old_job = worker
        .claim_next(&queues)
        .await
        .expect("claim old")
        .expect("old job exists");
    let old_lease = old_job.lease_token.expect("old lease");

    // Replacement valid EPUB arrives at the exact same path while old_job is running.
    std::fs::write(&epub_path, minimal_test_epub("Replaced Book", "Author")).expect("write replacement epub");
    let t_replace = tokio::time::Instant::now();
    reconciler.mark_event(epub_path.clone(), t_replace);
    reconciler.reconcile(&app.inbox_dir, &app.state.queue).await;
    reconciler.flush_ready(&app.state.queue, t_replace).await;

    // Old job finishes (skipping the old corrupt bytes) and releases the dedup_key.
    assert!(Worker::complete_job(&app.pool, old_job.id, old_lease).await.unwrap());
    let book_files_before: i64 = sqlx::query_scalar("SELECT count(*) FROM book_files")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(book_files_before, 0);

    // After the retry delay, flush_ready must enqueue the replacement EPUB instead of suppressing it.
    let t1 = t_replace + Duration::from_secs(2);
    reconciler.reconcile(&app.inbox_dir, &app.state.queue).await;
    reconciler.flush_ready(&app.state.queue, t1).await;

    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'book-detected'")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(
        queued, 1,
        "replacement EPUB must be enqueued after old job releases dedup_key"
    );

    while worker.process_one(&queues).await.expect("process replacement") {}
    let book_files_after: i64 = sqlx::query_scalar("SELECT count(*) FROM book_files")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(book_files_after, 1, "replacement EPUB must be ingested");
}

fn minimal_test_epub_with_cover(title: &str, author: &str, cover_bytes: &[u8]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default();

        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();

        zip.start_file("META-INF/container.xml", deflated).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#,
        )
        .unwrap();

        zip.start_file("OEBPS/cover.jpg", deflated).unwrap();
        zip.write_all(cover_bytes).unwrap();

        zip.start_file("OEBPS/content.opf", deflated).unwrap();
        let opf = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/dc/elements/1.1/" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>{title}</dc:title>
    <dc:creator>{author}</dc:creator>
    <dc:language>en</dc:language>
    <meta name="cover" content="cover-image"/>
  </metadata>
  <manifest>
    <item id="cover-image" href="cover.jpg" media-type="image/jpeg"/>
  </manifest>
  <spine/>
</package>"#
        );
        zip.write_all(opf.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

#[sqlx::test]
async fn stale_lease_parse_job_does_not_overwrite_current_cover(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    let covers_dir = app.inbox_dir.join(".covers");
    std::fs::create_dir_all(&covers_dir).expect("create .covers");
    let book_id = Uuid::new_v4();
    let existing_cover = covers_dir.join(format!("{book_id}.jpg"));
    std::fs::write(&existing_cover, b"current-cover").expect("write current cover");

    let epub_path = app.inbox_dir.join("parse-cover-race.epub");
    std::fs::write(
        &epub_path,
        minimal_test_epub_with_cover("Cover Race", "Author", b"stale-embedded-cover"),
    )
    .expect("write epub");

    sqlx::query("INSERT INTO books (id, status, cover_path, created_by) VALUES ($1, 'inbox', $2, $3)")
        .bind(book_id)
        .bind(existing_cover.to_string_lossy().to_string())
        .bind(admin.id)
        .execute(&app.pool)
        .await
        .expect("insert book");
    sqlx::query(
        "INSERT INTO book_files (book_id, format, original_name, inbox_path, file_size)
         VALUES ($1, 'epub', 'parse-cover-race.epub', $2, 100)",
    )
    .bind(book_id)
    .bind(epub_path.to_string_lossy().to_string())
    .execute(&app.pool)
    .await
    .expect("insert book_file");

    let job_id = app
        .state
        .queue
        .enqueue(
            "book-parse-file",
            "book_parse_file",
            json!({
                "book_id": book_id.to_string(),
                "file_path": epub_path.to_string_lossy().to_string(),
                "user_id": admin.id
            }),
            None,
            3,
        )
        .await
        .expect("enqueue")
        .expect("job_id");

    let worker = Worker::new(JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
        lease: None,
    });
    let claimed = worker
        .claim_next(&["book-parse-file".to_owned()])
        .await
        .expect("claim")
        .expect("job");
    let lease_a = claimed.lease_token.expect("lease_a");

    // Another worker takes lease_b before stale worker finalizes.
    sqlx::query("UPDATE jobs SET lease_token = $1 WHERE id = $2")
        .bind(Uuid::new_v4())
        .bind(job_id)
        .execute(&app.pool)
        .await
        .expect("overwrite lease");

    let (_tx, rx) = tokio::sync::watch::channel(false);
    let stale_ctx = JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
        lease: Some(JobLease {
            job_id,
            lease_token: lease_a,
            lost: rx,
        }),
    };

    BookParseFileJob {
        book_id: book_id.to_string(),
        file_path: epub_path.to_string_lossy().to_string(),
        user_id: Some(admin.id),
    }
    .handle(&stale_ctx)
    .await
    .expect("stale parse job exits cleanly");

    assert_eq!(
        std::fs::read(&existing_cover).expect("read existing cover"),
        b"current-cover",
        "stale parse job must never overwrite current cover"
    );
    let db_cover: Option<String> = sqlx::query_scalar("SELECT cover_path FROM books WHERE id = $1")
        .bind(book_id)
        .fetch_one(&app.pool)
        .await
        .expect("query cover_path");
    assert_eq!(db_cover.as_deref(), Some(existing_cover.to_string_lossy().as_ref()));

    let leftover_tmps: Vec<_> = std::fs::read_dir(&covers_dir)
        .expect("read .covers")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftover_tmps.is_empty(), "stale attempt temp files must be cleaned up");
}

#[sqlx::test]
async fn scheduler_retains_daily_catch_up_until_pass_succeeds(pool: PgPool) {
    let app = TestApp::new(pool);
    let now = Utc.with_ymd_and_hms(2026, 12, 3, 8, 15, 0).unwrap();

    // Build a closed pool to simulate a transient startup DB failure.
    let closed_pool = app.pool.clone();
    let mut state = SchedulerState::new();
    assert!(state.catch_up_pending());

    // Simulate a separate closed pool using connect_lazy to an unused port.
    let dead_pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(100))
        .connect_lazy("postgres://postgres@127.0.0.1:1/libris")
        .expect("lazy dead pool");
    let first_err = state.step(&dead_pool, &app.state.queue, now).await;
    assert!(first_err.is_err());
    assert!(
        state.catch_up_pending(),
        "failed startup pass must retain 24h catch-up window"
    );

    let executed = state
        .step(&closed_pool, &app.state.queue, now)
        .await
        .expect("subsequent pass succeeds");
    assert!(executed >= 4, "daily catch-up tasks must run once DB recovers");
    assert!(!state.catch_up_pending());

    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM scheduled_runs WHERE task = 'hardcover_sync'")
        .fetch_one(&app.pool)
        .await
        .expect("count hardcover_sync runs");
    assert_eq!(runs, 1);
}

#[sqlx::test]
async fn cleanup_orphaned_files_and_stale_inbox_preserve_concurrently_organized_books(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    // Seed a real file in library_dir so CleanupOrphanedFilesJob does not skip empty root.
    let existing_epub = app.library_dir.join("real.epub");
    std::fs::write(&existing_epub, b"real-epub").expect("write real epub");

    // 1. Orphan cleanup race: book_file starts pointing to missing old.epub, then organizer moves it to real.epub.
    let book_live = Uuid::new_v4();
    sqlx::query("INSERT INTO books (id, status, title, created_by) VALUES ($1, 'organized', 'Live', $2)")
        .bind(book_live)
        .bind(admin.id)
        .execute(&app.pool)
        .await
        .unwrap();
    let missing_path = app.library_dir.join("old-missing.epub");
    let live_file_id: Uuid = sqlx::query_scalar(
        "INSERT INTO book_files (book_id, format, original_name, storage_path, file_size)
         VALUES ($1, 'epub', 'live.epub', $2, 10)
         RETURNING id",
    )
    .bind(book_live)
    .bind(missing_path.to_string_lossy().to_string())
    .fetch_one(&app.pool)
    .await
    .unwrap();

    // Truly orphaned row that should still be deleted.
    let book_dead = Uuid::new_v4();
    sqlx::query("INSERT INTO books (id, status, title, created_by) VALUES ($1, 'organized', 'Dead', $2)")
        .bind(book_dead)
        .bind(admin.id)
        .execute(&app.pool)
        .await
        .unwrap();
    let dead_file_id: Uuid = sqlx::query_scalar(
        "INSERT INTO book_files (book_id, format, original_name, storage_path, file_size)
         VALUES ($1, 'epub', 'dead.epub', $2, 10)
         RETURNING id",
    )
    .bind(book_dead)
    .bind(app.library_dir.join("truly-missing.epub").to_string_lossy().to_string())
    .fetch_one(&app.pool)
    .await
    .unwrap();

    let mut org_tx = app.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(book_live.to_string())
        .execute(&mut *org_tx)
        .await
        .unwrap();
    sqlx::query("UPDATE book_files SET storage_path = $1 WHERE id = $2")
        .bind(existing_epub.to_string_lossy().to_string())
        .bind(live_file_id)
        .execute(&mut *org_tx)
        .await
        .unwrap();

    let ctx = JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    let orphan_handle = tokio::spawn(async move { CleanupOrphanedFilesJob.handle(&ctx).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    org_tx.commit().await.unwrap();
    orphan_handle.await.unwrap().unwrap();

    let live_exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM book_files WHERE id = $1)")
        .bind(live_file_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    let dead_exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM book_files WHERE id = $1)")
        .bind(dead_file_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert!(live_exists, "concurrently updated book_file must NOT be deleted");
    assert!(!dead_exists, "truly orphaned book_file must be deleted");

    // 2. Stale inbox cleanup race: two 31-day-old inbox books, one promoted to organized while locked.
    let stale_book = Uuid::new_v4();
    let promoted_book = Uuid::new_v4();
    let stale_inbox = app.inbox_dir.join("stale-31d.epub");
    let promoted_inbox = app.inbox_dir.join("promoted-31d.epub");
    std::fs::write(&stale_inbox, b"stale").unwrap();
    std::fs::write(&promoted_inbox, b"promoted").unwrap();

    for (bid, path) in [(stale_book, &stale_inbox), (promoted_book, &promoted_inbox)] {
        sqlx::query("INSERT INTO books (id, status, title, created_by, updated_at) VALUES ($1, 'inbox', 'Old', $2, now() - interval '31 days')")
            .bind(bid)
            .bind(admin.id)
            .execute(&app.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO book_files (book_id, format, original_name, inbox_path, file_size) VALUES ($1, 'epub', 'old.epub', $2, 5)")
            .bind(bid)
            .bind(path.to_string_lossy().to_string())
            .execute(&app.pool)
            .await
            .unwrap();
    }

    let mut promo_tx = app.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(promoted_book.to_string())
        .execute(&mut *promo_tx)
        .await
        .unwrap();
    sqlx::query("UPDATE books SET status = 'organized', updated_at = now() WHERE id = $1")
        .bind(promoted_book)
        .execute(&mut *promo_tx)
        .await
        .unwrap();

    let ctx2 = JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    let stale_handle = tokio::spawn(async move { CleanupStaleInboxJob.handle(&ctx2).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    promo_tx.commit().await.unwrap();
    stale_handle.await.unwrap().unwrap();

    let stale_still_exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM books WHERE id = $1)")
        .bind(stale_book)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    let promoted_still_exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM books WHERE id = $1)")
        .bind(promoted_book)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert!(!stale_still_exists && !stale_inbox.exists());
    assert!(promoted_still_exists && promoted_inbox.exists());
}

#[sqlx::test]
async fn parse_job_aborts_without_publishing_when_organizer_moved_epub(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    let old_inbox = app.inbox_dir.join("moved-during-parse.epub");
    let new_storage = app.library_dir.join("moved-during-parse.epub");
    std::fs::write(
        &old_inbox,
        minimal_test_epub_with_cover("Stale Parse Title", "Old Author", b"old-cover"),
    )
    .unwrap();
    std::fs::write(&new_storage, b"organized-bytes").unwrap();

    let book_id = Uuid::new_v4();
    sqlx::query("INSERT INTO books (id, status, title, created_by) VALUES ($1, 'organized', 'Organized Title', $2)")
        .bind(book_id)
        .bind(admin.id)
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO book_files (book_id, format, original_name, storage_path, inbox_path, file_size)
         VALUES ($1, 'epub', 'moved.epub', $2, NULL, 15)",
    )
    .bind(book_id)
    .bind(new_storage.to_string_lossy().to_string())
    .execute(&app.pool)
    .await
    .unwrap();

    let ctx = JobContext {
        pool: app.pool.clone(),
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    BookParseFileJob {
        book_id: book_id.to_string(),
        file_path: old_inbox.to_string_lossy().to_string(),
        user_id: Some(admin.id),
    }
    .handle(&ctx)
    .await
    .expect("parse aborts cleanly when file moved");

    let (title, cover_path): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT title, cover_path FROM books WHERE id = $1")
            .bind(book_id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(title.as_deref(), Some("Organized Title"));
    assert!(cover_path.is_none());

    let candidate_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM book_metadata_candidates WHERE book_id = $1")
        .bind(book_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(candidate_cnt, 0);

    let fetch_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'book-fetch-metadata'")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(fetch_jobs, 0);

    let covers_dir = app.inbox_dir.join(".covers");
    if covers_dir.exists() {
        assert_eq!(std::fs::read_dir(&covers_dir).unwrap().count(), 0);
    }
}

#[sqlx::test]
async fn scheduler_restores_daily_catch_up_after_post_startup_outage(pool: PgPool) {
    let app = TestApp::new(pool);
    let mut state = SchedulerState::new();

    // 1. Startup pass at 01:00:00 UTC succeeds (hourly_maintenance runs; daily 02:00 tasks not due yet).
    let t_startup = Utc.with_ymd_and_hms(2026, 12, 3, 1, 0, 0).unwrap();
    state.step(&app.pool, &app.state.queue, t_startup).await.unwrap();
    assert!(!state.catch_up_pending());

    // 2. Post-startup outage across the 02:00:00 UTC daily slot.
    let dead_pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(100))
        .connect_lazy("postgres://postgres@127.0.0.1:1/libris")
        .unwrap();
    let t_outage = Utc.with_ymd_and_hms(2026, 12, 3, 2, 0, 30).unwrap();
    assert!(state.step(&dead_pool, &app.state.queue, t_outage).await.is_err());
    assert!(
        state.catch_up_pending(),
        "post-startup failure must restore 24h catch-up window"
    );

    // 3. Recovery at 02:10:00 UTC (outside 2m window) must catch up the missed 02:00:00 UTC slot.
    let t_recover = Utc.with_ymd_and_hms(2026, 12, 3, 2, 10, 0).unwrap();
    state.step(&app.pool, &app.state.queue, t_recover).await.unwrap();
    assert!(!state.catch_up_pending());

    let missed_slot = Utc.with_ymd_and_hms(2026, 12, 3, 2, 0, 0).unwrap();
    let runs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM scheduled_runs WHERE task = 'hardcover_sync' AND slot_at = $1")
            .bind(missed_slot)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(runs, 1);
}
