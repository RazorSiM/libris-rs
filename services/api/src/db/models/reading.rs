use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, Type};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
#[sqlx(type_name = "reading_status", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum ReadingStatus {
    Unread,
    Reading,
    Finished,
    Paused,
}

impl ReadingStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unread => "unread",
            Self::Reading => "reading",
            Self::Finished => "finished",
            Self::Paused => "paused",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "unread" => Some(Self::Unread),
            "reading" => Some(Self::Reading),
            "finished" => Some(Self::Finished),
            "paused" => Some(Self::Paused),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct ReadingProgress {
    pub id: Uuid,
    pub book_id: Option<Uuid>,
    pub user_id: i64,
    pub document: String,
    pub device: String,
    pub device_id: Option<String>,
    pub progress: String,
    pub percentage: f64,
    pub timestamp: i64,
    pub raw_payload: Option<serde_json::Value>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct ReadingAggregate {
    pub id: Uuid,
    pub user_id: i64,
    pub book_id: Option<Uuid>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub manual_status: Option<ReadingStatus>,
    pub manual_started_at: Option<DateTime<Utc>>,
    pub manual_finished_at: Option<DateTime<Utc>>,
    pub manual_paused_at: Option<DateTime<Utc>>,
    pub manual_set_at: Option<DateTime<Utc>>,
    pub external_status: Option<ReadingStatus>,
    pub external_status_synced_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}
