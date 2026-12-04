use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::cache::RouteCache;
use crate::domain::epub::{NormalizedMetadata, compute_partial_md5, embed_metadata};
use crate::domain::paths::{assert_path_within_root, organized_book_dir, publish_file_no_overwrite, sanitize_filename};
use crate::domain::ssrf::fetch_cover_image;
use crate::error::{AppError, AppResult};
use crate::jobs::maintenance::{
    clear_pending_file_cleanups, clear_pending_file_cleanups_tx, record_pending_file_cleanups,
};
use crate::queue::JobContext;
use crate::realtime::{self, RealtimeEvent};

const MAX_ORGANIZE_ATTEMPTS: usize = 3;

struct BlockingTempCleanup(Option<PathBuf>);

impl BlockingTempCleanup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for BlockingTempCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(&path);
            if let Some(parent) = path.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
}

struct TempCleanup(Option<PathBuf>);

impl Drop for TempCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn_blocking(move || {
                let _ = std::fs::remove_file(&path);
                if let Some(parent) = path.parent() {
                    let _ = std::fs::remove_dir(parent);
                }
            });
        }
    }
}

#[derive(Default)]
struct PublishGateState {
    cancelled: bool,
    committed: bool,
    published_paths: Vec<PathBuf>,
}

struct PublishRollbackGuard {
    pool: PgPool,
    book_id: Uuid,
    state: Arc<Mutex<PublishGateState>>,
}

impl PublishRollbackGuard {
    fn new(pool: PgPool, book_id: Uuid) -> (Self, Arc<Mutex<PublishGateState>>) {
        let state = Arc::new(Mutex::new(PublishGateState::default()));
        (
            Self {
                pool,
                book_id,
                state: Arc::clone(&state),
            },
            state,
        )
    }

    /// Disarms automatic deletion on drop and returns the published paths so
    /// commit failure can reconcile against PostgreSQL instead of blindly deleting.
    fn take_for_commit(&self) -> Vec<PathBuf> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.committed = true;
        std::mem::take(&mut guard.published_paths)
    }

    async fn cleanup(self) {
        let paths = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.cancelled = true;
            if guard.committed {
                Vec::new()
            } else {
                guard.committed = true;
                std::mem::take(&mut guard.published_paths)
            }
        };
        if paths.is_empty() {
            return;
        }
        let to_remove = paths.clone();
        let _ = tokio::task::spawn_blocking(move || {
            for path in to_remove {
                let _ = std::fs::remove_file(&path);
                if let Some(parent) = path.parent() {
                    let _ = std::fs::remove_dir(parent);
                }
            }
        })
        .await;
        clear_pending_file_cleanups(&self.pool, &paths).await;
    }
}

impl Drop for PublishRollbackGuard {
    fn drop(&mut self) {
        let paths = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.cancelled = true;
            if guard.committed {
                Vec::new()
            } else {
                std::mem::take(&mut guard.published_paths)
            }
        };
        if !paths.is_empty()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let pool = self.pool.clone();
            let book_id = self.book_id;
            handle.spawn(async move {
                let _ = record_pending_file_cleanups(&pool, Some(book_id), &paths, true).await;
                let removed = tokio::task::spawn_blocking(move || {
                    let mut cleared = Vec::new();
                    for path in paths {
                        match std::fs::remove_file(&path) {
                            Ok(()) => {
                                if let Some(parent) = path.parent() {
                                    let _ = std::fs::remove_dir(parent);
                                }
                                cleared.push(path);
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                cleared.push(path);
                            }
                            Err(_) => {}
                        }
                    }
                    cleared
                })
                .await
                .unwrap_or_default();
                clear_pending_file_cleanups(&pool, &removed).await;
            });
        }
    }
}

/// Reconciles published files after an uncertain `tx.commit()` error.
///
/// Only removes a path if PostgreSQL is reachable and confirms that neither
/// `book_files.storage_path` nor `books.cover_path` references it. If the
/// database query fails, all files are preserved on disk.
pub async fn reconcile_uncertain_commit(pool: &PgPool, book_uuid: Uuid, file_id: Uuid, published_paths: &[PathBuf]) {
    if published_paths.is_empty() {
        return;
    }

    let Ok(mut tx) = pool.begin().await else {
        tracing::warn!(
            book_id = %book_uuid,
            "Preserving published files after uncertain commit because reconciliation transaction failed to start"
        );
        return;
    };

    if let Err(err) = sqlx::query("SET LOCAL lock_timeout = '5s'").execute(&mut *tx).await {
        tracing::warn!(
            book_id = %book_uuid,
            error = %err,
            "Preserving published files after uncertain commit because lock_timeout failed"
        );
        return;
    }

    // Serialize with the original transaction's per-book advisory lock so any
    // in-flight commit or rollback finishes before we take our Read Committed snapshot.
    if let Err(err) = sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(book_uuid.to_string())
        .execute(&mut *tx)
        .await
    {
        tracing::warn!(
            book_id = %book_uuid,
            error = %err,
            "Preserving published files after uncertain commit because advisory lock failed"
        );
        return;
    }

    let row = sqlx::query(
        "SELECT
            (SELECT storage_path FROM book_files WHERE id = $1 LIMIT 1) AS storage_path,
            (SELECT cover_path FROM books WHERE id = $2 LIMIT 1) AS cover_path",
    )
    .bind(file_id)
    .bind(book_uuid)
    .fetch_one(&mut *tx)
    .await;

    let Ok(row) = row else {
        tracing::warn!(
            book_id = %book_uuid,
            "Preserving published files after uncertain commit because database reconciliation failed"
        );
        return;
    };

    let db_storage: Option<String> = row.try_get("storage_path").ok().flatten();
    let db_cover: Option<String> = row.try_get("cover_path").ok().flatten();
    let _ = tx.rollback().await;

    let to_remove: Vec<PathBuf> = published_paths
        .iter()
        .filter(|path| {
            let s = path.to_string_lossy();
            db_storage.as_deref() != Some(s.as_ref()) && db_cover.as_deref() != Some(s.as_ref())
        })
        .cloned()
        .collect();

    if to_remove.is_empty() {
        return;
    }

    let cleared = to_remove.clone();
    let _ = tokio::task::spawn_blocking(move || {
        for path in to_remove {
            let _ = std::fs::remove_file(&path);
            if let Some(parent) = path.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    })
    .await;
    clear_pending_file_cleanups(pool, &cleared).await;
}

struct StagedOrganize {
    canonical_dest_dir: PathBuf,
    base: String,
    tmp_epub: PathBuf,
    tmp_epub_guard: TempCleanup,
    content_hash: String,
    file_size: i64,
    tmp_cover: Option<(PathBuf, String, TempCleanup)>,
    valid_existing_storage: Option<PathBuf>,
    valid_existing_cover: Option<PathBuf>,
}

impl StagedOrganize {
    async fn cleanup(mut self) {
        let mut paths = Vec::new();
        if let Some(p) = self.tmp_epub_guard.0.take() {
            paths.push(p);
        }
        if let Some((_, _, mut guard)) = self.tmp_cover.take()
            && let Some(p) = guard.0.take()
        {
            paths.push(p);
        }
        if paths.is_empty() {
            return;
        }
        let _ = tokio::task::spawn_blocking(move || {
            for path in paths {
                let _ = std::fs::remove_file(&path);
                if let Some(parent) = path.parent() {
                    let _ = std::fs::remove_dir(parent);
                }
            }
        })
        .await;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookOrganizeJob {
    pub book_id: String,
    #[serde(default)]
    pub user_id: Option<i64>,
}

impl BookOrganizeJob {
    pub async fn handle(self, ctx: &JobContext) -> AppResult<()> {
        if ctx.is_lease_lost() || !ctx.is_lease_valid_in_db().await? {
            return Ok(());
        }

        let book_uuid = Uuid::parse_str(&self.book_id).map_err(|e| AppError::msg(format!("Invalid book_id: {e}")))?;
        type CachedCover = Option<(String, Option<(Vec<u8>, &'static str)>)>;
        let mut cached_cover: CachedCover = None;

        for attempt in 0..MAX_ORGANIZE_ATTEMPTS {
            // Phase 1: Read snapshot and stage files outside any DB transaction/lock.
            let row = sqlx::query(
                "SELECT id, title, author, isbn_10, isbn_13, publisher, published_year,
                        language, description, cover_url, cover_path, page_count,
                        series, series_index, genres, tags,
                        hardcover_book_id, hardcover_edition_id, created_by, updated_at
                 FROM books WHERE id = $1 LIMIT 1",
            )
            .bind(book_uuid)
            .fetch_optional(&ctx.pool)
            .await?;

            let Some(row) = row else {
                return Ok(());
            };

            let owner_id: i64 = row.try_get("created_by")?;
            let snapshot_updated_at: DateTime<Utc> = row.try_get("updated_at")?;
            let title: Option<String> = row.try_get("title")?;
            let author: Option<String> = row.try_get("author")?;
            let snapshot_cover_url: Option<String> = row.try_get("cover_url")?;
            let snapshot_cover_path: Option<String> = row.try_get("cover_path")?;

            let meta = NormalizedMetadata {
                title: title.clone(),
                author: author.clone(),
                isbn_10: row.try_get("isbn_10")?,
                isbn_13: row.try_get("isbn_13")?,
                publisher: row.try_get("publisher")?,
                published_year: row.try_get("published_year")?,
                language: row.try_get("language")?,
                description: row.try_get("description")?,
                cover_url: snapshot_cover_url.clone(),
                page_count: row.try_get("page_count")?,
                series: row.try_get("series")?,
                series_index: row.try_get("series_index")?,
                genres: row.try_get("genres")?,
                tags: row.try_get("tags")?,
                hardcover_book_id: row.try_get("hardcover_book_id")?,
                hardcover_edition_id: row.try_get("hardcover_edition_id")?,
            };

            let file_row = sqlx::query(
                "SELECT id, storage_path, inbox_path FROM book_files
                 WHERE book_id = $1 ORDER BY created_at ASC LIMIT 1",
            )
            .bind(book_uuid)
            .fetch_optional(&ctx.pool)
            .await?;

            let Some(file_row) = file_row else {
                return Err(AppError::msg("Book has no associated file"));
            };
            let file_id: Uuid = file_row.try_get("id")?;
            let snapshot_storage_path: Option<String> = file_row.try_get("storage_path")?;
            let snapshot_inbox_path: Option<String> = file_row.try_get("inbox_path")?;

            let source_path = snapshot_storage_path
                .clone()
                .or_else(|| snapshot_inbox_path.clone())
                .ok_or_else(|| AppError::msg("Book file has neither storage_path nor inbox_path"))?;

            let downloaded_cover = match snapshot_cover_url.as_deref() {
                Some(url) => {
                    if let Some((cached_url, cached_bytes)) = &cached_cover
                        && cached_url == url
                    {
                        cached_bytes.clone()
                    } else {
                        let fetched = match fetch_cover_image(url, &ctx.config.cover_fetch_allowlist).await {
                            Ok(res) => Some(res),
                            Err(err) => {
                                tracing::warn!("Failed to fetch remote cover for {}: {err}", self.book_id);
                                None
                            }
                        };
                        cached_cover = Some((url.to_owned(), fetched.clone()));
                        fetched
                    }
                }
                None => {
                    cached_cover = None;
                    None
                }
            };

            if ctx.is_lease_lost() || !ctx.is_lease_valid_in_db().await? {
                return Ok(());
            }

            let book_id_clone = self.book_id.clone();
            let lib_path = ctx.config.library_path.clone();
            let inb_path = ctx.config.inbox_path.clone();
            let title_clone = title.clone();
            let author_clone = author.clone();
            let existing_storage_clone = snapshot_storage_path.clone();
            let existing_cover_clone = snapshot_cover_path.clone();
            let downloaded_cover_clone = downloaded_cover;

            let stage_res = tokio::task::spawn_blocking(move || -> AppResult<StagedOrganize> {
                let library_root = Path::new(&lib_path);
                let inbox_root = Path::new(&inb_path);
                std::fs::create_dir_all(library_root)?;

                let valid_source = assert_path_within_root(library_root, Path::new(&source_path))
                    .or_else(|_| assert_path_within_root(inbox_root, Path::new(&source_path)))?;

                let dest_dir = organized_book_dir(
                    library_root,
                    author_clone.as_deref(),
                    title_clone.as_deref(),
                    &book_id_clone,
                );
                std::fs::create_dir_all(&dest_dir)?;
                let canonical_dest_dir = std::fs::canonicalize(&dest_dir)?;

                let base = sanitize_filename(title_clone.as_deref().unwrap_or("book"));
                let valid_existing_storage = existing_storage_clone
                    .as_deref()
                    .and_then(|p| assert_path_within_root(library_root, Path::new(p)).ok());
                let source_for_copy = valid_existing_storage.clone().unwrap_or(valid_source);

                let tmp_epub = canonical_dest_dir.join(format!(".organize-{}.tmp", Uuid::new_v4()));
                let mut tmp_epub_blocking = BlockingTempCleanup(Some(tmp_epub.clone()));
                std::fs::copy(&source_for_copy, &tmp_epub)?;
                if let Err(err) = embed_metadata(&tmp_epub, &meta) {
                    tracing::warn!("Failed to embed EPUB metadata into {}: {err}", tmp_epub.display());
                }
                let content_hash = compute_partial_md5(&tmp_epub)?;
                let file_size = i64::try_from(std::fs::metadata(&tmp_epub)?.len())
                    .map_err(|_| AppError::msg("Organized EPUB size exceeds i64::MAX"))?;

                let valid_existing_cover = existing_cover_clone.as_deref().and_then(|p| {
                    assert_path_within_root(library_root, Path::new(p))
                        .or_else(|_| assert_path_within_root(inbox_root, Path::new(p)))
                        .ok()
                });

                let mut tmp_cover_blocking = None;
                if let Some((bytes, ext)) = downloaded_cover_clone {
                    let p = canonical_dest_dir.join(format!(".cover-{}.tmp", Uuid::new_v4()));
                    let guard = BlockingTempCleanup(Some(p.clone()));
                    std::fs::write(&p, bytes)?;
                    tmp_cover_blocking = Some((p, ext.to_owned(), guard));
                } else if let Some(valid_old_cover) = &valid_existing_cover
                    && !valid_old_cover.starts_with(&canonical_dest_dir)
                {
                    let ext = valid_old_cover
                        .extension()
                        .and_then(|s| s.to_str())
                        .unwrap_or("jpg")
                        .to_owned();
                    let p = canonical_dest_dir.join(format!(".cover-{}.tmp", Uuid::new_v4()));
                    let guard = BlockingTempCleanup(Some(p.clone()));
                    if std::fs::copy(valid_old_cover, &p).is_ok() {
                        tmp_cover_blocking = Some((p, ext.to_owned(), guard));
                    }
                }

                tmp_epub_blocking.disarm();
                let tmp_cover = tmp_cover_blocking.map(|(p, ext, mut g)| {
                    g.disarm();
                    (p.clone(), ext, TempCleanup(Some(p)))
                });

                Ok(StagedOrganize {
                    canonical_dest_dir,
                    base,
                    tmp_epub: tmp_epub.clone(),
                    tmp_epub_guard: TempCleanup(Some(tmp_epub)),
                    content_hash,
                    file_size,
                    tmp_cover,
                    valid_existing_storage,
                    valid_existing_cover,
                })
            })
            .await
            .map_err(|e| AppError::msg(format!("Organize staging task panicked: {e}")))?;

            let staged = match stage_res {
                Ok(s) => s,
                Err(err) => {
                    if attempt + 1 < MAX_ORGANIZE_ATTEMPTS {
                        let moved = sqlx::query_as::<_, (Option<String>, Option<String>)>(
                            "SELECT storage_path, inbox_path FROM book_files WHERE id = $1 LIMIT 1",
                        )
                        .bind(file_id)
                        .fetch_optional(&ctx.pool)
                        .await?;
                        if let Some((cur_storage, cur_inbox)) = moved
                            && (cur_storage != snapshot_storage_path || cur_inbox != snapshot_inbox_path)
                        {
                            continue;
                        }
                    }
                    return Err(err);
                }
            };

            // Phase 2: Short finalization transaction (advisory lock + lease verify + instant publish + DB update).
            let mut tx = ctx.pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                .bind(book_uuid.to_string())
                .execute(&mut *tx)
                .await?;

            if !ctx.verify_lease_tx(&mut tx).await? {
                tx.rollback().await?;
                staged.cleanup().await;
                tracing::warn!(book_id = %self.book_id, "Skipping book organize: worker lease lost");
                return Ok(());
            }

            let current_book =
                sqlx::query("SELECT updated_at, cover_url, cover_path FROM books WHERE id = $1 LIMIT 1 FOR UPDATE")
                    .bind(book_uuid)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some(current_book) = current_book else {
                tx.rollback().await?;
                staged.cleanup().await;
                return Ok(());
            };
            let current_updated_at: DateTime<Utc> = current_book.try_get("updated_at")?;
            let current_cover_url: Option<String> = current_book.try_get("cover_url")?;
            let current_cover_path: Option<String> = current_book.try_get("cover_path")?;

            let current_file = sqlx::query("SELECT storage_path FROM book_files WHERE id = $1 LIMIT 1 FOR UPDATE")
                .bind(file_id)
                .fetch_optional(&mut *tx)
                .await?;
            let Some(current_file) = current_file else {
                tx.rollback().await?;
                staged.cleanup().await;
                return Err(AppError::msg("Book file disappeared during organize"));
            };
            let current_storage_path: Option<String> = current_file.try_get("storage_path")?;

            if current_updated_at != snapshot_updated_at
                || current_cover_url != snapshot_cover_url
                || current_storage_path != snapshot_storage_path
                || current_cover_path != snapshot_cover_path
            {
                tx.rollback().await?;
                staged.cleanup().await;
                if attempt + 1 == MAX_ORGANIZE_ATTEMPTS {
                    return Err(AppError::msg("Book changed concurrently during organize"));
                }
                continue;
            }

            let (rollback_guard, gate) = PublishRollbackGuard::new(ctx.pool.clone(), book_uuid);
            let gate_for_publish = Arc::clone(&gate);
            let lease_lost_rx = ctx.lease_lost_rx();
            let existing_cover_for_fallback = snapshot_cover_path.clone();

            let publish_out = tokio::task::spawn_blocking(move || -> AppResult<Option<_>> {
                let mut staged = staged;
                let mut epub_blocking = BlockingTempCleanup(staged.tmp_epub_guard.0.take());
                let mut cover_blocking = staged
                    .tmp_cover
                    .take()
                    .map(|(p, ext, mut g)| (p, ext, BlockingTempCleanup(g.0.take())));
                let is_aborted = || {
                    gate_for_publish.lock().unwrap_or_else(|e| e.into_inner()).cancelled
                        || lease_lost_rx.as_ref().is_some_and(|rx| *rx.borrow())
                };
                let register_published = |path: &Path| -> bool {
                    let aborted = {
                        let mut g = gate_for_publish.lock().unwrap_or_else(|e| e.into_inner());
                        if g.cancelled || lease_lost_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                            true
                        } else {
                            g.published_paths.push(path.to_path_buf());
                            false
                        }
                    };
                    if aborted {
                        let _ = std::fs::remove_file(path);
                        if let Some(parent) = path.parent() {
                            let _ = std::fs::remove_dir(parent);
                        }
                        return false;
                    }
                    true
                };

                if is_aborted() {
                    return Ok(None);
                }

                let dest_epub =
                    publish_file_no_overwrite(&staged.tmp_epub, &staged.canonical_dest_dir, &staged.base, "epub")?;
                epub_blocking.disarm();
                if !register_published(&dest_epub) {
                    return Ok(None);
                }

                let old_storage_to_remove = staged.valid_existing_storage.take().filter(|old| old != &dest_epub);

                let mut final_cover_path = existing_cover_for_fallback;
                let mut old_cover_to_remove: Option<PathBuf> = None;
                if let Some((tmp_cover, ext, mut tmp_cover_guard)) = cover_blocking.take() {
                    if is_aborted() {
                        return Ok(None);
                    }
                    let dest_cover = publish_file_no_overwrite(&tmp_cover, &staged.canonical_dest_dir, "cover", &ext)?;
                    tmp_cover_guard.disarm();
                    if !register_published(&dest_cover) {
                        return Ok(None);
                    }
                    if let Some(valid_old_cover) = staged.valid_existing_cover.take()
                        && valid_old_cover != dest_cover
                    {
                        old_cover_to_remove = Some(valid_old_cover);
                    }
                    final_cover_path = Some(dest_cover.to_string_lossy().to_string());
                }

                Ok(Some((
                    dest_epub,
                    staged.content_hash,
                    staged.file_size,
                    final_cover_path,
                    old_storage_to_remove,
                    old_cover_to_remove,
                )))
            })
            .await
            .map_err(|e| AppError::msg(format!("Organize publish task panicked: {e}")))??;

            let Some((
                dest_epub,
                content_hash,
                file_size,
                final_cover_path,
                old_storage_to_remove,
                old_cover_to_remove,
            )) = publish_out
            else {
                tx.rollback().await?;
                rollback_guard.cleanup().await;
                return Ok(());
            };

            let published_snapshot = {
                let guard = gate.lock().unwrap_or_else(|e| e.into_inner());
                guard.published_paths.clone()
            };
            if let Err(err) = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                record_pending_file_cleanups(&ctx.pool, Some(book_uuid), &published_snapshot, true),
            )
            .await
            .map_err(|_| AppError::msg("Timed out recording pending file cleanups"))
            .and_then(|r| r)
            {
                let _ = tx.rollback().await;
                rollback_guard.cleanup().await;
                return Err(err);
            }

            let dest_epub_str = dest_epub.to_string_lossy().to_string();

            let file_res = sqlx::query(
                "UPDATE book_files
                 SET storage_path = $1, inbox_path = NULL, content_hash = $2, file_size = $3, missing_since = NULL, updated_at = now()
                 WHERE id = $4 AND book_id = $5 AND storage_path IS NOT DISTINCT FROM $6",
            )
            .bind(&dest_epub_str)
            .bind(&content_hash)
            .bind(file_size)
            .bind(file_id)
            .bind(book_uuid)
            .bind(&snapshot_storage_path)
            .execute(&mut *tx)
            .await?;

            let book_res = sqlx::query(
                "UPDATE books
                 SET status = 'organized', cover_path = COALESCE($1, cover_path),
                     approved_at = COALESCE(approved_at, now()), updated_at = now()
                 WHERE id = $2
                   AND updated_at = $3
                   AND cover_path IS NOT DISTINCT FROM $4
                   AND cover_url IS NOT DISTINCT FROM $5",
            )
            .bind(&final_cover_path)
            .bind(book_uuid)
            .bind(snapshot_updated_at)
            .bind(&snapshot_cover_path)
            .bind(&snapshot_cover_url)
            .execute(&mut *tx)
            .await?;

            if file_res.rows_affected() != 1 || book_res.rows_affected() != 1 {
                tx.rollback().await?;
                rollback_guard.cleanup().await;
                let still_exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM books WHERE id = $1 LIMIT 1")
                    .bind(book_uuid)
                    .fetch_optional(&ctx.pool)
                    .await?;
                if still_exists.is_none() {
                    return Ok(());
                }
                if attempt + 1 == MAX_ORGANIZE_ATTEMPTS {
                    return Err(AppError::msg("Book changed concurrently during organize"));
                }
                continue;
            }

            // Phase 3: Commit with uncertain-outcome reconciliation.
            clear_pending_file_cleanups_tx(&mut tx, &published_snapshot).await?;
            let published_paths = rollback_guard.take_for_commit();
            if let Err(commit_err) = tx.commit().await {
                reconcile_uncertain_commit(&ctx.pool, book_uuid, file_id, &published_paths).await;
                return Err(commit_err.into());
            }

            // Phase 4: Post-commit cleanup of obsolete files & cache/SSE notifications.
            let inb_cleanup = ctx.config.inbox_path.clone();
            let lib_cleanup = ctx.config.library_path.clone();
            let final_cover_cleanup = final_cover_path.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let inbox_root = Path::new(&inb_cleanup);
                let canonical_lib = std::fs::canonicalize(&lib_cleanup).ok();
                if let Some(inbox) = snapshot_inbox_path
                    && let Ok(valid_inbox) = assert_path_within_root(inbox_root, Path::new(&inbox))
                    && valid_inbox != dest_epub
                {
                    let _ = std::fs::remove_file(valid_inbox);
                }
                if let Some(old_c) = old_cover_to_remove
                    && final_cover_cleanup.as_deref().map(Path::new) != Some(old_c.as_path())
                {
                    let _ = std::fs::remove_file(&old_c);
                }
                if let Some(old_p) = old_storage_to_remove
                    && old_p != dest_epub
                {
                    let _ = std::fs::remove_file(&old_p);
                    if let Some(parent) = old_p.parent()
                        && std::fs::remove_dir(parent).is_ok()
                        && let Some(grandparent) = parent.parent()
                        && let Some(ref c_lib) = canonical_lib
                        && grandparent != c_lib.as_path()
                        && grandparent.starts_with(c_lib)
                    {
                        let _ = std::fs::remove_dir(grandparent);
                    }
                }
            })
            .await;

            RouteCache::invalidate_opds_and_stats_in_db(&ctx.pool).await;

            realtime::publish(
                &ctx.pool,
                &RealtimeEvent::BookOrganized {
                    user_id: owner_id,
                    book_id: self.book_id,
                },
            )
            .await;

            return Ok(());
        }

        Ok(())
    }
}
