use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::crypto::hash_password;
use crate::db::repos::users;
use crate::error::{AppError, AppResult};
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetupStatusResponse {
    pub required: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SetupRequest {
    pub name: String,
    pub email: String,
    pub password: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SetupUserDto {
    pub id: String,
    pub name: String,
    pub email: String,
    pub role: String,
}

#[utoipa::path(
    get,
    path = "/api/setup",
    tag = "setup",
    summary = "Check if first-run setup is required",
    responses(
        (status = 200, description = "Setup status", body = SetupStatusResponse)
    )
)]
pub async fn status(State(state): State<AppState>) -> AppResult<Json<SetupStatusResponse>> {
    let has_users = users::any_user_exists(&state.pool).await?;
    Ok(Json(SetupStatusResponse { required: !has_users }))
}

#[utoipa::path(
    post,
    path = "/api/setup",
    tag = "setup",
    summary = "Create the initial admin account",
    request_body = SetupRequest,
    responses(
        (status = 201, description = "Initial admin created", body = SetupUserDto),
        (status = 400, description = "Invalid input"),
        (status = 409, description = "Setup already completed")
    )
)]
pub async fn store(State(state): State<AppState>, Json(body): Json<SetupRequest>) -> AppResult<Response> {
    let name = body.name.trim().to_owned();
    let email = body.email.trim().to_lowercase();
    if name.is_empty() || !email.contains('@') || body.password.len() < 8 {
        return Err(AppError::BadRequest(
            "Name, valid email, and password (min 8 chars) are required".into(),
        ));
    }

    if users::any_user_exists(&state.pool).await? {
        return Err(AppError::Conflict("Setup has already been completed".into()));
    }

    let password_hash = hash_password(body.password, state.keys.argon2_params.clone()).await?;
    let Some(user) = users::create_initial_admin(&state.pool, &name, &email, &password_hash).await? else {
        return Err(AppError::Conflict("Setup has already been completed".into()));
    };

    Ok((
        StatusCode::CREATED,
        Json(SetupUserDto {
            id: user.id.to_string(),
            name: user.name,
            email: user.email,
            role: user.role,
        }),
    )
        .into_response())
}
