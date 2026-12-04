use std::path::Path;

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use serde::Serialize;
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::extractors::ApiCaller;
use crate::db::repos::books::{self as books_repo, PatchField};
use crate::domain::languages::normalize_language;
use crate::domain::paths::assert_path_within_root;
use crate::domain::ssrf::validate_remote_image_url;
use crate::error::{AppError, AppResult, is_unique_violation};
use crate::http::dto::book_dto::{ApproveBookRequest, CandidateDto};
use crate::http::handlers::auth::OkResponse;
use crate::jobs::maintenance::record_pending_file_cleanups;
use crate::policies::book_policy::can_manage_book;
use crate::queue::QueueClient;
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

    let patch_str = |k: &str| -> PatchField<String> {
        let Some(field) = body.fields.get(k) else {
            return PatchField::Unchanged;
        };
        if field.value.is_null() {
            return PatchField::Clear;
        }
        match field.value.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => PatchField::Set(s.to_owned()),
            None => PatchField::Clear,
        }
    };
    let patch_i32 = |k: &str, non_negative: bool| -> AppResult<PatchField<i32>> {
        let Some(field) = body.fields.get(k) else {
            return Ok(PatchField::Unchanged);
        };
        if field.value.is_null() {
            return Ok(PatchField::Clear);
        }
        let n = field
            .value
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .filter(|&v| !non_negative || v >= 0)
            .ok_or_else(|| AppError::BadRequest(format!("Invalid numeric value for `{k}`")))?;
        Ok(PatchField::Set(n))
    };
    let patch_f32 = |k: &str| -> AppResult<PatchField<f32>> {
        let Some(field) = body.fields.get(k) else {
            return Ok(PatchField::Unchanged);
        };
        if field.value.is_null() {
            return Ok(PatchField::Clear);
        }
        let n = field
            .value
            .as_f64()
            .map(|v| v as f32)
            .filter(|v| v.is_finite())
            .ok_or_else(|| AppError::BadRequest(format!("Invalid float value for `{k}`")))?;
        Ok(PatchField::Set(n))
    };
    let patch_vec = |k: &str| -> PatchField<Vec<String>> {
        let Some(field) = body.fields.get(k) else {
            return PatchField::Unchanged;
        };
        if field.value.is_null() {
            return PatchField::Clear;
        }
        match field.value.as_array() {
            Some(arr) => PatchField::Set(
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect(),
            ),
            None => PatchField::Unchanged,
        }
    };

    let language_patch = match patch_str("language") {
        PatchField::Unchanged => PatchField::Unchanged,
        PatchField::Clear => PatchField::Clear,
        PatchField::Set(l) => match normalize_language(Some(&l)) {
            Some(norm) => PatchField::Set(norm),
            None => {
                return Err(AppError::BadRequest(format!("Unsupported language `{l}`")));
            }
        },
    };
    let cover_url_patch = match patch_str("coverUrl") {
        PatchField::Unchanged => PatchField::Unchanged,
        PatchField::Clear => PatchField::Clear,
        PatchField::Set(u) => {
            validate_remote_image_url(&u, &state.config.cover_fetch_allowlist)
                .map_err(|e| AppError::BadRequest(e.to_string()))?;
            PatchField::Set(u)
        }
    };

    let mut tx = state.pool.begin().await?;
    let res = books_repo::update_book_metadata_tx(
        &mut tx,
        book_uuid,
        books_repo::BookMetadataPatch {
            title: patch_str("title"),
            author: patch_str("author"),
            isbn_10: patch_str("isbn10"),
            isbn_13: patch_str("isbn13"),
            publisher: patch_str("publisher"),
            published_year: patch_i32("publishedYear", false)?,
            language: language_patch,
            description: patch_str("description"),
            cover_url: cover_url_patch,
            page_count: patch_i32("pageCount", true)?,
            series: patch_str("series"),
            series_index: patch_f32("seriesIndex")?,
            genres: patch_vec("genres"),
            tags: patch_vec("tags"),
        },
        true,
    )
    .await;

    match res {
        Ok(true) => {}
        Ok(false) => {
            let _ = tx.rollback().await;
            return Err(AppError::NotFound("Book not found".into()));
        }
        Err(err) => {
            let _ = tx.rollback().await;
            if is_unique_violation(&err, Some("books_series_series_index_uniq"))
                || is_unique_violation(&err, None)
            {
                return Err(AppError::Conflict(
                    "Another book already occupies this series index".into(),
                ));
            }
            return Err(err);
        }
    }

    let dedup = format!("book_organize:{id}");
    QueueClient::enqueue_tx(
        &mut tx,
        "book-organize",
        "book_organize",
        json!({ "book_id": id, "user_id": created_by }),
        Some(&dedup),
        3,
    )
    .await?;
    tx.commit().await?;

    state.cache.invalidate_opds_and_stats().await;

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
    let failed_paths = tokio::task::spawn_blocking(move || {
        let inbox_root = Path::new(&inbox_path);
        let library_root = Path::new(&library_path);
        let canonical_lib = std::fs::canonicalize(library_root).ok();
        let mut failed = Vec::new();
        for p in paths_to_remove {
            let candidate = Path::new(&p);
            if let Ok(valid) = assert_path_within_root(library_root, candidate)
                .or_else(|_| assert_path_within_root(inbox_root, candidate))
            {
                match std::fs::remove_file(&valid) {
                    Ok(()) => {
                        if let Some(ref c_lib) = canonical_lib
                            && valid.starts_with(c_lib)
                            && let Some(parent) = valid.parent()
                            && parent != c_lib.as_path()
                            && std::fs::remove_dir(parent).is_ok()
                            && let Some(grandparent) = parent.parent()
                            && grandparent != c_lib.as_path()
                            && grandparent.starts_with(c_lib)
                        {
                            let _ = std::fs::remove_dir(grandparent);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        tracing::warn!(path = %valid.display(), error = %e, "Failed to remove deleted book file");
                        failed.push(valid);
                    }
                }
            }
        }
        failed
    })
    .await
    .unwrap_or_default();

    if !failed_paths.is_empty() {
        let _ = record_pending_file_cleanups(&state.pool, None, &failed_paths, true).await;
    }

    state.cache.invalidate_opds_and_stats().await;

    Ok(Json(OkResponse { ok: true }))
}
