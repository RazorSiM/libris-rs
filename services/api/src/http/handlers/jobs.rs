use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use chrono::SecondsFormat;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::auth::extractors::AdminUser;
use crate::db::repos::jobs as jobs_repo;
use crate::error::{AppError, AppResult};
use crate::http::handlers::auth::OkResponse;
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QueueCountsDto {
    pub waiting: u64,
    pub active: u64,
    pub failed: i64,
    pub delayed: u64,
    pub is_paused: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct JobsStatusResponse {
    pub queues: HashMap<String, QueueCountsDto>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FailedJobDto {
    pub id: String,
    pub queue_name: String,
    pub error: String,
    pub payload: String,
    pub failed_at: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct FailedJobsResponse {
    pub jobs: Vec<FailedJobDto>,
    pub total: usize,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobItemDto {
    pub id: String,
    pub queue_name: String,
    pub status: String,
    pub attempts: i32,
    pub payload: String,
    pub created_at: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobsListResponse {
    pub jobs: Vec<JobItemDto>,
    pub total: i64,
    pub page: i64,
    pub limit: i64,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct JobsListQuery {
    pub page: Option<i64>,
    pub limit: Option<i64>,
    pub queue: Option<String>,
    pub status: Option<String>,
}

pub async fn build_status_map(pool: &sqlx::PgPool) -> AppResult<HashMap<String, QueueCountsDto>> {
    let map = jobs_repo::get_status(pool).await?;
    Ok(map
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                QueueCountsDto {
                    waiting: v.waiting,
                    active: v.active,
                    failed: v.failed,
                    delayed: v.delayed,
                    is_paused: v.is_paused,
                },
            )
        })
        .collect())
}

pub async fn build_failed_response(pool: &sqlx::PgPool) -> AppResult<FailedJobsResponse> {
    let items = jobs_repo::list_failed(pool).await?;
    let jobs: Vec<FailedJobDto> = items
        .into_iter()
        .map(|j| FailedJobDto {
            id: j.id.to_string(),
            queue_name: j.queue,
            error: j.error,
            payload: j.payload.to_string(),
            failed_at: j.failed_at.to_rfc3339_opts(SecondsFormat::Secs, true),
        })
        .collect();
    let total = jobs.len();
    Ok(FailedJobsResponse { jobs, total })
}

#[utoipa::path(
    get,
    path = "/api/jobs/status",
    tag = "jobs",
    summary = "Queue depths and failed counts (admin only)",
    responses(
        (status = 200, description = "Queue counts", body = JobsStatusResponse)
    )
)]
pub async fn status(_admin: AdminUser, State(state): State<AppState>) -> AppResult<Json<JobsStatusResponse>> {
    let queues = build_status_map(&state.pool).await?;
    Ok(Json(JobsStatusResponse { queues }))
}

#[utoipa::path(
    get,
    path = "/api/jobs/failed",
    tag = "jobs",
    summary = "List failed jobs (admin only)",
    responses(
        (status = 200, description = "Failed jobs", body = FailedJobsResponse)
    )
)]
pub async fn failed(_admin: AdminUser, State(state): State<AppState>) -> AppResult<Json<FailedJobsResponse>> {
    let resp = build_failed_response(&state.pool).await?;
    Ok(Json(resp))
}

#[utoipa::path(
    get,
    path = "/api/jobs",
    tag = "jobs",
    summary = "List pending/active/delayed jobs (admin only)",
    params(JobsListQuery),
    responses(
        (status = 200, description = "Jobs list", body = JobsListResponse)
    )
)]
pub async fn index(
    _admin: AdminUser,
    State(state): State<AppState>,
    Query(query): Query<JobsListQuery>,
) -> AppResult<Json<JobsListResponse>> {
    let page = query.page.unwrap_or(1).clamp(1, 100_000);
    let limit = query.limit.unwrap_or(25).clamp(1, 100);
    let offset = page.saturating_sub(1).saturating_mul(limit);
    let queue_filter = query.queue.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let status_filter = query
        .status
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "waiting" | "active" | "delayed"));

    let (items, total) =
        jobs_repo::list_jobs(&state.pool, queue_filter, status_filter.as_deref(), limit, offset).await?;

    let jobs = items
        .into_iter()
        .map(|j| JobItemDto {
            id: j.id.to_string(),
            queue_name: j.queue,
            status: j.status,
            attempts: j.attempts,
            payload: j.payload.to_string(),
            created_at: j.created_at.to_rfc3339_opts(SecondsFormat::Secs, true),
        })
        .collect();

    Ok(Json(JobsListResponse {
        jobs,
        total,
        page,
        limit,
    }))
}

#[utoipa::path(
    post,
    path = "/api/jobs/{id}/retry",
    tag = "jobs",
    summary = "Retry a failed job (admin only)",
    params(("id" = String, Path, description = "Failed job ID")),
    responses(
        (status = 200, description = "Job requeued", body = OkResponse),
        (status = 404, description = "Failed job not found")
    )
)]
pub async fn retry(
    _admin: AdminUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<OkResponse>> {
    let Ok(job_id) = id.parse::<i64>() else {
        return Err(AppError::NotFound("Failed job not found".into()));
    };
    if !jobs_repo::retry_failed(&state.pool, job_id).await? {
        return Err(AppError::NotFound("Failed job not found".into()));
    }
    Ok(Json(OkResponse { ok: true }))
}

#[utoipa::path(
    delete,
    path = "/api/jobs/failed/{id}",
    tag = "jobs",
    summary = "Forget (delete) a failed job (admin only)",
    params(("id" = String, Path, description = "Failed job ID")),
    responses(
        (status = 200, description = "Failed job deleted", body = OkResponse),
        (status = 404, description = "Failed job not found")
    )
)]
pub async fn forget_failed(
    _admin: AdminUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<OkResponse>> {
    let Ok(job_id) = id.parse::<i64>() else {
        return Err(AppError::NotFound("Failed job not found".into()));
    };
    if !jobs_repo::forget_failed(&state.pool, job_id).await? {
        return Err(AppError::NotFound("Failed job not found".into()));
    }
    Ok(Json(OkResponse { ok: true }))
}

#[utoipa::path(
    post,
    path = "/api/jobs/queues/{name}/pause",
    tag = "jobs",
    summary = "Pause a queue (admin only)",
    params(("name" = String, Path, description = "Queue name")),
    responses(
        (status = 200, description = "Queue paused", body = OkResponse),
        (status = 400, description = "Unknown queue")
    )
)]
pub async fn pause(
    _admin: AdminUser,
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<Json<OkResponse>> {
    if !jobs_repo::is_valid_queue(&name) {
        return Err(AppError::BadRequest("Unknown queue".into()));
    }
    jobs_repo::set_queue_paused(&state.pool, &name, true).await?;
    Ok(Json(OkResponse { ok: true }))
}

#[utoipa::path(
    post,
    path = "/api/jobs/queues/{name}/resume",
    tag = "jobs",
    summary = "Resume a paused queue (admin only)",
    params(("name" = String, Path, description = "Queue name")),
    responses(
        (status = 200, description = "Queue resumed", body = OkResponse),
        (status = 400, description = "Unknown queue")
    )
)]
pub async fn resume(
    _admin: AdminUser,
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<Json<OkResponse>> {
    if !jobs_repo::is_valid_queue(&name) {
        return Err(AppError::BadRequest("Unknown queue".into()));
    }
    jobs_repo::set_queue_paused(&state.pool, &name, false).await?;
    Ok(Json(OkResponse { ok: true }))
}

#[utoipa::path(
    post,
    path = "/api/jobs/queues/{name}/clear",
    tag = "jobs",
    summary = "Clear pending and failed jobs on a queue (admin only)",
    params(("name" = String, Path, description = "Queue name")),
    responses(
        (status = 200, description = "Queue cleared", body = OkResponse),
        (status = 400, description = "Unknown queue")
    )
)]
pub async fn clear(
    _admin: AdminUser,
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<Json<OkResponse>> {
    if !jobs_repo::is_valid_queue(&name) {
        return Err(AppError::BadRequest("Unknown queue".into()));
    }
    jobs_repo::clear_queue(&state.pool, &name).await?;
    Ok(Json(OkResponse { ok: true }))
}
