use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use moka::future::Cache;
use sqlx::PgPool;

const MAX_L1_ENTRIES: u64 = 1024;
const L1_TTL: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct RouteCache {
    pool: PgPool,
    l1: Cache<String, Bytes>,
    opds_epoch: Arc<AtomicU64>,
    stats_epoch: Arc<AtomicU64>,
}

impl RouteCache {
    pub fn new(pool: PgPool) -> Self {
        let l1 = Cache::builder()
            .max_capacity(MAX_L1_ENTRIES)
            .time_to_live(L1_TTL)
            .build();
        Self {
            pool,
            l1,
            opds_epoch: Arc::new(AtomicU64::new(1)),
            stats_epoch: Arc::new(AtomicU64::new(1)),
        }
    }

    pub async fn opds_cache_key(&self, user_id: i64, path_and_query: &str) -> String {
        let epoch = self.opds_epoch.load(Ordering::Relaxed);
        format!("routes:opds:v{epoch}:user:{user_id}:{path_and_query}")
    }

    pub async fn stats_cache_key(&self, user_id: i64, query: &str) -> String {
        let epoch = self.stats_epoch.load(Ordering::Relaxed);
        format!("routes:stats:v{epoch}:user:{user_id}:{query}")
    }

    pub async fn facets_cache_key(&self) -> String {
        let epoch = self.opds_epoch.load(Ordering::Relaxed);
        format!("routes:opds:v{epoch}:library:facets")
    }

    pub async fn get_bytes(&self, key: &str) -> Option<Bytes> {
        self.l1.get(key).await
    }

    pub async fn put_bytes(&self, key: String, val: Bytes) {
        self.l1.insert(key, val).await;
    }

    pub async fn sync_epochs(&self) {
        match sqlx::query_as::<_, (String, i64)>("SELECT namespace, epoch FROM cache_epochs")
            .fetch_all(&self.pool)
            .await
        {
            Ok(rows) => {
                for (ns, ep) in rows {
                    let ep_u64 = u64::try_from(ep.max(1)).unwrap_or(1);
                    match ns.as_str() {
                        "opds" => {
                            let prev = self.opds_epoch.fetch_max(ep_u64, Ordering::AcqRel);
                            if ep_u64 > prev {
                                self.l1.invalidate_all();
                            }
                        }
                        "stats" => {
                            self.stats_epoch.fetch_max(ep_u64, Ordering::AcqRel);
                        }
                        _ => {}
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "Failed to sync route cache epochs");
            }
        }
    }

    pub async fn invalidate_opds(&self) {
        Self::bump_epoch_db(&self.pool, "opds", Some(&self.opds_epoch)).await;
        self.l1.invalidate_all();
    }

    pub async fn invalidate_stats(&self) {
        Self::bump_epoch_db(&self.pool, "stats", Some(&self.stats_epoch)).await;
    }

    pub async fn invalidate_opds_and_stats(&self) {
        self.invalidate_opds().await;
        self.invalidate_stats().await;
    }

    pub async fn invalidate_opds_in_db(pool: &PgPool) {
        Self::bump_epoch_db(pool, "opds", None).await;
    }

    pub async fn invalidate_stats_in_db(pool: &PgPool) {
        Self::bump_epoch_db(pool, "stats", None).await;
    }

    pub async fn invalidate_opds_and_stats_in_db(pool: &PgPool) {
        Self::bump_epoch_db(pool, "opds", None).await;
        Self::bump_epoch_db(pool, "stats", None).await;
    }

    async fn bump_epoch_db(pool: &PgPool, namespace: &str, local: Option<&AtomicU64>) {
        let res = sqlx::query_scalar::<_, i64>(
            "INSERT INTO cache_epochs (namespace, epoch)
             VALUES ($1, 2)
             ON CONFLICT (namespace) DO UPDATE SET epoch = cache_epochs.epoch + 1
             RETURNING epoch",
        )
        .bind(namespace)
        .fetch_one(pool)
        .await;

        match res {
            Ok(ep) => {
                if let Some(atom) = local {
                    let ep_u64 = u64::try_from(ep.max(1)).unwrap_or(1);
                    atom.fetch_max(ep_u64, Ordering::AcqRel);
                }
            }
            Err(err) => {
                tracing::warn!(namespace, error = %err, "Failed to bump route cache epoch");
            }
        }

        if let Err(err) = sqlx::query("SELECT pg_notify('libris_cache_invalidate', $1)")
            .bind(namespace)
            .execute(pool)
            .await
        {
            tracing::warn!(namespace, error = %err, "Failed to notify libris_cache_invalidate");
        }
    }

    pub fn spawn_listener(&self) -> tokio::task::JoinHandle<()> {
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }

        let cache = self.clone();
        tokio::spawn(async move {
            cache.sync_epochs().await;

            let fallback_cache = cache.clone();
            let _fallback_guard = AbortOnDrop(tokio::spawn(async move {
                let mut fallback = tokio::time::interval_at(
                    tokio::time::Instant::now() + Duration::from_secs(5),
                    Duration::from_secs(5),
                );
                fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    fallback.tick().await;
                    fallback_cache.sync_epochs().await;
                }
            }));

            loop {
                match crate::db::connect_listener(&cache.pool).await {
                    Ok(mut listener) => {
                        if let Err(err) = listener.listen("libris_cache_invalidate").await {
                            tracing::warn!(error = %err, "Failed to listen on libris_cache_invalidate");
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            continue;
                        }
                        cache.sync_epochs().await;
                        loop {
                            match listener.try_recv().await {
                                Ok(Some(_) | None) => cache.sync_epochs().await,
                                Err(err) => {
                                    tracing::warn!(error = %err, "Cache PgListener disconnected");
                                    tokio::time::sleep(Duration::from_secs(2)).await;
                                    break;
                                }
                            }
                        }
                    }
                    Err(sqlx::Error::PoolClosed) => break,
                    Err(err) => {
                        tracing::warn!(error = %err, "Cache PgListener connect failed");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        })
    }
}
