use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::auth::extractors::ApiCaller;
use crate::db::repos::reading;
use crate::error::{AppError, AppResult};
use crate::http::dto::book_dto::{BookDto, PaginationDto};
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
pub struct ReadingStatusCountsResponse {
    pub reading: i64,
    pub finished: i64,
    pub unread: i64,
    pub paused: i64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReadingBookItemDto {
    #[serde(flatten)]
    pub book: BookDto,
    pub reading_status: String,
    pub percentage: f64,
    pub device: Option<String>,
    pub last_read_at: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ReadingStatusListResponse {
    pub status: String,
    pub data: Vec<ReadingBookItemDto>,
    pub pagination: PaginationDto,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct ReadingStatusQuery {
    pub page: Option<i64>,
    pub limit: Option<i64>,
    pub search: Option<String>,
    pub q: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/reading-status/counts",
    tag = "reading-status",
    summary = "Get per-shelf reading counts for current user",
    responses(
        (status = 200, description = "Reading status counts", body = ReadingStatusCountsResponse)
    )
)]
pub async fn counts(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
) -> AppResult<Json<ReadingStatusCountsResponse>> {
    let (reading_cnt, finished, unread, paused) = reading::get_reading_status_counts(&state.pool, user.id).await?;
    Ok(Json(ReadingStatusCountsResponse {
        reading: reading_cnt,
        finished,
        unread,
        paused,
    }))
}

#[utoipa::path(
    get,
    path = "/api/reading-status/{status}",
    tag = "reading-status",
    summary = "List organized books by effective reading status",
    params(
        ("status" = String, Path, description = "reading, finished, unread, or paused"),
        ReadingStatusQuery
    ),
    responses(
        (status = 200, description = "Filtered reading shelf", body = ReadingStatusListResponse),
        (status = 400, description = "Invalid status")
    )
)]
pub async fn by_status(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(status): AxumPath<String>,
    Query(query): Query<ReadingStatusQuery>,
) -> AppResult<Json<ReadingStatusListResponse>> {
    if !matches!(status.as_str(), "unread" | "reading" | "finished" | "paused") {
        return Err(AppError::BadRequest("Invalid reading status".into()));
    }

    let page = query.page.unwrap_or(1).clamp(1, 100_000);
    let limit = query.limit.unwrap_or(24).clamp(1, 100);
    let offset = page.saturating_sub(1).saturating_mul(limit);
    let search = query
        .search
        .as_deref()
        .or(query.q.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let dir = match query.order.as_deref() {
        Some("asc") => "ASC",
        _ => "DESC",
    };
    let order_clause = match query.sort.as_deref() {
        Some("title") => format!("title {dir} NULLS LAST, created_at DESC"),
        Some("author") => format!("author {dir} NULLS LAST, created_at DESC"),
        Some("percentage") => format!("max_pct {dir}, created_at DESC"),
        _ => format!("last_activity {dir} NULLS LAST"),
    };

    let (rows, total) =
        reading::list_by_reading_status(&state.pool, user.id, &status, search, &order_clause, limit, offset).await?;

    let data = rows
        .into_iter()
        .map(|r| ReadingBookItemDto {
            book: r.book,
            reading_status: r.reading_status,
            percentage: r.percentage,
            device: r.device,
            last_read_at: r.last_read_at,
        })
        .collect();

    Ok(Json(ReadingStatusListResponse {
        status,
        data,
        pagination: PaginationDto::new(page, limit, total),
    }))
}
