pub mod sse;

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum RealtimeEvent {
    #[serde(rename = "session.revoked")]
    SessionRevoked {
        user_id: i64,
        reason: String,
        revoked_session_tag: Option<String>,
        keep_session_tag: Option<String>,
    },
    #[serde(rename = "session.rescoped")]
    SessionRescoped { user_id: i64, reason: String },
    #[serde(rename = "book.detected")]
    BookDetected { user_id: i64, book_id: String },
    #[serde(rename = "book.parsed")]
    BookParsed { user_id: i64, book_id: String },
    #[serde(rename = "book.metadata-ready")]
    BookMetadataReady { user_id: i64, book_id: String },
    #[serde(rename = "book.organized")]
    BookOrganized { user_id: i64, book_id: String },
    #[serde(rename = "job.failed")]
    JobFailed {
        user_id: i64,
        book_id: String,
        queue: String,
        error: String,
    },
    #[serde(rename = "hardcover.sync-progress")]
    HardcoverSyncProgress {
        user_id: i64,
        phase: String,
        current: usize,
        total: usize,
    },
    #[serde(rename = "hardcover.sync-complete")]
    HardcoverSyncComplete { user_id: i64, synced: usize, failed: usize },
}

pub async fn publish(pool: &PgPool, event: &RealtimeEvent) {
    let Ok(payload) = serde_json::to_string(event) else {
        return;
    };
    // pg_notify rejects payloads >= 8000 bytes; truncate error if needed.
    if payload.len() >= 7900 {
        tracing::warn!(len = payload.len(), "RealtimeEvent payload too large for pg_notify");
        return;
    }
    if let Err(err) = sqlx::query("SELECT pg_notify('libris_events', $1)")
        .bind(payload)
        .execute(pool)
        .await
    {
        tracing::warn!(error = %err, "Failed to publish realtime event");
    }
}
