use std::collections::HashMap;
use std::time::Instant;

use axum::Json;
use axum::extract::State;
use chrono::SecondsFormat;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::extractors::{AdminUser, SessionUser};
use crate::db;
use crate::db::repos::{credentials, settings as settings_repo, users};
use crate::error::{AppError, AppResult};
use crate::http::handlers::jobs::{FailedJobsResponse, QueueCountsDto, build_failed_response, build_status_map};
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SettingsResponse {
    pub kosync_configured: bool,
    pub hardcover_metadata_enabled: bool,
    pub hardcover_sync_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbox_path: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PatchSettingsRequest {
    pub hardcover_metadata_enabled: Option<bool>,
    pub hardcover_sync_enabled: Option<bool>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PatchSettingsResponse {
    pub updated: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HealthCheckStatusDto {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SystemHealthDto {
    pub status: &'static str,
    pub checks: HashMap<String, HealthCheckStatusDto>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminSettingsSnapshotDto {
    pub library_path: String,
    pub inbox_path: String,
    pub hardcover_metadata_enabled: bool,
    pub hardcover_sync_enabled: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServiceCredentialStatusDto {
    pub configured: bool,
    pub service: &'static str,
    pub username: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CredentialsStatusMapDto {
    pub opds: ServiceCredentialStatusDto,
    pub kosync: ServiceCredentialStatusDto,
    pub hardcover: ServiceCredentialStatusDto,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SettingsStatusResponse {
    pub health: Option<SystemHealthDto>,
    pub queues: Option<HashMap<String, QueueCountsDto>>,
    pub failed_jobs: Option<FailedJobsResponse>,
    pub settings: Option<AdminSettingsSnapshotDto>,
    pub credentials: CredentialsStatusMapDto,
}

#[utoipa::path(
    get,
    path = "/api/settings",
    tag = "settings",
    summary = "Get application settings",
    responses(
        (status = 200, description = "Current settings", body = SettingsResponse)
    )
)]
pub async fn show(State(state): State<AppState>, session_user: SessionUser) -> AppResult<Json<SettingsResponse>> {
    let kosync_configured = credentials::has_kosync_credential(&state.pool, session_user.user.id).await?;
    let hardcover_metadata_enabled = settings_repo::get_bool(&state.pool, "hardcover.metadataEnabled", true).await?;
    let hardcover_sync_enabled = settings_repo::get_bool(&state.pool, "hardcover.syncEnabled", false).await?;

    let (library_path, inbox_path) = if session_user.user.is_admin() {
        (
            Some(state.config.library_path.clone()),
            Some(state.config.inbox_path.clone()),
        )
    } else {
        (None, None)
    };

    Ok(Json(SettingsResponse {
        kosync_configured,
        hardcover_metadata_enabled,
        hardcover_sync_enabled,
        library_path,
        inbox_path,
    }))
}

#[utoipa::path(
    patch,
    path = "/api/settings",
    tag = "settings",
    summary = "Update persistent application settings (admin only)",
    request_body = PatchSettingsRequest,
    responses(
        (status = 200, description = "Settings updated", body = PatchSettingsResponse),
        (status = 400, description = "No valid settings provided"),
        (status = 403, description = "Admin required")
    )
)]
pub async fn update(
    _admin: AdminUser,
    State(state): State<AppState>,
    Json(body): Json<PatchSettingsRequest>,
) -> AppResult<Json<PatchSettingsResponse>> {
    let mut updated = Vec::new();
    if let Some(v) = body.hardcover_metadata_enabled {
        settings_repo::set_bool(&state.pool, "hardcover.metadataEnabled", v).await?;
        updated.push("hardcoverMetadataEnabled".to_owned());
    }
    if let Some(v) = body.hardcover_sync_enabled {
        settings_repo::set_bool(&state.pool, "hardcover.syncEnabled", v).await?;
        updated.push("hardcoverSyncEnabled".to_owned());
    }

    if updated.is_empty() {
        return Err(AppError::BadRequest("No valid settings provided".into()));
    }

    Ok(Json(PatchSettingsResponse { updated }))
}

#[utoipa::path(
    get,
    path = "/api/settings/status",
    tag = "settings",
    summary = "System diagnostics and health status",
    responses(
        (status = 200, description = "System status", body = SettingsStatusResponse)
    )
)]
pub async fn status(
    State(state): State<AppState>,
    session_user: SessionUser,
) -> AppResult<Json<SettingsStatusResponse>> {
    let uid = session_user.user.id;
    let ((opds_cnt, opds_updated), kosync_row, hc_row) = tokio::try_join!(
        users::active_api_key_summary(&state.pool, uid),
        credentials::get_kosync_credential(&state.pool, uid),
        credentials::get_service_credential(&state.pool, "hardcover", uid),
    )?;

    let credentials = CredentialsStatusMapDto {
        opds: ServiceCredentialStatusDto {
            configured: opds_cnt > 0,
            service: "opds",
            username: if opds_cnt > 0 {
                Some(session_user.user.email.clone())
            } else {
                None
            },
            updated_at: opds_updated.map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true)),
        },
        kosync: kosync_row
            .map(|(username, updated_at)| ServiceCredentialStatusDto {
                configured: true,
                service: "kosync",
                username: Some(username),
                updated_at: Some(updated_at.to_rfc3339_opts(SecondsFormat::Secs, true)),
            })
            .unwrap_or(ServiceCredentialStatusDto {
                configured: false,
                service: "kosync",
                username: None,
                updated_at: None,
            }),
        hardcover: hc_row
            .map(|(username, updated_at)| ServiceCredentialStatusDto {
                configured: true,
                service: "hardcover",
                username: Some(username),
                updated_at: Some(updated_at.to_rfc3339_opts(SecondsFormat::Secs, true)),
            })
            .unwrap_or(ServiceCredentialStatusDto {
                configured: false,
                service: "hardcover",
                username: None,
                updated_at: None,
            }),
    };

    if !session_user.user.is_admin() {
        return Ok(Json(SettingsStatusResponse {
            health: None,
            queues: None,
            failed_jobs: None,
            settings: None,
            credentials,
        }));
    }

    let ((db_ok, db_latency), inbox_ok, library_ok, meta_enabled, sync_enabled, q_res, f_res) = tokio::join!(
        async {
            let start = Instant::now();
            let ok = db::check_health(&state.pool).await;
            let ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            (ok, ms)
        },
        tokio::fs::try_exists(&state.config.inbox_path),
        tokio::fs::try_exists(&state.config.library_path),
        settings_repo::get_bool(&state.pool, "hardcover.metadataEnabled", true),
        settings_repo::get_bool(&state.pool, "hardcover.syncEnabled", false),
        build_status_map(&state.pool),
        build_failed_response(&state.pool),
    );
    let inbox_exists = inbox_ok.unwrap_or(false);
    let library_exists = library_ok.unwrap_or(false);

    let mut checks = HashMap::new();
    checks.insert(
        "database".to_owned(),
        HealthCheckStatusDto {
            status: if db_ok { "ok" } else { "error" },
            latency_ms: Some(db_latency),
            error: if db_ok {
                None
            } else {
                Some("Database unreachable".to_owned())
            },
        },
    );
    checks.insert(
        "inbox".to_owned(),
        HealthCheckStatusDto {
            status: if inbox_exists { "ok" } else { "error" },
            latency_ms: None,
            error: if inbox_exists {
                None
            } else {
                Some("Inbox path not found".to_owned())
            },
        },
    );
    checks.insert(
        "library".to_owned(),
        HealthCheckStatusDto {
            status: if library_exists { "ok" } else { "error" },
            latency_ms: None,
            error: if library_exists {
                None
            } else {
                Some("Library path not found".to_owned())
            },
        },
    );

    let overall_status = if db_ok && inbox_exists && library_exists {
        "ok"
    } else if db_ok {
        "degraded"
    } else {
        "error"
    };

    Ok(Json(SettingsStatusResponse {
        health: Some(SystemHealthDto {
            status: overall_status,
            checks,
        }),
        queues: match q_res {
            Ok(q) => Some(q),
            Err(err) => {
                tracing::warn!(error = %err, "Failed to load queue status in settings/status");
                None
            }
        },
        failed_jobs: match f_res {
            Ok(f) => Some(f),
            Err(err) => {
                tracing::warn!(error = %err, "Failed to load failed jobs in settings/status");
                None
            }
        },
        settings: Some(AdminSettingsSnapshotDto {
            library_path: state.config.library_path.clone(),
            inbox_path: state.config.inbox_path.clone(),
            hardcover_metadata_enabled: match meta_enabled {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(error = %err, "Failed to read hardcover.metadataEnabled");
                    true
                }
            },
            hardcover_sync_enabled: match sync_enabled {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(error = %err, "Failed to read hardcover.syncEnabled");
                    false
                }
            },
        }),
        credentials,
    }))
}
