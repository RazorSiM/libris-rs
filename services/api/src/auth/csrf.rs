use axum::Json;
use axum::extract::{Request, State};
use axum::http::header::{COOKIE, HOST, ORIGIN, REFERER};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use url::Url;

use crate::state::AppState;

fn is_safe_method(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn has_cookie(headers: &HeaderMap) -> bool {
    headers
        .get_all(COOKIE)
        .iter()
        .any(|v| v.to_str().map_or(true, |c| !c.trim().is_empty()))
}

fn is_trusted_origin(origin: &str, headers: &HeaderMap, state: &AppState) -> bool {
    let normalized = origin.trim().trim_end_matches('/');

    if !state.config.app_env.is_production()
        && matches!(
            normalized,
            "http://localhost:3100" | "http://127.0.0.1:3100" | "http://localhost:3000" | "http://127.0.0.1:3000"
        )
    {
        return true;
    }

    if let Some(host) = headers.get(HOST).and_then(|v| v.to_str().ok()) {
        let https_only = state.config.session_cookie_secure
            || state.config.app_url.trim().to_ascii_lowercase().starts_with("https://");
        let https_origin = format!("https://{host}");
        if normalized.eq_ignore_ascii_case(&https_origin) {
            return true;
        }
        if !https_only {
            let http_origin = format!("http://{host}");
            if normalized.eq_ignore_ascii_case(&http_origin) {
                return true;
            }
        }
    }

    let app_url = state.config.app_url.trim_end_matches('/');
    if !app_url.is_empty() && normalized.eq_ignore_ascii_case(app_url) {
        return true;
    }

    for allowed in &state.config.cors_allowed_origins {
        if normalized.eq_ignore_ascii_case(allowed) {
            return true;
        }
    }

    false
}

pub async fn verify_browser_origin(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if is_safe_method(request.method()) || !has_cookie(request.headers()) {
        return next.run(request).await;
    }

    let headers = request.headers();
    if let Some(origin_val) = headers.get(ORIGIN) {
        let Ok(origin) = origin_val.to_str() else {
            return (StatusCode::FORBIDDEN, Json(json!({ "error": "Untrusted origin" }))).into_response();
        };
        if !is_trusted_origin(origin, headers, &state) {
            return (StatusCode::FORBIDDEN, Json(json!({ "error": "Untrusted origin" }))).into_response();
        }
        return next.run(request).await;
    }

    let sec_fetch_site = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok());
    if let Some(sfs) = sec_fetch_site
        && sfs.eq_ignore_ascii_case("cross-site")
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Cross-site request rejected" })),
        )
            .into_response();
    }

    if let Some(referer_val) = headers.get(REFERER) {
        let Ok(referer) = referer_val.to_str() else {
            return (StatusCode::FORBIDDEN, Json(json!({ "error": "Untrusted referer" }))).into_response();
        };
        let ref_origin = Url::parse(referer).ok().map(|u| u.origin().ascii_serialization());
        if let Some(ref_origin) = ref_origin
            && is_trusted_origin(&ref_origin, headers, &state)
        {
            return next.run(request).await;
        }
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "Untrusted referer" }))).into_response();
    }

    if sec_fetch_site.is_some_and(|s| s.eq_ignore_ascii_case("same-origin")) {
        return next.run(request).await;
    }

    if state.config.app_env.is_production() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Missing origin headers" })),
        )
            .into_response();
    }

    next.run(request).await
}
