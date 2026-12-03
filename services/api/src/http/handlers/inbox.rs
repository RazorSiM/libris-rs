use std::collections::HashMap;
use std::path::Path;

use axum::Json;
use axum::extract::{Multipart, Path as AxumPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::extractors::ApiCaller;
use crate::db::repos::{books as books_repo, library_catalog};
use crate::domain::epub::{compute_sha256, is_valid_epub};
use crate::domain::paths::{assert_path_within_root, next_available_path, sanitize_filename};
use crate::error::{AppError, AppResult};
use crate::http::dto::book_dto::{BookDto, CandidateDto, PaginationDto};
use crate::http::handlers::auth::OkResponse;
use crate::policies::book_policy::can_manage_book;
use crate::state::AppState;

const MAX_UPLOAD_FILES: usize = 50;
const MAX_UPLOAD_FILE_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InboxListResponse {
    pub data: Vec<BookDto>,
    pub pagination: PaginationDto,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InboxDetailResponse {
    #[serde(flatten)]
    pub book: BookDto,
    pub candidates: Vec<CandidateDto>,
    pub possible_duplicate: Option<BookDto>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct InboxCountResponse {
    pub count: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ProcessingStageDto {
    pub stage: String,
    pub label: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct InboxProcessingResponse {
    pub processing: HashMap<String, ProcessingStageDto>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UploadedFileItemDto {
    pub filename: String,
    pub size: u64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SkippedFileItemDto {
    pub filename: String,
    pub reason: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorFileItemDto {
    pub filename: String,
    pub error: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UploadResponse {
    pub uploaded: Vec<UploadedFileItemDto>,
    pub skipped: Vec<SkippedFileItemDto>,
    pub errors: Vec<ErrorFileItemDto>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct InboxListQuery {
    pub page: Option<i64>,
    pub limit: Option<i64>,
    pub q: Option<String>,
    pub sort: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/inbox",
    tag = "inbox",
    summary = "List books awaiting review",
    params(InboxListQuery),
    responses(
        (status = 200, description = "Inbox items", body = InboxListResponse)
    )
)]
pub async fn index(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    Query(query): Query<InboxListQuery>,
) -> AppResult<Json<InboxListResponse>> {
    let page = query.page.unwrap_or(1).clamp(1, 100_000);
    let limit = query.limit.unwrap_or(24).clamp(1, 100);
    let offset = page.saturating_sub(1).saturating_mul(limit);
    let search = query.q.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let order_clause = match query.sort.as_deref() {
        Some("oldest" | "created_asc") => "b.created_at ASC",
        Some("title" | "title_asc") => "b.title ASC NULLS LAST, b.created_at DESC",
        Some("title_desc") => "b.title DESC NULLS LAST, b.created_at DESC",
        _ => "b.created_at DESC",
    };

    let (data, total) = library_catalog::list_inbox(
        &state.pool,
        user.is_admin(),
        user.id,
        search,
        order_clause,
        limit,
        offset,
    )
    .await?;

    Ok(Json(InboxListResponse {
        data,
        pagination: PaginationDto::new(page, limit, total),
    }))
}

#[utoipa::path(
    get,
    path = "/api/inbox/count",
    tag = "inbox",
    summary = "Count books in inbox/review",
    responses(
        (status = 200, description = "Inbox count", body = InboxCountResponse)
    )
)]
pub async fn count(ApiCaller(user): ApiCaller, State(state): State<AppState>) -> AppResult<Json<InboxCountResponse>> {
    let count = library_catalog::count_inbox(&state.pool, user.is_admin(), user.id).await?;
    Ok(Json(InboxCountResponse { count }))
}

#[utoipa::path(
    get,
    path = "/api/inbox/processing",
    tag = "inbox",
    summary = "List books currently processing in inbox",
    responses(
        (status = 200, description = "Processing stages by book ID", body = InboxProcessingResponse)
    )
)]
pub async fn processing(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
) -> AppResult<Json<InboxProcessingResponse>> {
    let ids = library_catalog::list_inbox_processing_ids(&state.pool, user.is_admin(), user.id).await?;
    let mut processing = HashMap::with_capacity(ids.len());
    for id in ids {
        processing.insert(
            id,
            ProcessingStageDto {
                stage: "parsing".to_owned(),
                label: "Processing metadata...".to_owned(),
            },
        );
    }
    Ok(Json(InboxProcessingResponse { processing }))
}

#[utoipa::path(
    get,
    path = "/api/inbox/{id}",
    tag = "inbox",
    summary = "Get inbox item detail with metadata candidates",
    params(("id" = String, Path, description = "Book UUID")),
    responses(
        (status = 200, description = "Inbox item detail", body = InboxDetailResponse),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found")
    )
)]
pub async fn show(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> AppResult<Json<InboxDetailResponse>> {
    let Ok(book_uuid) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    let Some((mut book, created_by, dup_id)) = books_repo::fetch_book_by_id(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if !can_manage_book(&user, created_by) {
        return Err(AppError::Forbidden("Forbidden".into()));
    }

    book.files = books_repo::fetch_book_files(&state.pool, book_uuid).await?;
    let candidates = books_repo::fetch_book_candidates(&state.pool, book_uuid).await?;
    let possible_duplicate = if let Some(did) = dup_id {
        if let Some((dup_book, dup_owner, _)) = books_repo::fetch_book_by_id(&state.pool, did).await? {
            if dup_book.status == "organized" || can_manage_book(&user, dup_owner) {
                Some(dup_book)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    Ok(Json(InboxDetailResponse {
        book,
        candidates,
        possible_duplicate,
    }))
}

#[utoipa::path(
    patch,
    path = "/api/inbox/{id}/rescan",
    tag = "inbox",
    summary = "Re-run metadata extraction and lookup for an inbox book",
    params(("id" = String, Path, description = "Book UUID")),
    responses(
        (status = 200, description = "Rescan enqueued", body = OkResponse),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found")
    )
)]
pub async fn rescan(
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

    let Some(file_path) = books_repo::get_book_file_path(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book file not found".into()));
    };

    let dedup = format!("book_parse_file:rescan:{id}");
    state
        .queue
        .enqueue(
            "book-parse-file",
            "book_parse_file",
            json!({ "book_id": id, "file_path": file_path, "user_id": created_by }),
            Some(&dedup),
            3,
        )
        .await?;

    Ok(Json(OkResponse { ok: true }))
}

pub(crate) fn image_mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => "image/jpeg",
    }
}

pub(crate) async fn serve_image_file(path: &Path) -> AppResult<Response> {
    let mime = image_mime_for_path(path);
    let data = tokio::fs::read(path)
        .await
        .map_err(|_| AppError::NotFound("Cover not found".into()))?;
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "private, max-age=3600"),
        ],
        data,
    )
        .into_response())
}

#[utoipa::path(
    get,
    path = "/api/inbox/{id}/cover",
    tag = "inbox",
    summary = "Serve extracted cover image for an inbox book",
    params(("id" = String, Path, description = "Book UUID")),
    responses(
        (status = 200, description = "Cover image bytes"),
        (status = 404, description = "Cover not found")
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
    let Some((_, created_by, _)) = books_repo::fetch_book_by_id(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    if !can_manage_book(&user, created_by) {
        return Err(AppError::Forbidden("Forbidden".into()));
    }

    let Some(cover_path) = books_repo::fetch_book_cover_path(&state.pool, book_uuid).await? else {
        return Err(AppError::NotFound("Cover not found".into()));
    };

    let inbox_path = state.config.inbox_path.clone();
    let library_path = state.config.library_path.clone();
    let Ok(Ok(valid_path)) = tokio::task::spawn_blocking(move || {
        let p = Path::new(&cover_path);
        assert_path_within_root(Path::new(&inbox_path), p)
            .or_else(|_| assert_path_within_root(Path::new(&library_path), p))
    })
    .await
    else {
        return Err(AppError::NotFound("Cover not found".into()));
    };

    serve_image_file(&valid_path).await
}

#[utoipa::path(
    post,
    path = "/api/inbox/upload",
    tag = "inbox",
    summary = "Upload one or more EPUB files to the inbox",
    responses(
        (status = 200, description = "Upload processed", body = UploadResponse),
        (status = 400, description = "All files invalid or missing"),
        (status = 413, description = "Too many files")
    )
)]
pub async fn upload(
    ApiCaller(user): ApiCaller,
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> AppResult<Response> {
    let inbox_dir = Path::new(&state.config.inbox_path).to_path_buf();
    tokio::fs::create_dir_all(&inbox_dir).await?;

    let mut uploaded: Vec<UploadedFileItemDto> = Vec::new();
    let mut skipped: Vec<SkippedFileItemDto> = Vec::new();
    let mut errors: Vec<ErrorFileItemDto> = Vec::new();
    let mut total_files = 0usize;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest(format!("Invalid multipart upload: {e}")))?
    {
        let Some(raw_name) = field.file_name().map(ToOwned::to_owned) else {
            continue;
        };
        total_files += 1;
        if total_files > MAX_UPLOAD_FILES {
            return Err(AppError::Internal(format!(
                "Maximum {MAX_UPLOAD_FILES} files per upload"
            )));
        }

        let client_name = sanitize_filename(&raw_name);
        let ext_ok = Path::new(&raw_name)
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("epub"));
        if !ext_ok {
            errors.push(ErrorFileItemDto {
                filename: client_name,
                error: "Only .epub files are supported".to_owned(),
            });
            continue;
        }

        let hidden_tmp = inbox_dir.join(format!(".upload-{}.tmp", Uuid::new_v4()));
        let mut tmp_file = tokio::fs::File::create(&hidden_tmp).await?;
        let mut size = 0u64;
        let mut too_large = false;

        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| AppError::BadRequest(format!("Upload stream error: {e}")))?
        {
            size += chunk.len() as u64;
            if size > MAX_UPLOAD_FILE_BYTES {
                too_large = true;
                break;
            }
            tmp_file.write_all(&chunk).await?;
        }
        tmp_file.flush().await?;
        drop(tmp_file);

        if too_large {
            let _ = tokio::fs::remove_file(&hidden_tmp).await;
            errors.push(ErrorFileItemDto {
                filename: client_name,
                error: "File exceeds 100 MB limit".to_owned(),
            });
            continue;
        }

        let tmp_check = hidden_tmp.clone();
        let validation = tokio::task::spawn_blocking(move || -> AppResult<Option<String>> {
            if !is_valid_epub(&tmp_check) {
                return Ok(None);
            }
            let checksum = compute_sha256(&tmp_check)?;
            Ok(Some(checksum))
        })
        .await
        .map_err(|e| AppError::msg(format!("Upload validation panicked: {e}")))??;

        let Some(checksum) = validation else {
            let _ = tokio::fs::remove_file(&hidden_tmp).await;
            errors.push(ErrorFileItemDto {
                filename: client_name,
                error: "File is not a valid EPUB".to_owned(),
            });
            continue;
        };

        if books_repo::is_checksum_uploaded(&state.pool, &checksum).await? {
            let _ = tokio::fs::remove_file(&hidden_tmp).await;
            skipped.push(SkippedFileItemDto {
                filename: client_name,
                reason: "Duplicate file already in library or inbox".to_owned(),
            });
            continue;
        }

        let stem = Path::new(&raw_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("book")
            .to_owned();
        let inbox_clone = inbox_dir.clone();
        let tmp_move = hidden_tmp.clone();
        let dest = tokio::task::spawn_blocking(move || -> AppResult<std::path::PathBuf> {
            let dest = next_available_path(&inbox_clone, &stem, "epub");
            if let Err(err) = std::fs::rename(&tmp_move, &dest) {
                let _ = std::fs::remove_file(&tmp_move);
                return Err(err.into());
            }
            Ok(dest)
        })
        .await
        .map_err(|e| AppError::msg(format!("Upload write panicked: {e}")))??;

        let dest_filename = dest
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("book.epub")
            .to_owned();

        books_repo::register_upload(&state.pool, &checksum, user.id, &dest_filename).await?;

        let dest_str = dest.to_string_lossy().to_string();
        let dedup = format!("book_detected:{dest_str}");
        state
            .queue
            .enqueue(
                "book-detected",
                "book_detected",
                json!({ "file_path": dest_str }),
                Some(&dedup),
                3,
            )
            .await?;

        uploaded.push(UploadedFileItemDto {
            filename: dest_filename,
            size,
        });
    }

    if uploaded.is_empty() && skipped.is_empty() && errors.is_empty() {
        return Err(AppError::BadRequest("No files uploaded".into()));
    }

    let status = if uploaded.is_empty() && skipped.is_empty() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };

    Ok((
        status,
        Json(UploadResponse {
            uploaded,
            skipped,
            errors,
        }),
    )
        .into_response())
}
