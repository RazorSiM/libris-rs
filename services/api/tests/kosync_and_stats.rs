mod common;

use common::TestApp;
use md5::{Digest as _, Md5};
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test]
async fn kosync_auth_progress_and_stats_work(pool: PgPool) {
    let app = TestApp::new(pool);
    let user = app.create_reader().await;
    let raw_pw = "koreader-secret-1234";
    let wire_key = hex::encode(Md5::digest(raw_pw.as_bytes()));

    app.put("/api/credentials/kosync")
        .acting_as(&user)
        .json(json!({ "username": "koreader_user", "password": raw_pw }))
        .send()
        .await
        .assert_ok();

    app.post("/kosync/users/create")
        .json(json!({ "username": "x", "password": "y" }))
        .send()
        .await
        .assert_status(409);

    app.get("/kosync/users/auth")
        .header("x-auth-user", "koreader_user")
        .header("x-auth-key", &wire_key)
        .send()
        .await
        .assert_ok()
        .assert_json(json!({ "authorized": "OK" }));

    app.put("/kosync/syncs/progress")
        .header("x-auth-user", "koreader_user")
        .header("x-auth-key", &wire_key)
        .json(json!({
            "document": "doc-hash-1",
            "progress": "/body/p[1]",
            "device": "kobo",
            "percentage": 0.42
        }))
        .send()
        .await
        .assert_ok();

    app.get("/kosync/syncs/progress/doc-hash-1")
        .header("x-auth-user", "koreader_user")
        .header("x-auth-key", &wire_key)
        .send()
        .await
        .assert_ok()
        .assert_json(json!({
            "document": "doc-hash-1",
            "device": "kobo",
            "percentage": 0.42
        }));

    app.get("/api/stats").acting_as(&user).send().await.assert_ok();
}

#[sqlx::test]
async fn kosync_handoff_prefers_recent_saves_within_one_percentage_point(pool: PgPool) {
    let app = TestApp::new(pool);
    let user = app.create_reader().await;
    let password = "test-sync-handoff";
    let key = hex::encode(Md5::digest(password.as_bytes()));
    app.put("/api/credentials/kosync")
        .acting_as(&user)
        .json(json!({ "username": "handoff", "password": password }))
        .send()
        .await
        .assert_ok();

    let push = |device, progress, percentage| {
        app.put("/kosync/syncs/progress")
            .header("x-auth-user", "handoff")
            .header("x-auth-key", &key)
            .json(json!({
                "document": "same-book",
                "device": device,
                "device_id": format!("{device}-id"),
                "progress": progress,
                "percentage": percentage
            }))
            .send()
    };
    let pull = || {
        app.get("/kosync/syncs/progress/same-book")
            .header("x-auth-user", "handoff")
            .header("x-auth-key", &key)
            .send()
    };

    // KOReader ignores a response carrying its own device and device_id.
    push("era", "/body/p[1]", 0.1516).await.assert_ok();
    sqlx::query("UPDATE reading_progress SET timestamp = 1 WHERE document = 'same-book'")
        .execute(&app.pool)
        .await
        .unwrap();
    let location = "/body/p[2]/text()[1].0";
    push("pixel", location, 0.1503045).await.assert_ok();
    let expected = json!({
        "device": "pixel", "device_id": "pixel-id",
        "progress": location, "percentage": 0.1503045
    });
    pull().await.assert_ok().assert_json(expected.clone());

    // In page mode the cover can be page 1 of 300, not 0%.
    push("era", "/body/cover", 1.0 / 300.0).await.assert_ok();
    pull().await.assert_ok().assert_json(expected.clone());

    push("era", "/body/cover", 0.0).await.assert_ok();
    pull().await.assert_ok().assert_json(expected);

    push("era", "/body/p[3]", 0.1503045).await.assert_ok();
    pull()
        .await
        .assert_ok()
        .assert_json(json!({ "device": "era", "progress": "/body/p[3]" }));

    // A reconnecting device can upload an old queued position before pulling.
    push("pixel", "/body/p[65]", 0.65).await.assert_ok();
    push("era", "/body/p[20]", 0.20).await.assert_ok();
    pull().await.assert_ok().assert_json(json!({ "device": "pixel" }));

    // The tolerance includes exactly one percentage point, but no more.
    push("era", "/body/p[63]", 0.6399).await.assert_ok();
    pull().await.assert_ok().assert_json(json!({ "device": "pixel" }));
    push("era", "/body/p[64]", 0.64).await.assert_ok();
    pull().await.assert_ok().assert_json(json!({ "device": "era" }));

    // Zero loses even inside the tolerance, unless all saves are zero.
    push("pixel", "/body/p[1]", 0.005).await.assert_ok();
    push("era", "/body/cover", 0.0).await.assert_ok();
    pull().await.assert_ok().assert_json(json!({ "device": "pixel" }));
    push("pixel", "/body/cover", 0.0).await.assert_ok();
    pull()
        .await
        .assert_ok()
        .assert_json(json!({ "device": "pixel", "percentage": 0.0 }));
}
