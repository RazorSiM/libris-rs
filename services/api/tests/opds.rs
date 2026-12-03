mod common;

use base64::Engine as _;
use common::TestApp;
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test]
async fn opds_requires_basic_auth_and_serves_atom_feeds(pool: PgPool) {
    let app = TestApp::new(pool);
    let reader = app.create_reader().await;

    let unauth = app.get("/opds").send().await;
    unauth.assert_unauthorized();
    assert_eq!(
        unauth.headers.get("www-authenticate").and_then(|v| v.to_str().ok()),
        Some("Basic realm=\"Libris OPDS\"")
    );

    let key_res = app
        .post("/api/app-passwords")
        .acting_as(&reader)
        .json(json!({ "name": "calibre" }))
        .send()
        .await;
    key_res.assert_created();
    let token = key_res.json()["token"].as_str().unwrap().to_owned();
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("{}:{token}", reader.email));

    let root = app
        .get("/opds")
        .header("Authorization", format!("Basic {basic}"))
        .send()
        .await;
    root.assert_ok();
    assert!(root.text().contains("urn:libris:opds:root"));
    assert!(root.text().contains("/opds/books"));

    let books = app
        .get("/opds/books")
        .header("Authorization", format!("Basic {basic}"))
        .send()
        .await;
    books.assert_ok();
    assert!(books.text().contains("All Books"));

    let search = app
        .get("/opds/search")
        .header("Authorization", format!("Basic {basic}"))
        .send()
        .await;
    search.assert_ok();
    assert!(search.text().contains("OpenSearchDescription"));
}
