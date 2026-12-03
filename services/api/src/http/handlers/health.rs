use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use utoipa::ToSchema;

use crate::db;
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
pub struct HealthLiveResponse {
    pub status: &'static str,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HealthResponse {
    pub status: &'static str,
    pub database: bool,
    pub storage: bool,
}

#[utoipa::path(
    get,
    path = "/api/health/live",
    tag = "health",
    summary = "Liveness probe",
    responses(
        (status = 200, description = "Service is alive", body = HealthLiveResponse)
    )
)]
pub async fn live() -> Json<HealthLiveResponse> {
    Json(HealthLiveResponse { status: "ok" })
}

#[utoipa::path(
    get,
    path = "/api/health",
    tag = "health",
    summary = "Readiness health check",
    responses(
        (status = 200, description = "Health check", body = HealthResponse),
        (status = 503, description = "Service degraded", body = HealthResponse)
    )
)]
pub async fn check(State(state): State<AppState>) -> Response {
    let (database, inbox_ok, library_ok) = tokio::join!(
        db::check_health(&state.pool),
        tokio::fs::try_exists(&state.config.inbox_path),
        tokio::fs::try_exists(&state.config.library_path),
    );
    let storage = inbox_ok.unwrap_or(false) && library_ok.unwrap_or(false);
    let ok = database && storage;
    let status = if ok { "ok" } else { "degraded" };
    let code = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        code,
        Json(HealthResponse {
            status,
            database,
            storage,
        }),
    )
        .into_response()
}
