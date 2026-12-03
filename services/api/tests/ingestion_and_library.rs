mod common;

use std::io::Write;

use app::queue::JobContext;
use app::queue::worker::Worker;
use common::TestApp;
use serde_json::json;
use sqlx::PgPool;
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
