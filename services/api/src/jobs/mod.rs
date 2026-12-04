pub mod book_detected;
pub mod book_fetch_metadata;
pub mod book_organize;
pub mod book_parse_file;
pub mod hardcover_sync;
pub mod maintenance;

pub use book_detected::BookDetectedJob;
pub use book_fetch_metadata::BookFetchMetadataJob;
pub use book_organize::BookOrganizeJob;
pub use book_parse_file::BookParseFileJob;
pub use hardcover_sync::HardcoverSyncJob;
pub use maintenance::{
    CleanupOrphanedFilesJob, CleanupStaleInboxJob, CleanupStaleUploadsJob, ProgressHistoryCleanupJob,
};

use crate::error::{AppError, AppResult};
use crate::queue::JobContext;

pub async fn dispatch_job(ctx: &JobContext, job_type: &str, payload: serde_json::Value) -> AppResult<()> {
    match job_type {
        "book_detected" => {
            let job: BookDetectedJob = serde_json::from_value(payload)
                .map_err(|e| AppError::Internal(format!("Invalid BookDetectedJob payload: {e}")))?;
            job.handle(ctx).await
        }
        "book_parse_file" => {
            let job: BookParseFileJob = serde_json::from_value(payload)
                .map_err(|e| AppError::Internal(format!("Invalid BookParseFileJob payload: {e}")))?;
            job.handle(ctx).await
        }
        "book_fetch_metadata" => {
            let job: BookFetchMetadataJob = serde_json::from_value(payload)
                .map_err(|e| AppError::Internal(format!("Invalid BookFetchMetadataJob payload: {e}")))?;
            job.handle(ctx).await
        }
        "book_organize" => {
            let job: BookOrganizeJob = serde_json::from_value(payload)
                .map_err(|e| AppError::Internal(format!("Invalid BookOrganizeJob payload: {e}")))?;
            job.handle(ctx).await
        }
        "hardcover_sync" => {
            let job: HardcoverSyncJob = serde_json::from_value(payload)
                .map_err(|e| AppError::Internal(format!("Invalid HardcoverSyncJob payload: {e}")))?;
            job.handle(ctx).await
        }
        "progress_history_cleanup" => ProgressHistoryCleanupJob.handle(ctx).await,
        "cleanup_stale_inbox" => CleanupStaleInboxJob.handle(ctx).await,
        "cleanup_stale_uploads" => CleanupStaleUploadsJob.handle(ctx).await,
        "cleanup_orphaned_files" => CleanupOrphanedFilesJob.handle(ctx).await,
        other => Err(AppError::Internal(format!("Unknown job_type: {other}"))),
    }
}
