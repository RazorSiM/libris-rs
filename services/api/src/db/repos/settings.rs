use sqlx::PgPool;

use crate::error::AppResult;

pub async fn get_bool(pool: &PgPool, key: &str, default: bool) -> AppResult<bool> {
    let val = sqlx::query_scalar::<_, serde_json::Value>("SELECT value FROM app_settings WHERE key = $1 LIMIT 1")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(val.and_then(|v| v.as_bool()).unwrap_or(default))
}

pub async fn set_bool(pool: &PgPool, key: &str, val: bool) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO app_settings (key, value)
         VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
    )
    .bind(key)
    .bind(serde_json::Value::Bool(val))
    .execute(pool)
    .await?;
    Ok(())
}
