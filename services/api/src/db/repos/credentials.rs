use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::error::AppResult;

pub async fn get_kosync_credential(pool: &PgPool, user_id: i64) -> AppResult<Option<(String, DateTime<Utc>)>> {
    let row = sqlx::query_as::<_, (String, DateTime<Utc>)>(
        "SELECT username, updated_at FROM kosync_credentials WHERE user_id = $1 LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn has_kosync_credential(pool: &PgPool, user_id: i64) -> AppResult<bool> {
    let ok: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM kosync_credentials WHERE user_id = $1)")
        .bind(user_id)
        .fetch_one(pool)
        .await?;
    Ok(ok)
}

pub async fn is_kosync_username_taken(pool: &PgPool, username: &str, exclude_user_id: i64) -> AppResult<bool> {
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM kosync_credentials WHERE username = $1 AND user_id <> $2)")
            .bind(username)
            .bind(exclude_user_id)
            .fetch_one(pool)
            .await?;
    Ok(taken)
}

pub async fn upsert_kosync_credential(pool: &PgPool, user_id: i64, username: &str, secret_hash: &str) -> AppResult<()> {
    let res = sqlx::query(
        "INSERT INTO kosync_credentials (user_id, username, secret_hash)
         VALUES ($1, $2, $3)
         ON CONFLICT (user_id) DO UPDATE
         SET username = EXCLUDED.username,
             secret_hash = EXCLUDED.secret_hash,
             updated_at = now()",
    )
    .bind(user_id)
    .bind(username)
    .bind(secret_hash)
    .execute(pool)
    .await;
    if let Err(e) = res {
        let app_err = crate::error::AppError::from(e);
        if crate::error::is_unique_violation(&app_err, None) {
            return Err(crate::error::AppError::Conflict(
                "KoSync username is already taken".into(),
            ));
        }
        return Err(app_err);
    }
    Ok(())
}

pub async fn delete_kosync_credential(pool: &PgPool, user_id: i64) -> AppResult<u64> {
    let res = sqlx::query("DELETE FROM kosync_credentials WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

pub async fn get_service_credential(
    pool: &PgPool,
    service: &str,
    user_id: i64,
) -> AppResult<Option<(String, DateTime<Utc>)>> {
    let row = sqlx::query_as::<_, (String, DateTime<Utc>)>(
        "SELECT username, updated_at
         FROM service_credentials
         WHERE service = $1 AND user_id = $2
         LIMIT 1",
    )
    .bind(service)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn upsert_service_credential(
    pool: &PgPool,
    service: &str,
    user_id: i64,
    username: &str,
    sealed_secret: &str,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO service_credentials (service, user_id, username, password_hash)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (service, user_id) DO UPDATE
         SET username = EXCLUDED.username,
             password_hash = EXCLUDED.password_hash,
             updated_at = now()",
    )
    .bind(service)
    .bind(user_id)
    .bind(username)
    .bind(sealed_secret)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete_service_credential(pool: &PgPool, service: &str, user_id: i64) -> AppResult<u64> {
    let res = sqlx::query("DELETE FROM service_credentials WHERE service = $1 AND user_id = $2")
        .bind(service)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}
