use std::path::{Component, Path};

use axum::Json;
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;

use crate::domain::paths::assert_path_within_root;
use crate::state::AppState;

const RESERVED_PREFIXES: &[&str] = &["/api", "/opds", "/kosync", "/_docs", "/up", "/config.json"];

fn is_reserved_prefix(path: &str) -> bool {
    RESERVED_PREFIXES
        .iter()
        .any(|prefix| path == *prefix || path.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('/')))
}

fn content_type_for(rel_path: &str) -> &'static str {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    match ext.as_deref() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map" | "webmanifest") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("txt") => "text/plain; charset=utf-8",
        Some("xml") => "application/xml; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn cache_control_for(rel_path: &str) -> &'static str {
    if rel_path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else if rel_path == "index.html" {
        "no-cache"
    } else {
        "public, max-age=3600"
    }
}

async fn serve_file(path: &Path, rel_path: &str, head_only: bool) -> Response {
    let mime = content_type_for(rel_path);
    let cache_control = cache_control_for(rel_path);

    if head_only {
        let Ok(meta) = tokio::fs::metadata(path).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, mime.to_owned()),
                (header::CACHE_CONTROL, cache_control.to_owned()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
                (header::CONTENT_LENGTH, meta.len().to_string()),
            ],
            Bytes::new(),
        )
            .into_response();
    }

    let Ok(data) = tokio::fs::read(path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, cache_control),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Bytes::from(data),
    )
        .into_response()
}

/// Runtime configuration consumed by the SPA on startup.
pub async fn runtime_config(State(state): State<AppState>) -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "docsUrl": state.config.docs_url,
        })),
    )
        .into_response()
}

/// Serve built Vue 3 SPA static files and client-side history fallback.
pub async fn serve(State(state): State<AppState>, method: Method, uri: Uri) -> Response {
    serve_from_root(Path::new(&state.config.public_path), &method, uri.path()).await
}

pub(crate) async fn serve_from_root(public_root: &Path, method: &Method, path: &str) -> Response {
    if *method != Method::GET && *method != Method::HEAD {
        return StatusCode::NOT_FOUND.into_response();
    }

    if is_reserved_prefix(path) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(root_meta) = tokio::fs::metadata(public_root).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !root_meta.is_dir() {
        return StatusCode::NOT_FOUND.into_response();
    }

    let rel_path = path.trim_start_matches('/');
    if rel_path.contains("..") || rel_path.contains('\\') || rel_path.contains('\0') {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !Path::new(rel_path)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        return StatusCode::NOT_FOUND.into_response();
    }

    let head_only = *method == Method::HEAD;

    if !rel_path.is_empty() {
        let candidate = public_root.join(rel_path);
        if tokio::fs::metadata(&candidate).await.is_ok_and(|m| m.is_file()) {
            let root = public_root.to_path_buf();
            let Ok(Ok(canonical)) =
                tokio::task::spawn_blocking(move || assert_path_within_root(&root, &candidate)).await
            else {
                return StatusCode::NOT_FOUND.into_response();
            };
            return serve_file(&canonical, rel_path, head_only).await;
        }
        if rel_path.starts_with("assets/") {
            return StatusCode::NOT_FOUND.into_response();
        }
    }

    let index_path = public_root.join("index.html");
    if tokio::fs::metadata(&index_path).await.is_ok_and(|m| m.is_file()) {
        let root = public_root.to_path_buf();
        if let Ok(Ok(canonical)) =
            tokio::task::spawn_blocking(move || assert_path_within_root(&root, &index_path)).await
        {
            return serve_file(&canonical, "index.html", head_only).await;
        }
    }

    StatusCode::NOT_FOUND.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_public() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("libris-spa-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("assets")).expect("create temp public/assets");
        std::fs::write(dir.join("index.html"), "<!doctype html><html><body>SPA</body></html>")
            .expect("write index.html");
        std::fs::write(dir.join("assets/app-test123.js"), "console.log('libris');").expect("write asset js");
        dir
    }

    #[tokio::test]
    async fn serves_spa_files_and_protects_api_prefixes() {
        let root = make_temp_public();

        let res = serve_from_root(&root, &Method::GET, "/").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(res.headers().get(header::CACHE_CONTROL).unwrap(), "no-cache");

        let res = serve_from_root(&root, &Method::GET, "/assets/app-test123.js").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            res.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );

        let res = serve_from_root(&root, &Method::HEAD, "/assets/app-test123.js").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(header::CONTENT_LENGTH).unwrap(),
            &"console.log('libris');".len().to_string()
        );

        let res = serve_from_root(&root, &Method::GET, "/library/books/42").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(res.headers().get(header::CACHE_CONTROL).unwrap(), "no-cache");

        for missing in [
            "/assets/missing.js",
            "/api/nonexistent",
            "/opds/missing",
            "/kosync/missing",
            "/_docs/missing",
            "/../../etc/passwd",
            "/assets/../../secret",
        ] {
            let res = serve_from_root(&root, &Method::GET, missing).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "expected 404 for {missing}");
        }

        let res = serve_from_root(&root, &Method::POST, "/library").await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let _ = std::fs::remove_dir_all(&root);
    }
}
