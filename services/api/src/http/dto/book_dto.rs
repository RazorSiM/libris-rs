use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sqlx::{Row, postgres::PgRow};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::error::AppResult;

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PaginationDto {
    pub page: i64,
    pub limit: i64,
    pub total: i64,
    pub total_pages: i64,
}

impl PaginationDto {
    pub fn new(page: i64, limit: i64, total: i64) -> Self {
        let safe_limit = limit.max(1);
        let total_pages = if total <= 0 {
            1
        } else {
            total.saturating_add(safe_limit - 1) / safe_limit
        };
        Self {
            page,
            limit: safe_limit,
            total,
            total_pages,
        }
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UploaderDto {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BookDto {
    pub id: String,
    pub status: String,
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
    pub created_by: String,
    pub uploader: Option<UploaderDto>,
    pub files: Vec<BookFileDto>,
    pub approved_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

pub fn public_cover_url(id: &str, status: &str, has_cover: bool) -> Option<String> {
    if !has_cover {
        return None;
    }
    if status == "organized" {
        Some(format!("/api/library/{id}/cover"))
    } else {
        Some(format!("/api/inbox/{id}/cover"))
    }
}

impl BookDto {
    pub fn from_row(row: &PgRow) -> AppResult<Self> {
        let id = row.try_get::<Uuid, _>("id")?.to_string();
        let status: String = row.try_get("status")?;
        let created_by_id: i64 = row.try_get("created_by")?;
        let uploader_name: Option<String> = row.try_get("uploader_name").ok().flatten();
        let uploader = uploader_name.map(|label| UploaderDto {
            id: created_by_id.to_string(),
            label,
        });
        let raw_cover: Option<String> = row.try_get("cover_path")?;
        let cover_path = raw_cover.as_deref().and_then(|path| {
            use md5::{Digest as _, Md5};

            public_cover_url(&id, &status, true).map(|url| format!("{url}?v={:x}", Md5::digest(path.as_bytes())))
        });

        Ok(Self {
            id,
            status,
            title: row.try_get("title")?,
            author: row.try_get("author")?,
            isbn_10: row.try_get("isbn_10")?,
            isbn_13: row.try_get("isbn_13")?,
            publisher: row.try_get("publisher")?,
            published_year: row.try_get("published_year")?,
            language: row.try_get("language")?,
            description: row.try_get("description")?,
            cover_url: row.try_get("cover_url")?,
            cover_path,
            page_count: row.try_get("page_count")?,
            series: row.try_get("series")?,
            series_index: row.try_get("series_index")?,
            genres: row.try_get("genres")?,
            tags: row.try_get("tags")?,
            hardcover_book_id: row.try_get("hardcover_book_id")?,
            hardcover_edition_id: row.try_get("hardcover_edition_id")?,
            created_by: created_by_id.to_string(),
            uploader,
            files: Vec::new(),
            approved_at: row.try_get("approved_at")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BookFileDto {
    pub id: String,
    pub book_id: String,
    pub format: String,
    pub original_name: String,
    pub file_size: i64,
    pub checksum: Option<String>,
    pub content_hash: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CandidateDto {
    pub id: String,
    pub book_id: String,
    pub source: String,
    pub normalized: serde_json::Value,
    pub confidence: String,
    pub selected_fields: Vec<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApprovedFieldValue {
    pub source: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ApproveBookRequest {
    pub fields: HashMap<String, ApprovedFieldValue>,
}
