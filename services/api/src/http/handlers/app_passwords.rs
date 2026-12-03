use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::SecondsFormat;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::extractors::SessionUser;
use crate::crypto::hash_api_key;
use crate::db::repos::users;
use crate::error::{AppError, AppResult};
use crate::http::handlers::auth::OkResponse;
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AppPasswordDto {
    pub id: String,
    pub name: String,
    pub prefix: String,
    pub enabled: bool,
    pub last_used_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AppPasswordListResponse {
    pub keys: Vec<AppPasswordDto>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateAppPasswordRequest {
    pub name: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateAppPasswordResponse {
    pub key: AppPasswordDto,
    pub token: String,
}

#[utoipa::path(
    get,
    path = "/api/app-passwords",
    tag = "app-passwords",
    summary = "List app passwords for current user",
    responses(
        (status = 200, description = "App passwords", body = AppPasswordListResponse)
    )
)]
pub async fn index(
    State(state): State<AppState>,
    session_user: SessionUser,
) -> AppResult<Json<AppPasswordListResponse>> {
    let rows = users::list_api_keys(&state.pool, session_user.user.id).await?;
    let keys = rows
        .into_iter()
        .map(|k| AppPasswordDto {
            id: k.id.to_string(),
            name: k.name,
            prefix: k.prefix,
            enabled: k.enabled,
            last_used_at: k.last_used_at.map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true)),
            created_at: k.created_at.to_rfc3339_opts(SecondsFormat::Secs, true),
        })
        .collect();
    Ok(Json(AppPasswordListResponse { keys }))
}

#[utoipa::path(
    post,
    path = "/api/app-passwords",
    tag = "app-passwords",
    summary = "Create a new app password",
    request_body = CreateAppPasswordRequest,
    responses(
        (status = 201, description = "App password created (plaintext token shown once)", body = CreateAppPasswordResponse),
        (status = 400, description = "Invalid name")
    )
)]
pub async fn store(
    State(state): State<AppState>,
    session_user: SessionUser,
    Json(body): Json<CreateAppPasswordRequest>,
) -> AppResult<Response> {
    let name = body.name.trim().to_owned();
    if name.is_empty() || name.len() > 32 {
        return Err(AppError::BadRequest(
            "App password label must be 1-32 characters".into(),
        ));
    }

    let mut raw_bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut raw_bytes);
    let raw_token = format!("lib_{}", hex::encode(raw_bytes));
    let prefix: String = raw_token.chars().take(12).collect();
    let key_hash = hash_api_key(&raw_token);

    let k = users::create_api_key(&state.pool, session_user.user.id, &name, &key_hash, &prefix).await?;
    let dto = AppPasswordDto {
        id: k.id.to_string(),
        name: k.name,
        prefix: k.prefix,
        enabled: k.enabled,
        last_used_at: k.last_used_at.map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true)),
        created_at: k.created_at.to_rfc3339_opts(SecondsFormat::Secs, true),
    };

    Ok((
        StatusCode::CREATED,
        Json(CreateAppPasswordResponse {
            key: dto,
            token: raw_token,
        }),
    )
        .into_response())
}

#[utoipa::path(
    delete,
    path = "/api/app-passwords/{id}",
    tag = "app-passwords",
    summary = "Revoke an app password",
    params(("id" = String, Path, description = "App password UUID")),
    responses(
        (status = 200, description = "App password deleted", body = OkResponse),
        (status = 404, description = "App password not found")
    )
)]
pub async fn destroy(
    State(state): State<AppState>,
    session_user: SessionUser,
    Path(id): Path<String>,
) -> AppResult<Json<OkResponse>> {
    let Ok(uuid) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("App password not found".into()));
    };

    let affected = users::delete_api_key(&state.pool, uuid, session_user.user.id).await?;
    if affected == 0 {
        return Err(AppError::NotFound("App password not found".into()));
    }

    Ok(Json(OkResponse { ok: true }))
}
