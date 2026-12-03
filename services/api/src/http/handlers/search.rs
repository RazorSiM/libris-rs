use std::collections::HashSet;

use axum::Json;
use axum::extract::{Query, State};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::auth::extractors::ApiCaller;
use crate::db::repos::book_search;
use crate::error::AppResult;
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SearchSuggestionDto {
    pub id: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub status: String,
    pub cover_url: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SearchSuggestResponse {
    pub data: Vec<SearchSuggestionDto>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct SearchSuggestQuery {
    pub q: Option<String>,
    pub limit: Option<i64>,
}

#[utoipa::path(
    get,
    path = "/api/search/suggest",
    tag = "search",
    summary = "Quick search suggestions for command palette",
    params(SearchSuggestQuery),
    responses(
        (status = 200, description = "Search suggestions", body = SearchSuggestResponse)
    )
)]
pub async fn suggest(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    Query(query): Query<SearchSuggestQuery>,
) -> AppResult<Json<SearchSuggestResponse>> {
    let term = query.q.as_deref().map(str::trim).unwrap_or_default();
    if term.is_empty() {
        return Ok(Json(SearchSuggestResponse { data: Vec::new() }));
    }

    let limit = query.limit.unwrap_or(8).clamp(1, 25);
    let is_admin = user.is_admin();

    let mut rows = book_search::query_title_prefix(&state.pool, user.id, is_admin, term, limit).await?;
    if (rows.len() as i64) < limit {
        let fts = book_search::query_fts(&state.pool, user.id, is_admin, term, limit).await?;
        let mut seen: HashSet<String> = rows.iter().map(|d| d.id.clone()).collect();
        for item in fts {
            if seen.insert(item.id.clone()) {
                rows.push(item);
                if (rows.len() as i64) >= limit {
                    break;
                }
            }
        }
    }

    let data = rows
        .into_iter()
        .map(|r| SearchSuggestionDto {
            id: r.id,
            title: r.title,
            author: r.author,
            status: r.status,
            cover_url: r.cover_url,
        })
        .collect();

    Ok(Json(SearchSuggestResponse { data }))
}
