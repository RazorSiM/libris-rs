mod common;

use app::crypto::session_tag;
use app::realtime::RealtimeEvent;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::TestApp;
use http_body_util::BodyExt;
use md5::{Digest as _, Md5};
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt;

#[sqlx::test]
async fn kosync_and_runtime_config_work(pool: PgPool) {
    let app = TestApp::new(pool);
    let user = app.create_reader().await;
    let raw_pw = "koreader-secret-1234";
    let wire_key = hex::encode(Md5::digest(raw_pw.as_bytes()));

    app.put("/api/credentials/kosync")
        .acting_as(&user)
        .json(json!({ "username": "koreader_nan", "password": raw_pw }))
        .send()
        .await
        .assert_ok();

    let cfg = app.get("/config.json").send().await;
    cfg.assert_ok()
        .assert_json(json!({ "docsUrl": "https://docs.libris.raz.wtf" }));
    assert!(cfg.json().get("reverbAppKey").is_none());
    assert!(cfg.json().get("wsBaseUrl").is_none());

    app.put("/kosync/syncs/progress")
        .header("x-auth-user", "koreader_nan")
        .header("x-auth-key", &wire_key)
        .json(json!({
            "document": "doc-hash-finite",
            "progress": "/body/p[1]",
            "device": "kobo",
            "percentage": 0.5
        }))
        .send()
        .await
        .assert_ok();
}

#[sqlx::test]
async fn sse_events_auth_fanout_and_session_closed(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader = app.create_reader().await;

    // 1. Unauthenticated -> 401
    app.get("/api/events").send().await.assert_unauthorized();

    // 2. App Password -> 403
    let key_res = app
        .post("/api/app-passwords")
        .acting_as(&reader)
        .json(json!({ "name": "cli" }))
        .send()
        .await;
    key_res.assert_created();
    let token = key_res.json()["token"].as_str().unwrap().to_owned();
    app.get("/api/events")
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .assert_forbidden();

    // 3. Cross-site Sec-Fetch-Site -> 403
    app.get("/api/events")
        .acting_as(&reader)
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await
        .assert_forbidden();

    // 4. Open live SSE stream for reader and admin, verify fanout + session.closed
    let reader_cookie = app.session_cookie_for(&reader).await;
    let req = Request::builder()
        .uri("/api/events")
        .header(header::COOKIE, &reader_cookie)
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("x-accel-buffering").and_then(|v| v.to_str().ok()),
        Some("no")
    );
    let mut body = resp.into_body();

    // Dispatch book.detected for reader -> reader receives it
    app.state.sse.dispatch(RealtimeEvent::BookDetected {
        user_id: reader.id,
        book_id: "book-123".to_owned(),
    });

    let frame1 = body.frame().await.expect("frame1").expect("ok frame1");
    let text1 = String::from_utf8_lossy(frame1.data_ref().unwrap());
    assert!(text1.contains("event: book.detected"));
    assert!(text1.contains("book-123"));

    // Dispatch session.revoked -> sends event: session.closed and closes stream
    app.state.sse.dispatch(RealtimeEvent::SessionRevoked {
        user_id: reader.id,
        reason: "signed_out".to_owned(),
        revoked_session_tag: None,
        keep_session_tag: None,
    });
    let frame2 = body.frame().await.expect("frame2").expect("ok frame2");
    let text2 = String::from_utf8_lossy(frame2.data_ref().unwrap());
    assert!(text2.contains("event: session.closed"));
    assert!(text2.contains("revoked"));
    assert!(body.frame().await.is_none(), "stream must close after session.closed");

    // Admin deduplication check: admin who is also owner gets event once
    let (_, mut admin_rx) = app.state.sse.register(admin.id, true, session_tag("admin-sess"));
    app.state.sse.dispatch(RealtimeEvent::BookOrganized {
        user_id: admin.id,
        book_id: "book-admin".to_owned(),
    });
    let first = admin_rx.try_recv().expect("admin receives event");
    assert_eq!(first.event, "book.organized");
    assert!(admin_rx.try_recv().is_err(), "admin owner must not receive duplicate");
}

#[sqlx::test]
async fn route_cache_epoch_invalidation_works(pool: PgPool) {
    let app = TestApp::new(pool);
    let key_before = app.state.cache.opds_cache_key(1, "/opds").await;
    app.state.cache.invalidate_opds().await;
    let key_after = app.state.cache.opds_cache_key(1, "/opds").await;
    assert_ne!(key_before, key_after);
}
