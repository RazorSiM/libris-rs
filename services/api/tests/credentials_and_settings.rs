mod common;

use common::TestApp;
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test]
async fn app_passwords_are_denied_on_sensitive_routes(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    let res = app
        .post("/api/app-passwords")
        .acting_as(&admin)
        .json(json!({ "name": "cli" }))
        .send()
        .await;
    res.assert_created();
    let body = res.json();
    let token = body["token"].as_str().expect("token");

    for path in [
        "/api/settings",
        "/api/app-passwords",
        "/api/credentials/kosync",
        "/api/admin/users",
    ] {
        app.get(path)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .assert_forbidden();
    }
}

#[sqlx::test]
async fn settings_withholds_paths_from_non_admin(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader = app.create_reader().await;

    let reader_res = app.get("/api/settings").acting_as(&reader).send().await;
    reader_res.assert_ok();
    let reader_json = reader_res.json();
    assert!(reader_json.get("libraryPath").is_none());
    assert!(reader_json.get("inboxPath").is_none());

    let admin_res = app.get("/api/settings").acting_as(&admin).send().await;
    admin_res.assert_ok();
    let admin_json = admin_res.json();
    assert!(admin_json.get("libraryPath").is_some());
    assert!(admin_json.get("inboxPath").is_some());

    app.patch("/api/settings")
        .acting_as(&reader)
        .json(json!({ "hardcoverSyncEnabled": true }))
        .send()
        .await
        .assert_forbidden();

    app.patch("/api/settings")
        .acting_as(&admin)
        .json(json!({ "hardcoverSyncEnabled": true }))
        .send()
        .await
        .assert_ok();
}

#[sqlx::test]
async fn kosync_and_hardcover_credentials_roundtrip(pool: PgPool) {
    let app = TestApp::new(pool);
    let user = app.create_reader().await;

    app.put("/api/credentials/kosync")
        .acting_as(&user)
        .json(json!({ "username": "reader", "password": "verysecurepassword123" }))
        .send()
        .await
        .assert_ok();

    app.get("/api/credentials/kosync")
        .acting_as(&user)
        .send()
        .await
        .assert_ok()
        .assert_json(json!({ "configured": true, "username": "reader" }));

    app.put("/api/credentials/hardcover")
        .acting_as(&user)
        .json(json!({ "username": "hardcover", "password": "hc_secret_token" }))
        .send()
        .await
        .assert_ok();

    app.delete("/api/credentials/hardcover")
        .acting_as(&user)
        .send()
        .await
        .assert_ok();
}
