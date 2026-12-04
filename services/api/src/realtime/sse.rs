use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, HeaderName, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream::Stream;
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::{mpsc, oneshot};

use crate::auth::extractors::SessionUser;
use crate::crypto::session_tag;
use crate::error::AppError;
use crate::realtime::RealtimeEvent;
use crate::state::AppState;

const CLIENT_BUFFER: usize = 64;

#[derive(Debug, Clone)]
pub struct SseFrame {
    pub event: &'static str,
    pub data: String,
    pub close_after: bool,
}

pub struct SseClientRx {
    data: mpsc::Receiver<SseFrame>,
    ctrl: Option<oneshot::Receiver<SseFrame>>,
}

impl SseClientRx {
    pub async fn recv(&mut self) -> Option<SseFrame> {
        if let Some(ctrl) = self.ctrl.as_mut() {
            tokio::select! {
                biased;
                res = ctrl => {
                    self.ctrl = None;
                    if let Ok(frame) = res {
                        return Some(frame);
                    }
                    self.data.recv().await
                }
                frame = self.data.recv() => frame,
            }
        } else {
            self.data.recv().await
        }
    }

    pub fn try_recv(&mut self) -> Result<SseFrame, mpsc::error::TryRecvError> {
        if let Some(ctrl) = self.ctrl.as_mut() {
            match ctrl.try_recv() {
                Ok(frame) => {
                    self.ctrl = None;
                    return Ok(frame);
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.ctrl = None;
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        self.data.try_recv()
    }
}

#[derive(Clone)]
struct ClientEntry {
    user_id: i64,
    is_admin: bool,
    session_id: String,
    session_tag: String,
    tx: mpsc::Sender<SseFrame>,
    ctrl_tx: Arc<Mutex<Option<oneshot::Sender<SseFrame>>>>,
}

impl ClientEntry {
    fn send_control(&self, frame: SseFrame) {
        if let Some(ctrl) = self.ctrl_tx.lock().unwrap_or_else(|e| e.into_inner()).take()
            && ctrl.send(frame.clone()).is_ok()
        {
            return;
        }
        let _ = self.tx.try_send(frame);
    }
}

#[derive(Clone)]
pub struct SseHub {
    next_id: Arc<AtomicU64>,
    clients: Arc<RwLock<HashMap<u64, ClientEntry>>>,
    closed: Arc<AtomicBool>,
}

impl Default for SseHub {
    fn default() -> Self {
        Self::new()
    }
}

impl SseHub {
    pub fn new() -> Self {
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
            clients: Arc::new(RwLock::new(HashMap::new())),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn register(&self, user_id: i64, is_admin: bool, session_id: String) -> (u64, SseClientRx) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, data) = mpsc::channel(CLIENT_BUFFER);
        let (ctrl_tx, ctrl_rx) = oneshot::channel();
        if self.closed.load(Ordering::Acquire) {
            return (
                id,
                SseClientRx {
                    data,
                    ctrl: Some(ctrl_rx),
                },
            );
        }
        let tag = session_tag(&session_id);
        let entry = ClientEntry {
            user_id,
            is_admin,
            session_id,
            session_tag: tag,
            tx,
            ctrl_tx: Arc::new(Mutex::new(Some(ctrl_tx))),
        };
        let mut guard = self.clients.write().unwrap_or_else(|e| e.into_inner());
        if !self.closed.load(Ordering::Acquire) {
            guard.insert(id, entry);
        }
        (
            id,
            SseClientRx {
                data,
                ctrl: Some(ctrl_rx),
            },
        )
    }

    pub fn disconnect_all_for_reauth(&self, reason: &str) {
        let targets: Vec<ClientEntry> = {
            let mut guard = self.clients.write().unwrap_or_else(|e| e.into_inner());
            if guard.is_empty() {
                return;
            }
            guard.drain().map(|(_, c)| c).collect()
        };
        let frame = SseFrame {
            event: "session.closed",
            data: json!({ "reason": reason }).to_string(),
            close_after: true,
        };
        for client in targets {
            client.send_control(frame.clone());
        }
    }

    pub async fn revalidate_all(&self, pool: &PgPool) {
        let snapshot: Vec<(u64, String, i64, bool)> = {
            let guard = self.clients.read().unwrap_or_else(|e| e.into_inner());
            if guard.is_empty() {
                return;
            }
            guard
                .iter()
                .map(|(&id, c)| (id, c.session_id.clone(), c.user_id, c.is_admin))
                .collect()
        };

        let session_ids: Vec<String> = {
            let mut ids: Vec<String> = snapshot.iter().map(|(_, sid, _, _)| sid.clone()).collect();
            ids.sort();
            ids.dedup();
            ids
        };

        let rows: Vec<(String, i64, String, bool)> = match sqlx::query_as(
            "SELECT s.id, s.user_id, u.role, u.banned
             FROM sessions s
             JOIN users u ON u.id = s.user_id
             WHERE s.id = ANY($1)
               AND s.expires_at > now()",
        )
        .bind(&session_ids)
        .fetch_all(pool)
        .await
        {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(error = %err, "SSE session revalidation failed; disconnecting streams");
                self.disconnect_all_for_reauth("reauth_required");
                return;
            }
        };

        let active: HashMap<String, (i64, bool, bool)> = rows
            .into_iter()
            .map(|(sid, uid, role, banned)| {
                let is_admin = role.split(',').any(|p| p.trim().eq_ignore_ascii_case("admin"));
                (sid, (uid, is_admin, banned))
            })
            .collect();

        let mut close_targets: Vec<(u64, &'static str)> = Vec::new();
        for (conn_id, sid, user_id, was_admin) in snapshot {
            match active.get(&sid) {
                None => close_targets.push((conn_id, "revoked")),
                Some((db_uid, _db_is_admin, banned)) if *db_uid != user_id || *banned => {
                    close_targets.push((conn_id, "revoked"));
                }
                Some((_, db_is_admin, _)) if *db_is_admin != was_admin => {
                    close_targets.push((conn_id, "rescoped"));
                }
                Some(_) => {}
            }
        }

        if close_targets.is_empty() {
            return;
        }

        let senders: Vec<(ClientEntry, &'static str)> = {
            let mut guard = self.clients.write().unwrap_or_else(|e| e.into_inner());
            close_targets
                .into_iter()
                .filter_map(|(id, reason)| guard.remove(&id).map(|c| (c, reason)))
                .collect()
        };

        for (client, reason) in senders {
            client.send_control(SseFrame {
                event: "session.closed",
                data: json!({ "reason": reason }).to_string(),
                close_after: true,
            });
        }
    }

    pub fn close_all(&self) {
        self.closed.store(true, Ordering::Release);
        self.clients.write().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn unregister(&self, conn_id: u64) {
        self.clients.write().unwrap_or_else(|e| e.into_inner()).remove(&conn_id);
    }

    pub fn client_count(&self) -> usize {
        self.clients.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn dispatch(&self, event: RealtimeEvent) {
        match event {
            RealtimeEvent::SessionRevoked {
                user_id,
                reason: _,
                revoked_session_tag,
                keep_session_tag,
            } => {
                let targets: Vec<ClientEntry> = {
                    let mut guard = self.clients.write().unwrap_or_else(|e| e.into_inner());
                    let ids: Vec<u64> = guard
                        .iter()
                        .filter(|(_, c)| {
                            if c.user_id != user_id {
                                return false;
                            }
                            if let Some(ref rev_tag) = revoked_session_tag
                                && &c.session_tag != rev_tag
                            {
                                return false;
                            }
                            if let Some(ref keep_tag) = keep_session_tag
                                && &c.session_tag == keep_tag
                            {
                                return false;
                            }
                            true
                        })
                        .map(|(&id, _)| id)
                        .collect();
                    ids.into_iter().filter_map(|id| guard.remove(&id)).collect()
                };

                let frame = SseFrame {
                    event: "session.closed",
                    data: json!({ "reason": "revoked" }).to_string(),
                    close_after: true,
                };
                for client in targets {
                    client.send_control(frame.clone());
                }
            }
            RealtimeEvent::SessionRescoped { user_id, reason: _ } => {
                let targets: Vec<ClientEntry> = {
                    let mut guard = self.clients.write().unwrap_or_else(|e| e.into_inner());
                    let ids: Vec<u64> = guard
                        .iter()
                        .filter(|(_, c)| c.user_id == user_id)
                        .map(|(&id, _)| id)
                        .collect();
                    ids.into_iter().filter_map(|id| guard.remove(&id)).collect()
                };

                let frame = SseFrame {
                    event: "session.closed",
                    data: json!({ "reason": "rescoped" }).to_string(),
                    close_after: true,
                };
                for client in targets {
                    client.send_control(frame.clone());
                }
            }
            RealtimeEvent::BookDetected { user_id, book_id } => {
                self.send_to_owner_or_admin(
                    user_id,
                    "book.detected",
                    json!({ "user_id": user_id, "book_id": book_id }).to_string(),
                );
            }
            RealtimeEvent::BookParsed { user_id, book_id } => {
                self.send_to_owner_or_admin(
                    user_id,
                    "book.parsed",
                    json!({ "user_id": user_id, "book_id": book_id }).to_string(),
                );
            }
            RealtimeEvent::BookMetadataReady { user_id, book_id } => {
                self.send_to_owner_or_admin(
                    user_id,
                    "book.metadata-ready",
                    json!({ "user_id": user_id, "book_id": book_id }).to_string(),
                );
            }
            RealtimeEvent::BookOrganized { user_id, book_id } => {
                self.send_to_owner_or_admin(
                    user_id,
                    "book.organized",
                    json!({ "user_id": user_id, "book_id": book_id }).to_string(),
                );
            }
            RealtimeEvent::JobFailed {
                user_id,
                book_id,
                queue,
                error,
            } => {
                self.send_to_owner_or_admin(
                    user_id,
                    "job.failed",
                    json!({
                        "user_id": user_id,
                        "book_id": book_id,
                        "queue": queue,
                        "error": error,
                    })
                    .to_string(),
                );
            }
            RealtimeEvent::HardcoverSyncProgress {
                user_id,
                phase,
                current,
                total,
            } => {
                self.send_to_user(
                    user_id,
                    "hardcover.sync-progress",
                    json!({
                        "user_id": user_id,
                        "phase": phase,
                        "current": current,
                        "total": total,
                    })
                    .to_string(),
                );
            }
            RealtimeEvent::HardcoverSyncComplete {
                user_id,
                synced,
                failed,
            } => {
                self.send_to_user(
                    user_id,
                    "hardcover.sync-complete",
                    json!({
                        "user_id": user_id,
                        "synced": synced,
                        "failed": failed,
                    })
                    .to_string(),
                );
            }
        }
    }

    fn send_to_owner_or_admin(&self, owner_id: i64, event: &'static str, data: String) {
        let frame = SseFrame {
            event,
            data,
            close_after: false,
        };
        let targets: Vec<(u64, mpsc::Sender<SseFrame>)> = {
            let guard = self.clients.read().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .filter(|(_, c)| c.user_id == owner_id || c.is_admin)
                .map(|(&id, c)| (id, c.tx.clone()))
                .collect()
        };
        self.send_and_prune_full(targets, frame);
    }

    fn send_to_user(&self, user_id: i64, event: &'static str, data: String) {
        let frame = SseFrame {
            event,
            data,
            close_after: false,
        };
        let targets: Vec<(u64, mpsc::Sender<SseFrame>)> = {
            let guard = self.clients.read().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .filter(|(_, c)| c.user_id == user_id)
                .map(|(&id, c)| (id, c.tx.clone()))
                .collect()
        };
        self.send_and_prune_full(targets, frame);
    }

    fn send_and_prune_full(&self, targets: Vec<(u64, mpsc::Sender<SseFrame>)>, frame: SseFrame) {
        let mut drop_ids = Vec::new();
        for (id, tx) in targets {
            if let Err(err) = tx.try_send(frame.clone()) {
                tracing::debug!(conn_id = id, error = %err, "Dropping slow/closed SSE client");
                drop_ids.push(id);
            }
        }
        if !drop_ids.is_empty() {
            let mut guard = self.clients.write().unwrap_or_else(|e| e.into_inner());
            for id in drop_ids {
                guard.remove(&id);
            }
        }
    }
}

pub fn spawn_pg_listener(pool: PgPool, hub: SseHub) -> tokio::task::JoinHandle<()> {
    spawn_pg_listener_with_recheck_interval(pool, hub, Duration::from_secs(15))
}

pub fn spawn_pg_listener_with_recheck_interval(
    pool: PgPool,
    hub: SseHub,
    recheck_interval: Duration,
) -> tokio::task::JoinHandle<()> {
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    tokio::spawn(async move {
        let recheck_pool = pool.clone();
        let recheck_hub = hub.clone();
        let _recheck_guard = AbortOnDrop(tokio::spawn(async move {
            let mut recheck = tokio::time::interval_at(
                tokio::time::Instant::now() + recheck_interval,
                recheck_interval,
            );
            recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                recheck.tick().await;
                recheck_hub.revalidate_all(&recheck_pool).await;
            }
        }));

        loop {
            match crate::db::connect_listener(&pool).await {
                Ok(mut listener) => {
                    if let Err(err) = listener.listen("libris_events").await {
                        tracing::warn!(error = %err, "Failed to listen on libris_events");
                        hub.disconnect_all_for_reauth("reauth_required");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    // Cover any session/role notifications lost before or during connect.
                    hub.revalidate_all(&pool).await;
                    loop {
                        match listener.try_recv().await {
                            Ok(Some(notification)) => {
                                match serde_json::from_str::<RealtimeEvent>(notification.payload()) {
                                    Ok(event) => hub.dispatch(event),
                                    Err(err) => {
                                        tracing::warn!(error = %err, "Invalid realtime event payload");
                                    }
                                }
                            }
                            Ok(None) => {
                                tracing::warn!("Realtime PgListener reconnected; revalidating active SSE streams");
                                hub.revalidate_all(&pool).await;
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "Realtime PgListener disconnected");
                                hub.revalidate_all(&pool).await;
                                tokio::time::sleep(Duration::from_secs(2)).await;
                                break;
                            }
                        }
                    }
                }
                Err(sqlx::Error::PoolClosed) => break,
                Err(err) => {
                    tracing::warn!(error = %err, "Realtime PgListener connect failed");
                    hub.disconnect_all_for_reauth("reauth_required");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    })
}

struct StreamGuard {
    conn_id: u64,
    hub: SseHub,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.hub.unregister(self.conn_id);
    }
}

pub async fn events_handler(
    State(state): State<AppState>,
    session_user: SessionUser,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok())
        && sfs.eq_ignore_ascii_case("cross-site")
    {
        return Err(AppError::Forbidden("Cross-site SSE request rejected".into()));
    }

    let (conn_id, rx) = state.sse.register(
        session_user.user.id,
        session_user.user.is_admin(),
        session_user.session_id.clone(),
    );

    let hub = state.sse.clone();
    let stream = make_sse_stream(rx, StreamGuard { conn_id, hub });

    let sse = Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)));

    let mut resp = (StatusCode::OK, sse).into_response();
    let hdrs = resp.headers_mut();
    hdrs.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    hdrs.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(resp)
}

fn make_sse_stream(
    rx: SseClientRx,
    guard: StreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static {
    async_stream(rx, guard)
}

fn async_stream(
    rx: SseClientRx,
    guard: StreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static {
    futures_util::stream::unfold(
        (rx, Some(guard), false),
        |(mut rx_stream, guard_opt, closed)| async move {
            if closed {
                drop(guard_opt);
                return None;
            }
            match rx_stream.recv().await {
                Some(frame) => {
                    let close_after = frame.close_after;
                    let event = Event::default().event(frame.event).data(frame.data);
                    Some((Ok(event), (rx_stream, guard_opt, close_after)))
                }
                None => {
                    drop(guard_opt);
                    None
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::SseHub;

    #[test]
    fn close_all_terminates_active_and_new_streams() {
        let hub = SseHub::new();
        let (_id1, mut rx1) = hub.register(1, false, "tag1".to_owned());
        assert_eq!(hub.client_count(), 1);

        hub.close_all();
        assert_eq!(hub.client_count(), 0);
        assert!(matches!(
            rx1.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));

        let (_id2, mut rx2) = hub.register(2, false, "tag2".to_owned());
        assert_eq!(hub.client_count(), 0);
        assert!(matches!(
            rx2.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
    }
}
