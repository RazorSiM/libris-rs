use std::sync::Arc;

use axum::extract::FromRef;
use axum_extra::extract::cookie::Key;
use sqlx::PgPool;

use crate::auth::session_store::SmartPgSessionStore;
use crate::cache::RouteCache;
use crate::config::AppConfig;
use crate::crypto::AppKeys;
use crate::error::AppResult;
use crate::queue::QueueClient;
use crate::realtime::sse::SseHub;

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub config: Arc<AppConfig>,
    pub keys: Arc<AppKeys>,
    pub sessions: SmartPgSessionStore,
    pub cache: RouteCache,
    pub sse: SseHub,
    pub queue: QueueClient,
}

impl AppState {
    pub fn new(pool: PgPool, config: AppConfig) -> AppResult<Self> {
        let keys = AppKeys::derive(&config.master_key, config.app_env)?;
        let sessions = SmartPgSessionStore::new(pool.clone(), config.session_lifetime);
        let cache = RouteCache::new(pool.clone());
        let sse = SseHub::new();
        let queue = QueueClient::new(pool.clone());
        Ok(Self {
            pool,
            config: Arc::new(config),
            keys: Arc::new(keys),
            sessions,
            cache,
            sse,
            queue,
        })
    }
}

impl FromRef<AppState> for PgPool {
    fn from_ref(state: &AppState) -> Self {
        state.pool.clone()
    }
}

impl FromRef<AppState> for AppConfig {
    fn from_ref(state: &AppState) -> Self {
        (*state.config).clone()
    }
}

impl FromRef<AppState> for AppKeys {
    fn from_ref(state: &AppState) -> Self {
        (*state.keys).clone()
    }
}

impl FromRef<AppState> for Key {
    fn from_ref(state: &AppState) -> Self {
        state.keys.cookie_key.clone()
    }
}

impl FromRef<AppState> for SmartPgSessionStore {
    fn from_ref(state: &AppState) -> Self {
        state.sessions.clone()
    }
}

impl FromRef<AppState> for RouteCache {
    fn from_ref(state: &AppState) -> Self {
        state.cache.clone()
    }
}

impl FromRef<AppState> for SseHub {
    fn from_ref(state: &AppState) -> Self {
        state.sse.clone()
    }
}
