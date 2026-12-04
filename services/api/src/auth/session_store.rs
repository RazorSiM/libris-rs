use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::models::SessionRow;
use crate::error::AppResult;

const MAX_WRITE_CACHE_ENTRIES: usize = 4096;
const WRITE_DEBOUNCE: Duration = Duration::from_secs(30);

type WriteCacheMap = HashMap<String, (Instant, Option<i64>)>;

/// PostgreSQL-backed session store with 30s debounced activity writes.
///
/// Reads always query PostgreSQL directly so bans, logouts, and session revocations
/// take effect immediately. Activity touches on `GET` requests are debounced in-memory
/// for 30s to avoid row-lock contention under concurrent reads.
#[derive(Clone)]
pub struct SmartPgSessionStore {
    pool: PgPool,
    lifetime: Duration,
    last_writes: Arc<RwLock<WriteCacheMap>>,
}

impl SmartPgSessionStore {
    pub fn new(pool: PgPool, lifetime: Duration) -> Self {
        Self {
            pool,
            lifetime,
            last_writes: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn lifetime_secs(&self) -> i64 {
        i64::try_from(self.lifetime.as_secs()).unwrap_or(i64::MAX)
    }

    pub fn evict(&self, id: &str) {
        self.last_writes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
    }

    pub fn evict_others(&self, user_id: i64, except: &str) {
        self.last_writes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|k, (_, uid)| k == except || *uid != Some(user_id));
    }

    pub async fn read(&self, id: &str) -> AppResult<Option<SessionRow>> {
        let row = sqlx::query_as::<_, SessionRow>(
            "SELECT id, user_id, ip_address, user_agent, payload, last_activity, created_at, expires_at
             FROM sessions
             WHERE id = $1 AND expires_at > now()
             LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    pub async fn create(&self, user_id: i64, ip_address: Option<&str>, user_agent: Option<&str>) -> AppResult<String> {
        let id = Uuid::new_v4().simple().to_string();
        let lifetime_secs = self.lifetime_secs() as f64;
        sqlx::query(
            "INSERT INTO sessions (id, user_id, ip_address, user_agent, payload, last_activity, created_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, now(), now(), now() + ($6 * interval '1 second'))",
        )
        .bind(&id)
        .bind(user_id)
        .bind(ip_address)
        .bind(user_agent)
        .bind(json!({ "user_id": user_id }))
        .bind(lifetime_secs)
        .execute(&self.pool)
        .await?;

        self.record_write(&id, Some(user_id));
        Ok(id)
    }

    pub async fn touch(
        &self,
        id: &str,
        user_id: i64,
        ip_address: Option<&str>,
        user_agent: Option<&str>,
    ) -> AppResult<()> {
        let now = Instant::now();
        {
            let guard = self.last_writes.read().unwrap_or_else(|e| e.into_inner());
            if let Some((last_at, last_uid)) = guard.get(id)
                && *last_uid == Some(user_id)
                && now.saturating_duration_since(*last_at) < WRITE_DEBOUNCE
            {
                return Ok(());
            }
        }

        let lifetime_secs = self.lifetime_secs() as f64;
        sqlx::query(
            "UPDATE sessions
             SET last_activity = now(),
                 expires_at = now() + ($2 * interval '1 second'),
                 ip_address = COALESCE($3, ip_address),
                 user_agent = COALESCE($4, user_agent)
             WHERE id = $1",
        )
        .bind(id)
        .bind(lifetime_secs)
        .bind(ip_address)
        .bind(user_agent)
        .execute(&self.pool)
        .await?;

        self.record_write(id, Some(user_id));
        Ok(())
    }

    pub async fn destroy(&self, id: &str) -> AppResult<()> {
        sqlx::query("DELETE FROM sessions WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        self.evict(id);
        Ok(())
    }

    pub async fn destroy_by_id_and_user(&self, id: &str, user_id: i64) -> AppResult<u64> {
        let res = sqlx::query("DELETE FROM sessions WHERE id = $1 AND user_id = $2")
            .bind(id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        self.evict(id);
        Ok(res.rows_affected())
    }

    pub async fn destroy_others(&self, user_id: i64, except: &str) -> AppResult<()> {
        sqlx::query("DELETE FROM sessions WHERE user_id = $1 AND id <> $2")
            .bind(user_id)
            .bind(except)
            .execute(&self.pool)
            .await?;
        self.evict_others(user_id, except);
        Ok(())
    }

    pub async fn collect_garbage(&self) -> AppResult<u64> {
        let res = sqlx::query("DELETE FROM sessions WHERE expires_at < now()")
            .execute(&self.pool)
            .await?;
        let now = Instant::now();
        self.last_writes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, (t, _)| now.saturating_duration_since(*t) < WRITE_DEBOUNCE);
        Ok(res.rows_affected())
    }

    fn record_write(&self, id: &str, user_id: Option<i64>) {
        let now = Instant::now();
        let mut guard = self.last_writes.write().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_WRITE_CACHE_ENTRIES {
            guard.retain(|_, (t, _)| now.saturating_duration_since(*t) < WRITE_DEBOUNCE);
            if guard.len() >= MAX_WRITE_CACHE_ENTRIES {
                guard.clear();
            }
        }
        guard.insert(id.to_owned(), (now, user_id));
    }
}
