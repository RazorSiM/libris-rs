use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::auth::extractors::ApiCaller;
use crate::db::repos::library_catalog;
use crate::error::{AppError, AppResult};
use crate::http::dto::book_dto::{BookDto, public_cover_url};
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SeriesSummaryDto {
    pub name: String,
    pub book_count: i64,
    pub cover_book_id: Option<String>,
    pub cover_path: Option<String>,
    pub cover_url: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SeriesListResponse {
    pub data: Vec<SeriesSummaryDto>,
    pub total: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SeriesDetailResponse {
    pub series: String,
    pub name: String,
    pub books: Vec<BookDto>,
    pub total: i64,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct SeriesListQuery {
    pub q: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/series",
    tag = "series",
    summary = "List series in the organized library",
    params(SeriesListQuery),
    responses(
        (status = 200, description = "Series list", body = SeriesListResponse)
    )
)]
pub async fn index(
    _caller: ApiCaller,
    State(state): State<AppState>,
    Query(query): Query<SeriesListQuery>,
) -> AppResult<Json<SeriesListResponse>> {
    let search = query.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let rows = library_catalog::list_series(&state.pool, search).await?;

    let data: Vec<SeriesSummaryDto> = rows
        .into_iter()
        .map(|r| {
            let cover_path = r
                .cover_path_book_id
                .as_deref()
                .and_then(|id| public_cover_url(id, "organized", true));
            SeriesSummaryDto {
                name: r.name,
                book_count: r.book_count,
                cover_book_id: r.cover_book_id,
                cover_path,
                cover_url: r.cover_url,
            }
        })
        .collect();
    let total = data.len() as i64;

    Ok(Json(SeriesListResponse { data, total }))
}

#[utoipa::path(
    get,
    path = "/api/series/{name}",
    tag = "series",
    summary = "Get books in a series ordered by series_index",
    params(("name" = String, Path, description = "Series name")),
    responses(
        (status = 200, description = "Series detail", body = SeriesDetailResponse),
        (status = 404, description = "Series not found")
    )
)]
pub async fn show(
    _caller: ApiCaller,
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
) -> AppResult<Json<SeriesDetailResponse>> {
    let books = library_catalog::get_series_books(&state.pool, &name).await?;
    if books.is_empty() {
        return Err(AppError::NotFound("Series not found".into()));
    }
    let total = books.len() as i64;
    Ok(Json(SeriesDetailResponse {
        series: name.clone(),
        name,
        books,
        total,
    }))
}
