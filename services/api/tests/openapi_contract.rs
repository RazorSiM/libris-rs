mod common;

use common::TestApp;
use sqlx::PgPool;

#[sqlx::test]
async fn openapi_spec_and_scalar_cover_expected_routes(pool: PgPool) {
    let app = TestApp::new(pool);

    app.get("/_docs/scalar").send().await.assert_ok();

    let res = app.get("/_docs/openapi.json").send().await;
    res.assert_ok();
    let spec = res.json();
    let paths = spec["paths"].as_object().expect("paths object");

    for expected in [
        "/api/health/live",
        "/api/health",
        "/api/setup",
        "/api/auth/sign-in",
        "/api/auth/session",
        "/api/admin/users",
        "/api/app-passwords",
        "/api/credentials/{service}",
        "/api/settings",
        "/api/dashboard",
        "/api/inbox",
        "/api/inbox/upload",
        "/api/books/{id}/approve",
        "/api/library",
        "/api/library/facets",
        "/api/series",
        "/api/search/suggest",
        "/api/reading-status/counts",
        "/api/hardcover/status",
        "/api/stats",
        "/api/jobs/status",
    ] {
        assert!(paths.contains_key(expected), "OpenAPI spec missing {expected}");
    }
}
