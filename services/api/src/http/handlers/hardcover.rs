use axum::Json;
use axum::extract::{Query, State};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::{IntoParams, ToSchema};

use crate::auth::extractors::ApiCaller;
use crate::db::repos::{reading, settings as settings_repo};
use crate::domain::epub::NormalizedMetadata;
use crate::domain::hardcover::{get_user_hardcover_token, search_books, verify_token};
use crate::error::{AppError, AppResult};
use crate::http::handlers::auth::OkResponse;
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HardcoverStatusResponse {
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    pub last_sync_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HardcoverSearchHitDto {
    pub source: &'static str,
    pub normalized: serde_json::Value,
    pub confidence: f64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HardcoverSearchResponse {
    pub results: Vec<HardcoverSearchHitDto>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HardcoverSyncLogDto {
    pub id: String,
    pub book_id: String,
    pub book_title: String,
    pub status: Option<String>,
    pub progress: Option<f64>,
    pub synced_at: String,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct HardcoverSearchQuery {
    pub q: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct HardcoverSyncLogQuery {
    pub limit: Option<i64>,
}

#[utoipa::path(
    get,
    path = "/api/hardcover/status",
    tag = "hardcover",
    summary = "Check whether current user has a Hardcover token configured",
    responses(
        (status = 200, description = "Hardcover status", body = HardcoverStatusResponse)
    )
)]
pub async fn status(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
) -> AppResult<Json<HardcoverStatusResponse>> {
    let last_sync_at = reading::get_hardcover_last_sync(&state.pool, user.id).await?;

    let Some(token) = get_user_hardcover_token(&state.pool, &state.keys, user.id).await? else {
        return Ok(Json(HardcoverStatusResponse {
            connected: false,
            username: None,
            last_sync_at,
            error: None,
        }));
    };

    let token_fp = &crate::crypto::hash_api_key(&token)[..16];
    let cache_key = format!("hardcover:verify:user:{}:{token_fp}", user.id);
    if let Some(cached) = state.cache.get_bytes(&cache_key).await
        && let Ok(username) = String::from_utf8(cached.to_vec())
    {
        return Ok(Json(HardcoverStatusResponse {
            connected: true,
            username: Some(username),
            last_sync_at,
            error: None,
        }));
    }

    match verify_token(&token).await {
        Ok(me) => {
            state
                .cache
                .put_bytes(cache_key, bytes::Bytes::from(me.username.clone()))
                .await;
            Ok(Json(HardcoverStatusResponse {
                connected: true,
                username: Some(me.username),
                last_sync_at,
                error: None,
            }))
        }
        Err(err) => {
            tracing::warn!(user_id = user.id, error = %err, "Hardcover token verification failed");
            let msg = err.to_string();
            let public_err =
                if msg.contains("401") || msg.contains("403") || msg.to_ascii_lowercase().contains("unauthorized") {
                    "Invalid Hardcover API token".to_owned()
                } else {
                    "Failed to verify Hardcover token".to_owned()
                };
            Ok(Json(HardcoverStatusResponse {
                connected: false,
                username: None,
                last_sync_at,
                error: Some(public_err),
            }))
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/hardcover/search",
    tag = "hardcover",
    summary = "Search Hardcover books for manual metadata autofill",
    params(HardcoverSearchQuery),
    responses(
        (status = 200, description = "Search results", body = HardcoverSearchResponse),
        (status = 503, description = "Hardcover not connected or disabled")
    )
)]
pub async fn search(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    Query(query): Query<HardcoverSearchQuery>,
) -> AppResult<Json<HardcoverSearchResponse>> {
    if !settings_repo::get_bool(&state.pool, "hardcover.metadataEnabled", true).await? {
        return Err(AppError::ServiceUnavailable(
            "Hardcover metadata lookup is disabled".into(),
        ));
    }
    let Some(token) = get_user_hardcover_token(&state.pool, &state.keys, user.id).await? else {
        return Err(AppError::ServiceUnavailable("Hardcover token not configured".into()));
    };

    let q = query.q.as_deref().map(str::trim).unwrap_or_default();
    if q.is_empty() {
        return Ok(Json(HardcoverSearchResponse { results: Vec::new() }));
    }

    let hits = search_books(&token, q, 10).await?;
    let results = hits
        .into_iter()
        .enumerate()
        .filter_map(|(idx, h)| {
            let normalized = serde_json::to_value(NormalizedMetadata::from(h)).ok()?;
            Some(HardcoverSearchHitDto {
                source: "hardcover",
                normalized,
                confidence: if idx == 0 { 0.88 } else { 0.68 },
            })
        })
        .collect();

    Ok(Json(HardcoverSearchResponse { results }))
}

#[utoipa::path(
    post,
    path = "/api/hardcover/sync",
    tag = "hardcover",
    summary = "Trigger Hardcover reading-status sync",
    responses(
        (status = 200, description = "Sync queued", body = OkResponse),
        (status = 503, description = "Hardcover not connected")
    )
)]
pub async fn sync(ApiCaller(user): ApiCaller, State(state): State<AppState>) -> AppResult<Json<OkResponse>> {
    if get_user_hardcover_token(&state.pool, &state.keys, user.id)
        .await?
        .is_none()
    {
        return Err(AppError::ServiceUnavailable("Hardcover token not configured".into()));
    }

    let dedup = format!("hardcover_sync:user:{}", user.id);
    state
        .queue
        .enqueue(
            "hardcover-sync",
            "hardcover_sync",
            json!({ "user_id": user.id }),
            Some(&dedup),
            3,
        )
        .await?;

    Ok(Json(OkResponse { ok: true }))
}

#[utoipa::path(
    get,
    path = "/api/hardcover/sync/log",
    tag = "hardcover",
    summary = "List Hardcover sync log entries for current user",
    params(HardcoverSyncLogQuery),
    responses(
        (status = 200, description = "Sync log", body = Vec<HardcoverSyncLogDto>)
    )
)]
pub async fn sync_log(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    Query(query): Query<HardcoverSyncLogQuery>,
) -> AppResult<Json<Vec<HardcoverSyncLogDto>>> {
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let rows = reading::list_hardcover_sync_log(&state.pool, user.id, limit).await?;
    Ok(Json(
        rows.into_iter()
            .map(|r| HardcoverSyncLogDto {
                id: r.id,
                book_id: r.book_id,
                book_title: r.book_title,
                status: r.status,
                progress: r.progress,
                synced_at: r.synced_at,
            })
            .collect(),
    ))
}
