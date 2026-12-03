use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::header::USER_AGENT;
use axum::response::{IntoResponse, Response};
use axum_extra::extract::cookie::SignedCookieJar;
use chrono::SecondsFormat;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::extractors::{
    SESSION_COOKIE_NAME, SessionUser, build_session_cookie, clear_session_cookie, extract_client_ip,
};
use crate::crypto::{hash_password, session_tag, verify_dummy_password, verify_password};
use crate::db::models::User;
use crate::db::repos::users;
use crate::error::{AppError, AppResult};
use crate::realtime::{self, RealtimeEvent};
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuthUserDto {
    pub id: String,
    pub name: String,
    pub email: String,
    pub role: String,
    pub banned: bool,
}

impl From<&User> for AuthUserDto {
    fn from(user: &User) -> Self {
        Self {
            id: user.id.to_string(),
            name: user.name.clone(),
            email: user.email.clone(),
            role: user.role.clone(),
            banned: user.banned,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuthSessionResponse {
    pub user: AuthUserDto,
    pub session_tag: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SignInRequest {
    pub email: String,
    pub password: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateProfileRequest {
    pub name: String,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
    #[serde(default)]
    pub revoke_other_sessions: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfoDto {
    pub id: String,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    pub last_activity: String,
    pub created_at: String,
    pub expires_at: String,
    pub is_current: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OkResponse {
    pub ok: bool,
}

#[utoipa::path(
    post,
    path = "/api/auth/sign-in",
    tag = "auth",
    summary = "Sign in with email and password",
    request_body = SignInRequest,
    responses(
        (status = 200, description = "Signed in", body = AuthSessionResponse),
        (status = 401, description = "Invalid credentials")
    )
)]
pub async fn sign_in(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    headers: HeaderMap,
    Json(body): Json<SignInRequest>,
) -> AppResult<Response> {
    let email = body.email.trim().to_lowercase();
    let Some(user) = users::find_by_email(&state.pool, &email).await? else {
        verify_dummy_password(body.password).await;
        return Err(AppError::Unauthorized("Invalid email or password".into()));
    };

    if user.banned {
        verify_dummy_password(body.password).await;
        return Err(AppError::Unauthorized("Invalid email or password".into()));
    }

    if !verify_password(body.password, user.password.clone()).await {
        return Err(AppError::Unauthorized("Invalid email or password".into()));
    }

    // Rotate any existing session cookie on sign-in.
    if let Some(old) = jar.get(SESSION_COOKIE_NAME) {
        let _ = state.sessions.destroy(old.value()).await;
    }

    let ip = extract_client_ip(&headers, &state);
    let ua = headers.get(USER_AGENT).and_then(|v| v.to_str().ok());
    let session_id = state.sessions.create(user.id, ip.as_deref(), ua).await?;
    let cookie = build_session_cookie(
        session_id.clone(),
        state.sessions.lifetime_secs(),
        state.config.session_cookie_secure,
    );

    let resp = AuthSessionResponse {
        user: AuthUserDto::from(&user),
        session_tag: session_tag(&session_id),
    };
    Ok((jar.add(cookie), Json(resp)).into_response())
}

#[utoipa::path(
    post,
    path = "/api/auth/sign-out",
    tag = "auth",
    summary = "Sign out current session",
    responses(
        (status = 200, description = "Signed out", body = OkResponse)
    )
)]
pub async fn sign_out(State(state): State<AppState>, jar: SignedCookieJar) -> AppResult<Response> {
    if let Some(cookie) = jar.get(SESSION_COOKIE_NAME) {
        let sid = cookie.value().to_owned();
        if let Ok(Some(row)) = state.sessions.read(&sid).await {
            let _ = state.sessions.destroy(&sid).await;
            if let Some(uid) = row.user_id {
                realtime::publish(
                    &state.pool,
                    &RealtimeEvent::SessionRevoked {
                        user_id: uid,
                        reason: "signed_out".to_owned(),
                        revoked_session_tag: Some(session_tag(&sid)),
                        keep_session_tag: None,
                    },
                )
                .await;
            }
        }
    }

    let cleared = clear_session_cookie(state.config.session_cookie_secure);
    Ok((jar.remove(cleared), Json(OkResponse { ok: true })).into_response())
}

#[utoipa::path(
    get,
    path = "/api/auth/session",
    tag = "auth",
    summary = "Get current authenticated user",
    responses(
        (status = 200, description = "Current session", body = AuthSessionResponse),
        (status = 401, description = "Unauthenticated")
    )
)]
pub async fn session(session_user: SessionUser) -> Json<AuthSessionResponse> {
    Json(AuthSessionResponse {
        user: AuthUserDto::from(&session_user.user),
        session_tag: session_tag(&session_user.session_id),
    })
}

#[utoipa::path(
    patch,
    path = "/api/auth/profile",
    tag = "auth",
    summary = "Update current user's display name",
    request_body = UpdateProfileRequest,
    responses(
        (status = 200, description = "Profile updated", body = AuthSessionResponse),
        (status = 400, description = "Invalid name")
    )
)]
pub async fn update_profile(
    State(state): State<AppState>,
    session_user: SessionUser,
    Json(body): Json<UpdateProfileRequest>,
) -> AppResult<Json<AuthSessionResponse>> {
    let name = body.name.trim().to_owned();
    if name.is_empty() || name.len() > 255 {
        return Err(AppError::BadRequest("Invalid display name".into()));
    }

    let updated = users::update_name(&state.pool, session_user.user.id, &name).await?;
    Ok(Json(AuthSessionResponse {
        user: AuthUserDto::from(&updated),
        session_tag: session_tag(&session_user.session_id),
    }))
}

#[utoipa::path(
    post,
    path = "/api/auth/change-password",
    tag = "auth",
    summary = "Change current user's password",
    request_body = ChangePasswordRequest,
    responses(
        (status = 200, description = "Password updated", body = OkResponse),
        (status = 400, description = "Invalid input or wrong current password")
    )
)]
pub async fn change_password(
    State(state): State<AppState>,
    session_user: SessionUser,
    jar: SignedCookieJar,
    headers: HeaderMap,
    Json(body): Json<ChangePasswordRequest>,
) -> AppResult<Response> {
    if !verify_password(body.current_password, session_user.user.password.clone()).await {
        return Err(AppError::bad_request_code(
            "Current password is incorrect",
            "INVALID_PASSWORD",
        ));
    }

    if body.new_password.len() < 8 {
        return Err(AppError::BadRequest(
            "New password must be at least 8 characters".into(),
        ));
    }

    let hashed = hash_password(body.new_password, state.keys.argon2_params.clone()).await?;
    users::update_password(&state.pool, session_user.user.id, &hashed).await?;

    if body.revoke_other_sessions {
        let keep_tag = session_tag(&session_user.session_id);
        state
            .sessions
            .destroy_others(session_user.user.id, &session_user.session_id)
            .await?;

        // Rotate current session token as well and notify sibling tabs.
        let ip = extract_client_ip(&headers, &state);
        let ua = headers.get(USER_AGENT).and_then(|v| v.to_str().ok());
        let new_sid = state.sessions.create(session_user.user.id, ip.as_deref(), ua).await?;
        let _ = state.sessions.destroy(&session_user.session_id).await;

        realtime::publish(
            &state.pool,
            &RealtimeEvent::SessionRevoked {
                user_id: session_user.user.id,
                reason: "other_sessions_revoked".to_owned(),
                revoked_session_tag: None,
                keep_session_tag: Some(keep_tag),
            },
        )
        .await;

        let cookie = build_session_cookie(
            new_sid,
            state.sessions.lifetime_secs(),
            state.config.session_cookie_secure,
        );
        return Ok((jar.add(cookie), Json(OkResponse { ok: true })).into_response());
    }

    Ok(Json(OkResponse { ok: true }).into_response())
}

#[utoipa::path(
    get,
    path = "/api/auth/sessions",
    tag = "auth",
    summary = "List active sessions for current user",
    responses(
        (status = 200, description = "List of active sessions", body = Vec<SessionInfoDto>)
    )
)]
pub async fn list_sessions(
    State(state): State<AppState>,
    session_user: SessionUser,
) -> AppResult<Json<Vec<SessionInfoDto>>> {
    let rows = users::list_sessions(&state.pool, session_user.user.id).await?;
    let out = rows
        .into_iter()
        .map(|row| SessionInfoDto {
            is_current: row.id == session_user.session_id,
            id: row.id,
            ip_address: row.ip_address,
            user_agent: row.user_agent,
            last_activity: row.last_activity.to_rfc3339_opts(SecondsFormat::Secs, true),
            created_at: row.created_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            expires_at: row.expires_at.to_rfc3339_opts(SecondsFormat::Secs, true),
        })
        .collect();

    Ok(Json(out))
}

#[utoipa::path(
    delete,
    path = "/api/auth/sessions/{id}",
    tag = "auth",
    summary = "Revoke a specific session",
    params(
        ("id" = String, Path, description = "Session ID")
    ),
    responses(
        (status = 200, description = "Session revoked", body = OkResponse),
        (status = 404, description = "Session not found")
    )
)]
pub async fn revoke_session(
    State(state): State<AppState>,
    session_user: SessionUser,
    Path(id): Path<String>,
) -> AppResult<Json<OkResponse>> {
    let revoked_tag = session_tag(&id);
    let affected = state.sessions.destroy_by_id_and_user(&id, session_user.user.id).await?;
    if affected == 0 {
        return Err(AppError::NotFound("Session not found".into()));
    }

    realtime::publish(
        &state.pool,
        &RealtimeEvent::SessionRevoked {
            user_id: session_user.user.id,
            reason: "session_revoked".to_owned(),
            revoked_session_tag: Some(revoked_tag),
            keep_session_tag: None,
        },
    )
    .await;

    Ok(Json(OkResponse { ok: true }))
}

#[utoipa::path(
    delete,
    path = "/api/auth/sessions",
    tag = "auth",
    summary = "Revoke all other sessions for current user",
    responses(
        (status = 200, description = "Other sessions revoked", body = OkResponse)
    )
)]
pub async fn revoke_other_sessions(
    State(state): State<AppState>,
    session_user: SessionUser,
) -> AppResult<Json<OkResponse>> {
    let keep_tag = session_tag(&session_user.session_id);
    state
        .sessions
        .destroy_others(session_user.user.id, &session_user.session_id)
        .await?;

    realtime::publish(
        &state.pool,
        &RealtimeEvent::SessionRevoked {
            user_id: session_user.user.id,
            reason: "other_sessions_revoked".to_owned(),
            revoked_session_tag: None,
            keep_session_tag: Some(keep_tag),
        },
    )
    .await;

    Ok(Json(OkResponse { ok: true }))
}
