mod common;

use std::io::Write;
use std::time::Duration;

use app::domain::epub::compute_partial_md5;
use app::domain::paths::organized_book_dir;
use app::jobs::BookOrganizeJob;
use app::jobs::book_organize::reconcile_uncertain_commit;
use app::queue::JobContext;
use app::queue::worker::Worker;
use axum::body::Body;
use axum::http::{Request, header};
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
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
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
        config: app.state.config.clone(),
        keys: app.state.keys.clone(),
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
