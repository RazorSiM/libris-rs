use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, Type};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
#[sqlx(type_name = "book_status", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum BookStatus {
    Inbox,
    Review,
    Organized,
}

impl BookStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Review => "review",
            Self::Organized => "organized",
        }
    }
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct Book {
    pub id: Uuid,
    pub status: BookStatus,
    pub title: Option<String>,
    pub author: Option<String>,
    pub isbn_10: Option<String>,
    pub isbn_13: Option<String>,
    pub publisher: Option<String>,
    pub published_year: Option<i32>,
    pub language: Option<String>,
    pub description: Option<String>,
    pub cover_url: Option<String>,
    pub cover_path: Option<String>,
    pub page_count: Option<i32>,
    pub series: Option<String>,
    pub series_index: Option<f32>,
    pub genres: Vec<String>,
    pub tags: Vec<String>,
    pub hardcover_book_id: Option<i32>,
    pub hardcover_edition_id: Option<i32>,
    pub created_by: i64,
    pub possible_duplicate_of: Option<Uuid>,
    pub approved_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct BookFile {
    pub id: Uuid,
    pub book_id: Uuid,
    pub format: String,
    pub original_name: String,
    pub storage_path: Option<String>,
    pub inbox_path: Option<String>,
    pub file_size: i64,
    pub checksum: Option<String>,
    pub content_hash: Option<String>,
    pub original_content_hash: Option<String>,
    pub missing_since: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct BookMetadataCandidate {
    pub id: Uuid,
    pub book_id: Uuid,
    pub source: String,
    pub raw_response: Option<serde_json::Value>,
    pub normalized: serde_json::Value,
    pub confidence: f64,
    pub selected_fields: Vec<String>,
}
