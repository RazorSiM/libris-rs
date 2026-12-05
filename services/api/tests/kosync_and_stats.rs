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

    app.put("/kosync/syncs/progress")
        .header("x-auth-user", "koreader_user")
        .header("x-auth-key", &wire_key)
        .json(json!({
            "document": "doc-hash-1",
            "progress": "/body/p[1]/text()[1].0",
            "device": "pocketbook",
            "percentage": 0.30
        }))
        .send()
        .await
        .assert_ok();

    // Make the older push explicit so the regression test is independent of timestamp resolution.
    sqlx::query("UPDATE reading_progress SET timestamp = 1 WHERE document = $1 AND device = $2")
        .bind("doc-hash-1")
        .bind("kobo")
        .execute(&app.pool)
        .await
        .unwrap();

    app.get("/kosync/syncs/progress/doc-hash-1")
        .header("x-auth-user", "koreader_user")
        .header("x-auth-key", &wire_key)
        .send()
        .await
        .assert_ok()
        .assert_json(json!({
            "document": "doc-hash-1",
            "device": "kobo",
            "progress": "/body/p[1]",
            "percentage": 0.42
        }));

    sqlx::query("UPDATE reading_progress SET percentage = 0.42 WHERE document = $1 AND device = $2")
        .bind("doc-hash-1")
        .bind("pocketbook")
        .execute(&app.pool)
        .await
        .unwrap();

    app.get("/kosync/syncs/progress/doc-hash-1")
        .header("x-auth-user", "koreader_user")
        .header("x-auth-key", &wire_key)
        .send()
        .await
        .assert_ok()
        .assert_json(json!({ "device": "pocketbook", "percentage": 0.42 }));

    app.get("/api/stats").acting_as(&user).send().await.assert_ok();
}
