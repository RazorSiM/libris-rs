mod common;

use std::io::Write;
use std::time::Duration;

use app::db::repos::books as books_repo;
use app::domain::epub::{compute_partial_md5, compute_sha256};
use app::domain::paths::organized_book_dir;
use app::jobs::book_organize::reconcile_uncertain_commit;
use app::jobs::{BookDetectedJob, BookOrganizeJob, CleanupStaleInboxJob};
use app::queue::JobContext;
use app::queue::scheduler;
use app::queue::worker::Worker;
use axum::body::Body;
use axum::http::{Request, header};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use common::TestApp;
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

fn minimal_epub(title: &str, author: &str) -> Vec<u8> {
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
    <dc:subject>Science Fiction</dc:subject>
    <dc:identifier>9780441172719</dc:identifier>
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

#[sqlx::test]
async fn book_cover_upload_serves_replacement_and_checks_ownership(pool: PgPool) {
    let app = TestApp::new(pool);
    let owner = app.create_reader().await;
    let viewer = app.create_reader().await;
    let book_id: Uuid = sqlx::query_scalar(
        "INSERT INTO books (created_by, title, status) VALUES ($1, 'Cover test', 'organized') RETURNING id",
    )
    .bind(owner.id)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    let book_url = format!("/api/library/{book_id}");
    let cover_url = format!("{book_url}/cover");
    let owner_cookie = app.session_cookie_for(&owner).await;
    let viewer_cookie = app.session_cookie_for(&viewer).await;
    let upload = |cookie: &str, image: &[u8]| {
        let mut body = b"--cover\r\nContent-Disposition: form-data; name=\"file\"; filename=\"cover\"\r\n\r\n".to_vec();
        body.extend_from_slice(image);
        body.extend_from_slice(b"\r\n--cover--\r\n");
        app.router.clone().oneshot(
            Request::put(cover_url.as_str())
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, "http://127.0.0.1:3000")
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=cover")
                .body(Body::from(body))
                .unwrap(),
        )
    };

    let png = STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/l2cAAAAASUVORK5CYII=")
        .unwrap();
    let gif = STANDARD
        .decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")
        .unwrap();
    assert_eq!(upload(&viewer_cookie, &png).await.unwrap().status(), 403);
    assert_eq!(upload(&owner_cookie, b"plain text").await.unwrap().status(), 400);
    assert_eq!(upload(&owner_cookie, &png).await.unwrap().status(), 200);
    let old_path = books_repo::fetch_book_cover_path(&app.pool, book_id)
        .await
        .unwrap()
        .unwrap();

    let first = app.get(&book_url).acting_as(&viewer).send().await.json();
    let first_url = first["coverPath"].as_str().unwrap();
    let response = app.get(first_url).acting_as(&viewer).send().await;
    response.assert_ok();
    assert_eq!(response.bytes, png);

    assert_eq!(upload(&owner_cookie, &gif).await.unwrap().status(), 200);
    let second = app.get(&book_url).acting_as(&viewer).send().await.json();
    let second_url = second["coverPath"].as_str().unwrap();
    assert_ne!(first_url, second_url);
    let response = app.get(second_url).acting_as(&viewer).send().await;
    response.assert_ok();
    assert_eq!(response.headers[header::CONTENT_TYPE], "image/gif");
    assert_eq!(response.bytes, gif);

    app::jobs::maintenance::reconcile_pending_file_cleanups(&app.pool, &app.inbox_dir, &app.library_dir)
        .await
        .unwrap();
    assert!(!std::path::Path::new(&old_path).exists());
}

#[sqlx::test]
async fn ingestion_pipeline_and_app_password_library_access(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader = app.create_reader().await;

    let epub_path = app.inbox_dir.join(format!("neuromancer-{}.epub", uuid::Uuid::new_v4()));
    std::fs::write(&epub_path, minimal_epub("Neuromancer", "William Gibson")).expect("write epub");

    app.state
        .queue
        .enqueue(
            "book-detected",
            "book_detected",
            json!({ "file_path": epub_path.to_string_lossy().to_string() }),
            None,
            3,
        )
        .await
        .expect("enqueue BookDetectedJob");

    let ctx = JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    let worker = Worker::new(ctx);
    let queues = vec![
        "book-detected".to_owned(),
        "book-parse-file".to_owned(),
        "book-fetch-metadata".to_owned(),
        "book-organize".to_owned(),
    ];
    while worker.process_one(&queues).await.expect("process job") {}

    let (book_id, status): (String, String) = sqlx::query_as(
        "SELECT id::text, status::text FROM books WHERE title = 'Neuromancer' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&app.pool)
    .await
    .expect("query book");
    assert_eq!(status, "review");

    // Non-owner reader cannot access admin's unapproved inbox book via library endpoints (IDOR check)
    app.get(format!("/api/library/{book_id}"))
        .acting_as(&reader)
        .send()
        .await
        .assert_not_found();
    app.get(format!("/api/library/{book_id}/cover"))
        .acting_as(&reader)
        .send()
        .await
        .assert_not_found();

    // Approve book as admin and run BookOrganizeJob
    app.post(format!("/api/books/{book_id}/approve"))
        .acting_as(&admin)
        .json(json!({
            "fields": {
                "title": { "source": "file", "value": "Neuromancer" },
                "author": { "source": "file", "value": "William Gibson" },
                "series": { "source": "manual", "value": "Sprawl" },
                "seriesIndex": { "source": "manual", "value": 1 }
            }
        }))
        .send()
        .await
        .assert_ok();

    while worker.process_one(&queues).await.expect("process organize") {}

    // Mint an App Password for reader and query /api/library
    let key_res = app
        .post("/api/app-passwords")
        .acting_as(&reader)
        .json(json!({ "name": "reader-app" }))
        .send()
        .await;
    key_res.assert_created();
    let token = key_res.json()["token"].as_str().unwrap().to_owned();

    let lib_res = app
        .get("/api/library?q=Neuromancer")
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await;
    lib_res.assert_ok();
    let lib_json = lib_res.json();
    assert_eq!(lib_json["pagination"]["total"], 1);
    assert_eq!(lib_json["data"][0]["title"], "Neuromancer");
    assert!(!lib_json["data"][0]["files"].as_array().unwrap().is_empty());

    // Series & reading status override
    app.get("/api/series/Sprawl")
        .acting_as(&reader)
        .send()
        .await
        .assert_ok();

    app.patch(format!("/api/library/{book_id}/reading-status"))
        .acting_as(&reader)
        .json(json!({ "status": "reading" }))
        .send()
        .await
        .assert_ok();

    app.get("/api/reading-status/counts")
        .acting_as(&reader)
        .send()
        .await
        .assert_ok()
        .assert_json(json!({ "reading": 1, "finished": 0, "unread": 0, "paused": 0 }));

    // Search suggest (title-prefix fast path & FTS fallback)
    let prefix_res = app.get("/api/search/suggest?q=neuro").acting_as(&reader).send().await;
    prefix_res.assert_ok();
    assert_eq!(prefix_res.json()["data"][0]["title"], "Neuromancer");

    let fts_res = app.get("/api/search/suggest?q=gibson").acting_as(&reader).send().await;
    fts_res.assert_ok();
    assert_eq!(fts_res.json()["data"][0]["title"], "Neuromancer");

    // Non-owner reader cannot delete admin's book
    app.delete(format!("/api/books/{book_id}"))
        .acting_as(&reader)
        .send()
        .await
        .assert_forbidden();
}

#[sqlx::test]
async fn organize_never_overwrites_same_prefix_books_or_existing_files(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    let id1 = Uuid::parse_str("11111111-0000-4000-8000-000000000001").unwrap();
    let id2 = Uuid::parse_str("11111111-0000-4000-8000-000000000002").unwrap();

    let epub1 = app.inbox_dir.join("dune-1.epub");
    let epub2 = app.inbox_dir.join("dune-2.epub");
    std::fs::write(&epub1, minimal_epub("Dune", "Frank Herbert")).expect("write epub1");
    std::fs::write(&epub2, minimal_epub("Dune Special", "Frank Herbert")).expect("write epub2");

    for (id, epub_path) in [(id1, &epub1), (id2, &epub2)] {
        sqlx::query("INSERT INTO books (id, status, title, author, created_by) VALUES ($1, 'review', 'Dune', 'Frank Herbert', $2)")
            .bind(id)
            .bind(admin.id)
            .execute(&app.pool)
            .await
            .expect("insert book");
        sqlx::query(
            "INSERT INTO book_files (book_id, format, original_name, inbox_path, file_size)
             VALUES ($1, 'epub', 'dune.epub', $2, 100)",
        )
        .bind(id)
        .bind(epub_path.to_string_lossy().to_string())
        .execute(&app.pool)
        .await
        .expect("insert book_file");
    }

    // Pre-create an unrelated sentinel file at the primary target filename for book 1.
    let dir1 = organized_book_dir(&app.library_dir, Some("Frank Herbert"), Some("Dune"), &id1.to_string());
    std::fs::create_dir_all(&dir1).expect("create dir1");
    let sentinel_path = dir1.join("Dune.epub");
    std::fs::write(&sentinel_path, b"unrelated-sentinel").expect("write sentinel");

    let ctx = JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };

    BookOrganizeJob {
        book_id: id1.to_string(),
        user_id: Some(admin.id),
    }
    .handle(&ctx)
    .await
    .expect("organize book 1");

    BookOrganizeJob {
        book_id: id2.to_string(),
        user_id: Some(admin.id),
    }
    .handle(&ctx)
    .await
    .expect("organize book 2");

    assert_eq!(
        std::fs::read(&sentinel_path).expect("read sentinel"),
        b"unrelated-sentinel",
        "existing file at Dune.epub must never be overwritten"
    );

    let path1: String = sqlx::query_scalar("SELECT storage_path FROM book_files WHERE book_id = $1")
        .bind(id1)
        .fetch_one(&app.pool)
        .await
        .expect("storage_path 1");
    let path2: String = sqlx::query_scalar("SELECT storage_path FROM book_files WHERE book_id = $1")
        .bind(id2)
        .fetch_one(&app.pool)
        .await
        .expect("storage_path 2");

    assert_ne!(path1, path2);
    assert_eq!(std::path::Path::new(&path1), dir1.join("Dune-1.epub"));
    assert!(std::path::Path::new(&path1).exists());
    assert!(std::path::Path::new(&path2).exists());

    // Concurrent re-organize of book 1 must keep DB hash & size consistent with the file on disk.
    let (r1, r2) = tokio::join!(
        BookOrganizeJob {
            book_id: id1.to_string(),
            user_id: Some(admin.id),
        }
        .handle(&ctx),
        BookOrganizeJob {
            book_id: id1.to_string(),
            user_id: Some(admin.id),
        }
        .handle(&ctx),
    );
    r1.expect("concurrent organize 1");
    r2.expect("concurrent organize 2");

    let (final_path, db_hash, db_size): (String, String, i64) =
        sqlx::query_as("SELECT storage_path, content_hash, file_size FROM book_files WHERE book_id = $1")
            .bind(id1)
            .fetch_one(&app.pool)
            .await
            .expect("query final book_file");
    let disk_path = std::path::Path::new(&final_path);
    let disk_hash = compute_partial_md5(disk_path).expect("disk hash");
    let disk_size = std::fs::metadata(disk_path).expect("disk meta").len() as i64;
    assert_eq!(db_hash, disk_hash);
    assert_eq!(db_size, disk_size);
}

#[sqlx::test]
async fn cancelled_upload_request_leaves_no_temp_files(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let cookie = app.session_cookie_for(&admin).await;

    let (chunk_sent_tx, chunk_sent_rx) = tokio::sync::oneshot::channel::<()>();
    let boundary = "----libris-cancel-boundary";
    let header_part = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"slow.epub\"\r\nContent-Type: application/epub+zip\r\n\r\nPK\x03\x04partial"
    );

    let stream = async_stream_body(header_part, chunk_sent_tx);
    let req = Request::builder()
        .method("POST")
        .uri("/api/inbox/upload")
        .header(header::COOKIE, cookie)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from_stream(stream))
        .expect("build upload request");

    let router = app.router.clone();
    let req_task = tokio::spawn(async move {
        let _ = router.oneshot(req).await;
    });

    chunk_sent_rx.await.expect("first chunk sent");
    // Wait until the upload handler creates the hidden temp file before cancelling.
    let mut observed_tmp = false;
    for _ in 0..200 {
        let has_tmp = std::fs::read_dir(&app.inbox_dir)
            .expect("read inbox")
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().starts_with(".upload-"));
        if has_tmp {
            observed_tmp = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        observed_tmp,
        "upload handler must create .upload-*.tmp before cancellation"
    );

    req_task.abort();
    let _ = req_task.await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let remaining: Vec<_> = std::fs::read_dir(&app.inbox_dir)
        .expect("read inbox after cancel")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        remaining.is_empty(),
        "cancelled upload must leave no temp or partial files, found: {remaining:?}"
    );
}

fn async_stream_body(
    first_chunk: String,
    chunk_sent_tx: tokio::sync::oneshot::Sender<()>,
) -> impl futures_util::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send + 'static {
    let mut tx_opt = Some(chunk_sent_tx);
    let mut sent = false;
    futures_util::stream::poll_fn(move |_cx| {
        if !sent {
            sent = true;
            if let Some(tx) = tx_opt.take() {
                let _ = tx.send(());
            }
            return std::task::Poll::Ready(Some(Ok(bytes::Bytes::from(first_chunk.clone()))));
        }
        std::task::Poll::Pending
    })
}

#[sqlx::test]
async fn reconcile_uncertain_commit_preserves_committed_and_cleans_rolled_back_files(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    let book_id = Uuid::new_v4();
    let book_dir = app.library_dir.join("uncertain-book");
    std::fs::create_dir_all(&book_dir).expect("create book_dir");

    let committed_epub = book_dir.join("committed.epub");
    let committed_cover = book_dir.join("committed.jpg");
    std::fs::write(&committed_epub, b"committed-epub").expect("write committed epub");
    std::fs::write(&committed_cover, b"committed-cover").expect("write committed cover");

    let uncommitted_epub = book_dir.join("uncommitted.epub");
    let uncommitted_cover = book_dir.join("uncommitted.jpg");
    std::fs::write(&uncommitted_epub, b"uncommitted-epub").expect("write uncommitted epub");
    std::fs::write(&uncommitted_cover, b"uncommitted-cover").expect("write uncommitted cover");

    sqlx::query(
        "INSERT INTO books (id, status, title, cover_path, created_by) VALUES ($1, 'organized', 'Test', $2, $3)",
    )
    .bind(book_id)
    .bind(committed_cover.to_string_lossy().to_string())
    .bind(admin.id)
    .execute(&app.pool)
    .await
    .expect("insert book");
    let file_id: Uuid = sqlx::query_scalar(
        "INSERT INTO book_files (book_id, format, original_name, storage_path, file_size)
         VALUES ($1, 'epub', 'committed.epub', $2, 14)
         RETURNING id",
    )
    .bind(book_id)
    .bind(committed_epub.to_string_lossy().to_string())
    .fetch_one(&app.pool)
    .await
    .expect("insert book_file");

    // 1. Committed files are preserved; rolled-back files are cleaned up.
    reconcile_uncertain_commit(
        &app.pool,
        book_id,
        file_id,
        &[
            committed_epub.clone(),
            committed_cover.clone(),
            uncommitted_epub.clone(),
            uncommitted_cover.clone(),
        ],
    )
    .await;

    assert!(committed_epub.exists(), "committed EPUB must be preserved");
    assert!(committed_cover.exists(), "committed cover must be preserved");
    assert!(!uncommitted_epub.exists(), "rolled-back EPUB must be removed");
    assert!(!uncommitted_cover.exists(), "rolled-back cover must be removed");

    // 2. When PostgreSQL is unreachable, uncertain-commit reconciliation preserves all files.
    app.pool.close().await;
    reconcile_uncertain_commit(
        &app.pool,
        book_id,
        file_id,
        &[committed_epub.clone(), committed_cover.clone()],
    )
    .await;
    assert!(
        committed_epub.exists() && committed_cover.exists(),
        "files must be preserved when database reconciliation fails"
    );
}

#[sqlx::test]
async fn reconcile_uncertain_commit_waits_for_in_flight_tx_before_deciding(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    let book_id = Uuid::new_v4();
    let book_dir = app.library_dir.join("in-flight-book");
    std::fs::create_dir_all(&book_dir).expect("create book_dir");

    let old_epub = book_dir.join("old.epub");
    let new_epub = book_dir.join("new.epub");
    let new_cover = book_dir.join("new.jpg");
    std::fs::write(&old_epub, b"old-epub").expect("write old epub");
    std::fs::write(&new_epub, b"new-epub").expect("write new epub");
    std::fs::write(&new_cover, b"new-cover").expect("write new cover");

    sqlx::query("INSERT INTO books (id, status, title, created_by) VALUES ($1, 'review', 'Test', $2)")
        .bind(book_id)
        .bind(admin.id)
        .execute(&app.pool)
        .await
        .expect("insert book");
    let file_id: Uuid = sqlx::query_scalar(
        "INSERT INTO book_files (book_id, format, original_name, storage_path, file_size)
         VALUES ($1, 'epub', 'old.epub', $2, 8)
         RETURNING id",
    )
    .bind(book_id)
    .bind(old_epub.to_string_lossy().to_string())
    .fetch_one(&app.pool)
    .await
    .expect("insert book_file");

    // 1. Writer holds advisory lock & updates rows, but has not committed yet.
    let mut writer_tx = app.pool.begin().await.expect("begin writer tx");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(book_id.to_string())
        .execute(&mut *writer_tx)
        .await
        .expect("acquire advisory lock");
    sqlx::query("UPDATE book_files SET storage_path = $1 WHERE id = $2")
        .bind(new_epub.to_string_lossy().to_string())
        .bind(file_id)
        .execute(&mut *writer_tx)
        .await
        .expect("update file in writer_tx");
    sqlx::query("UPDATE books SET status = 'organized', cover_path = $1 WHERE id = $2")
        .bind(new_cover.to_string_lossy().to_string())
        .bind(book_id)
        .execute(&mut *writer_tx)
        .await
        .expect("update book in writer_tx");

    let pool_clone = app.pool.clone();
    let paths_commit = vec![new_epub.clone(), new_cover.clone()];
    let rec_handle = tokio::spawn(async move {
        reconcile_uncertain_commit(&pool_clone, book_id, file_id, &paths_commit).await;
    });

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !rec_handle.is_finished(),
        "recovery must wait for the in-flight writer transaction"
    );
    assert!(new_epub.exists() && new_cover.exists());

    writer_tx.commit().await.expect("commit writer tx");
    rec_handle.await.expect("join recovery");
    assert!(
        new_epub.exists() && new_cover.exists(),
        "recovery must preserve files once the in-flight commit completes"
    );

    // 2. When writer_tx rolls back, recovery unblocks and cleans up the uncommitted files.
    let rolled_back_epub = book_dir.join("rolled-back.epub");
    let rolled_back_cover = book_dir.join("rolled-back.jpg");
    std::fs::write(&rolled_back_epub, b"rb-epub").expect("write rb epub");
    std::fs::write(&rolled_back_cover, b"rb-cover").expect("write rb cover");

    let mut rb_tx = app.pool.begin().await.expect("begin rb tx");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(book_id.to_string())
        .execute(&mut *rb_tx)
        .await
        .expect("acquire advisory lock 2");
    sqlx::query("UPDATE book_files SET storage_path = $1 WHERE id = $2")
        .bind(rolled_back_epub.to_string_lossy().to_string())
        .bind(file_id)
        .execute(&mut *rb_tx)
        .await
        .expect("update file in rb_tx");

    let pool_clone2 = app.pool.clone();
    let paths_rb = vec![rolled_back_epub.clone(), rolled_back_cover.clone()];
    let rec_handle2 = tokio::spawn(async move {
        reconcile_uncertain_commit(&pool_clone2, book_id, file_id, &paths_rb).await;
    });

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!rec_handle2.is_finished());

    rb_tx.rollback().await.expect("rollback rb_tx");
    rec_handle2.await.expect("join recovery 2");
    assert!(!rolled_back_epub.exists() && !rolled_back_cover.exists());
    assert!(new_epub.exists() && new_cover.exists());
}

#[sqlx::test]
async fn organize_aborts_cleanly_when_book_deleted_concurrently(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    let epub_path = app.inbox_dir.join("delete-race.epub");
    std::fs::write(&epub_path, minimal_epub("Delete Race", "Author")).expect("write epub");

    let book_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO books (id, status, title, author, created_by) VALUES ($1, 'review', 'Delete Race', 'Author', $2)",
    )
    .bind(book_id)
    .bind(admin.id)
    .execute(&app.pool)
    .await
    .expect("insert book");
    sqlx::query(
        "INSERT INTO book_files (book_id, format, original_name, inbox_path, file_size)
         VALUES ($1, 'epub', 'delete-race.epub', $2, 100)",
    )
    .bind(book_id)
    .bind(epub_path.to_string_lossy().to_string())
    .execute(&app.pool)
    .await
    .expect("insert book_file");

    // Case A: Delete holds the per-book advisory lock while BookOrganizeJob stages and blocks on Phase 2.
    let mut del_tx = app.pool.begin().await.expect("begin del_tx");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(book_id.to_string())
        .execute(&mut *del_tx)
        .await
        .expect("lock book_id in del_tx");
    sqlx::query("DELETE FROM books WHERE id = $1")
        .bind(book_id)
        .execute(&mut *del_tx)
        .await
        .expect("delete book in del_tx");

    let ctx = JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    let ctx_org = ctx.clone();
    let org_handle = tokio::spawn(async move {
        BookOrganizeJob {
            book_id: book_id.to_string(),
            user_id: Some(admin.id),
        }
        .handle(&ctx_org)
        .await
    });

    // Wait until Phase 1 stages `.organize-*.tmp`, proving Phase 2 is blocked on the advisory lock.
    let book_dir = organized_book_dir(
        &app.library_dir,
        Some("Author"),
        Some("Delete Race"),
        &book_id.to_string(),
    );
    let mut staged_seen = false;
    for _ in 0..100 {
        if let Ok(entries) = std::fs::read_dir(&book_dir)
            && entries
                .filter_map(Result::ok)
                .any(|e| e.file_name().to_string_lossy().starts_with(".organize-"))
        {
            staged_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        staged_seen,
        "BookOrganizeJob must stage before blocking on advisory lock"
    );
    assert!(!org_handle.is_finished(), "BookOrganizeJob must block on delete lock");

    del_tx.commit().await.expect("commit del_tx");
    org_handle
        .await
        .expect("join org")
        .expect("organize after concurrent delete exits cleanly");

    let has_epub_or_tmp = std::fs::read_dir(&book_dir).ok().is_some_and(|entries| {
        entries.filter_map(Result::ok).any(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.ends_with(".epub") || n.ends_with(".tmp")
        })
    });
    assert!(
        !has_epub_or_tmp,
        "deleted book must not leave orphaned EPUB or tmp files in library_dir"
    );

    // Case B: BookOrganizeJob holds the advisory lock and updates storage_path while delete waits.
    let book_id2 = Uuid::new_v4();
    sqlx::query("INSERT INTO books (id, status, title, author, created_by) VALUES ($1, 'review', 'Delete Race 2', 'Author', $2)")
        .bind(book_id2)
        .bind(admin.id)
        .execute(&app.pool)
        .await
        .expect("insert book 2");
    let file_id2: Uuid = sqlx::query_scalar(
        "INSERT INTO book_files (book_id, format, original_name, inbox_path, file_size)
         VALUES ($1, 'epub', 'delete-race-2.epub', $2, 100)
         RETURNING id",
    )
    .bind(book_id2)
    .bind(epub_path.to_string_lossy().to_string())
    .fetch_one(&app.pool)
    .await
    .expect("insert book_file 2");

    let mut org_tx = app.pool.begin().await.expect("begin org_tx");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(book_id2.to_string())
        .execute(&mut *org_tx)
        .await
        .expect("lock book_id2 in org_tx");
    let new_storage = app.library_dir.join("Author/Delete Race 2/Delete Race 2.epub");
    sqlx::query("UPDATE book_files SET storage_path = $1, inbox_path = NULL WHERE id = $2")
        .bind(new_storage.to_string_lossy().to_string())
        .bind(file_id2)
        .execute(&mut *org_tx)
        .await
        .expect("update storage_path in org_tx");

    let pool_del = app.pool.clone();
    let del_handle = tokio::spawn(async move { books_repo::delete_book_and_collect_paths(&pool_del, book_id2).await });

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!del_handle.is_finished(), "delete must block on book advisory lock");

    org_tx.commit().await.expect("commit org_tx");
    let collected = del_handle
        .await
        .expect("join del")
        .expect("delete succeeds after org_tx commits");
    assert_eq!(collected, vec![new_storage.to_string_lossy().to_string()]);
}

#[sqlx::test]
async fn non_admin_upload_records_owner_before_detection_even_without_enqueue(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader = app.create_reader().await;

    let epub_bytes = minimal_epub("Reader Upload", "Some Author");
    let epub_path = app.inbox_dir.join("reader-upload.epub");
    std::fs::write(&epub_path, &epub_bytes).expect("write epub");
    let checksum = compute_sha256(&epub_path).expect("sha256");

    let reg_id =
        books_repo::claim_upload_registration(&app.pool, &app.inbox_dir, &checksum, reader.id, "reader-upload.epub")
            .await
            .expect("claim registration")
            .expect("registration id");

    // Duplicate upload attempt must be rejected while registration is active.
    assert!(
        books_repo::claim_upload_registration(&app.pool, &app.inbox_dir, &checksum, admin.id, "dup.epub")
            .await
            .expect("dup claim")
            .is_none()
    );

    // Simulate watcher running BookDetectedJob after an interrupted HTTP handler never called enqueue.
    let ctx = JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    BookDetectedJob {
        file_path: epub_path.to_string_lossy().to_string(),
        fingerprint: None,
        owner_user_id: None,
        upload_reg_id: None,
    }
    .handle(&ctx)
    .await
    .expect("detect book");

    let created_by: i64 = sqlx::query_scalar("SELECT created_by FROM books LIMIT 1")
        .fetch_one(&app.pool)
        .await
        .expect("query created_by");
    assert_eq!(
        created_by, reader.id,
        "book must be owned by uploader, not fallback admin"
    );
    assert_ne!(created_by, admin.id);

    let reg_remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM upload_registry WHERE id = $1")
        .bind(reg_id)
        .fetch_one(&app.pool)
        .await
        .expect("count remaining reg");
    assert_eq!(reg_remaining, 0);

    // Unregistering a failed upload frees the checksum for retry.
    let epub2_bytes = minimal_epub("Retryable Upload", "Author");
    let epub2_path = app.inbox_dir.join("retryable.epub");
    std::fs::write(&epub2_path, &epub2_bytes).expect("write epub2");
    let checksum2 = compute_sha256(&epub2_path).expect("sha256 2");
    let reg2 =
        books_repo::claim_upload_registration(&app.pool, &app.inbox_dir, &checksum2, reader.id, "retryable.epub")
            .await
            .expect("claim 2")
            .expect("reg2");
    books_repo::unregister_upload(&app.pool, reg2)
        .await
        .expect("unregister 2");
    assert!(
        books_repo::claim_upload_registration(&app.pool, &app.inbox_dir, &checksum2, reader.id, "retryable.epub")
            .await
            .expect("reclaim 2")
            .is_some()
    );
}

#[sqlx::test]
async fn organize_discards_stale_cover_url_when_snapshot_changes(pool: PgPool) {
    use axum::routing::get;

    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    let epub_path = app.inbox_dir.join("cover-race.epub");
    std::fs::write(&epub_path, minimal_epub("Cover Race", "Author")).expect("write epub");

    let book_id = Uuid::new_v4();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock cover server");
    let port = listener.local_addr().expect("local_addr").port();
    let old_url = format!("http://127.0.0.1:{port}/old.jpg");
    let new_url = format!("http://127.0.0.1:{port}/new.jpg");

    sqlx::query("INSERT INTO books (id, status, title, author, cover_url, created_by) VALUES ($1, 'review', 'Cover Race', 'Author', $2, $3)")
        .bind(book_id)
        .bind(&old_url)
        .bind(admin.id)
        .execute(&app.pool)
        .await
        .expect("insert book");
    sqlx::query(
        "INSERT INTO book_files (book_id, format, original_name, inbox_path, file_size)
         VALUES ($1, 'epub', 'cover-race.epub', $2, 100)",
    )
    .bind(book_id)
    .bind(epub_path.to_string_lossy().to_string())
    .execute(&app.pool)
    .await
    .expect("insert book_file");

    let pool_srv = app.pool.clone();
    let new_url_srv = new_url.clone();
    let cover_router = axum::Router::new()
        .route(
            "/old.jpg",
            get(move || {
                let pool_srv = pool_srv.clone();
                let new_url_srv = new_url_srv.clone();
                async move {
                    // Simulate a concurrent metadata edit changing cover_url while /old.jpg is fetched.
                    sqlx::query(
                        "UPDATE books SET cover_url = $1, updated_at = now() + interval '1 second' WHERE id = $2",
                    )
                    .bind(&new_url_srv)
                    .bind(book_id)
                    .execute(&pool_srv)
                    .await
                    .expect("update cover_url");
                    let mut body = vec![0xFF, 0xD8, 0xFF, 0xE0];
                    body.extend_from_slice(b"old-cover-bytes");
                    ([(axum::http::header::CONTENT_TYPE, "image/jpeg")], body)
                }
            }),
        )
        .route(
            "/new.jpg",
            get(|| async {
                let mut body = vec![0xFF, 0xD8, 0xFF, 0xE0];
                body.extend_from_slice(b"new-cover-bytes");
                ([(axum::http::header::CONTENT_TYPE, "image/jpeg")], body)
            }),
        );

    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, cover_router).await;
    });

    let mut cfg = (*app.state.config).clone();
    cfg.cover_fetch_allowlist = format!("http://127.0.0.1:{port}");
    let ctx = JobContext {
        pool: app.pool.clone(),
        config: cfg,
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };

    BookOrganizeJob {
        book_id: book_id.to_string(),
        user_id: Some(admin.id),
    }
    .handle(&ctx)
    .await
    .expect("organize retries with new snapshot cover_url");

    srv_task.abort();

    let cover_path: String = sqlx::query_scalar("SELECT cover_path FROM books WHERE id = $1")
        .bind(book_id)
        .fetch_one(&app.pool)
        .await
        .expect("query cover_path");
    let cover_bytes = std::fs::read(&cover_path).expect("read organized cover");
    assert!(
        cover_bytes.ends_with(b"new-cover-bytes"),
        "organized cover must come from the updated snapshot URL, not the stale cover_url"
    );
}

#[sqlx::test]
async fn maintenance_preserves_published_upload_owner_and_expires_unpublished_reservations(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader = app.create_reader().await;

    // Upload A: published > 1h ago (waiting in a paused/backlogged detection queue).
    let epub_a = app.inbox_dir.join("published-old.epub");
    std::fs::write(&epub_a, minimal_epub("Published Old", "Author")).expect("write epub A");
    let checksum_a = compute_sha256(&epub_a).expect("sha256 A");
    let reg_a =
        books_repo::claim_upload_registration(&app.pool, &app.inbox_dir, &checksum_a, reader.id, "published-old.epub")
            .await
            .expect("claim A")
            .expect("reg_a");
    books_repo::mark_upload_published(&app.pool, reg_a, "published-old.epub")
        .await
        .expect("mark A published");
    sqlx::query("UPDATE upload_registry SET created_at = now() - interval '2 hours', published_at = now() - interval '2 hours' WHERE id = $1")
        .bind(reg_a)
        .execute(&app.pool)
        .await
        .expect("backdate A");

    // Upload B: abandoned unpublished reservation > 1h ago.
    let reg_b = books_repo::claim_upload_registration(
        &app.pool,
        &app.inbox_dir,
        "unpublished-dead-checksum",
        reader.id,
        "abandoned.epub",
    )
    .await
    .expect("claim B")
    .expect("reg_b");
    sqlx::query("UPDATE upload_registry SET created_at = now() - interval '2 hours' WHERE id = $1")
        .bind(reg_b)
        .execute(&app.pool)
        .await
        .expect("backdate B");

    // Run both hourly_maintenance (via scheduler) and CleanupStaleInboxJob.
    let now = chrono::Utc::now();
    scheduler::tick_window(&app.pool, &app.state.queue, now, true)
        .await
        .expect("scheduler tick");
    let ctx = JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    CleanupStaleInboxJob.handle(&ctx).await.expect("cleanup stale inbox");

    let a_exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM upload_registry WHERE id = $1)")
        .bind(reg_a)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    let b_exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM upload_registry WHERE id = $1)")
        .bind(reg_b)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert!(a_exists, "published upload ownership must survive maintenance");
    assert!(!b_exists, "abandoned unpublished reservation must expire");

    // Detection later consumes reg_a and assigns ownership to reader (not admin).
    BookDetectedJob {
        file_path: epub_a.to_string_lossy().to_string(),
        fingerprint: None,
        owner_user_id: None,
        upload_reg_id: None,
    }
    .handle(&ctx)
    .await
    .expect("detect published upload");

    let owner: i64 = sqlx::query_scalar("SELECT created_by FROM books LIMIT 1")
        .fetch_one(&app.pool)
        .await
        .expect("query owner");
    assert_eq!(owner, reader.id);
    assert_ne!(owner, admin.id);
}

#[sqlx::test]
async fn upload_finalization_is_atomic_with_detection_enqueue(pool: PgPool) {
    let app = TestApp::new(pool);
    let reader = app.create_reader().await;

    // 1. Missing registration ID must fail atomically and NOT enqueue book_detected.
    let missing_id = Uuid::new_v4();
    let err = books_repo::finalize_published_upload(
        &app.pool,
        missing_id,
        "missing-checksum",
        reader.id,
        "missing.epub",
        "/tmp/missing.epub",
        None,
    )
    .await
    .expect_err("missing registration must fail finalization");
    assert!(err.to_string().contains("missing"));
    let jobs_after_fail: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'book-detected'")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(jobs_after_fail, 0, "failed finalization must not enqueue job");

    // 2. Valid registration sets published_at and enqueues book_detected in one tx.
    let epub_bytes = minimal_epub("Atomic Finalize", "Author");
    let epub_path = app.inbox_dir.join("atomic.epub");
    std::fs::write(&epub_path, &epub_bytes).expect("write epub");
    let checksum = compute_sha256(&epub_path).expect("sha256");

    let reg_id = books_repo::claim_upload_registration(&app.pool, &app.inbox_dir, &checksum, reader.id, "atomic.epub")
        .await
        .expect("claim")
        .expect("reg_id");
    books_repo::finalize_published_upload(
        &app.pool,
        reg_id,
        &checksum,
        reader.id,
        "atomic.epub",
        &epub_path.to_string_lossy(),
        None,
    )
    .await
    .expect("finalize succeeds");

    let published_at_set: bool =
        sqlx::query_scalar("SELECT published_at IS NOT NULL FROM upload_registry WHERE id = $1")
            .bind(reg_id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert!(published_at_set, "published_at must be recorded");
    let jobs_after_ok: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'book-detected'")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(jobs_after_ok, 1, "book_detected job must be enqueued");
}

#[sqlx::test]
async fn reconcile_heals_unpublished_reservation_when_epub_exists_on_disk(pool: PgPool) {
    use app::jobs::CleanupStaleUploadsJob;

    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader = app.create_reader().await;

    // Simulate EPUB written to disk with a deduplicated filename while published_at remained NULL > 1h.
    let epub_on_disk = app.inbox_dir.join("reader-book-1.epub");
    std::fs::write(&epub_on_disk, minimal_epub("Disk Healed", "Author")).expect("write epub");
    let checksum = compute_sha256(&epub_on_disk).expect("sha256");

    let reg_id =
        books_repo::claim_upload_registration(&app.pool, &app.inbox_dir, &checksum, reader.id, "reader-book.epub")
            .await
            .expect("claim")
            .expect("reg_id");
    sqlx::query("UPDATE upload_registry SET created_at = now() - interval '2 hours' WHERE id = $1")
        .bind(reg_id)
        .execute(&app.pool)
        .await
        .expect("backdate reg");

    // Another user trying to claim the same checksum must NOT delete the stale row and steal ownership.
    let steal_attempt =
        books_repo::claim_upload_registration(&app.pool, &app.inbox_dir, &checksum, admin.id, "stolen.epub")
            .await
            .expect("claim attempt");
    assert!(
        steal_attempt.is_none(),
        "existing file on disk must block duplicate claim"
    );

    let healed_owner: i64 = sqlx::query_scalar("SELECT user_id FROM upload_registry WHERE id = $1")
        .bind(reg_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(healed_owner, reader.id);

    // Also verify CleanupStaleUploadsJob heals an unhealed stale reservation on disk and expires missing ones.
    let epub2_on_disk = app.inbox_dir.join("healed-by-job.epub");
    std::fs::write(&epub2_on_disk, minimal_epub("Healed By Job", "Author")).expect("write epub2");
    let checksum2 = compute_sha256(&epub2_on_disk).expect("sha256 2");
    let reg2 =
        books_repo::claim_upload_registration(&app.pool, &app.inbox_dir, &checksum2, reader.id, "healed-by-job.epub")
            .await
            .expect("claim 2")
            .expect("reg2");
    let reg_missing = books_repo::claim_upload_registration(
        &app.pool,
        &app.inbox_dir,
        "missing-from-disk-checksum",
        reader.id,
        "missing.epub",
    )
    .await
    .expect("claim missing")
    .expect("reg_missing");
    sqlx::query("UPDATE upload_registry SET created_at = now() - interval '2 hours' WHERE id IN ($1, $2)")
        .bind(reg2)
        .bind(reg_missing)
        .execute(&app.pool)
        .await
        .expect("backdate");

    let ctx = JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    CleanupStaleUploadsJob
        .handle(&ctx)
        .await
        .expect("cleanup stale uploads");

    let reg2_pub: Option<bool> =
        sqlx::query_scalar("SELECT published_at IS NOT NULL FROM upload_registry WHERE id = $1")
            .bind(reg2)
            .fetch_optional(&app.pool)
            .await
            .unwrap();
    assert_eq!(reg2_pub, Some(true), "file on disk must heal reservation");

    let missing_exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM upload_registry WHERE id = $1)")
        .bind(reg_missing)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert!(!missing_exists, "missing file reservation must expire");
}

#[sqlx::test]
async fn upload_finalization_succeeds_idempotently_when_detection_ingested_first(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader = app.create_reader().await;

    let epub_path = app.inbox_dir.join("race-first.epub");
    std::fs::write(&epub_path, minimal_epub("Race First", "Author")).expect("write epub");
    let checksum = compute_sha256(&epub_path).expect("sha256");

    let reg_id =
        books_repo::claim_upload_registration(&app.pool, &app.inbox_dir, &checksum, reader.id, "race-first.epub")
            .await
            .expect("claim")
            .expect("reg_id");

    // Watcher runs BookDetectedJob before HTTP upload finalization runs.
    let ctx = JobContext {
        pool: app.pool.clone(),
        config: (*app.state.config).clone(),
        keys: (*app.state.keys).clone(),
        queue: app.state.queue.clone(),
        lease: None,
    };
    BookDetectedJob {
        file_path: epub_path.to_string_lossy().to_string(),
        fingerprint: None,
        owner_user_id: None,
        upload_reg_id: None,
    }
    .handle(&ctx)
    .await
    .expect("detect book first");

    // Matching uploader finalization must succeed idempotently.
    books_repo::finalize_published_upload(
        &app.pool,
        reg_id,
        &checksum,
        reader.id,
        "race-first.epub",
        &epub_path.to_string_lossy(),
        None,
    )
    .await
    .expect("idempotent finalization must succeed for matching uploader");

    // Mismatched uploader must still fail.
    let err = books_repo::finalize_published_upload(
        &app.pool,
        reg_id,
        &checksum,
        admin.id,
        "race-first.epub",
        &epub_path.to_string_lossy(),
        None,
    )
    .await
    .expect_err("mismatched uploader must fail finalization");
    assert!(err.to_string().contains("missing"));
}
