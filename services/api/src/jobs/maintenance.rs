use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::db::repos::books as books_repo;
use crate::domain::paths::assert_path_within_root;
use crate::error::AppResult;
use crate::queue::JobContext;

pub const STALE_TEMP_FILE_AGE: Duration = Duration::from_secs(3600);

pub async fn record_pending_file_cleanups(
    pool: &PgPool,
    book_id: Option<Uuid>,
    paths: &[PathBuf],
    remove_empty_parent: bool,
) -> AppResult<()> {
    for path in paths {
        let path_str = path.to_string_lossy().to_string();
        sqlx::query(
            "INSERT INTO pending_file_cleanups (file_path, book_id, remove_empty_parent)
             VALUES ($1, $2, $3)
             ON CONFLICT (file_path) DO NOTHING",
        )
        .bind(&path_str)
        .bind(book_id)
        .bind(remove_empty_parent)
        .execute(pool)
        .await?;
    }
    Ok(())
}

pub async fn clear_pending_file_cleanups_tx(
    tx: &mut Transaction<'_, Postgres>,
    paths: &[PathBuf],
) -> AppResult<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let path_strs: Vec<String> = paths.iter().map(|p| p.to_string_lossy().to_string()).collect();
    sqlx::query("DELETE FROM pending_file_cleanups WHERE file_path = ANY($1)")
        .bind(&path_strs)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn clear_pending_file_cleanups(pool: &PgPool, paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let path_strs: Vec<String> = paths.iter().map(|p| p.to_string_lossy().to_string()).collect();
    if let Err(err) = sqlx::query("DELETE FROM pending_file_cleanups WHERE file_path = ANY($1)")
        .bind(&path_strs)
        .execute(pool)
        .await
    {
        tracing::warn!(error = %err, "Failed to clear pending file cleanups");
    }
}

pub async fn reconcile_pending_file_cleanups(
    pool: &PgPool,
    inbox_path: &Path,
    library_path: &Path,
) -> AppResult<u64> {
    let rows = sqlx::query(
        "SELECT file_path, book_id, remove_empty_parent
         FROM pending_file_cleanups
         ORDER BY created_at ASC
         LIMIT 200",
    )
    .fetch_all(pool)
    .await?;

    let mut cleaned = 0u64;
    for row in rows {
        let file_path: String = row.try_get("file_path")?;
        let book_id: Option<Uuid> = row.try_get("book_id")?;
        let remove_empty_parent: bool = row.try_get("remove_empty_parent")?;

        let mut tx = match pool.begin().await {
            Ok(tx) => tx,
            Err(err) => {
                tracing::warn!(path = %file_path, error = %err, "Failed to start pending cleanup check tx");
                continue;
            }
        };
        if sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(&mut *tx)
            .await
            .is_err()
        {
            continue;
        }
        if let Some(bid) = book_id
            && sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                .bind(bid.to_string())
                .execute(&mut *tx)
                .await
                .is_err()
        {
            continue;
        }
        let referenced: bool = match sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM book_files WHERE storage_path = $1)
                 OR EXISTS (SELECT 1 FROM books WHERE cover_path = $1)",
        )
        .bind(&file_path)
        .fetch_one(&mut *tx)
        .await
        {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(path = %file_path, error = %err, "Pending cleanup DB reference check failed");
                continue;
            }
        };
        let _ = tx.rollback().await;

        if referenced {
            let _ = sqlx::query("DELETE FROM pending_file_cleanups WHERE file_path = $1")
                .bind(&file_path)
                .execute(pool)
                .await;
            continue;
        }

        let inb = inbox_path.to_path_buf();
        let lib = library_path.to_path_buf();
        let fp_clone = file_path.clone();
        let remove_res = tokio::task::spawn_blocking(move || -> Result<bool, std::io::Error> {
            let p = Path::new(&fp_clone);
            if !p.try_exists()? {
                return Ok(true);
            }
            let canonical_lib = match std::fs::canonicalize(&lib) {
                Ok(p) => Some(p),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            let canonical_inb = match std::fs::canonicalize(&inb) {
                Ok(p) => Some(p),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            let canonical_target = match std::fs::canonicalize(p) {
                Ok(p) => p,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
                Err(e) => return Err(e),
            };
            let within_lib = canonical_lib.as_ref().is_some_and(|r| canonical_target.starts_with(r));
            let within_inb = canonical_inb.as_ref().is_some_and(|r| canonical_target.starts_with(r));
            if !within_lib && !within_inb {
                tracing::warn!(path = %fp_clone, "Pending cleanup path escapes inbox/library roots; clearing row");
                return Ok(true);
            }
            match std::fs::remove_file(&canonical_target) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            if remove_empty_parent
                && let Some(parent) = canonical_target.parent()
                && let Some(ref c_lib) = canonical_lib
                && parent != c_lib.as_path()
                && parent.starts_with(c_lib)
            {
                let _ = std::fs::remove_dir(parent);
            }
            Ok(true)
        })
        .await;

        match remove_res {
            Ok(Ok(true)) => {
                let _ = sqlx::query("DELETE FROM pending_file_cleanups WHERE file_path = $1")
                    .bind(&file_path)
                    .execute(pool)
                    .await;
                cleaned += 1;
            }
            Ok(Ok(false)) => {}
            Ok(Err(err)) => {
                tracing::warn!(path = %file_path, error = %err, "Pending file cleanup failed; will retry");
            }
            Err(err) => {
                tracing::warn!(path = %file_path, error = %err, "Pending file cleanup task panicked");
            }
        }
    }

    Ok(cleaned)
}

fn is_older_than(meta: &std::fs::Metadata, cutoff: SystemTime) -> bool {
    meta.modified().ok().is_some_and(|m| m <= cutoff)
}

fn cleanup_stale_library_dir(
    dir: &Path,
    lib_root: &Path,
    cutoff: SystemTime,
    depth: usize,
    removed: &mut u64,
    stop: Option<&std::sync::atomic::AtomicBool>,
) {
    if depth > 5 || stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire)) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire)) {
            return;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            cleanup_stale_library_dir(&path, lib_root, cutoff, depth + 1, removed, stop);
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if (name.starts_with(".organize-") || name.starts_with(".cover-") || name.starts_with(".publish-"))
            && name.ends_with(".tmp")
            && is_older_than(&meta, cutoff)
            && std::fs::remove_file(&path).is_ok()
        {
            *removed += 1;
            if let Some(parent) = path.parent()
                && parent != lib_root
                && parent.starts_with(lib_root)
            {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
}

fn cleanup_inbox_dir_sync(
    inb: &Path,
    cutoff: SystemTime,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> u64 {
    let mut removed = 0u64;
    if let Ok(entries) = std::fs::read_dir(inb) {
        for entry in entries.flatten() {
            if stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire)) {
                return removed;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_file()
                && let Some(name) = path.file_name().and_then(|s| s.to_str())
                && (name.starts_with(".upload-") || name.starts_with(".publish-"))
                && name.ends_with(".tmp")
                && is_older_than(&meta, cutoff)
                && std::fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
    }

    let covers_dir = inb.join(".covers");
    if let Ok(entries) = std::fs::read_dir(&covers_dir) {
        for entry in entries.flatten() {
            if stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire)) {
                return removed;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_file()
                && let Some(name) = path.file_name().and_then(|s| s.to_str())
                && name.starts_with('.')
                && name.ends_with(".tmp")
                && is_older_than(&meta, cutoff)
                && std::fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
    }

    removed
}

pub async fn cleanup_stale_inbox_temp_files(
    inbox_path: &Path,
    min_age: Duration,
    stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> AppResult<u64> {
    let inb = inbox_path.to_path_buf();
    let count = tokio::task::spawn_blocking(move || -> u64 {
        let Some(cutoff) = SystemTime::now().checked_sub(min_age) else {
            return 0;
        };
        cleanup_inbox_dir_sync(&inb, cutoff, stop.as_deref())
    })
    .await
    .unwrap_or(0);
    Ok(count)
}

pub async fn cleanup_stale_temp_files(
    inbox_path: &Path,
    library_path: &Path,
    min_age: Duration,
) -> AppResult<u64> {
    let inb = inbox_path.to_path_buf();
    let lib = library_path.to_path_buf();
    let count = tokio::task::spawn_blocking(move || -> u64 {
        let Some(cutoff) = SystemTime::now().checked_sub(min_age) else {
            return 0;
        };
        let mut removed = cleanup_inbox_dir_sync(&inb, cutoff, None);
        if let Ok(canonical_lib) = std::fs::canonicalize(&lib) {
            cleanup_stale_library_dir(&canonical_lib, &canonical_lib, cutoff, 0, &mut removed, None);
        }
        removed
    })
    .await
    .unwrap_or(0);
    Ok(count)
}

pub struct ProgressHistoryCleanupJob;

impl ProgressHistoryCleanupJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        loop {
            let deleted = sqlx::query(
                "DELETE FROM reading_progress_history
                 WHERE ctid IN (
                     SELECT ctid FROM reading_progress_history
                     WHERE created_at < now() - interval '1 year'
                     LIMIT 10000
                 )",
            )
            .execute(&ctx.pool)
            .await?
            .rows_affected();
            if deleted < 10_000 {
                break;
            }
        }
        Ok(())
    }
}

pub struct CleanupStaleUploadsJob;

impl CleanupStaleUploadsJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        books_repo::reconcile_and_expire_upload_reservations(&ctx.pool, Path::new(&ctx.config.inbox_path)).await?;
        Ok(())
    }
}

pub struct CleanupStaleInboxJob;

impl CleanupStaleInboxJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        books_repo::reconcile_and_expire_upload_reservations(&ctx.pool, Path::new(&ctx.config.inbox_path)).await?;

        let candidate_ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id
             FROM books
             WHERE status = 'inbox' AND updated_at < now() - interval '30 days'",
        )
        .fetch_all(&ctx.pool)
        .await?;

        if candidate_ids.is_empty() {
            return Ok(());
        }

        let mut paths_to_delete: Vec<String> = Vec::new();
        for book_id in candidate_ids {
            let mut tx = ctx.pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                .bind(book_id.to_string())
                .execute(&mut *tx)
                .await?;

            let book_row = sqlx::query(
                "SELECT cover_path
                 FROM books
                 WHERE id = $1 AND status = 'inbox' AND updated_at < now() - interval '30 days'
                 LIMIT 1
                 FOR UPDATE",
            )
            .bind(book_id)
            .fetch_optional(&mut *tx)
            .await?;

            let Some(book_row) = book_row else {
                tx.rollback().await?;
                continue;
            };

            let file_rows = sqlx::query("SELECT inbox_path FROM book_files WHERE book_id = $1 FOR UPDATE")
                .bind(book_id)
                .fetch_all(&mut *tx)
                .await?;

            let del = sqlx::query(
                "DELETE FROM books
                 WHERE id = $1 AND status = 'inbox' AND updated_at < now() - interval '30 days'",
            )
            .bind(book_id)
            .execute(&mut *tx)
            .await?;

            if del.rows_affected() != 1 {
                tx.rollback().await?;
                continue;
            }

            tx.commit().await?;

            if let Ok(Some(cp)) = book_row.try_get::<Option<String>, _>("cover_path") {
                paths_to_delete.push(cp);
            }
            for frow in file_rows {
                if let Ok(Some(ip)) = frow.try_get::<Option<String>, _>("inbox_path") {
                    paths_to_delete.push(ip);
                }
            }
        }

        if !paths_to_delete.is_empty() {
            let inbox_root = Path::new(&ctx.config.inbox_path).to_path_buf();
            let _ = tokio::task::spawn_blocking(move || {
                for p in paths_to_delete {
                    if let Ok(valid) = assert_path_within_root(&inbox_root, Path::new(&p)) {
                        let _ = std::fs::remove_file(valid);
                    }
                }
            })
            .await;
        }

        Ok(())
    }
}

pub struct CleanupOrphanedFilesJob;

impl CleanupOrphanedFilesJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        let inbox_root = Path::new(&ctx.config.inbox_path);
        let lib_root = Path::new(&ctx.config.library_path);
        if let Err(err) = reconcile_pending_file_cleanups(&ctx.pool, inbox_root, lib_root).await {
            tracing::warn!(error = %err, "Failed to reconcile pending file cleanups");
        }
        let _ = cleanup_stale_temp_files(inbox_root, lib_root, STALE_TEMP_FILE_AGE).await;

        // Guard against transient volume unmounts wiping the book_files table.
        let Ok(mut dir) = tokio::fs::read_dir(lib_root).await else {
            tracing::warn!("Skipping CleanupOrphanedFilesJob: library_path is not readable");
            return Ok(());
        };
        if dir.next_entry().await.ok().flatten().is_none() {
            tracing::warn!("Skipping CleanupOrphanedFilesJob: library_path is empty");
            return Ok(());
        }

        let mut last_id: Option<Uuid> = None;
        loop {
            if ctx.is_lease_lost() {
                break;
            }
            let rows = sqlx::query(
                "SELECT id, book_id, storage_path, missing_since
                 FROM book_files
                 WHERE storage_path IS NOT NULL
                   AND ($1::uuid IS NULL OR id > $1)
                 ORDER BY id ASC
                 LIMIT 1000",
            )
            .bind(last_id)
            .fetch_all(&ctx.pool)
            .await?;

            if rows.is_empty() {
                break;
            }

            for row in &rows {
                if ctx.is_lease_lost() {
                    break;
                }
                let id: Uuid = row.try_get("id")?;
                last_id = Some(id);
                let book_id: Uuid = row.try_get("book_id")?;
                let path: String = row.try_get("storage_path")?;
                let missing_since: Option<chrono::DateTime<chrono::Utc>> = row.try_get("missing_since")?;

                let stat_res =
                    tokio::time::timeout(Duration::from_secs(5), tokio::fs::try_exists(Path::new(&path))).await;
                match stat_res {
                    Ok(Ok(true)) => {
                        if missing_since.is_some() {
                            let mut tx = ctx.pool.begin().await?;
                            sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                                .bind(book_id.to_string())
                                .execute(&mut *tx)
                                .await?;

                            sqlx::query(
                                "UPDATE book_files
                                 SET missing_since = NULL, updated_at = now()
                                 WHERE id = $1 AND storage_path = $2 AND missing_since IS NOT NULL",
                            )
                            .bind(id)
                            .bind(&path)
                            .execute(&mut *tx)
                            .await?;
                            tx.commit().await?;
                        }
                    }
                    Ok(Ok(false)) => {
                        let mut tx = ctx.pool.begin().await?;
                        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                            .bind(book_id.to_string())
                            .execute(&mut *tx)
                            .await?;

                        let current_row = sqlx::query(
                            "SELECT storage_path, missing_since FROM book_files WHERE id = $1 FOR UPDATE",
                        )
                        .bind(id)
                        .fetch_optional(&mut *tx)
                        .await?;

                        if let Some(cur) = current_row {
                            let cur_path: Option<String> = cur.try_get("storage_path")?;
                            let cur_missing: Option<chrono::DateTime<chrono::Utc>> = cur.try_get("missing_since")?;
                            if cur_path.as_deref() == Some(path.as_str()) {
                                match tokio::time::timeout(
                                    Duration::from_secs(2),
                                    tokio::fs::try_exists(Path::new(&path)),
                                )
                                .await
                                {
                                    Ok(Ok(true)) => {
                                        if cur_missing.is_some() {
                                            sqlx::query(
                                                "UPDATE book_files
                                                 SET missing_since = NULL, updated_at = now()
                                                 WHERE id = $1 AND storage_path = $2",
                                            )
                                            .bind(id)
                                            .bind(&path)
                                            .execute(&mut *tx)
                                            .await?;
                                        }
                                    }
                                    Ok(Ok(false)) => {
                                        tracing::warn!(
                                            book_id = %book_id,
                                            file_id = %id,
                                            path = %path,
                                            "Library file missing on disk; preserving book_files row and marking missing_since"
                                        );
                                        sqlx::query(
                                            "UPDATE book_files
                                             SET missing_since = COALESCE(missing_since, now()), updated_at = now()
                                             WHERE id = $1 AND storage_path = $2",
                                        )
                                        .bind(id)
                                        .bind(&path)
                                        .execute(&mut *tx)
                                        .await?;
                                    }
                                    Ok(Err(err)) => {
                                        tracing::warn!(
                                            book_id = %book_id,
                                            file_id = %id,
                                            path = %path,
                                            error = %err,
                                            "Failed to stat library file during cleanup; leaving row untouched"
                                        );
                                    }
                                    Err(_) => {
                                        tracing::warn!(
                                            book_id = %book_id,
                                            file_id = %id,
                                            path = %path,
                                            "Timed out stating library file during cleanup; leaving row untouched"
                                        );
                                    }
                                }
                            }
                        }
                        tx.commit().await?;
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(
                            book_id = %book_id,
                            file_id = %id,
                            path = %path,
                            error = %err,
                            "Failed to stat library file; skipping"
                        );
                    }
                    Err(_) => {
                        tracing::warn!(
                            book_id = %book_id,
                            file_id = %id,
                            path = %path,
                            "Timed out stating library file; skipping"
                        );
                    }
                }
            }
            if rows.len() < 1000 {
                break;
            }
        }
        Ok(())
    }
}
