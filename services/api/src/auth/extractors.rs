use axum::extract::FromRequestParts;
use axum::http::header::{AUTHORIZATION, USER_AGENT};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use base64::Engine as _;
use sqlx::{PgPool, Row};

use crate::crypto::{AppKeys, hash_api_key};
use crate::db::models::User;
use crate::error::AppError;
use crate::state::AppState;

pub const SESSION_COOKIE_NAME: &str = "libris_session";

pub fn build_session_cookie(session_id: String, lifetime_secs: i64, secure: bool) -> Cookie<'static> {
    Cookie::build((SESSION_COOKIE_NAME, session_id))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(secure)
        .max_age(time::Duration::seconds(lifetime_secs))
        .build()
}

pub fn clear_session_cookie(secure: bool) -> Cookie<'static> {
    Cookie::build((SESSION_COOKIE_NAME, ""))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(secure)
        .max_age(time::Duration::seconds(0))
        .build()
}

pub fn extract_app_password_token(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok())
        && let Some(bearer) = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer "))
    {
        let trimmed = bearer.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

pub fn extract_client_ip(headers: &HeaderMap, peer_ip: Option<std::net::IpAddr>, state: &AppState) -> Option<String> {
    crate::http::middleware::resolve_client_ip(
        headers,
        peer_ip,
        state.config.trust_proxy_headers,
        &state.config.trusted_proxies,
    )
    .map(|ip| ip.to_string())
}

fn api_key_touch_cache() -> &'static moka::future::Cache<String, ()> {
    static CACHE: std::sync::OnceLock<moka::future::Cache<String, ()>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        moka::future::Cache::builder()
            .max_capacity(4096)
            .time_to_live(std::time::Duration::from_secs(60))
            .build()
    })
}

async fn find_user_by_api_key(pool: &PgPool, raw_token: &str) -> Result<Option<User>, AppError> {
    let key_hash = hash_api_key(raw_token);
    let row = sqlx::query(
        "SELECT u.*,
                (k.last_used_at IS NULL OR k.last_used_at < now() - interval '60 seconds') AS needs_touch
         FROM api_keys k
         JOIN users u ON u.id = k.user_id
         WHERE k.key_hash = $1 AND k.enabled = true AND u.banned = false
         LIMIT 1",
    )
    .bind(&key_hash)
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    let needs_touch: bool = row.try_get("needs_touch")?;
    let user = sqlx::FromRow::from_row(&row)?;

    if needs_touch && api_key_touch_cache().get(&key_hash).await.is_none() {
        api_key_touch_cache().insert(key_hash.clone(), ()).await;
        let pool_bg = pool.clone();
        let hash_bg = key_hash;
        tokio::spawn(async move {
            let _ = sqlx::query("UPDATE api_keys SET last_used_at = now() WHERE key_hash = $1")
                .bind(hash_bg)
                .execute(&pool_bg)
                .await;
        });
    }

    Ok(Some(user))
}

async fn resolve_session_user(parts: &Parts, state: &AppState) -> Result<Option<(User, String)>, AppError> {
    let jar = SignedCookieJar::from_headers(&parts.headers, state.keys.cookie_key.clone());
    let Some(cookie) = jar.get(SESSION_COOKIE_NAME) else {
        return Ok(None);
    };
    let session_id = cookie.value().to_owned();
    if session_id.is_empty() {
        return Ok(None);
    }

    let Some(session_row) = state.sessions.read(&session_id).await? else {
        return Ok(None);
    };
    let Some(user_id) = session_row.user_id else {
        return Ok(None);
    };

    let Some(user) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1 LIMIT 1")
        .bind(user_id)
        .fetch_optional(&state.pool)
        .await?
    else {
        return Ok(None);
    };

    if user.banned {
        return Ok(None);
    }

    let peer_ip = parts
        .extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip());
    let ip = extract_client_ip(&parts.headers, peer_ip, state);
    let ua = parts
        .headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let _ = state
        .sessions
        .touch(&session_id, user.id, ip.as_deref(), ua.as_deref())
        .await;

    Ok(Some((user, session_id)))
}

#[derive(Debug, Clone)]
pub struct SessionUser {
    pub user: User,
    pub session_id: String,
}

impl FromRequestParts<AppState> for SessionUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        if extract_app_password_token(&parts.headers).is_some() {
            return Err(AppError::Forbidden("App passwords cannot access this endpoint".into()));
        }

        let Some((user, session_id)) = resolve_session_user(parts, state).await? else {
            return Err(AppError::Unauthorized("Unauthorized".into()));
        };

        Ok(Self { user, session_id })
    }
}

#[derive(Debug, Clone)]
pub struct AdminUser(pub SessionUser);

impl FromRequestParts<AppState> for AdminUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let session_user = SessionUser::from_request_parts(parts, state).await?;
        if !session_user.user.is_admin() {
            return Err(AppError::Forbidden("Admin privileges required".into()));
        }
        Ok(Self(session_user))
    }
}

#[derive(Debug, Clone)]
pub struct ApiCaller(pub User);

impl FromRequestParts<AppState> for ApiCaller {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        if let Some(token) = extract_app_password_token(&parts.headers) {
            if let Some(user) = find_user_by_api_key(&state.pool, &token).await?
                && !user.banned
            {
                return Ok(Self(user));
            }
            return Err(AppError::Unauthorized("Unauthorized".into()));
        }

        if let Some((user, _)) = resolve_session_user(parts, state).await? {
            return Ok(Self(user));
        }

        Err(AppError::Unauthorized("Unauthorized".into()))
    }
}

#[derive(Debug, Clone)]
pub struct OpdsUser(pub User);

impl FromRequestParts<AppState> for OpdsUser {
    type Rejection = (StatusCode, [(&'static str, &'static str); 1], &'static str);

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let unauth = || {
            (
                StatusCode::UNAUTHORIZED,
                [("WWW-Authenticate", "Basic realm=\"Libris OPDS\"")],
                "Unauthorized",
            )
        };

        let Some(auth_header) = parts.headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
            return Err(unauth());
        };
        let Some(encoded) = auth_header
            .strip_prefix("Basic ")
            .or_else(|| auth_header.strip_prefix("basic "))
        else {
            return Err(unauth());
        };
        let Ok(decoded_bytes) = base64::engine::general_purpose::STANDARD.decode(encoded.trim()) else {
            return Err(unauth());
        };
        let Ok(decoded) = String::from_utf8(decoded_bytes) else {
            return Err(unauth());
        };
        let Some((_, password)) = decoded.split_once(':') else {
            return Err(unauth());
        };
        if password.is_empty() {
            return Err(unauth());
        }

        match find_user_by_api_key(&state.pool, password).await {
            Ok(Some(user)) if !user.banned => Ok(Self(user)),
            Ok(_) => Err(unauth()),
            Err(err) => {
                tracing::error!(error = %err, "OPDS authentication database query failed");
                Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    [("Content-Type", "text/plain")],
                    "Service Unavailable",
                ))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct KosyncUser(pub User);

impl FromRequestParts<AppState> for KosyncUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let Some(username) = parts
            .headers
            .get("x-auth-user")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(AppError::Unauthorized("Unauthorized".into()));
        };
        let Some(wire_secret) = parts
            .headers
            .get("x-auth-key")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(AppError::Unauthorized("Unauthorized".into()));
        };

        if let Some(user) = authenticate_kosync(&state.pool, &state.keys, username, wire_secret).await? {
            return Ok(Self(user));
        }
        Err(AppError::Unauthorized("Unauthorized".into()))
    }
}

pub async fn authenticate_kosync(
    pool: &PgPool,
    keys: &AppKeys,
    username: &str,
    wire_secret: &str,
) -> Result<Option<User>, AppError> {
    let row = sqlx::query(
        "SELECT kc.user_id, kc.secret_hash, u.banned
         FROM kosync_credentials kc
         JOIN users u ON u.id = kc.user_id
         WHERE kc.username = $1
         LIMIT 1",
    )
    .bind(username)
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    let banned: bool = row.try_get("banned")?;
    if banned {
        return Ok(None);
    }
    let stored: String = row.try_get("secret_hash")?;
    if !keys.verify_kosync_secret(wire_secret, &stored)? {
        return Ok(None);
    }

    let user_id: i64 = row.try_get("user_id")?;
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1 LIMIT 1")
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    Ok(user.filter(|u| !u.banned))
}
