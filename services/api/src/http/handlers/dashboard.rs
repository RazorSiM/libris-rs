use std::collections::HashMap;

use axum::Json;
use axum::extract::State;
use serde::Serialize;
use utoipa::ToSchema;

use crate::auth::extractors::ApiCaller;
use crate::db::repos::stats as stats_repo;
use crate::error::AppResult;
use crate::http::dto::book_dto::BookDto;
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DashboardStatsDto {
    pub total_books: i64,
    pub total_authors: i64,
    pub top_genre: Option<String>,
    pub total_file_size: i64,
    pub processing_count: i64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CurrentlyReadingItemDto {
    pub id: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub cover_path: Option<String>,
    pub percentage: f64,
    pub device: String,
    pub last_read: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PipelineQueueCountsDto {
    pub waiting: i64,
    pub active: i64,
    pub failed: i64,
    pub delayed: i64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DashboardResponse {
    pub inbox_count: i64,
    pub stats: DashboardStatsDto,
    pub currently_reading: Vec<CurrentlyReadingItemDto>,
    pub recently_added: Vec<BookDto>,
    pub pipeline: HashMap<String, PipelineQueueCountsDto>,
}

#[utoipa::path(
    get,
    path = "/api/dashboard",
    tag = "dashboard",
    summary = "Get home dashboard stats, currently reading, and recently added books",
    responses(
        (status = 200, description = "Dashboard payload", body = DashboardResponse)
    )
)]
pub async fn show(ApiCaller(user): ApiCaller, State(state): State<AppState>) -> AppResult<Json<DashboardResponse>> {
    let agg = stats_repo::fetch_dashboard(&state.pool, user.id, user.is_admin()).await?;

    let currently_reading = agg
        .currently_reading
        .into_iter()
        .map(|r| CurrentlyReadingItemDto {
            id: r.id,
            title: r.title,
            author: r.author,
            cover_path: r.cover_path,
            percentage: r.percentage,
            device: r.device,
            last_read: r.last_read,
        })
        .collect();

    let pipeline = agg
        .pipeline
        .into_iter()
        .map(|(k, (waiting, active, failed, delayed))| {
            (
                k,
                PipelineQueueCountsDto {
                    waiting,
                    active,
                    failed,
                    delayed,
                },
            )
        })
        .collect();

    Ok(Json(DashboardResponse {
        inbox_count: agg.inbox_count,
        stats: DashboardStatsDto {
            total_books: agg.total_books,
            total_authors: agg.total_authors,
            top_genre: agg.top_genre,
            total_file_size: agg.total_file_size,
            processing_count: agg.processing_count,
        },
        currently_reading,
        recently_added: agg.recently_added,
        pipeline,
    }))
}
