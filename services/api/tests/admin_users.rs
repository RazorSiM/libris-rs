mod common;

use common::TestApp;
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test]
async fn non_admin_cannot_access_admin_users(pool: PgPool) {
    let app = TestApp::new(pool);
    let reader = app.create_reader().await;

    app.get("/api/admin/users")
        .acting_as(&reader)
        .send()
        .await
        .assert_forbidden();
}

#[sqlx::test]
async fn admin_cannot_ban_or_demote_last_admin_or_self(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;

    app.post(format!("/api/admin/users/{}/ban", admin.id))
        .acting_as(&admin)
        .json(json!({ "reason": "self" }))
        .send()
        .await
        .assert_status(400);

    app.post(format!("/api/admin/users/{}/role", admin.id))
        .acting_as(&admin)
        .json(json!({ "role": "user" }))
        .send()
        .await
        .assert_status(400);
}

#[sqlx::test]
async fn banning_disables_api_keys_and_unbanning_keeps_them_disabled(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader = app.create_reader().await;

    let created = app
        .post("/api/app-passwords")
        .acting_as(&reader)
        .json(json!({ "name": "koreader" }))
        .send()
        .await;
    created.assert_created();

    app.post(format!("/api/admin/users/{}/ban", reader.id))
        .acting_as(&admin)
        .json(json!({ "reason": "spam" }))
        .send()
        .await
        .assert_ok();

    let enabled: bool = sqlx::query_scalar("SELECT enabled FROM api_keys WHERE user_id = $1")
        .bind(reader.id)
        .fetch_one(&app.pool)
        .await
        .expect("query api_keys");
    assert!(!enabled);

    app.post(format!("/api/admin/users/{}/unban", reader.id))
        .acting_as(&admin)
        .send()
        .await
        .assert_ok();

    let enabled_after: bool = sqlx::query_scalar("SELECT enabled FROM api_keys WHERE user_id = $1")
        .bind(reader.id)
        .fetch_one(&app.pool)
        .await
        .expect("query api_keys after unban");
    assert!(!enabled_after);
}

#[sqlx::test]
async fn deleting_user_reassigns_books_to_acting_admin(pool: PgPool) {
    let app = TestApp::new(pool);
    let admin = app.create_admin().await;
    let reader = app.create_reader().await;

    sqlx::query("INSERT INTO books (title, created_by) VALUES ('Owned Book', $1)")
        .bind(reader.id)
        .execute(&app.pool)
        .await
        .expect("insert book");

    app.delete(format!("/api/admin/users/{}", reader.id))
        .acting_as(&admin)
        .send()
        .await
        .assert_ok();

    let owner: i64 = sqlx::query_scalar("SELECT created_by FROM books WHERE title = 'Owned Book'")
        .fetch_one(&app.pool)
        .await
        .expect("query book owner");
    assert_eq!(owner, admin.id);
}
