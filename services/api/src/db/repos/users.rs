use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};

use crate::db::models::{ApiKey, SessionRow, User};
use crate::error::AppResult;

pub async fn any_user_exists(pool: &PgPool) -> AppResult<bool> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users)")
        .fetch_one(pool)
        .await?;
    Ok(exists)
}

pub async fn find_by_id(pool: &PgPool, id: i64) -> AppResult<Option<User>> {
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1 LIMIT 1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(user)
}

pub async fn find_by_email(pool: &PgPool, email: &str) -> AppResult<Option<User>> {
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE email = $1 LIMIT 1")
        .bind(email)
        .fetch_optional(pool)
        .await?;
    Ok(user)
}

pub async fn list_all(pool: &PgPool) -> AppResult<Vec<User>> {
    let users = sqlx::query_as::<_, User>("SELECT * FROM users ORDER BY created_at ASC")
        .fetch_all(pool)
        .await?;
    Ok(users)
}

pub async fn create_initial_admin(
    pool: &PgPool,
    name: &str,
    email: &str,
    password_hash: &str,
) -> AppResult<Option<User>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(73421001)")
        .execute(&mut *tx)
        .await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&mut *tx)
        .await?;
    if count > 0 {
        tx.rollback().await?;
        return Ok(None);
    }

    let user = sqlx::query_as::<_, User>(
        "INSERT INTO users (name, email, password, role, banned, created_at, updated_at)
         VALUES ($1, $2, $3, 'admin', false, now(), now())
         RETURNING *",
    )
    .bind(name)
    .bind(email)
    .bind(password_hash)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(Some(user))
}

pub async fn create_user(pool: &PgPool, name: &str, email: &str, password_hash: &str, role: &str) -> AppResult<User> {
    let res = sqlx::query_as::<_, User>(
        "INSERT INTO users (name, email, password, role, banned, created_at, updated_at)
         VALUES ($1, $2, $3, $4, false, now(), now())
         RETURNING *",
    )
    .bind(name)
    .bind(email)
    .bind(password_hash)
    .bind(role)
    .fetch_one(pool)
    .await;
    match res {
        Ok(user) => Ok(user),
        Err(e) => {
            let app_err = crate::error::AppError::from(e);
            if crate::error::is_unique_violation(&app_err, None) {
                return Err(crate::error::AppError::Conflict("Email already in use".into()));
            }
            Err(app_err)
        }
    }
}

pub async fn update_name(pool: &PgPool, user_id: i64, name: &str) -> AppResult<Option<User>> {
    let user = sqlx::query_as::<_, User>("UPDATE users SET name = $2, updated_at = now() WHERE id = $1 RETURNING *")
        .bind(user_id)
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(user)
}

pub async fn update_name_and_email(
    pool: &PgPool,
    user_id: i64,
    name: &str,
    email: &str,
) -> AppResult<Option<User>> {
    let res = sqlx::query_as::<_, User>(
        "UPDATE users SET name = $2, email = $3, updated_at = now() WHERE id = $1 RETURNING *",
    )
    .bind(user_id)
    .bind(name)
    .bind(email)
    .fetch_optional(pool)
    .await;
    match res {
        Ok(user) => Ok(user),
        Err(e) => {
            let app_err = crate::error::AppError::from(e);
            if crate::error::is_unique_violation(&app_err, None) {
                return Err(crate::error::AppError::Conflict("Email already in use".into()));
            }
            Err(app_err)
        }
    }
}

pub async fn update_password(pool: &PgPool, user_id: i64, password_hash: &str) -> AppResult<()> {
    sqlx::query("UPDATE users SET password = $2, updated_at = now() WHERE id = $1")
        .bind(user_id)
        .bind(password_hash)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn update_password_and_clear_sessions(pool: &PgPool, user_id: i64, password_hash: &str) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE users SET password = $2, updated_at = now() WHERE id = $1")
        .bind(user_id)
        .bind(password_hash)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM sessions WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn unban_user(pool: &PgPool, user_id: i64) -> AppResult<Option<User>> {
    let user = sqlx::query_as::<_, User>(
        "UPDATE users SET banned = false, ban_reason = NULL, ban_expires = NULL, updated_at = now() WHERE id = $1 RETURNING *",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(user)
}

pub async fn lock_active_admins(tx: &mut Transaction<'_, Postgres>) -> AppResult<usize> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM users
         WHERE banned = false
           AND EXISTS (
               SELECT 1 FROM unnest(string_to_array(lower(role), ',')) AS r WHERE btrim(r) = 'admin'
           )
         ORDER BY id ASC
         FOR UPDATE",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(ids.len())
}

pub async fn list_sessions(pool: &PgPool, user_id: i64) -> AppResult<Vec<SessionRow>> {
    let rows = sqlx::query_as::<_, SessionRow>(
        "SELECT id, user_id, ip_address, user_agent, payload, last_activity, created_at, expires_at
         FROM sessions
         WHERE user_id = $1 AND expires_at > now()
         ORDER BY last_activity DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_api_keys(pool: &PgPool, user_id: i64) -> AppResult<Vec<ApiKey>> {
    let rows = sqlx::query_as::<_, ApiKey>(
        "SELECT id, user_id, name, key_hash, prefix, enabled, last_used_at, created_at
         FROM api_keys
         WHERE user_id = $1
         ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn create_api_key(
    pool: &PgPool,
    user_id: i64,
    name: &str,
    key_hash: &str,
    prefix: &str,
) -> AppResult<ApiKey> {
    let row = sqlx::query_as::<_, ApiKey>(
        "INSERT INTO api_keys (user_id, name, key_hash, prefix)
         VALUES ($1, $2, $3, $4)
         RETURNING id, user_id, name, key_hash, prefix, enabled, last_used_at, created_at",
    )
    .bind(user_id)
    .bind(name)
    .bind(key_hash)
    .bind(prefix)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

pub async fn delete_api_key(pool: &PgPool, id: uuid::Uuid, user_id: i64) -> AppResult<u64> {
    let res = sqlx::query("DELETE FROM api_keys WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

pub async fn active_api_key_summary(pool: &PgPool, user_id: i64) -> AppResult<(i64, Option<DateTime<Utc>>)> {
    let row: (i64, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT count(*), MAX(created_at)
         FROM api_keys
         WHERE user_id = $1 AND enabled = true",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await?;
    Ok(row)
}
