mod common;

use common::TestApp;
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test]
async fn setup_creates_first_admin_and_then_returns_409(pool: PgPool) {
    let app = TestApp::new(pool);

    app.get("/api/setup")
        .send()
        .await
        .assert_ok()
        .assert_json(json!({ "required": true }));

    app.post("/api/setup")
        .json(json!({
            "name": "Admin",
            "email": "admin@example.com",
            "password": "supersecretpassword"
        }))
        .send()
        .await
        .assert_created();

    app.get("/api/setup")
        .send()
        .await
        .assert_ok()
        .assert_json(json!({ "required": false }));

    app.post("/api/setup")
        .json(json!({
            "name": "Second",
            "email": "second@example.com",
            "password": "supersecretpassword"
        }))
        .send()
        .await
        .assert_status(409);
}

#[sqlx::test]
async fn sign_in_session_profile_and_sign_out_work(pool: PgPool) {
    let app = TestApp::new(pool);
    let user = app.create_reader().await;

    app.get("/api/auth/session")
        .header("accept", "application/json")
        .send()
        .await
        .assert_unauthorized();

    app.post("/api/auth/sign-in")
        .json(json!({
            "email": user.email,
            "password": "wrong-password"
        }))
        .send()
        .await
        .assert_unauthorized();

    let sign_in_resp = app
        .post("/api/auth/sign-in")
        .json(json!({
            "email": user.email,
            "password": "password"
        }))
        .send()
        .await;
    sign_in_resp.assert_ok();

    let set_cookie = sign_in_resp
        .headers
        .get("set-cookie")
        .expect("set-cookie header")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    app.get("/api/auth/session")
        .cookie(&set_cookie)
        .send()
        .await
        .assert_ok();

    app.patch("/api/auth/profile")
        .acting_as(&user)
        .json(json!({ "name": "Updated Name" }))
        .send()
        .await
        .assert_ok();

    let reloaded = app.reload_user(user.id).await;
    assert_eq!(reloaded.name, "Updated Name");

    app.post("/api/auth/sign-out")
        .cookie(&set_cookie)
        .send()
        .await
        .assert_ok();

    app.get("/api/auth/session")
        .cookie(&set_cookie)
        .send()
        .await
        .assert_unauthorized();
}

#[sqlx::test]
async fn banned_user_cannot_sign_in_or_use_session(pool: PgPool) {
    let app = TestApp::new(pool);
    let banned = app
        .create_user("Banned", "banned@example.com", "password", "user", true)
        .await;

    app.post("/api/auth/sign-in")
        .json(json!({
            "email": banned.email,
            "password": "password"
        }))
        .send()
        .await
        .assert_unauthorized();

    app.get("/api/auth/session")
        .acting_as(&banned)
        .send()
        .await
        .assert_unauthorized();
}
