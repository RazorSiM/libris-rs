use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, HeaderName, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream::Stream;
use serde_json::json;
use sqlx::PgPool;
use sqlx::postgres::PgListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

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

#[derive(Clone)]
struct ClientEntry {
    user_id: i64,
    is_admin: bool,
    session_tag: String,
    tx: mpsc::Sender<SseFrame>,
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

    pub fn register(&self, user_id: i64, is_admin: bool, session_tag: String) -> (u64, mpsc::Receiver<SseFrame>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(CLIENT_BUFFER);
        if self.closed.load(Ordering::Acquire) {
            return (id, rx);
        }
        let entry = ClientEntry {
            user_id,
            is_admin,
            session_tag,
            tx,
        };
        let mut guard = self.clients.write().unwrap_or_else(|e| e.into_inner());
        if !self.closed.load(Ordering::Acquire) {
            guard.insert(id, entry);
        }
        (id, rx)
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
                let mut to_remove = Vec::new();
                let targets: Vec<(u64, mpsc::Sender<SseFrame>)> = {
                    let guard = self.clients.read().unwrap_or_else(|e| e.into_inner());
                    guard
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
                        .map(|(&id, c)| (id, c.tx.clone()))
                        .collect()
                };

                let frame = SseFrame {
                    event: "session.closed",
                    data: json!({ "reason": "revoked" }).to_string(),
                    close_after: true,
                };
                for (id, tx) in targets {
                    let _ = tx.try_send(frame.clone());
                    to_remove.push(id);
                }
                if !to_remove.is_empty() {
                    let mut guard = self.clients.write().unwrap_or_else(|e| e.into_inner());
                    for id in to_remove {
                        guard.remove(&id);
                    }
                }
            }
            RealtimeEvent::SessionRescoped { user_id, reason: _ } => {
                let targets: Vec<(u64, mpsc::Sender<SseFrame>)> = {
                    let guard = self.clients.read().unwrap_or_else(|e| e.into_inner());
                    guard
                        .iter()
                        .filter(|(_, c)| c.user_id == user_id)
                        .map(|(&id, c)| (id, c.tx.clone()))
                        .collect()
                };

                let frame = SseFrame {
                    event: "session.closed",
                    data: json!({ "reason": "rescoped" }).to_string(),
                    close_after: true,
                };
                let mut to_remove = Vec::with_capacity(targets.len());
                for (id, tx) in targets {
                    let _ = tx.try_send(frame.clone());
                    to_remove.push(id);
                }
                if !to_remove.is_empty() {
                    let mut guard = self.clients.write().unwrap_or_else(|e| e.into_inner());
                    for id in to_remove {
                        guard.remove(&id);
                    }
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
    tokio::spawn(async move {
        loop {
            match PgListener::connect_with(&pool).await {
                Ok(mut listener) => {
                    if let Err(err) = listener.listen("libris_events").await {
                        tracing::warn!(error = %err, "Failed to listen on libris_events");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    loop {
                        match listener.recv().await {
                            Ok(notification) => match serde_json::from_str::<RealtimeEvent>(notification.payload()) {
                                Ok(event) => hub.dispatch(event),
                                Err(err) => {
                                    tracing::warn!(error = %err, "Invalid realtime event payload");
                                }
                            },
                            Err(err) => {
                                tracing::warn!(error = %err, "Realtime PgListener disconnected");
                                break;
                            }
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "Realtime PgListener connect failed");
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

    let tag = session_tag(&session_user.session_id);
    let (conn_id, rx) = state
        .sse
        .register(session_user.user.id, session_user.user.is_admin(), tag);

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
    rx: mpsc::Receiver<SseFrame>,
    guard: StreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static {
    async_stream(rx, guard)
}

fn async_stream(
    rx: mpsc::Receiver<SseFrame>,
    guard: StreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static {
    use futures_util::StreamExt;

    let inner = ReceiverStream::new(rx);
    futures_util::stream::unfold(
        (inner, Some(guard), false),
        |(mut rx_stream, guard_opt, closed)| async move {
            if closed {
                drop(guard_opt);
                return None;
            }
            match rx_stream.next().await {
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
