use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::Datelike;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::auth::extractors::ApiCaller;
use crate::db::repos::stats as stats_repo;
use crate::error::{AppError, AppResult};
use crate::state::AppState;

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BooksFinishedDto {
    pub all_time: i64,
    pub this_year: i64,
    pub this_month: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GenreCountDto {
    pub genre: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StreakDto {
    pub current: i64,
    pub longest: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HeatmapDayDto {
    pub day: String,
    pub pages: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PagesHeatmapDto {
    pub year: i32,
    pub days: Vec<HeatmapDayDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MonthlyFinishedDto {
    pub month: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReadingVelocityDayDto {
    pub day: String,
    pub avg_pages: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AuthorCountDto {
    pub author: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DaysBucketDto {
    pub bucket: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LibraryGrowthDto {
    pub month: String,
    pub cumulative: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StatsResponse {
    pub books_finished: BooksFinishedDto,
    pub genre_distribution: Vec<GenreCountDto>,
    pub streak: StreakDto,
    pub avg_days_to_finish: i64,
    pub pages_heatmap: PagesHeatmapDto,
    pub finished_per_month: Vec<MonthlyFinishedDto>,
    pub reading_velocity: Vec<ReadingVelocityDayDto>,
    pub top_authors: Vec<AuthorCountDto>,
    pub days_to_finish_buckets: Vec<DaysBucketDto>,
    pub library_growth: Vec<LibraryGrowthDto>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct StatsQuery {
    pub year: Option<i32>,
}

#[utoipa::path(
    get,
    path = "/api/stats",
    tag = "stats",
    summary = "Get reading analytics for current user (cached 60s)",
    params(StatsQuery),
    responses(
        (status = 200, description = "Reading analytics", body = StatsResponse)
    )
)]
pub async fn show(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    Query(query): Query<StatsQuery>,
) -> AppResult<Response> {
    let current_year = chrono::Utc::now().year();
    let year = query.year.filter(|y| (1970..=2100).contains(y)).unwrap_or(current_year);

    let key = state.cache.stats_cache_key(user.id, &format!("year={year}")).await;
    if let Some(cached_json) = state.cache.get_bytes(&key).await {
        return Ok(([(header::CONTENT_TYPE, "application/json")], cached_json).into_response());
    }

    let raw = stats_repo::fetch_stats(&state.pool, user.id, year).await?;
    let resp = StatsResponse {
        books_finished: BooksFinishedDto {
            all_time: raw.all_time,
            this_year: raw.this_year,
            this_month: raw.this_month,
        },
        genre_distribution: raw
            .genres
            .into_iter()
            .map(|(genre, count)| GenreCountDto { genre, count })
            .collect(),
        streak: StreakDto {
            current: raw.current_streak,
            longest: raw.longest_streak,
        },
        avg_days_to_finish: raw.avg_days,
        pages_heatmap: PagesHeatmapDto {
            year,
            days: raw
                .heatmap_days
                .into_iter()
                .map(|(day, pages)| HeatmapDayDto { day, pages })
                .collect(),
        },
        finished_per_month: raw
            .finished_per_month
            .into_iter()
            .map(|(month, count)| MonthlyFinishedDto { month, count })
            .collect(),
        reading_velocity: raw
            .reading_velocity
            .into_iter()
            .map(|(day, avg_pages)| ReadingVelocityDayDto { day, avg_pages })
            .collect(),
        top_authors: raw
            .top_authors
            .into_iter()
            .map(|(author, count)| AuthorCountDto { author, count })
            .collect(),
        days_to_finish_buckets: raw
            .days_buckets
            .into_iter()
            .map(|(bucket, count)| DaysBucketDto { bucket, count })
            .collect(),
        library_growth: raw
            .library_growth
            .into_iter()
            .map(|(month, cumulative)| LibraryGrowthDto { month, cumulative })
            .collect(),
    };

    let body = Bytes::from(serde_json::to_string(&resp).map_err(|e| AppError::msg(e.to_string()))?);
    state.cache.put_bytes(key, body.clone()).await;
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}
