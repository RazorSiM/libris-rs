use std::sync::OnceLock;

use axum::Json;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::http::openapi_spec;
use crate::state::AppState;

fn cached_openapi_spec() -> &'static utoipa::openapi::OpenApi {
    static SPEC: OnceLock<utoipa::openapi::OpenApi> = OnceLock::new();
    SPEC.get_or_init(openapi_spec)
}

pub async fn spec(State(state): State<AppState>) -> Response {
    if state.config.docs_disabled() {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(cached_openapi_spec()).into_response()
}

pub async fn scalar(State(state): State<AppState>) -> Response {
    if state.config.docs_disabled() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let html = r#"<!doctype html>
<html>
  <head>
    <title>Libris API Reference</title>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
  </head>
  <body>
    <script id="api-reference" data-url="/_docs/openapi.json"></script>
    <script src="https://cdn.jsdelivr.net/npm/@scalar/api-reference@1.25.0" crossorigin="anonymous"></script>
  </body>
</html>"#;
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}
