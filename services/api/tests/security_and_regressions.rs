mod common;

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
    let (_, mut admin_rx) = app.state.sse.register(admin.id, true, "admin-sess".to_owned());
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

#[cfg(unix)]
#[sqlx::test]
async fn cli_all_sigterm_closes_active_sse_connection_and_exits_cleanly(pool: PgPool) {
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    struct KillOnDrop(Option<Child>);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let app = TestApp::new(pool);
    let reader = app.create_reader().await;
    let cookie = app.session_cookie_for(&reader).await;

    let db_name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&app.pool)
        .await
        .expect("current_database");
    let base_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let mut parsed_url = url::Url::parse(&base_url).expect("parse DATABASE_URL");
    parsed_url.set_path(&format!("/{db_name}"));
    let test_db_url = parsed_url.to_string();

    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = probe.local_addr().expect("local_addr").port();
    drop(probe);

    let bin = env!("CARGO_BIN_EXE_api");
    let child = Command::new(bin)
        .args(["all", "--host", "127.0.0.1", "--port", &port.to_string()])
        .env("DATABASE_URL", &test_db_url)
        .env("APP_KEY", "libris-test-master-key-32-bytes!")
        .env("APP_ENV", "testing")
        .env("LIBRIS_PUBLIC_PATH", &app.public_dir)
        .env("LIBRIS_INBOX_PATH", &app.inbox_dir)
        .env("LIBRIS_LIBRARY_PATH", &app.library_dir)
        .env("LOG_LEVEL", "warn")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn api all");
    let mut child_guard = KillOnDrop(Some(child));

    let client = reqwest::Client::new();
    let health_url = format!("http://127.0.0.1:{port}/api/health/live");
    let mut ready = false;
    for _ in 0..100 {
        if let Ok(resp) = client.get(&health_url).send().await
            && resp.status().is_success()
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "api all did not become ready in time");

    let sse_url = format!("http://127.0.0.1:{port}/api/events");
    let mut sse_resp = client
        .get(&sse_url)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await
        .expect("connect SSE");
    assert_eq!(sse_resp.status(), reqwest::StatusCode::OK);

    // Wait briefly for PgListener subscription to become active, then verify an event arrives.
    let mut received_event = false;
    for _ in 0..20 {
        app::realtime::publish(
            &app.pool,
            &RealtimeEvent::BookDetected {
                user_id: reader.id,
                book_id: "cli-sse-test".to_owned(),
            },
        )
        .await;
        if let Ok(Ok(Some(chunk))) = tokio::time::timeout(Duration::from_millis(150), sse_resp.chunk()).await {
            let text = String::from_utf8_lossy(&chunk);
            if text.contains("event: book.detected") {
                received_event = true;
                break;
            }
        }
    }
    assert!(received_event, "live SSE stream must receive published event");

    let pid = child_guard.0.as_ref().expect("child").id() as libc::pid_t;
    // SAFETY: sending SIGTERM to our spawned child process.
    let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
    assert_eq!(rc, 0, "SIGTERM to child must succeed");

    // Stream must reach EOF cleanly once SseHub::close_all() runs on shutdown.
    let eof_res = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(chunk) = sse_resp.chunk().await.expect("read SSE chunk") {
            let _ = chunk;
        }
    })
    .await;
    assert!(eof_res.is_ok(), "SSE stream must close promptly on SIGTERM");

    let mut child = child_guard.0.take().expect("take child");
    let status = tokio::task::spawn_blocking(move || {
        for _ in 0..100 {
            if let Some(status) = child.try_wait().expect("try_wait") {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        None
    })
    .await
    .expect("join wait")
    .expect("api all must exit within 5s after SIGTERM");
    assert!(status.success(), "api all must exit cleanly on SIGTERM, got {status}");
}

#[sqlx::test]
async fn sse_revalidate_closes_demoted_admin_expired_and_banned_streams(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader_keep = app.create_reader().await;
    let reader_expire = app.create_reader().await;
    let reader_ban = app.create_reader().await;

    let admin_sid = app
        .state
        .sessions
        .create(admin.id, Some("127.0.0.1"), Some("agent"))
        .await
        .unwrap();
    let keep_sid = app
        .state
        .sessions
        .create(reader_keep.id, Some("127.0.0.1"), Some("agent"))
        .await
        .unwrap();
    let expire_sid = app
        .state
        .sessions
        .create(reader_expire.id, Some("127.0.0.1"), Some("agent"))
        .await
        .unwrap();
    let ban_sid = app
        .state
        .sessions
        .create(reader_ban.id, Some("127.0.0.1"), Some("agent"))
        .await
        .unwrap();

    let (_, mut admin_rx) = app.state.sse.register(admin.id, true, admin_sid);
    let (_, mut keep_rx) = app.state.sse.register(reader_keep.id, false, keep_sid);
    let (_, mut expire_rx) = app.state.sse.register(reader_expire.id, false, expire_sid.clone());
    let (_, mut ban_rx) = app.state.sse.register(reader_ban.id, false, ban_sid);
    assert_eq!(app.state.sse.client_count(), 4);

    // Mutate DB directly without publishing any NOTIFY.
    sqlx::query("UPDATE users SET role = 'user' WHERE id = $1")
        .bind(admin.id)
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET expires_at = now() - interval '1 minute' WHERE id = $1")
        .bind(&expire_sid)
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET banned = true WHERE id = $1")
        .bind(reader_ban.id)
        .execute(&app.pool)
        .await
        .unwrap();

    app.state.sse.revalidate_all(&app.pool).await;

    let admin_frame = admin_rx.try_recv().expect("demoted admin receives session.closed");
    assert_eq!(admin_frame.event, "session.closed");
    assert!(admin_frame.data.contains("rescoped"));
    assert!(admin_frame.close_after);

    let expire_frame = expire_rx.try_recv().expect("expired session receives session.closed");
    assert_eq!(expire_frame.event, "session.closed");
    assert!(expire_frame.data.contains("revoked"));
    assert!(expire_frame.close_after);

    let ban_frame = ban_rx.try_recv().expect("banned user receives session.closed");
    assert_eq!(ban_frame.event, "session.closed");
    assert!(ban_frame.data.contains("revoked"));
    assert!(ban_frame.close_after);

    assert!(keep_rx.try_recv().is_err(), "valid active stream must stay open");
    assert_eq!(app.state.sse.client_count(), 1);
}

#[sqlx::test]
async fn sse_listener_revalidates_periodically_without_notify(pool: PgPool) {
    use std::time::Duration;

    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let admin_sid = app
        .state
        .sessions
        .create(admin.id, Some("127.0.0.1"), Some("agent"))
        .await
        .unwrap();

    let (_, mut admin_rx) = app.state.sse.register(admin.id, true, admin_sid);
    let listener_task = app::realtime::sse::spawn_pg_listener_with_recheck_interval(
        app.pool.clone(),
        app.state.sse.clone(),
        Duration::from_millis(50),
    );

    // Demote admin directly in SQL without sending any NOTIFY.
    sqlx::query("UPDATE users SET role = 'user' WHERE id = $1")
        .bind(admin.id)
        .execute(&app.pool)
        .await
        .unwrap();

    let frame = tokio::time::timeout(Duration::from_secs(2), admin_rx.recv())
        .await
        .expect("periodic revalidation must fire promptly")
        .expect("session.closed frame");
    assert_eq!(frame.event, "session.closed");
    assert!(frame.data.contains("rescoped"));

    listener_task.abort();
    let _ = listener_task.await;
}

#[sqlx::test]
async fn change_password_with_revoke_other_sessions_closes_old_session_sse_stream_immediately(pool: PgPool) {
    use std::time::Duration;

    let app = TestApp::new(pool);
    let user = app.create_reader().await;

    let listener_task = app::realtime::sse::spawn_pg_listener_with_recheck_interval(
        app.pool.clone(),
        app.state.sse.clone(),
        Duration::from_secs(600),
    );
    tokio::time::sleep(Duration::from_millis(80)).await;

    let old_sid = app
        .state
        .sessions
        .create(user.id, Some("127.0.0.1"), Some("agent"))
        .await
        .unwrap();
    let (_, mut old_rx) = app.state.sse.register(user.id, false, old_sid.clone());

    let signed_cookie = app.cookie_for_sid(&old_sid);
    let resp = app
        .post("/api/auth/change-password")
        .header("cookie", signed_cookie)
        .json(json!({
            "currentPassword": "password",
            "newPassword": "newpassword123",
            "revokeOtherSessions": true,
        }))
        .send()
        .await;
    resp.assert_ok();

    let frame = tokio::time::timeout(Duration::from_secs(2), old_rx.recv())
        .await
        .expect("old session SSE stream must close immediately on password rotation")
        .expect("session.closed frame");
    assert_eq!(frame.event, "session.closed");
    assert!(frame.data.contains("revoked"));
    assert!(frame.close_after);

    listener_task.abort();
    let _ = listener_task.await;
}

#[sqlx::test]
async fn session_evict_others_only_evicts_target_user(pool: PgPool) {
    let app = TestApp::new(pool);
    let user_a = app.create_reader().await;
    let user_b = app.create_reader().await;

    let sid_a1 = app
        .state
        .sessions
        .create(user_a.id, Some("127.0.0.1"), Some("agent"))
        .await
        .unwrap();
    let sid_a2 = app
        .state
        .sessions
        .create(user_a.id, Some("127.0.0.1"), Some("agent"))
        .await
        .unwrap();
    let sid_b1 = app
        .state
        .sessions
        .create(user_b.id, Some("127.0.0.1"), Some("agent"))
        .await
        .unwrap();

    app.state
        .sessions
        .destroy_others(user_a.id, &sid_a1)
        .await
        .unwrap();

    assert!(app.state.sessions.read(&sid_a1).await.unwrap().is_some());
    assert!(app.state.sessions.read(&sid_a2).await.unwrap().is_none());
    assert!(app.state.sessions.read(&sid_b1).await.unwrap().is_some());
}
