pub mod models;
pub mod repos;

use std::time::Duration;

use sqlx::Executor;
use sqlx::PgPool;
use sqlx::postgres::{PgListener, PgPoolOptions};

use crate::config::AppConfig;
use crate::error::{AppError, AppResult};

pub async fn create_pool(cfg: &AppConfig) -> AppResult<PgPool> {
    let mut opts = PgPoolOptions::new()
        .max_connections(cfg.db_max_connections)
        .acquire_timeout(Duration::from_secs(10));
    if cfg.db_statement_timeout_secs > 0 {
        let timeout_ms = cfg
            .db_statement_timeout_secs
            .saturating_mul(1000)
            .min(i32::MAX as u64);
        let stmt = format!("SET statement_timeout = '{timeout_ms}ms'");
        opts = opts.after_connect(move |conn, _| {
            let stmt = stmt.clone();
            Box::pin(async move {
                conn.execute(stmt.as_str()).await?;
                Ok(())
            })
        });
    }
    let pool = opts.connect(&cfg.database_url).await?;
    Ok(pool)
}

/// Opens a `PgListener` on a dedicated 1-connection pool so long-lived `LISTEN`
/// sessions never consume slots from the main query `PgPool`.
pub async fn connect_listener(pool: &PgPool) -> Result<PgListener, sqlx::Error> {
    if pool.is_closed() {
        return Err(sqlx::Error::PoolClosed);
    }
    let listener_pool = PgPoolOptions::new()
        .max_connections(1)
        .max_lifetime(None)
        .idle_timeout(None)
        .connect_with((*pool.connect_options()).clone())
        .await?;
    PgListener::connect_with(&listener_pool).await
}

pub async fn run_migrations(pool: &PgPool) -> AppResult<()> {
    let mut conn = pool.acquire().await?;
    let prev_timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&mut *conn)
        .await?;
    conn.execute("SET statement_timeout = 0").await?;
    let res = sqlx::migrate!("./migrations").run(&mut *conn).await;
    let _ = sqlx::query("SELECT set_config('statement_timeout', $1, false)")
        .bind(prev_timeout)
        .execute(&mut *conn)
        .await;
    res.map_err(|e| AppError::Internal(format!("Migration failed: {e}")))?;
    Ok(())
}

pub async fn check_health(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(pool).await.is_ok()
}
