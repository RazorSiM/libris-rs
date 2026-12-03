mod common;

use common::TestApp;
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test]
async fn health_reports_database_and_storage_status(pool: PgPool) {
    let app = TestApp::new(pool);
    let response = app.get("/api/health").send().await;
    let body = response.json();
    assert_eq!(body["database"], true);
    assert_eq!(body["storage"], true);
    response.assert_ok();
    assert_eq!(body["status"], "ok");
}

#[sqlx::test]
async fn health_live_returns_ok(pool: PgPool) {
    let app = TestApp::new(pool);
    app.get("/api/health/live")
        .send()
        .await
        .assert_ok()
        .assert_json(json!({ "status": "ok" }));
}

#[sqlx::test]
async fn openapi_spec_contains_health_live(pool: PgPool) {
    let app = TestApp::new(pool);
    let response = app.get("/_docs/openapi.json").send().await;
    response.assert_ok();

    let body = response.json();
    assert_eq!(body["info"]["title"], "Libris API");
    assert!(
        body["paths"]["/api/health/live"]["get"].is_object(),
        "expected /api/health/live GET operation in OpenAPI spec"
    );
}

#[sqlx::test]
async fn unmatched_api_route_returns_not_found(pool: PgPool) {
    let app = TestApp::new(pool);
    app.get("/api/does-not-exist").send().await.assert_not_found();
}
