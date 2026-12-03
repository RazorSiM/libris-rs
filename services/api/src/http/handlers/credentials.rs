use axum::Json;
use axum::extract::{Path, State};
use chrono::SecondsFormat;
use md5::{Digest as _, Md5};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::extractors::SessionUser;
use crate::db::repos::credentials;
use crate::error::{AppError, AppResult};
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialStatusResponse {
    pub configured: bool,
    pub username: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct PutCredentialRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CredentialUpdatedResponse {
    pub configured: bool,
    pub username: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CredentialDeletedResponse {
    pub deleted: bool,
}

#[utoipa::path(
    get,
    path = "/api/credentials/{service}",
    tag = "credentials",
    summary = "Check service credentials (kosync or hardcover)",
    params(("service" = String, Path, description = "Service name: kosync or hardcover")),
    responses(
        (status = 200, description = "Credential status", body = CredentialStatusResponse),
        (status = 400, description = "Unsupported service")
    )
)]
pub async fn show(
    State(state): State<AppState>,
    session_user: SessionUser,
    Path(service): Path<String>,
) -> AppResult<Json<CredentialStatusResponse>> {
    match service.as_str() {
        "kosync" => {
            if let Some((username, updated_at)) =
                credentials::get_kosync_credential(&state.pool, session_user.user.id).await?
            {
                Ok(Json(CredentialStatusResponse {
                    configured: true,
                    username: Some(username),
                    updated_at: Some(updated_at.to_rfc3339_opts(SecondsFormat::Secs, true)),
                }))
            } else {
                Ok(Json(CredentialStatusResponse {
                    configured: false,
                    username: None,
                    updated_at: None,
                }))
            }
        }
        "hardcover" => {
            if let Some((username, updated_at)) =
                credentials::get_service_credential(&state.pool, "hardcover", session_user.user.id).await?
            {
                Ok(Json(CredentialStatusResponse {
                    configured: true,
                    username: Some(username),
                    updated_at: Some(updated_at.to_rfc3339_opts(SecondsFormat::Secs, true)),
                }))
            } else {
                Ok(Json(CredentialStatusResponse {
                    configured: false,
                    username: None,
                    updated_at: None,
                }))
            }
        }
        _ => Err(AppError::BadRequest("Unsupported service".into())),
    }
}

#[utoipa::path(
    put,
    path = "/api/credentials/{service}",
    tag = "credentials",
    summary = "Set or update service credentials",
    params(("service" = String, Path, description = "Service name: kosync or hardcover")),
    request_body = PutCredentialRequest,
    responses(
        (status = 200, description = "Credentials updated", body = CredentialUpdatedResponse),
        (status = 400, description = "Invalid input"),
        (status = 409, description = "Username already taken")
    )
)]
pub async fn update(
    State(state): State<AppState>,
    session_user: SessionUser,
    Path(service): Path<String>,
    Json(body): Json<PutCredentialRequest>,
) -> AppResult<Json<CredentialUpdatedResponse>> {
    let username = body.username.trim().to_owned();
    let password = body.password.trim().to_owned();
    if username.is_empty() || password.is_empty() {
        return Err(AppError::BadRequest("Username and password/token are required".into()));
    }

    match service.as_str() {
        "kosync" => {
            if password.len() < 12 {
                return Err(AppError::BadRequest(
                    "KoSync password must be at least 12 characters".into(),
                ));
            }
            // KOReader sends md5(password) as x-auth-key on the wire.
            let wire_value = hex::encode(Md5::digest(password.as_bytes()));
            let secret_hash = state.keys.hash_kosync_secret(&wire_value)?;

            if credentials::is_kosync_username_taken(&state.pool, &username, session_user.user.id).await? {
                return Err(AppError::Conflict(format!(
                    "KoSync username '{username}' is already taken"
                )));
            }

            credentials::upsert_kosync_credential(&state.pool, session_user.user.id, &username, &secret_hash).await?;
            Ok(Json(CredentialUpdatedResponse {
                configured: true,
                username,
            }))
        }
        "hardcover" => {
            let sealed = state.keys.encrypt_secret(&password)?;
            credentials::upsert_service_credential(&state.pool, "hardcover", session_user.user.id, &username, &sealed)
                .await?;
            Ok(Json(CredentialUpdatedResponse {
                configured: true,
                username,
            }))
        }
        _ => Err(AppError::BadRequest("Unsupported service".into())),
    }
}

#[utoipa::path(
    delete,
    path = "/api/credentials/{service}",
    tag = "credentials",
    summary = "Delete service credentials",
    params(("service" = String, Path, description = "Service name: kosync or hardcover")),
    responses(
        (status = 200, description = "Credentials deleted", body = CredentialDeletedResponse),
        (status = 404, description = "Not found")
    )
)]
pub async fn destroy(
    State(state): State<AppState>,
    session_user: SessionUser,
    Path(service): Path<String>,
) -> AppResult<Json<CredentialDeletedResponse>> {
    let affected = match service.as_str() {
        "kosync" => credentials::delete_kosync_credential(&state.pool, session_user.user.id).await?,
        "hardcover" => credentials::delete_service_credential(&state.pool, "hardcover", session_user.user.id).await?,
        _ => return Err(AppError::BadRequest("Unsupported service".into())),
    };

    if affected == 0 {
        return Err(AppError::NotFound("No credentials found for this service".into()));
    }

    Ok(Json(CredentialDeletedResponse { deleted: true }))
}
