use std::path::Path;

use axum::Json;
use axum::extract::{Multipart, Path as AxumPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::extractors::ApiCaller;
use crate::db::repos::library_catalog::{self, LibraryFilters, LibrarySort};
use crate::db::repos::{books as books_repo, books::PatchField, reading};
use crate::domain::languages::normalize_language;
use crate::domain::paths::{assert_path_within_root, sanitize_filename};
use crate::domain::ssrf::{detect_image_extension, validate_remote_image_url};
use crate::error::{AppError, AppResult, is_unique_violation};
use crate::http::dto::book_dto::{ApproveBookRequest, BookDto, PaginationDto, UploaderDto};
use crate::http::handlers::auth::OkResponse;
use crate::http::handlers::inbox::serve_image_file;
use crate::jobs::maintenance::record_pending_file_cleanups;
use crate::policies::book_policy::can_manage_book;
use crate::state::AppState;

const MAX_COVER_BYTES: usize = 5 * 1024 * 1024;
pub(crate) const COVER_BODY_LIMIT: usize = MAX_COVER_BYTES + 64 * 1024;

#[derive(ToSchema)]
#[allow(dead_code)]
struct UploadCoverRequest {
    #[schema(value_type = String, format = Binary)]
    file: Vec<u8>,
}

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

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateBookMetadataRequest {
    pub title: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<String>)]
    pub author: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<String>)]
    pub isbn_10: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<String>)]
    pub isbn_13: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<String>)]
    pub publisher: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<i32>)]
    pub published_year: Option<Option<i32>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<String>)]
    pub language: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<String>)]
    pub description: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<String>)]
    pub cover_url: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<i32>)]
    pub page_count: Option<Option<i32>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<String>)]
    pub series: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<f32>)]
    pub series_index: Option<Option<f32>>,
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
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|l| normalize_language(Some(l)).or_else(|| Some(l.to_owned())));
    let series = query.series.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let uploader = query.uploader_id.or(query.uploader);

    let sort = match query.sort.as_deref() {
        Some("title" | "title_asc") => LibrarySort::TitleAsc,
        Some("title_desc") => LibrarySort::TitleDesc,
        Some("author" | "author_asc") => LibrarySort::AuthorAsc,
        Some("author_desc") => LibrarySort::AuthorDesc,
        Some("series_asc") => LibrarySort::SeriesAsc,
        Some("added_oldest" | "created_asc") => LibrarySort::CreatedDesc,
        _ => LibrarySort::ApprovedDesc,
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
            sort,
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
fn parse_sync_cursor(raw: &str) -> AppResult<(DateTime<Utc>, Uuid)> {
    let trimmed = raw.trim();
    if let Some((ts_str, id_str)) = trimmed.split_once('|') {
        let ts = DateTime::parse_from_rfc3339(ts_str)
            .map_err(|_| AppError::BadRequest("Invalid sync cursor".into()))?
            .with_timezone(&Utc);
        let id = Uuid::parse_str(id_str).map_err(|_| AppError::BadRequest("Invalid sync cursor".into()))?;
        Ok((ts, id))
    } else {
        let ts = DateTime::parse_from_rfc3339(trimmed)
            .map_err(|_| AppError::BadRequest("Invalid sync cursor".into()))?
            .with_timezone(&Utc);
        Ok((ts, Uuid::nil()))
    }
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
    let cursor = query.cursor.as_deref().map(parse_sync_cursor).transpose()?;

    let (books, last_cursor) = library_catalog::list_sync_batch(&state.pool, cursor, limit).await?;
    let next_cursor = if books.len() as i64 == limit {
        last_cursor.map(|(ts, id)| format!("{}|{id}", ts.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)))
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

    let opt_str_patch = |v: Option<Option<String>>| -> PatchField<String> {
        match v {
            None => PatchField::Unchanged,
            Some(None) => PatchField::Clear,
            Some(Some(s)) => {
                let t = s.trim();
                if t.is_empty() {
                    PatchField::Clear
                } else {
                    PatchField::Set(t.to_owned())
                }
            }
        }
    };

    let language_patch = match opt_str_patch(body.language) {
        PatchField::Unchanged => PatchField::Unchanged,
        PatchField::Clear => PatchField::Clear,
        PatchField::Set(l) => match normalize_language(Some(&l)) {
            Some(norm) => PatchField::Set(norm),
            None => return Err(AppError::BadRequest(format!("Unsupported language `{l}`"))),
        },
    };
    let cover_url_patch = match opt_str_patch(body.cover_url) {
        PatchField::Unchanged => PatchField::Unchanged,
        PatchField::Clear => PatchField::Clear,
        PatchField::Set(u) => {
            validate_remote_image_url(&u, &state.config.cover_fetch_allowlist)
                .map_err(|e| AppError::BadRequest(e.to_string()))?;
            PatchField::Set(u)
        }
    };
    if let Some(Some(pc)) = body.page_count
        && pc < 0
    {
        return Err(AppError::BadRequest("pageCount must be non-negative".into()));
    }
    if let Some(Some(si)) = body.series_index
        && !si.is_finite()
    {
        return Err(AppError::BadRequest("seriesIndex must be finite".into()));
    }

    let res = books_repo::update_book_metadata(
        &state.pool,
        book_uuid,
        books_repo::BookMetadataPatch {
            title: PatchField::from(body.title.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())),
            author: opt_str_patch(body.author),
            isbn_10: opt_str_patch(body.isbn_10),
            isbn_13: opt_str_patch(body.isbn_13),
            publisher: opt_str_patch(body.publisher),
            published_year: PatchField::from(body.published_year),
            language: language_patch,
            description: opt_str_patch(body.description),
            cover_url: cover_url_patch,
            page_count: PatchField::from(body.page_count),
            series: opt_str_patch(body.series),
            series_index: PatchField::from(body.series_index),
            genres: PatchField::from(body.genres),
            tags: PatchField::from(body.tags),
        },
        false,
    )
    .await;

    match res {
        Ok(true) => {}
        Ok(false) => return Err(AppError::NotFound("Book not found".into())),
        Err(err) => {
            if is_unique_violation(&err, Some("books_series_series_index_uniq")) || is_unique_violation(&err, None) {
                return Err(AppError::Conflict(
                    "Another book already occupies this series index".into(),
                ));
            }
            return Err(err);
        }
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
    let Some((book, created_by, _)) = books_repo::fetch_book_by_id(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if book.status != "organized" && !can_manage_book(&user, created_by) {
        return Err(AppError::NotFound("Book not found".into()));
    }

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
    let Some((book, created_by, _)) = books_repo::fetch_book_by_id(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if book.status != "organized" && !can_manage_book(&user, created_by) {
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

    state.cache.invalidate_stats().await;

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
    let Some((book, created_by, _)) = books_repo::fetch_book_by_id(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if book.status != "organized" && !can_manage_book(&user, created_by) {
        return Err(AppError::NotFound("Book not found".into()));
    }

    reading::clear_manual_reading_status(&state.pool, user.id, book_uuid).await?;
    state.cache.invalidate_stats().await;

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

    let mut response = serve_image_file(&valid_path).await?;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-cache"),
    );
    Ok(response)
}

#[utoipa::path(
    put,
    path = "/api/library/{id}/cover",
    tag = "library",
    summary = "Upload or replace a book cover",
    params(("id" = String, Path, description = "Book UUID")),
    request_body(content = UploadCoverRequest, content_type = "multipart/form-data"),
    responses(
        (status = 200, description = "Cover saved", body = OkResponse),
        (status = 400, description = "Invalid image or upload"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Book not found"),
        (status = 413, description = "Cover exceeds 5 MiB")
    )
)]
pub async fn upload_cover(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(book_id): AxumPath<Uuid>,
    mut multipart: Multipart,
) -> AppResult<Json<OkResponse>> {
    let Some((_, owner, _)) = books_repo::fetch_book_by_id(&state.pool, book_id).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if !can_manage_book(&user, owner) {
        return Err(AppError::Forbidden("Forbidden".into()));
    }

    let multipart_error = |err: axum::extract::multipart::MultipartError| {
        if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
            AppError::PayloadTooLarge("Cover must be at most 5 MiB".into())
        } else {
            AppError::BadRequest("Invalid cover upload".into())
        }
    };
    let field = multipart
        .next_field()
        .await
        .map_err(multipart_error)?
        .filter(|field| field.name() == Some("file"))
        .ok_or_else(|| AppError::BadRequest("Choose a cover image".into()))?;
    let bytes = field.bytes().await.map_err(multipart_error)?;
    if bytes.len() > MAX_COVER_BYTES {
        return Err(AppError::PayloadTooLarge("Cover must be at most 5 MiB".into()));
    }
    if multipart.next_field().await.map_err(multipart_error)?.is_some() {
        return Err(AppError::BadRequest("Upload one cover image at a time".into()));
    }
    let ext = detect_image_extension(&bytes)
        .ok_or_else(|| AppError::BadRequest("Choose a JPEG, PNG, WebP, or GIF cover image".into()))?;

    // Finish publishing or recording cleanup even when the uploader disconnects.
    tokio::spawn(async move {
        let library_root = state.config.library_path.clone();
        let path = tokio::task::spawn_blocking(move || -> AppResult<_> {
            use std::io::Write as _;

            let library_root = Path::new(&library_root);
            let dir = library_root.join(".covers");
            std::fs::create_dir_all(&dir)?;
            let dir = assert_path_within_root(library_root, &dir)?;
            let path = dir.join(format!("{book_id}-{}.{ext}", Uuid::new_v4()));
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
            if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
                let _ = std::fs::remove_file(&path);
                return Err(err.into());
            }
            Ok(path)
        })
        .await
        .map_err(|err| AppError::msg(format!("Cover write task failed: {err}")))??;

        let result = books_repo::replace_cover(&state.pool, book_id, &path.to_string_lossy()).await;
        if !matches!(result, Ok(true)) {
            // The reaper checks database references before removing a file after an uncertain commit.
            if let Err(err) = record_pending_file_cleanups(&state.pool, Some(book_id), &[path], false).await {
                tracing::warn!(%book_id, error = %err, "Could not schedule cover cleanup");
            }
            result?;
            return Err(AppError::NotFound("Book not found".into()));
        }

        state.cache.invalidate_opds_and_stats().await;
        Ok(Json(OkResponse { ok: true }))
    })
    .await
    .map_err(|err| AppError::msg(format!("Cover upload task failed: {err}")))?
}

fn encode_rfc5987_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

pub(crate) async fn stream_epub_download(path: &Path, safe_name: &str) -> AppResult<Response> {
    use tokio::io::AsyncReadExt as _;

    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| AppError::NotFound("File not found".into()))?;
    let len = file
        .metadata()
        .await
        .map_err(|_| AppError::NotFound("File not found".into()))?
        .len();

    let ascii_fallback: String = safe_name
        .chars()
        .map(|c| {
            if c.is_ascii() && !matches!(c, '"' | '\\') && !c.is_control() {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded_utf8 = encode_rfc5987_value(safe_name);
    let disp = format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded_utf8}");

    let stream = futures_util::stream::try_unfold(file, |mut f| async move {
        let mut buf = vec![0u8; 64 * 1024];
        let n = f.read(&mut buf).await?;
        if n == 0 {
            Ok::<_, std::io::Error>(None)
        } else {
            buf.truncate(n);
            Ok(Some((bytes::Bytes::from(buf), f)))
        }
    });

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/epub+zip".to_owned()),
            (header::CONTENT_LENGTH, len.to_string()),
            (header::CONTENT_DISPOSITION, disp),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        axum::body::Body::from_stream(stream),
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
