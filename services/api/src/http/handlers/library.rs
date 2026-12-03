use std::path::Path;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::extractors::ApiCaller;
use crate::db::repos::library_catalog::{self, LibraryFilters};
use crate::db::repos::{books as books_repo, reading};
use crate::domain::languages::normalize_language;
use crate::domain::paths::{assert_path_within_root, sanitize_filename};
use crate::error::{AppError, AppResult};
use crate::http::dto::book_dto::{ApproveBookRequest, BookDto, PaginationDto, UploaderDto};
use crate::http::handlers::auth::OkResponse;
use crate::http::handlers::inbox::serve_image_file;
use crate::policies::book_policy::can_manage_book;
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LibraryListResponse {
    pub data: Vec<BookDto>,
    pub pagination: PaginationDto,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProgressAggregateDto {
    pub status: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub paused_at: Option<String>,
    pub manually_set: bool,
    pub externally_set: bool,
    pub percentage: f64,
    pub last_device: Option<String>,
    pub last_timestamp: Option<i64>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LibraryDetailResponse {
    #[serde(flatten)]
    pub book: BookDto,
    pub progress: ProgressAggregateDto,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LibraryFacetsResponse {
    pub authors: Vec<String>,
    pub genres: Vec<String>,
    pub languages: Vec<String>,
    pub series: Vec<String>,
    pub uploaders: Vec<UploaderDto>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProgressEntryDto {
    pub id: String,
    pub document: String,
    pub device: String,
    pub progress: String,
    pub percentage: f64,
    pub timestamp: i64,
    pub updated_at: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LibraryProgressResponse {
    pub book_id: String,
    pub progress: Vec<ProgressEntryDto>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateBookMetadataRequest {
    pub title: Option<String>,
    pub author: Option<String>,
    pub isbn_10: Option<String>,
    pub isbn_13: Option<String>,
    pub publisher: Option<String>,
    pub published_year: Option<i32>,
    pub language: Option<String>,
    pub description: Option<String>,
    pub cover_url: Option<String>,
    pub page_count: Option<i32>,
    pub series: Option<String>,
    pub series_index: Option<f32>,
    pub genres: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReadingStatusOverrideRequest {
    pub status: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub paused_at: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LibrarySyncResponse {
    pub books: Vec<BookDto>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct LibraryListQuery {
    pub page: Option<i64>,
    pub limit: Option<i64>,
    pub q: Option<String>,
    pub author: Option<String>,
    pub genre: Option<String>,
    pub language: Option<String>,
    pub series: Option<String>,
    #[serde(rename = "uploaderId")]
    pub uploader_id: Option<i64>,
    pub uploader: Option<i64>,
    pub sort: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct LibrarySyncQuery {
    pub limit: Option<i64>,
    pub cursor: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/library",
    tag = "library",
    summary = "List organized books with FTS/trigram search and facets",
    params(LibraryListQuery),
    responses(
        (status = 200, description = "Library page", body = LibraryListResponse)
    )
)]
pub async fn index(
    _caller: ApiCaller,
    State(state): State<AppState>,
    Query(query): Query<LibraryListQuery>,
) -> AppResult<Json<LibraryListResponse>> {
    let page = query.page.unwrap_or(1).clamp(1, 100_000);
    let limit = query.limit.unwrap_or(24).clamp(1, 100);
    let offset = page.saturating_sub(1).saturating_mul(limit);

    let search = query.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let author = query.author.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let genre = query.genre.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let language_norm = query
        .language
        .as_deref()
        .and_then(|l| normalize_language(Some(l)).or_else(|| Some(l.to_owned())));
    let series = query.series.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let uploader = query.uploader_id.or(query.uploader);

    let order_clause = match query.sort.as_deref() {
        Some("title" | "title_asc") => "b.title ASC NULLS LAST, b.created_at DESC",
        Some("title_desc") => "b.title DESC NULLS LAST, b.created_at DESC",
        Some("author" | "author_asc") => "b.author ASC NULLS LAST, b.created_at DESC",
        Some("author_desc") => "b.author DESC NULLS LAST, b.created_at DESC",
        Some("series_asc") => "b.series ASC NULLS LAST, b.series_index ASC NULLS LAST, b.title ASC NULLS LAST",
        Some("added_oldest" | "created_asc") => "b.created_at ASC",
        _ => "b.created_at DESC",
    };

    let (data, total) = library_catalog::list_library(
        &state.pool,
        LibraryFilters {
            search,
            author,
            genre,
            language: language_norm.as_deref(),
            series,
            uploader,
            order_clause,
            limit,
            offset,
        },
    )
    .await?;

    Ok(Json(LibraryListResponse {
        data,
        pagination: PaginationDto::new(page, limit, total),
    }))
}

#[utoipa::path(
    get,
    path = "/api/library/facets",
    tag = "library",
    summary = "Get distinct filter facets for organized library",
    responses(
        (status = 200, description = "Filter facets", body = LibraryFacetsResponse)
    )
)]
pub async fn facets(_caller: ApiCaller, State(state): State<AppState>) -> AppResult<Response> {
    let key = state.cache.facets_cache_key().await;
    if let Some(cached_json) = state.cache.get_bytes(&key).await {
        return Ok(([(header::CONTENT_TYPE, "application/json")], cached_json).into_response());
    }

    let (authors, genres, languages, series, uploaders) = library_catalog::fetch_facets(&state.pool).await?;
    let resp = LibraryFacetsResponse {
        authors,
        genres,
        languages,
        series,
        uploaders,
    };
    let body = Bytes::from(serde_json::to_string(&resp).map_err(|e| AppError::msg(e.to_string()))?);
    state.cache.put_bytes(key, body.clone()).await;

    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

#[utoipa::path(
    get,
    path = "/api/library/sync",
    tag = "library",
    summary = "List organized books for device sync (paginated)",
    params(LibrarySyncQuery),
    responses(
        (status = 200, description = "Organized books batch", body = LibrarySyncResponse)
    )
)]
pub async fn sync(
    _caller: ApiCaller,
    State(state): State<AppState>,
    Query(query): Query<LibrarySyncQuery>,
) -> AppResult<Json<LibrarySyncResponse>> {
    let limit = query.limit.unwrap_or(500).clamp(1, 2000);
    let cursor = query.cursor.as_deref().and_then(|s| {
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.with_timezone(&Utc).to_rfc3339())
    });

    let books = library_catalog::list_sync_batch(&state.pool, cursor.as_deref(), limit).await?;
    let next_cursor = if books.len() as i64 == limit {
        books.last().map(|b| b.updated_at.clone())
    } else {
        None
    };

    Ok(Json(LibrarySyncResponse { books, next_cursor }))
}

#[utoipa::path(
    get,
    path = "/api/library/{id}",
    tag = "library",
    summary = "Get organized book detail",
    params(("id" = String, Path, description = "Book UUID")),
    responses(
        (status = 200, description = "Book detail", body = LibraryDetailResponse),
        (status = 404, description = "Book not found")
    )
)]
pub async fn show(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> AppResult<Json<LibraryDetailResponse>> {
    let Ok(book_uuid) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    let Some((mut book, created_by, _)) = books_repo::fetch_book_by_id(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if book.status != "organized" && !can_manage_book(&user, created_by) {
        return Err(AppError::NotFound("Book not found".into()));
    }

    book.files = books_repo::fetch_book_files(&state.pool, book_uuid).await?;
    let prog = reading::get_book_progress_summary(&state.pool, user.id, book_uuid).await?;

    Ok(Json(LibraryDetailResponse {
        book,
        progress: ProgressAggregateDto {
            status: prog.status,
            started_at: prog.started_at,
            finished_at: prog.finished_at,
            paused_at: prog.paused_at,
            manually_set: prog.manually_set,
            externally_set: prog.externally_set,
            percentage: prog.percentage,
            last_device: prog.last_device,
            last_timestamp: prog.last_timestamp,
        },
    }))
}

#[utoipa::path(
    patch,
    path = "/api/library/{id}",
    tag = "library",
    summary = "Update book metadata",
    params(("id" = String, Path, description = "Book UUID")),
    request_body = UpdateBookMetadataRequest,
    responses(
        (status = 200, description = "Book updated", body = BookDto),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found"),
        (status = 409, description = "Series index conflict")
    )
)]
pub async fn update(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<UpdateBookMetadataRequest>,
) -> AppResult<Json<BookDto>> {
    let Ok(book_uuid) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    let Some((_, created_by, _)) = books_repo::fetch_book_by_id(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if !can_manage_book(&user, created_by) {
        return Err(AppError::Forbidden("Forbidden".into()));
    }

    let normalized_lang = body.language.as_deref().and_then(|l| normalize_language(Some(l)));
    let res = books_repo::update_book_metadata(
        &state.pool,
        book_uuid,
        books_repo::BookMetadataPatch {
            title: body.title,
            author: body.author,
            isbn_10: body.isbn_10,
            isbn_13: body.isbn_13,
            publisher: body.publisher,
            published_year: body.published_year,
            language: normalized_lang,
            description: body.description,
            cover_url: body.cover_url,
            page_count: body.page_count,
            series: body.series,
            series_index: body.series_index,
            genres: body.genres,
            tags: body.tags,
        },
        false,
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

    let (mut updated, _, _) = books_repo::fetch_book_by_id(&state.pool, book_uuid)
        .await?
        .ok_or_else(|| AppError::msg("Book disappeared"))?;
    updated.files = books_repo::fetch_book_files(&state.pool, book_uuid).await?;
    Ok(Json(updated))
}

#[utoipa::path(
    get,
    path = "/api/library/{id}/progress",
    tag = "library",
    summary = "Get per-device reading progress for a book",
    params(("id" = String, Path, description = "Book UUID")),
    responses(
        (status = 200, description = "Reading progress", body = LibraryProgressResponse),
        (status = 404, description = "Not found")
    )
)]
pub async fn progress(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> AppResult<Json<LibraryProgressResponse>> {
    let Ok(book_uuid) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("Book not found".into()));
    };

    let rows = reading::get_book_device_progress(&state.pool, user.id, book_uuid).await?;
    let progress = rows
        .into_iter()
        .map(|r| ProgressEntryDto {
            id: r.id,
            document: r.document,
            device: r.device,
            progress: r.progress,
            percentage: r.percentage,
            timestamp: r.timestamp,
            updated_at: r.updated_at,
        })
        .collect();

    Ok(Json(LibraryProgressResponse { book_id: id, progress }))
}

#[utoipa::path(
    post,
    path = "/api/library/{id}/refetch",
    tag = "library",
    summary = "Re-fetch external metadata candidates",
    params(("id" = String, Path, description = "Book UUID")),
    responses(
        (status = 200, description = "Metadata fetch queued", body = OkResponse),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found")
    )
)]
pub async fn refetch(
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

    let dedup = format!("book_fetch_metadata:refetch:{id}");
    state
        .queue
        .enqueue(
            "book-fetch-metadata",
            "book_fetch_metadata",
            json!({ "book_id": id, "user_id": created_by }),
            Some(&dedup),
            3,
        )
        .await?;

    Ok(Json(OkResponse { ok: true }))
}

#[utoipa::path(
    post,
    path = "/api/library/{id}/reorganize",
    tag = "library",
    summary = "Re-embed metadata and reorganize book files",
    params(("id" = String, Path, description = "Book UUID")),
    responses(
        (status = 200, description = "Organize queued", body = OkResponse),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found")
    )
)]
pub async fn reorganize(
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
    post,
    path = "/api/library/{id}/apply-metadata",
    tag = "library",
    summary = "Apply selected metadata fields and reorganize",
    params(("id" = String, Path, description = "Book UUID")),
    request_body = ApproveBookRequest,
    responses(
        (status = 200, description = "Metadata applied", body = OkResponse),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found")
    )
)]
pub async fn apply_metadata(
    caller: ApiCaller,
    state: State<AppState>,
    id: AxumPath<String>,
    body: Json<ApproveBookRequest>,
) -> AppResult<Json<OkResponse>> {
    crate::http::handlers::books::approve(caller, state, id, body).await
}

fn parse_optional_ts(raw: Option<String>) -> AppResult<Option<DateTime<Utc>>> {
    let Some(s) = raw.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    DateTime::parse_from_rfc3339(&s)
        .map(|dt| Some(dt.with_timezone(&Utc)))
        .map_err(|_| AppError::BadRequest("Invalid ISO-8601 timestamp".into()))
}

#[utoipa::path(
    patch,
    path = "/api/library/{id}/reading-status",
    tag = "library",
    summary = "Set manual reading status override",
    params(("id" = String, Path, description = "Book UUID")),
    request_body = ReadingStatusOverrideRequest,
    responses(
        (status = 200, description = "Reading status updated", body = OkResponse),
        (status = 400, description = "Invalid status"),
        (status = 404, description = "Book not found")
    )
)]
pub async fn set_reading_status(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<ReadingStatusOverrideRequest>,
) -> AppResult<Json<OkResponse>> {
    if !matches!(body.status.as_str(), "unread" | "reading" | "finished" | "paused") {
        return Err(AppError::BadRequest("Invalid reading status".into()));
    }
    let Ok(book_uuid) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if books_repo::fetch_book_by_id(&state.pool, book_uuid).await?.is_none() {
        return Err(AppError::NotFound("Book not found".into()));
    }

    let started_at = parse_optional_ts(body.started_at)?;
    let finished_at = parse_optional_ts(body.finished_at)?;
    let paused_at = parse_optional_ts(body.paused_at)?;

    reading::set_manual_reading_status(
        &state.pool,
        user.id,
        book_uuid,
        &body.status,
        started_at,
        finished_at,
        paused_at,
    )
    .await?;

    state.cache.invalidate_opds_and_stats().await;

    Ok(Json(OkResponse { ok: true }))
}

#[utoipa::path(
    delete,
    path = "/api/library/{id}/reading-status",
    tag = "library",
    summary = "Clear manual reading status override",
    params(("id" = String, Path, description = "Book UUID")),
    responses(
        (status = 200, description = "Override cleared", body = OkResponse),
        (status = 404, description = "Book not found")
    )
)]
pub async fn clear_reading_status(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> AppResult<Json<OkResponse>> {
    let Ok(book_uuid) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("Book not found".into()));
    };

    reading::clear_manual_reading_status(&state.pool, user.id, book_uuid).await?;
    state.cache.invalidate_opds_and_stats().await;

    Ok(Json(OkResponse { ok: true }))
}

#[utoipa::path(
    get,
    path = "/api/library/{id}/cover",
    tag = "library",
    summary = "Serve organized book cover image",
    params(("id" = String, Path, description = "Book UUID")),
    responses(
        (status = 200, description = "Cover image"),
        (status = 404, description = "Not found")
    )
)]
pub async fn cover(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> AppResult<Response> {
    let Ok(book_uuid) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    let Some((book, created_by, _)) = books_repo::fetch_book_by_id(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    let is_organized = book.status == "organized";
    if !is_organized && !can_manage_book(&user, created_by) {
        return Err(AppError::NotFound("Book not found".into()));
    }
    let Some(cover_path) = books_repo::fetch_book_cover_path(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Cover not found".into()));
    };

    let library_path = state.config.library_path.clone();
    let inbox_path = state.config.inbox_path.clone();
    let Ok(Ok(valid_path)) = tokio::task::spawn_blocking(move || {
        let p = Path::new(&cover_path);
        if is_organized {
            assert_path_within_root(Path::new(&library_path), p)
        } else {
            assert_path_within_root(Path::new(&library_path), p)
                .or_else(|_| assert_path_within_root(Path::new(&inbox_path), p))
        }
    })
    .await
    else {
        return Err(AppError::NotFound("Cover not found".into()));
    };

    serve_image_file(&valid_path).await
}

pub(crate) async fn stream_epub_download(path: &Path, safe_name: &str) -> AppResult<Response> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|_| AppError::NotFound("File not found".into()))?;
    let disp = format!("attachment; filename=\"{safe_name}\"");
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/epub+zip".to_owned()),
            (header::CONTENT_DISPOSITION, disp),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        bytes,
    )
        .into_response())
}

#[utoipa::path(
    get,
    path = "/api/library/{id}/download/{fileId}",
    tag = "library",
    summary = "Download an organized book file",
    params(
        ("id" = String, Path, description = "Book UUID"),
        ("fileId" = String, Path, description = "Book file UUID")
    ),
    responses(
        (status = 200, description = "EPUB file stream"),
        (status = 404, description = "Not found")
    )
)]
pub async fn download(
    _caller: ApiCaller,
    State(state): State<AppState>,
    AxumPath((id, file_id)): AxumPath<(String, String)>,
) -> AppResult<Response> {
    let (Ok(book_uuid), Ok(file_uuid)) = (Uuid::parse_str(&id), Uuid::parse_str(&file_id)) else {
        return Err(AppError::NotFound("File not found".into()));
    };

    let Some((storage_path_opt, original_name)) =
        books_repo::get_organized_file_for_download(&state.pool, file_uuid, Some(book_uuid)).await?
    else {
        return Err(AppError::NotFound("File not found".into()));
    };
    let Some(storage_path) = storage_path_opt else {
        return Err(AppError::NotFound("File not organized".into()));
    };

    let library_path = state.config.library_path.clone();
    let Ok(Ok(valid_path)) = tokio::task::spawn_blocking(move || {
        assert_path_within_root(Path::new(&library_path), Path::new(&storage_path))
    })
    .await
    else {
        return Err(AppError::NotFound("File not found".into()));
    };

    let safe_name = sanitize_filename(&original_name);
    stream_epub_download(&valid_path, &safe_name).await
}
