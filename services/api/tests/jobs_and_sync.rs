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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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

    let has_missing_since: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM information_schema.columns
            WHERE table_schema = 'public' AND table_name = 'book_files' AND column_name = 'missing_since'
        )",
    )
    .fetch_one(&pool)
    .await
    .expect("check book_files.missing_since after upgrade");
    assert!(has_missing_since, "forward migration must add book_files.missing_since");

    let has_inbox_files: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM information_schema.tables
            WHERE table_schema = 'public' AND table_name = 'inbox_files'
        )",
    )
    .fetch_one(&pool)
    .await
    .expect("check inbox_files after upgrade");
    assert!(has_inbox_files, "forward migration must add inbox_files table");

    let has_pending_cleanups: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM information_schema.tables
            WHERE table_schema = 'public' AND table_name = 'pending_file_cleanups'
        )",
    )
    .fetch_one(&pool)
    .await
    .expect("check pending_file_cleanups after upgrade");
    assert!(
        has_pending_cleanups,
        "forward migration must add pending_file_cleanups table"
    );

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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    BookDetectedJob {
        file_path: orig_path.to_string_lossy().to_string(),
        fingerprint: None,
        owner_user_id: None,
        upload_reg_id: None,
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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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
    let dead_missing: bool = sqlx::query_scalar("SELECT missing_since IS NOT NULL FROM book_files WHERE id = $1")
        .bind(dead_file_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert!(live_exists, "concurrently updated book_file must NOT be deleted");
    assert!(
        dead_missing,
        "missing book_file must be preserved and marked missing_since"
    );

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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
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

#[sqlx::test]
async fn worker_backs_off_on_transient_statement_timeout_and_recovers(pool: PgPool) {
    let app = TestApp::new(pool);

    // Enqueue a lightweight job.
    app.state
        .queue
        .enqueue("default", "progress_history_cleanup", json!({}), None, 3)
        .await
        .expect("enqueue");

    // Build a worker pool with a short statement_timeout so locking `jobs` triggers SQLSTATE 57014.
    let worker_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET statement_timeout = '50ms'").execute(conn).await?;
                Ok(())
            })
        })
        .connect_with((*app.pool.connect_options()).clone())
        .await
        .expect("create worker pool");

    let mut lock_tx = app.pool.begin().await.expect("begin lock tx");
    sqlx::query("LOCK TABLE jobs IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock_tx)
        .await
        .expect("lock jobs table");

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let worker = Worker::new(JobContext {
        pool: worker_pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    })
    .with_error_backoff(Duration::from_millis(25), Duration::from_millis(100));

    let worker_task = tokio::spawn(async move { worker.run(vec!["default".to_owned()], shutdown_rx).await });

    // Let the worker hit at least a couple of transient statement_timeout errors without exiting.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !worker_task.is_finished(),
        "worker must back off on transient statement_timeout instead of exiting"
    );

    // Release the table lock; worker should recover, complete the job, and then shut down cleanly.
    lock_tx.rollback().await.expect("release lock");

    let mut completed = false;
    for _ in 0..40 {
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs")
            .fetch_one(&app.pool)
            .await
            .unwrap();
        if remaining == 0 {
            completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(completed, "worker must recover and complete the job after lock release");

    let _ = shutdown_tx.send(true);
    let res = tokio::time::timeout(Duration::from_secs(5), worker_task)
        .await
        .expect("worker stops promptly")
        .expect("worker join");
    assert!(res.is_ok(), "worker must exit cleanly: {res:?}");
}

#[sqlx::test]
async fn listeners_do_not_starve_small_two_connection_pool(pool: PgPool) {
    use app::cache::RouteCache;
    use app::realtime::sse::{self, SseHub};

    let small_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(1))
        .connect_with((*pool.connect_options()).clone())
        .await
        .expect("create 2-connection pool");

    let cache = RouteCache::new(small_pool.clone());
    let cache_task = cache.spawn_listener();

    let sse_hub = SseHub::new();
    let sse_task = sse::spawn_pg_listener(small_pool.clone(), sse_hub);

    let mut worker_listener = app::db::connect_listener(&small_pool)
        .await
        .expect("connect worker listener");
    worker_listener.listen("libris_jobs").await.expect("listen libris_jobs");

    // Verify all 2 query-pool slots remain available for normal queries while 3 listeners are active.
    let (c1, c2) = tokio::join!(small_pool.acquire(), small_pool.acquire());
    let _c1 = c1.expect("first query connection must not be starved by listeners");
    let _c2 = c2.expect("second query connection must not be starved by listeners");
    drop(_c1);
    drop(_c2);

    // Verify NOTIFY delivery still works on the dedicated listener connection.
    sqlx::query("SELECT pg_notify('libris_jobs', 'default')")
        .execute(&small_pool)
        .await
        .expect("pg_notify");
    let notif = tokio::time::timeout(Duration::from_secs(2), worker_listener.recv())
        .await
        .expect("receive notify in time")
        .expect("listener recv");
    assert_eq!(notif.payload(), "default");

    cache_task.abort();
    sse_task.abort();
    let _ = cache_task.await;
    let _ = sse_task.await;
}

#[sqlx::test]
async fn reaper_archives_exhausted_jobs_and_claim_next_skips_exhausted(pool: PgPool) {
    let app = TestApp::new(pool);
    let ctx = JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    let worker = Worker::new(ctx);

    let job_id = app
        .state
        .queue
        .enqueue(
            "default",
            "progress_history_cleanup",
            json!({ "user_id": 1, "book_id": "crash-test" }),
            None,
            3,
        )
        .await
        .expect("enqueue")
        .expect("job_id");

    // Simulate 3 worker crashes (claim -> stale lease -> reclaim).
    for attempt in 1..=3 {
        let claimed = worker
            .claim_next(&["default".to_owned()])
            .await
            .expect("claim")
            .expect("job must be claimed");
        assert_eq!(claimed.id, job_id);
        assert_eq!(claimed.attempts, attempt);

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

        if attempt < 3 {
            let still_in_jobs: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM jobs WHERE id = $1)")
                .bind(job_id)
                .fetch_one(&app.pool)
                .await
                .unwrap();
            assert!(still_in_jobs, "job under max_attempts must remain in jobs");
        }
    }

    // After 3rd crash, job must be archived to failed_jobs and removed from jobs.
    let still_in_jobs: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM jobs WHERE id = $1)")
        .bind(job_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert!(!still_in_jobs, "exhausted job must be removed from jobs");

    let failed_count: i64 = sqlx::query_scalar("SELECT count(*) FROM failed_jobs WHERE queue = 'default'")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(failed_count, 1, "exhausted job must be archived in failed_jobs");

    // Defense in depth: claim_next must never claim an unreserved row with attempts >= max_attempts.
    sqlx::query(
        "INSERT INTO jobs (queue, job_type, payload, attempts, max_attempts)
         VALUES ('default', 'progress_history_cleanup', '{}'::jsonb, 3, 3)",
    )
    .execute(&app.pool)
    .await
    .expect("insert exhausted unreserved job");
    assert!(
        worker
            .claim_next(&["default".to_owned()])
            .await
            .expect("claim_next")
            .is_none(),
        "claim_next must skip rows with attempts >= max_attempts"
    );
}

#[sqlx::test]
async fn orphan_cleanup_preserves_records_during_subdirectory_outage_and_restores_on_recovery(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    // Seed another entry in library_dir so library_dir remains non-empty during subdirectory outage.
    std::fs::write(app.library_dir.join("other-visible.epub"), b"visible").unwrap();

    let sub_dir = app.library_dir.join("Author Subdir");
    let sub_dir_offline = app.temp_root.join("Author Subdir Offline");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let book_file = sub_dir.join("book.epub");
    std::fs::write(&book_file, b"organized-epub").unwrap();

    let book_id = Uuid::new_v4();
    sqlx::query("INSERT INTO books (id, status, title, created_by) VALUES ($1, 'organized', 'Outage Book', $2)")
        .bind(book_id)
        .bind(admin.id)
        .execute(&app.pool)
        .await
        .unwrap();
    let file_id: Uuid = sqlx::query_scalar(
        "INSERT INTO book_files (book_id, format, original_name, storage_path, file_size)
         VALUES ($1, 'epub', 'book.epub', $2, 14)
         RETURNING id",
    )
    .bind(book_id)
    .bind(book_file.to_string_lossy().to_string())
    .fetch_one(&app.pool)
    .await
    .unwrap();

    let ctx = JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };

    // Simulate temporary subdirectory unavailability while library_dir still has other entries.
    std::fs::rename(&sub_dir, &sub_dir_offline).unwrap();
    CleanupOrphanedFilesJob
        .handle(&ctx)
        .await
        .expect("cleanup during outage");

    let missing_since_during: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT missing_since FROM book_files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&app.pool)
            .await
            .expect("book_files row must be preserved during outage");
    assert!(missing_since_during.is_some(), "missing_since must be recorded");

    // Restore subdirectory and re-run cleanup: missing_since must clear and download must work.
    std::fs::rename(&sub_dir_offline, &sub_dir).unwrap();
    CleanupOrphanedFilesJob
        .handle(&ctx)
        .await
        .expect("cleanup after recovery");

    let missing_since_after: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT missing_since FROM book_files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert!(
        missing_since_after.is_none(),
        "missing_since must clear when storage returns"
    );

    let dl = app
        .get(format!("/api/library/{book_id}/download/{file_id}"))
        .acting_as(&admin)
        .send()
        .await;
    dl.assert_ok();
}

#[sqlx::test]
async fn failed_detection_is_tracked_durably_surfaced_in_inbox_and_recovered_when_cleared(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader = app.create_reader().await;

    let epub_path = app.inbox_dir.join("flaky-detect.epub");
    std::fs::write(&epub_path, minimal_test_epub("Flaky Detect", "Author")).expect("write epub");
    let canonical = std::fs::canonicalize(&epub_path).unwrap();
    let canonical_str = canonical.to_string_lossy().to_string();

    // Record uploader ownership via finalize_published_upload as upload handler does.
    let checksum = app::domain::epub::compute_sha256(&canonical).unwrap();
    let reg_id = app::db::repos::books::claim_upload_registration(
        &app.pool,
        &app.inbox_dir,
        &checksum,
        reader.id,
        "flaky-detect.epub",
    )
    .await
    .unwrap()
    .unwrap();
    let fp = app::db::repos::books::fingerprint_from_metadata(&std::fs::metadata(&canonical).unwrap());
    app::db::repos::books::finalize_published_upload(
        &app.pool,
        reg_id,
        &checksum,
        reader.id,
        "flaky-detect.epub",
        &canonical_str,
        Some(fp),
    )
    .await
    .unwrap();

    // Simulate exhausted retries via Worker::fail_job.

    let ctx = JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    let worker = Worker::new(ctx);
    let claimed = worker
        .claim_next(&["book-detected".to_owned()])
        .await
        .unwrap()
        .expect("claimed detection job");
    let lease = claimed.lease_token.unwrap();
    assert!(
        Worker::fail_job(&app.pool, &claimed, lease, "simulated transient storage outage")
            .await
            .unwrap()
    );

    // Durable inbox_files row must record status = 'failed' and owner.
    let (status, failed_job_id, owner_uid): (String, Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT status, failed_job_id, owner_user_id FROM inbox_files WHERE file_path = $1")
            .bind(&canonical_str)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert!(failed_job_id.is_some());
    assert_eq!(owner_uid, Some(reader.id));

    // GET /api/inbox surfaces failedFiles to uploader & admin without leaking full path.
    let inbox_resp = app.get("/api/inbox").acting_as(&reader).send().await;
    inbox_resp.assert_ok();
    let body = inbox_resp.json();
    let failed_files = body["failedFiles"].as_array().expect("failedFiles array");
    assert_eq!(failed_files.len(), 1);
    assert_eq!(failed_files[0]["filename"], "flaky-detect.epub");
    assert_eq!(failed_files[0]["error"], "simulated transient storage outage");

    // Reconciler does not re-queue while failed_job_id is still tracked.
    let mut reconciler = InboxReconciler::default();
    reconciler.reconcile(&app.inbox_dir, &app.state.queue).await;
    reconciler
        .flush_ready(&app.state.queue, tokio::time::Instant::now())
        .await;
    let queued_while_failed: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'book-detected'")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(queued_while_failed, 0);

    // If an admin forgets/clears the failed job while the EPUB remains on disk,
    // reconciliation detects failed_job_id IS NULL and re-queues detection.
    app::db::repos::jobs::forget_failed(&app.pool, failed_job_id.unwrap())
        .await
        .unwrap();
    let _ = admin;

    let mut fresh_reconciler = InboxReconciler::default();
    fresh_reconciler.reconcile(&app.inbox_dir, &app.state.queue).await;
    fresh_reconciler
        .flush_ready(&app.state.queue, tokio::time::Instant::now())
        .await;
    let queued_after_forget: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'book-detected'")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(queued_after_forget, 1, "cleared failed job must be re-queued from disk");
}

#[sqlx::test]
async fn hardcover_sync_reports_failures_reconciles_remote_read_id_and_reuses_client(pool: PgPool) {
    use std::sync::atomic::AtomicUsize;

    use app::domain::hardcover::HardcoverClient;
    use app::jobs::HardcoverSyncJob;
    use axum::{Json, Router, extract::State as AxumState, http::StatusCode, routing::post};

    #[derive(Clone)]
    struct MockHcState {
        mode: Arc<AtomicUsize>,
        insert_read_calls: Arc<AtomicUsize>,
        update_read_calls: Arc<AtomicUsize>,
    }

    async fn mock_graphql(
        AxumState(st): AxumState<MockHcState>,
        Json(body): Json<serde_json::Value>,
    ) -> (StatusCode, Json<serde_json::Value>) {
        let q = body["query"].as_str().unwrap_or("");
        let mode = st.mode.load(Ordering::Acquire);

        if q.contains("me { id username }") {
            if mode == 1 {
                return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": "down" })));
            }
            return (
                StatusCode::OK,
                Json(json!({ "data": { "me": [{ "id": 1, "username": "tester" }] } })),
            );
        }

        if q.contains("GetUserBooks") {
            return (
                StatusCode::OK,
                Json(json!({ "data": { "me": [{ "user_books": [] }] } })),
            );
        }

        if q.contains("UpsertUserBook(") {
            return (
                StatusCode::OK,
                Json(json!({ "data": { "insert_user_book": { "id": 777, "error": null } } })),
            );
        }

        if q.contains("GetUserBookLatestRead") {
            if mode == 3 {
                return (
                    StatusCode::OK,
                    Json(json!({
                        "data": {
                            "user_book_reads": [{
                                "id": 888,
                                "edition_id": 420,
                                "started_at": chrono::Utc::now().format("%Y-%m-%d").to_string(),
                                "finished_at": null,
                                "progress_pages": 100
                            }]
                        }
                    })),
                );
            }
            return (StatusCode::OK, Json(json!({ "data": { "user_book_reads": [] } })));
        }

        if q.contains("UpsertUserBookRead") {
            st.insert_read_calls.fetch_add(1, Ordering::AcqRel);
            if mode == 2 {
                return (StatusCode::BAD_GATEWAY, Json(json!({ "error": "read failed" })));
            }
            return (
                StatusCode::OK,
                Json(json!({ "data": { "insert_user_book_read": { "id": 555 } } })),
            );
        }

        if q.contains("UpdateUserBookRead") {
            st.update_read_calls.fetch_add(1, Ordering::AcqRel);
            return (
                StatusCode::OK,
                Json(json!({ "data": { "update_user_book_read": { "id": 888 } } })),
            );
        }

        (StatusCode::OK, Json(json!({ "data": {} })))
    }

    let mock_state = MockHcState {
        mode: Arc::new(AtomicUsize::new(1)),
        insert_read_calls: Arc::new(AtomicUsize::new(0)),
        update_read_calls: Arc::new(AtomicUsize::new(0)),
    };
    let router = Router::new()
        .route("/graphql", post(mock_graphql))
        .with_state(mock_state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let app = TestApp::new(pool);
    let user = app.create_reader().await;
    let sealed = app.state.keys.encrypt_secret("hc-secret-token").unwrap();
    sqlx::query(
        "INSERT INTO service_credentials (service, user_id, username, password_hash)
         VALUES ('hardcover', $1, 'tester', $2)",
    )
    .bind(user.id)
    .bind(sealed)
    .execute(&app.pool)
    .await
    .unwrap();

    let book_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO books (id, status, title, hardcover_book_id, hardcover_edition_id, page_count, created_by)
         VALUES ($1, 'organized', 'HC Book', 42, 420, 300, $2)",
    )
    .bind(book_id)
    .bind(user.id)
    .execute(&app.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO reading_progress (book_id, user_id, document, device, progress, percentage, timestamp)
         VALUES ($1, $2, 'doc', 'dev', '0.5', 0.5, 1)",
    )
    .bind(book_id)
    .bind(user.id)
    .execute(&app.pool)
    .await
    .unwrap();

    let hc = HardcoverClient::with_endpoint(format!("http://{addr}/graphql"));

    // Mode 1: verify_token returns 503 -> job must return Err (retryable), not Ok(()).
    let err1 = HardcoverSyncJob { user_id: Some(user.id) }
        .handle_with_client(&app.pool, &app.state.keys, &hc)
        .await
        .expect_err("retryable verify_token failure must fail job");
    assert!(err1.to_string().contains("incomplete"));

    // Mode 2: read mutation returns 502 -> job must return Err and must NOT mark last_status as synced.
    mock_state.mode.store(2, Ordering::Release);
    let err2 = HardcoverSyncJob { user_id: Some(user.id) }
        .handle_with_client(&app.pool, &app.state.keys, &hc)
        .await
        .expect_err("failed read mutation must fail job");
    assert!(err2.to_string().contains("incomplete"));
    let logged_status_after_fail: Option<String> =
        sqlx::query_scalar("SELECT last_status FROM hardcover_sync_log WHERE book_id = $1 AND user_id = $2")
            .bind(book_id)
            .bind(user.id)
            .fetch_optional(&app.pool)
            .await
            .unwrap()
            .flatten();
    assert!(
        logged_status_after_fail.is_none(),
        "failed read sync must not record last_status as synced"
    );

    // Mode 3: local hardcover_read_id is NULL, but remote already has read id 888 ->
    // sync must reconcile and call update_user_book_read instead of insert_user_book_read.
    let inserts_before = mock_state.insert_read_calls.load(Ordering::Acquire);
    mock_state.mode.store(3, Ordering::Release);
    HardcoverSyncJob { user_id: Some(user.id) }
        .handle_with_client(&app.pool, &app.state.keys, &hc)
        .await
        .expect("reconciled sync must succeed");
    assert_eq!(mock_state.insert_read_calls.load(Ordering::Acquire), inserts_before);
    assert_eq!(mock_state.update_read_calls.load(Ordering::Acquire), 1);

    let stored_read_id: Option<i32> =
        sqlx::query_scalar("SELECT hardcover_read_id FROM hardcover_sync_log WHERE book_id = $1 AND user_id = $2")
            .bind(book_id)
            .bind(user.id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(stored_read_id, Some(888));

    server.abort();
}

#[sqlx::test]
async fn worker_heartbeat_cancels_promptly_under_lock_and_release_active_lease_recovers(pool: PgPool) {
    let app = TestApp::new(pool);

    let job_id = app
        .state
        .queue
        .enqueue("default", "progress_history_cleanup", json!({}), None, 3)
        .await
        .unwrap()
        .unwrap();

    let worker = Worker::new(JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    })
    .with_heartbeat_interval(Duration::from_millis(20));

    let claimed = worker.claim_next(&["default".to_owned()]).await.unwrap().unwrap();
    let lease_token = claimed.lease_token.unwrap();
    let lease_handle = worker.active_lease_handle();
    lease_handle.set(job_id, lease_token);

    // Lock the job row so any in-flight heartbeat DB update blocks.
    let mut lock_tx = app.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(job_id)
        .fetch_one(&mut *lock_tx)
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let res = worker
        .run_with_lease(job_id, lease_token, |_ctx| async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            Ok(())
        })
        .await;
    assert!(res.is_some());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "run_with_lease must cancel/finish promptly even if heartbeat DB update was blocked"
    );
    lock_tx.rollback().await.unwrap();

    // release_active_lease must release the reserved job back to pending.
    lease_handle.release_active_lease().await;
    let reserved_after: bool = sqlx::query_scalar("SELECT reserved_at IS NOT NULL FROM jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert!(!reserved_after, "release_active_lease must release job back to pending");
}

#[sqlx::test]
async fn failed_detection_does_not_attribute_basename_or_reused_path_to_other_user(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let user_a = app.create_reader().await;
    let user_b = app.create_reader().await;

    // User A has an upload registration with basename "shared.epub" (no matching file at user B's path).
    let reg_a_checksum = "a".repeat(64);
    let _reg_a = app::db::repos::books::claim_upload_registration(
        &app.pool,
        &app.inbox_dir,
        &reg_a_checksum,
        user_a.id,
        "shared.epub",
    )
    .await
    .unwrap()
    .unwrap();

    // A different file with the same basename appears via watcher (no verified owner) and fails.
    let epub_path = app.inbox_dir.join("shared.epub");
    std::fs::write(&epub_path, b"not-a-valid-epub").unwrap();
    let canonical = std::fs::canonicalize(&epub_path).unwrap();
    let canonical_str = canonical.to_string_lossy().to_string();

    let mut reconciler = InboxReconciler::default();
    reconciler.reconcile(&app.inbox_dir, &app.state.queue).await;
    reconciler
        .flush_ready(&app.state.queue, tokio::time::Instant::now())
        .await;

    let worker = Worker::new(JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    });
    let claimed = worker.claim_next(&["book-detected".to_owned()]).await.unwrap().unwrap();
    let lease = claimed.lease_token.unwrap();
    assert!(
        Worker::fail_job(&app.pool, &claimed, lease, "corrupt epub")
            .await
            .unwrap()
    );

    // User A must NOT see the unowned failure; only admin sees it.
    let user_a_inbox = app.get("/api/inbox").acting_as(&user_a).send().await;
    user_a_inbox.assert_ok();
    assert_eq!(user_a_inbox.json()["failedFiles"].as_array().unwrap().len(), 0);

    let admin_inbox = app.get("/api/inbox").acting_as(&admin).send().await;
    admin_inbox.assert_ok();
    assert_eq!(admin_inbox.json()["failedFiles"].as_array().unwrap().len(), 1);

    // Now reuse the same path for a new file generation uploaded by User B -> previous owner (if any) must not stick,
    // and if a new unowned file replaces User B's failed file, User B must not see the new file's failure.
    sqlx::query("DELETE FROM failed_jobs").execute(&app.pool).await.unwrap();
    let epub_b = minimal_test_epub("User B Book", "Author B");
    std::fs::write(&epub_path, &epub_b).unwrap();
    let canonical_b = std::fs::canonicalize(&epub_path).unwrap();
    let checksum_b = app::domain::epub::compute_sha256(&canonical_b).unwrap();
    let fp_b = app::db::repos::books::fingerprint_from_metadata(&std::fs::metadata(&canonical_b).unwrap());
    let reg_b = app::db::repos::books::claim_upload_registration(
        &app.pool,
        &app.inbox_dir,
        &checksum_b,
        user_b.id,
        "shared.epub",
    )
    .await
    .unwrap()
    .unwrap();
    app::db::repos::books::finalize_published_upload(
        &app.pool,
        reg_b,
        &checksum_b,
        user_b.id,
        "shared.epub",
        &canonical_str,
        Some(fp_b),
    )
    .await
    .unwrap();

    // Replace the file at the same path with a new unowned generation (different size) and flush via watcher.
    std::fs::write(&epub_path, b"new-unowned-generation-with-different-size").unwrap();
    reconciler.mark_event(canonical.clone(), tokio::time::Instant::now());
    // Clear existing job so watcher can enqueue the new generation.
    sqlx::query("DELETE FROM jobs WHERE queue = 'book-detected'")
        .execute(&app.pool)
        .await
        .unwrap();
    reconciler
        .flush_ready(&app.state.queue, tokio::time::Instant::now())
        .await;

    let claimed_gen2 = worker.claim_next(&["book-detected".to_owned()]).await.unwrap().unwrap();
    let lease_gen2 = claimed_gen2.lease_token.unwrap();
    assert!(
        Worker::fail_job(&app.pool, &claimed_gen2, lease_gen2, "gen2 failed")
            .await
            .unwrap()
    );

    let user_b_inbox = app.get("/api/inbox").acting_as(&user_b).send().await;
    user_b_inbox.assert_ok();
    assert_eq!(
        user_b_inbox.json()["failedFiles"].as_array().unwrap().len(),
        0,
        "reused path must not inherit previous owner"
    );
}

#[sqlx::test]
async fn watcher_flush_does_not_overwrite_completed_detection_state(pool: PgPool) {
    let app = TestApp::new(pool);
    let epub_path = app.inbox_dir.join("invalid-watcher.epub");
    std::fs::write(&epub_path, b"not-an-epub").unwrap();
    let canonical = std::fs::canonicalize(&epub_path).unwrap();
    let canonical_str = canonical.to_string_lossy().to_string();

    let mut reconciler = InboxReconciler::default();
    reconciler.reconcile(&app.inbox_dir, &app.state.queue).await;
    reconciler
        .flush_ready(&app.state.queue, tokio::time::Instant::now())
        .await;

    // Detector runs and marks the file skipped.
    let worker = Worker::new(JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    });
    assert!(worker.process_one(&["book-detected".to_owned()]).await.unwrap());

    let status_after_detect: String = sqlx::query_scalar("SELECT status FROM inbox_files WHERE file_path = $1")
        .bind(&canonical_str)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(status_after_detect, "skipped");

    // Simulate a late watcher event for the exact same file generation.
    reconciler.mark_event(canonical.clone(), tokio::time::Instant::now());
    reconciler
        .flush_ready(&app.state.queue, tokio::time::Instant::now())
        .await;

    let status_after_flush: String = sqlx::query_scalar("SELECT status FROM inbox_files WHERE file_path = $1")
        .bind(&canonical_str)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(status_after_flush, "skipped");

    let jobs_count: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'book-detected'")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(jobs_count, 0, "skipped generation must not be re-queued");
}

#[sqlx::test]
async fn hardcover_sync_reread_and_unacknowledged_update_do_not_corrupt_reads_or_checkpoint(pool: PgPool) {
    use std::sync::atomic::AtomicUsize;

    use app::domain::hardcover::HardcoverClient;
    use app::jobs::HardcoverSyncJob;
    use axum::{Json, Router, extract::State as AxumState, http::StatusCode, routing::post};

    #[derive(Clone)]
    struct MockState {
        mode: Arc<AtomicUsize>,
        insert_calls: Arc<AtomicUsize>,
        update_calls: Arc<AtomicUsize>,
    }

    async fn mock_hc(
        AxumState(st): AxumState<MockState>,
        Json(body): Json<serde_json::Value>,
    ) -> (StatusCode, Json<serde_json::Value>) {
        let q = body["query"].as_str().unwrap_or("");
        let mode = st.mode.load(Ordering::Acquire);

        if q.contains("me { id username }") {
            return (
                StatusCode::OK,
                Json(json!({ "data": { "me": [{ "id": 1, "username": "tester" }] } })),
            );
        }
        if q.contains("GetUserBooks") {
            return (
                StatusCode::OK,
                Json(json!({
                    "data": {
                        "me": [{
                            "user_books": [{
                                "id": 777,
                                "book_id": 42,
                                "status_id": 2,
                                "user_book_reads": [{
                                    "id": 999,
                                    "edition_id": 420,
                                    "started_at": "2020-01-01",
                                    "finished_at": "2020-02-01",
                                    "progress_pages": 300
                                }]
                            }]
                        }]
                    }
                })),
            );
        }
        if q.contains("GetUserBookLatestRead") {
            let mut reads = vec![json!({
                "id": 999,
                "edition_id": 420,
                "started_at": "2020-01-01",
                "finished_at": "2020-02-01",
                "progress_pages": 300
            })];
            if st.insert_calls.load(Ordering::Acquire) > 0 {
                reads.insert(
                    0,
                    json!({
                        "id": 1001,
                        "edition_id": 420,
                        "started_at": null,
                        "finished_at": null,
                        "progress_pages": 60
                    }),
                );
            }
            return (StatusCode::OK, Json(json!({ "data": { "user_book_reads": reads } })));
        }
        if q.contains("UpsertUserBook(") {
            return (
                StatusCode::OK,
                Json(json!({ "data": { "insert_user_book": { "id": 777, "error": null } } })),
            );
        }
        if q.contains("UpsertUserBookRead") {
            st.insert_calls.fetch_add(1, Ordering::AcqRel);
            return (
                StatusCode::OK,
                Json(json!({ "data": { "insert_user_book_read": { "id": 1001 } } })),
            );
        }
        if q.contains("UpdateUserBookRead") {
            st.update_calls.fetch_add(1, Ordering::AcqRel);
            if mode == 1 {
                // Null mutation response -> must be treated as unacknowledged failure.
                return (
                    StatusCode::OK,
                    Json(json!({ "data": { "update_user_book_read": null } })),
                );
            }
            return (
                StatusCode::OK,
                Json(json!({ "data": { "update_user_book_read": { "id": 1001 } } })),
            );
        }
        (StatusCode::OK, Json(json!({ "data": {} })))
    }

    let st = MockState {
        mode: Arc::new(AtomicUsize::new(0)),
        insert_calls: Arc::new(AtomicUsize::new(0)),
        update_calls: Arc::new(AtomicUsize::new(0)),
    };
    let router = Router::new().route("/graphql", post(mock_hc)).with_state(st.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let app = TestApp::new(pool);
    let user = app.create_reader().await;
    let sealed = app.state.keys.encrypt_secret("hc-secret-token").unwrap();
    sqlx::query(
        "INSERT INTO service_credentials (service, user_id, username, password_hash)
         VALUES ('hardcover', $1, 'tester', $2)",
    )
    .bind(user.id)
    .bind(sealed)
    .execute(&app.pool)
    .await
    .unwrap();

    let book_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO books (id, status, title, hardcover_book_id, hardcover_edition_id, page_count, created_by)
         VALUES ($1, 'organized', 'Reread Book', 42, 420, 300, $2)",
    )
    .bind(book_id)
    .bind(user.id)
    .execute(&app.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO reading_progress (book_id, user_id, document, device, progress, percentage, timestamp)
         VALUES ($1, $2, 'doc', 'dev', '0.2', 0.2, 1)",
    )
    .bind(book_id)
    .bind(user.id)
    .execute(&app.pool)
    .await
    .unwrap();

    let hc = HardcoverClient::with_endpoint(format!("http://{addr}/graphql"));

    // Remote has only a completed historical read (999); sync must insert a new read (1001), not overwrite 999.
    HardcoverSyncJob { user_id: Some(user.id) }
        .handle_with_client(&app.pool, &app.state.keys, &hc)
        .await
        .expect("reread insert succeeds");
    assert_eq!(st.insert_calls.load(Ordering::Acquire), 1);
    assert_eq!(st.update_calls.load(Ordering::Acquire), 0);

    // Now advance local progress and have UpdateUserBookRead return null -> must fail & NOT checkpoint 0.6.
    sqlx::query("UPDATE reading_progress SET percentage = 0.6, timestamp = 2 WHERE book_id = $1 AND user_id = $2")
        .bind(book_id)
        .bind(user.id)
        .execute(&app.pool)
        .await
        .unwrap();
    st.mode.store(1, Ordering::Release);
    let err = HardcoverSyncJob { user_id: Some(user.id) }
        .handle_with_client(&app.pool, &app.state.keys, &hc)
        .await
        .expect_err("unacknowledged update must fail");
    assert!(err.to_string().contains("acknowledge"));

    let checkpoint_pct: f64 =
        sqlx::query_scalar("SELECT last_progress::float8 FROM hardcover_sync_log WHERE book_id = $1 AND user_id = $2")
            .bind(book_id)
            .bind(user.id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert!(
        (checkpoint_pct - 0.2).abs() < 0.001,
        "must keep previous checkpoint 0.2"
    );

    server.abort();
}

#[sqlx::test]
async fn pending_file_cleanup_reconciles_unreferenced_and_preserves_referenced_files(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let book_id = Uuid::new_v4();
    let book_dir = app.library_dir.join("Author").join("Book");
    std::fs::create_dir_all(&book_dir).unwrap();

    let unreferenced = book_dir.join("orphan.epub");
    let referenced = book_dir.join("kept.epub");
    std::fs::write(&unreferenced, b"orphan").unwrap();
    std::fs::write(&referenced, b"kept").unwrap();

    sqlx::query("INSERT INTO books (id, status, title, created_by) VALUES ($1, 'organized', 'Kept', $2)")
        .bind(book_id)
        .bind(admin.id)
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO book_files (book_id, format, original_name, storage_path, file_size)
         VALUES ($1, 'epub', 'kept.epub', $2, 4)",
    )
    .bind(book_id)
    .bind(referenced.to_string_lossy().to_string())
    .execute(&app.pool)
    .await
    .unwrap();

    app::jobs::maintenance::record_pending_file_cleanups(
        &app.pool,
        Some(book_id),
        &[unreferenced.clone(), referenced.clone()],
        true,
    )
    .await
    .unwrap();

    let cleaned = app::jobs::maintenance::reconcile_pending_file_cleanups(&app.pool, &app.inbox_dir, &app.library_dir)
        .await
        .unwrap();
    assert_eq!(cleaned, 1);
    assert!(!unreferenced.exists(), "unreferenced file must be removed");
    assert!(referenced.exists(), "DB-referenced file must be preserved");

    let remaining_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_file_cleanups")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(remaining_rows, 0);

    // Verify stale temp file cleanup removes old .tmp files.
    let stale_upload = app.inbox_dir.join(".upload-stale.tmp");
    std::fs::write(&stale_upload, b"stale").unwrap();
    let removed_tmp =
        app::jobs::maintenance::cleanup_stale_temp_files(&app.inbox_dir, &app.library_dir, Duration::from_secs(0))
            .await
            .unwrap();
    assert!(removed_tmp >= 1);
    assert!(!stale_upload.exists());
}
