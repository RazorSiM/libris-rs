use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::extractors::KosyncUser;
use crate::db::repos::reading;
use crate::error::{AppError, AppResult};
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
pub struct KosyncAuthResponse {
    pub authorized: &'static str,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct KosyncAuthBody {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct KosyncProgressBody {
    pub document: String,
    pub progress: String,
    pub device: String,
    pub percentage: Option<f64>,
    pub device_id: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct KosyncProgressResponse {
    pub document: String,
    pub progress: String,
    pub percentage: f64,
    pub device: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub timestamp: i64,
}

#[derive(Debug, Serialize)]
pub struct KosyncPutResponse {
    pub document: String,
    pub timestamp: i64,
}

async fn check_kosync_credentials(state: &AppState, username: &str, wire_secret: &str) -> AppResult<bool> {
    let Some((stored, banned)) = reading::get_kosync_secret_hash(&state.pool, username).await? else {
        return Ok(false);
    };
    if banned {
        return Ok(false);
    }
    state.keys.verify_kosync_secret(wire_secret, &stored)
}

pub async fn auth_get(State(state): State<AppState>, headers: HeaderMap) -> AppResult<Json<KosyncAuthResponse>> {
    let Some(username) = headers
        .get("x-auth-user")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(AppError::Unauthorized("Missing credentials".into()));
    };
    let Some(key) = headers
        .get("x-auth-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(AppError::Unauthorized("Missing credentials".into()));
    };
    if !check_kosync_credentials(&state, username, key).await? {
        return Err(AppError::Unauthorized("Invalid credentials".into()));
    }
    Ok(Json(KosyncAuthResponse { authorized: "OK" }))
}

pub async fn auth_post(
    State(state): State<AppState>,
    Json(body): Json<KosyncAuthBody>,
) -> AppResult<Json<KosyncAuthResponse>> {
    if !check_kosync_credentials(&state, body.username.trim(), body.password.trim()).await? {
        return Err(AppError::Unauthorized("Invalid credentials".into()));
    }
    Ok(Json(KosyncAuthResponse { authorized: "OK" }))
}

pub async fn create_disabled() -> AppError {
    AppError::Conflict("KoSync registration is disabled; configure credentials in Libris Settings".into())
}

pub async fn get_progress(
    KosyncUser(user): KosyncUser,
    State(state): State<AppState>,
    AxumPath(document): AxumPath<String>,
) -> AppResult<Json<KosyncProgressResponse>> {
    let Some(row) = reading::get_kosync_progress(&state.pool, user.id, &document).await? else {
        return Err(AppError::NotFound("No progress recorded".into()));
    };
    Ok(Json(KosyncProgressResponse {
        document: row.document,
        progress: row.progress,
        percentage: row.percentage,
        device: row.device,
        device_id: row.device_id,
        timestamp: row.timestamp,
    }))
}

pub async fn put_progress(
    KosyncUser(user): KosyncUser,
    State(state): State<AppState>,
    Json(body): Json<KosyncProgressBody>,
) -> AppResult<Json<KosyncPutResponse>> {
    let document = body.document.trim();
    let device = body.device.trim();
    let progress = body.progress.trim();
    if document.is_empty() || document.len() > 256 {
        return Err(AppError::BadRequest("Invalid document identifier".into()));
    }
    if device.is_empty() || device.len() > 256 {
        return Err(AppError::BadRequest("Invalid device name".into()));
    }
    if progress.is_empty() || progress.len() > 4096 {
        return Err(AppError::BadRequest("Invalid progress payload".into()));
    }

    let raw_pct = body.percentage.unwrap_or(0.0);
    if !raw_pct.is_finite() {
        return Err(AppError::BadRequest("Invalid percentage value".into()));
    }
    let percentage = raw_pct.clamp(0.0, 1.0);
    let ts = chrono::Utc::now().timestamp();

    reading::upsert_kosync_progress(
        &state.pool,
        reading::KosyncProgressUpdate {
            user_id: user.id,
            document,
            device,
            device_id: body.device_id.as_deref(),
            progress,
            percentage,
            ts,
        },
    )
    .await?;

    state.cache.invalidate_stats().await;

    Ok(Json(KosyncPutResponse {
        document: document.to_owned(),
        timestamp: ts,
    }))
}
