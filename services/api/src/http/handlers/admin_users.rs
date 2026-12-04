use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::SecondsFormat;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::extractors::AdminUser;
use crate::crypto::hash_password;
use crate::db::models::User;
use crate::db::repos::users;
use crate::error::{AppError, AppResult};
use crate::http::handlers::auth::OkResponse;
use crate::realtime::{self, RealtimeEvent};
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminUserDto {
    pub id: String,
    pub name: String,
    pub email: String,
    pub role: String,
    pub banned: bool,
    pub created_at: String,
}

impl From<&User> for AdminUserDto {
    fn from(user: &User) -> Self {
        Self {
            id: user.id.to_string(),
            name: user.name.clone(),
            email: user.email.clone(),
            role: user.role.clone(),
            banned: user.banned,
            created_at: user.created_at.to_rfc3339_opts(SecondsFormat::Secs, true),
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateUserRequest {
    pub name: String,
    pub email: String,
    pub password: String,
    #[serde(default = "default_role")]
    pub role: String,
}

fn default_role() -> String {
    "user".to_owned()
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateUserRequest {
    pub name: Option<String>,
    pub email: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SetRoleRequest {
    pub role: String,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BanUserRequest {
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetUserPasswordRequest {
    pub new_password: String,
}

#[utoipa::path(
    get,
    path = "/api/admin/users",
    tag = "admin",
    summary = "List all users (admin only)",
    responses(
        (status = 200, description = "Users list", body = Vec<AdminUserDto>)
    )
)]
pub async fn index(_admin: AdminUser, State(state): State<AppState>) -> AppResult<Json<Vec<AdminUserDto>>> {
    let list = users::list_all(&state.pool).await?;
    Ok(Json(list.iter().map(AdminUserDto::from).collect()))
}

#[utoipa::path(
    post,
    path = "/api/admin/users",
    tag = "admin",
    summary = "Create a user (admin only)",
    request_body = CreateUserRequest,
    responses(
        (status = 201, description = "User created", body = AdminUserDto),
        (status = 400, description = "Invalid input"),
        (status = 409, description = "Email already exists")
    )
)]
pub async fn store(
    _admin: AdminUser,
    State(state): State<AppState>,
    Json(body): Json<CreateUserRequest>,
) -> AppResult<Response> {
    let name = body.name.trim().to_owned();
    let email = body.email.trim().to_lowercase();
    if name.is_empty() || !email.contains('@') || body.password.len() < 8 {
        return Err(AppError::BadRequest(
            "Name, valid email, and password (min 8 chars) are required".into(),
        ));
    }

    let role = match body.role.as_str() {
        "admin" => "admin",
        "user" => "user",
        _ => return Err(AppError::BadRequest("Invalid role (must be `user` or `admin`)".into())),
    };
    if users::find_by_email(&state.pool, &email).await?.is_some() {
        return Err(AppError::Conflict("A user with that email already exists".into()));
    }

    let pw_hash = hash_password(body.password, state.keys.argon2_params.clone()).await?;
    let user = users::create_user(&state.pool, &name, &email, &pw_hash, role).await?;
    Ok((StatusCode::CREATED, Json(AdminUserDto::from(&user))).into_response())
}

#[utoipa::path(
    patch,
    path = "/api/admin/users/{id}",
    tag = "admin",
    summary = "Update user name or email (admin only)",
    params(("id" = i64, Path, description = "User ID")),
    request_body = UpdateUserRequest,
    responses(
        (status = 200, description = "User updated", body = AdminUserDto),
        (status = 404, description = "User not found"),
        (status = 409, description = "Email already exists")
    )
)]
pub async fn update_user(
    _admin: AdminUser,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<UpdateUserRequest>,
) -> AppResult<Json<AdminUserDto>> {
    let Some(user) = users::find_by_id(&state.pool, id).await? else {
        return Err(AppError::NotFound("User not found".into()));
    };

    let name = if let Some(raw_name) = body.name.as_deref() {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() || trimmed.len() > 255 {
            return Err(AppError::BadRequest("Invalid display name".into()));
        }
        trimmed.to_owned()
    } else {
        user.name.clone()
    };
    let email = if let Some(raw_email) = body.email.as_deref() {
        let normalized = raw_email.trim().to_lowercase();
        if normalized.is_empty() || !normalized.contains('@') {
            return Err(AppError::BadRequest("Invalid email address".into()));
        }
        normalized
    } else {
        user.email.clone()
    };

    if email != user.email && users::find_by_email(&state.pool, &email).await?.is_some() {
        return Err(AppError::Conflict("A user with that email already exists".into()));
    }

    let Some(updated) = users::update_name_and_email(&state.pool, id, &name, &email).await? else {
        return Err(AppError::NotFound("User not found".into()));
    };
    state.cache.invalidate_opds().await;
    Ok(Json(AdminUserDto::from(&updated)))
}

#[utoipa::path(
    post,
    path = "/api/admin/users/{id}/role",
    tag = "admin",
    summary = "Set user role (admin only)",
    params(("id" = i64, Path, description = "User ID")),
    request_body = SetRoleRequest,
    responses(
        (status = 200, description = "Role updated", body = AdminUserDto),
        (status = 400, description = "Cannot demote last admin"),
        (status = 404, description = "User not found")
    )
)]
pub async fn set_role(
    _admin: AdminUser,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<SetRoleRequest>,
) -> AppResult<Json<AdminUserDto>> {
    let new_role = match body.role.as_str() {
        "admin" => "admin",
        "user" => "user",
        _ => return Err(AppError::BadRequest("Invalid role".into())),
    };

    let mut tx = state.pool.begin().await?;
    let active_admins = users::lock_active_admins(&mut tx).await?;

    let Some(mut user) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Err(AppError::NotFound("User not found".into()));
    };

    if user.is_admin() && !user.banned && new_role != "admin" && active_admins <= 1 {
        return Err(AppError::BadRequest("Cannot demote the last active admin".into()));
    }

    sqlx::query("UPDATE users SET role = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(new_role)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    user.role = new_role.to_owned();

    realtime::publish(
        &state.pool,
        &RealtimeEvent::SessionRescoped {
            user_id: id,
            reason: "role_changed".to_owned(),
        },
    )
    .await;

    Ok(Json(AdminUserDto::from(&user)))
}

#[utoipa::path(
    post,
    path = "/api/admin/users/{id}/ban",
    tag = "admin",
    summary = "Ban a user (admin only)",
    params(("id" = i64, Path, description = "User ID")),
    request_body = BanUserRequest,
    responses(
        (status = 200, description = "User banned", body = AdminUserDto),
        (status = 400, description = "Cannot ban self or last admin"),
        (status = 404, description = "User not found")
    )
)]
pub async fn ban(
    AdminUser(actor): AdminUser,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<BanUserRequest>,
) -> AppResult<Json<AdminUserDto>> {
    if actor.user.id == id {
        return Err(AppError::BadRequest("You cannot ban yourself".into()));
    }

    let mut tx = state.pool.begin().await?;
    let active_admins = users::lock_active_admins(&mut tx).await?;

    let Some(mut user) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Err(AppError::NotFound("User not found".into()));
    };

    if user.is_admin() && !user.banned && active_admins <= 1 {
        return Err(AppError::BadRequest("Cannot ban the last active admin".into()));
    }

    sqlx::query("UPDATE users SET banned = true, ban_reason = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(&body.reason)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE api_keys SET enabled = false WHERE user_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM sessions WHERE user_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    user.banned = true;
    user.ban_reason = body.reason;

    realtime::publish(
        &state.pool,
        &RealtimeEvent::SessionRevoked {
            user_id: id,
            reason: "account_banned".to_owned(),
            revoked_session_tag: None,
            keep_session_tag: None,
        },
    )
    .await;

    Ok(Json(AdminUserDto::from(&user)))
}

#[utoipa::path(
    post,
    path = "/api/admin/users/{id}/unban",
    tag = "admin",
    summary = "Unban a user (admin only)",
    params(("id" = i64, Path, description = "User ID")),
    responses(
        (status = 200, description = "User unbanned", body = AdminUserDto),
        (status = 404, description = "User not found")
    )
)]
pub async fn unban(
    _admin: AdminUser,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<AdminUserDto>> {
    // Unbanning deliberately does NOT re-enable previously disabled api_keys.
    let Some(user) = users::unban_user(&state.pool, id).await? else {
        return Err(AppError::NotFound("User not found".into()));
    };
    Ok(Json(AdminUserDto::from(&user)))
}

#[utoipa::path(
    post,
    path = "/api/admin/users/{id}/password",
    tag = "admin",
    summary = "Set a user's password (admin only)",
    params(("id" = i64, Path, description = "User ID")),
    request_body = SetUserPasswordRequest,
    responses(
        (status = 200, description = "Password updated", body = OkResponse),
        (status = 400, description = "Invalid password"),
        (status = 404, description = "User not found")
    )
)]
pub async fn set_password(
    _admin: AdminUser,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<SetUserPasswordRequest>,
) -> AppResult<Json<OkResponse>> {
    if body.new_password.len() < 8 {
        return Err(AppError::BadRequest("Password must be at least 8 characters".into()));
    }

    if users::find_by_id(&state.pool, id).await?.is_none() {
        return Err(AppError::NotFound("User not found".into()));
    }

    let hashed = hash_password(body.new_password, state.keys.argon2_params.clone()).await?;
    let mut tx = state.pool.begin().await?;
    let res = sqlx::query("UPDATE users SET password = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(&hashed)
        .execute(&mut *tx)
        .await?;
    if res.rows_affected() == 0 {
        let _ = tx.rollback().await;
        return Err(AppError::NotFound("User not found".into()));
    }
    sqlx::query("DELETE FROM sessions WHERE user_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    realtime::publish(
        &state.pool,
        &RealtimeEvent::SessionRevoked {
            user_id: id,
            reason: "password_reset_by_admin".to_owned(),
            revoked_session_tag: None,
            keep_session_tag: None,
        },
    )
    .await;

    Ok(Json(OkResponse { ok: true }))
}

#[utoipa::path(
    delete,
    path = "/api/admin/users/{id}",
    tag = "admin",
    summary = "Delete a user and reassign their books to acting admin",
    params(("id" = i64, Path, description = "User ID")),
    responses(
        (status = 200, description = "User deleted", body = OkResponse),
        (status = 400, description = "Cannot delete self or last admin"),
        (status = 404, description = "User not found")
    )
)]
pub async fn destroy(
    AdminUser(actor): AdminUser,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<OkResponse>> {
    if actor.user.id == id {
        return Err(AppError::BadRequest("You cannot delete your own account".into()));
    }

    let mut tx = state.pool.begin().await?;
    let active_admins = users::lock_active_admins(&mut tx).await?;

    let Some(user) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Err(AppError::NotFound("User not found".into()));
    };

    if user.is_admin() && !user.banned && active_admins <= 1 {
        return Err(AppError::BadRequest("Cannot delete the last active admin".into()));
    }

    sqlx::query("UPDATE books SET created_by = $1 WHERE created_by = $2")
        .bind(actor.user.id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM sessions WHERE user_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    state.cache.invalidate_opds().await;

    realtime::publish(
        &state.pool,
        &RealtimeEvent::SessionRevoked {
            user_id: id,
            reason: "account_deleted".to_owned(),
            revoked_session_tag: None,
            keep_session_tag: None,
        },
    )
    .await;

    Ok(Json(OkResponse { ok: true }))
}
