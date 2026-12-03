use std::path::Path;

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use serde::Serialize;
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::extractors::ApiCaller;
use crate::db::repos::books as books_repo;
use crate::domain::languages::normalize_language;
use crate::domain::paths::assert_path_within_root;
use crate::error::{AppError, AppResult};
use crate::http::dto::book_dto::{ApproveBookRequest, CandidateDto};
use crate::http::handlers::auth::OkResponse;
use crate::policies::book_policy::can_manage_book;
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
pub struct CandidatesResponse {
    pub candidates: Vec<CandidateDto>,
}

#[utoipa::path(
    get,
    path = "/api/books/{id}/candidates",
    tag = "books",
    summary = "List metadata candidates for a book",
    params(("id" = String, Path, description = "Book UUID")),
    responses(
        (status = 200, description = "Metadata candidates", body = CandidatesResponse),
        (status = 404, description = "Book not found")
    )
)]
pub async fn candidates(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> AppResult<Json<CandidatesResponse>> {
    let Ok(book_uuid) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    let Some((book, created_by, _)) = books_repo::fetch_book_by_id(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if book.status != "organized" && !can_manage_book(&user, created_by) {
        return Err(AppError::Forbidden("Forbidden".into()));
    }

    let list = books_repo::fetch_book_candidates(&state.pool, book_uuid).await?;
    Ok(Json(CandidatesResponse { candidates: list }))
}

#[utoipa::path(
    post,
    path = "/api/books/{id}/approve",
    tag = "books",
    summary = "Approve metadata and enqueue book organization",
    params(("id" = String, Path, description = "Book UUID")),
    request_body = ApproveBookRequest,
    responses(
        (status = 200, description = "Book approved for organization", body = OkResponse),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Book not found")
    )
)]
pub async fn approve(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<ApproveBookRequest>,
) -> AppResult<Json<OkResponse>> {
    let Ok(book_uuid) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    let Some((_, created_by, _)) = books_repo::fetch_book_by_id(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if !can_manage_book(&user, created_by) {
        return Err(AppError::Forbidden("Forbidden".into()));
    }

    let get_str = |k: &str| -> Option<String> {
        body.fields
            .get(k)
            .and_then(|f| f.value.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    let get_i32 = |k: &str| -> Option<i32> { body.fields.get(k).and_then(|f| f.value.as_i64()).map(|n| n as i32) };
    let get_f32 = |k: &str| -> Option<f32> { body.fields.get(k).and_then(|f| f.value.as_f64()).map(|n| n as f32) };
    let get_vec = |k: &str| -> Option<Vec<String>> {
        body.fields.get(k).and_then(|f| {
            f.value
                .as_array()
                .map(|arr| arr.iter().filter_map(|v| v.as_str().map(ToOwned::to_owned)).collect())
        })
    };

    let normalized_lang = get_str("language").and_then(|l| normalize_language(Some(&l)));
    let res = books_repo::update_book_metadata(
        &state.pool,
        book_uuid,
        books_repo::BookMetadataPatch {
            title: get_str("title"),
            author: get_str("author"),
            isbn_10: get_str("isbn10"),
            isbn_13: get_str("isbn13"),
            publisher: get_str("publisher"),
            published_year: get_i32("publishedYear"),
            language: normalized_lang,
            description: get_str("description"),
            cover_url: get_str("coverUrl"),
            page_count: get_i32("pageCount"),
            series: get_str("series"),
            series_index: get_f32("seriesIndex"),
            genres: get_vec("genres"),
            tags: get_vec("tags"),
        },
        true,
    )
    .await;

    if let Err(err) = res {
        let msg = err.to_string();
        if msg.contains("23505") || msg.contains("books_series_series_index_uniq") {
            return Err(AppError::Conflict(
                "Another book already occupies this series index".into(),
            ));
        }
        return Err(err);
    }

    state.cache.invalidate_opds_and_stats().await;

    let dedup = format!("book_organize:{id}");
    state
        .queue
        .enqueue(
            "book-organize",
            "book_organize",
            json!({ "book_id": id, "user_id": created_by }),
            Some(&dedup),
            3,
        )
        .await?;

    Ok(Json(OkResponse { ok: true }))
}

#[utoipa::path(
    delete,
    path = "/api/books/{id}",
    tag = "books",
    summary = "Delete a book and its files",
    params(("id" = String, Path, description = "Book UUID")),
    responses(
        (status = 200, description = "Book deleted", body = OkResponse),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Book not found")
    )
)]
pub async fn destroy(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> AppResult<Json<OkResponse>> {
    let Ok(book_uuid) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    let Some((_, created_by, _)) = books_repo::fetch_book_by_id(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if !can_manage_book(&user, created_by) {
        return Err(AppError::Forbidden("Forbidden".into()));
    }

    let paths_to_remove = books_repo::delete_book_and_collect_paths(&state.pool, book_uuid).await?;

    let inbox_path = state.config.inbox_path.clone();
    let library_path = state.config.library_path.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let inbox_root = Path::new(&inbox_path);
        let library_root = Path::new(&library_path);
        for p in paths_to_remove {
            let candidate = Path::new(&p);
            if let Ok(valid) = assert_path_within_root(library_root, candidate)
                .or_else(|_| assert_path_within_root(inbox_root, candidate))
            {
                let _ = std::fs::remove_file(valid);
            }
        }
    })
    .await;

    state.cache.invalidate_opds_and_stats().await;

    Ok(Json(OkResponse { ok: true }))
}
