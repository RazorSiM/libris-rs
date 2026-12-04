use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use notify::{EventKind, RecursiveMode, Watcher};
use serde_json::json;
use sqlx::Row;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::config::AppConfig;
use crate::db::repos::books::{self as books_repo, InboxFileFingerprint};
use crate::error::{AppError, AppResult};
use crate::queue::{QueueClient, wait_for_shutdown};

const DEBOUNCE_DELAY: Duration = Duration::from_millis(800);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

struct PendingEntry {
    due: Instant,
    attempts: u32,
}

struct DurableInboxRecord {
    fp: InboxFileFingerprint,
    status: String,
    failed_job_id: Option<i64>,
}

#[derive(Default)]
pub struct InboxReconciler {
    pending: HashMap<PathBuf, PendingEntry>,
    submitted: HashMap<PathBuf, InboxFileFingerprint>,
}

impl InboxReconciler {
    pub fn mark_event(&mut self, path: PathBuf, due: Instant) {
        if is_candidate_epub(&path) {
            self.pending.insert(path, PendingEntry { due, attempts: 0 });
        }
    }

    pub fn mark_removed(&mut self, path: &Path) {
        self.pending.remove(path);
        self.submitted.remove(path);
    }

    pub async fn reconcile(&mut self, inbox_dir: &Path, queue: &QueueClient) {
        let canonical_inbox = tokio::fs::canonicalize(inbox_dir)
            .await
            .unwrap_or_else(|_| inbox_dir.to_path_buf());

        let known: HashSet<String> =
            match sqlx::query_scalar::<_, String>("SELECT inbox_path FROM book_files WHERE inbox_path IS NOT NULL")
                .fetch_all(queue.pool())
                .await
            {
                Ok(paths) => paths.into_iter().collect(),
                Err(err) => {
                    tracing::warn!("Inbox reconciliation query failed: {err}");
                    return;
                }
            };

        let active_jobs: HashSet<String> = match sqlx::query_scalar::<_, String>(
            "SELECT payload->>'file_path'
             FROM jobs
             WHERE queue = 'book-detected' AND payload ? 'file_path'",
        )
        .fetch_all(queue.pool())
        .await
        {
            Ok(paths) => paths.into_iter().collect(),
            Err(err) => {
                tracing::warn!("Inbox active-jobs query failed: {err}");
                return;
            }
        };

        let durable_rows = match sqlx::query(
            "SELECT file_path, file_size, mtime_secs, mtime_nanos, dev, ino, status, failed_job_id
             FROM inbox_files",
        )
        .fetch_all(queue.pool())
        .await
        {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!("Inbox durable state query failed: {err}");
                return;
            }
        };

        let mut durable: HashMap<String, DurableInboxRecord> = HashMap::with_capacity(durable_rows.len());
        for row in durable_rows {
            let Ok(file_path) = row.try_get::<String, _>("file_path") else {
                continue;
            };
            let Ok(status) = row.try_get::<String, _>("status") else {
                continue;
            };
            durable.insert(
                file_path,
                DurableInboxRecord {
                    fp: InboxFileFingerprint {
                        file_size: row.try_get("file_size").unwrap_or(0),
                        mtime_secs: row.try_get("mtime_secs").unwrap_or(None),
                        mtime_nanos: row.try_get("mtime_nanos").unwrap_or(None),
                        dev: row.try_get("dev").unwrap_or(None),
                        ino: row.try_get("ino").unwrap_or(None),
                    },
                    status,
                    failed_job_id: row.try_get("failed_job_id").unwrap_or(None),
                },
            );
        }

        let Ok(mut entries) = tokio::fs::read_dir(&canonical_inbox).await else {
            return;
        };

        let mut present = HashSet::new();
        let mut present_strs = HashSet::new();
        let now = Instant::now();
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!(error = %err, "Inbox directory read failed during reconciliation; skipping prune");
                    return;
                }
            };
            let path = entry.path();
            let Some(fp) = epub_fingerprint(&path).await else {
                continue;
            };
            present.insert(path.clone());
            let p_str = path.to_string_lossy().to_string();
            present_strs.insert(p_str.clone());

            if known.contains(&p_str) {
                continue;
            }

            if let Some(rec) = durable.get(&p_str)
                && rec.fp == fp
            {
                let should_skip = match rec.status.as_str() {
                    "ingested" | "skipped" => true,
                    "pending" => active_jobs.contains(&p_str),
                    "failed" => rec.failed_job_id.is_some(),
                    _ => false,
                };
                if should_skip {
                    self.submitted.insert(path, fp);
                    continue;
                }
            }

            self.submitted.remove(&path);
            self.pending
                .entry(path)
                .or_insert(PendingEntry { due: now, attempts: 0 });
        }

        for (p, rec) in &durable {
            if present_strs.contains(p) {
                continue;
            }
            if matches!(tokio::fs::try_exists(Path::new(p)).await, Ok(false)) {
                let _ = sqlx::query(
                    "DELETE FROM inbox_files
                     WHERE file_path = $1
                       AND file_size = $2
                       AND mtime_secs IS NOT DISTINCT FROM $3
                       AND mtime_nanos IS NOT DISTINCT FROM $4
                       AND dev IS NOT DISTINCT FROM $5
                       AND ino IS NOT DISTINCT FROM $6",
                )
                .bind(p)
                .bind(rec.fp.file_size)
                .bind(rec.fp.mtime_secs)
                .bind(rec.fp.mtime_nanos)
                .bind(rec.fp.dev)
                .bind(rec.fp.ino)
                .execute(queue.pool())
                .await;
            }
        }

        self.submitted.retain(|p, _| present.contains(p));
    }

    pub async fn flush_ready(&mut self, queue: &QueueClient, now: Instant) {
        if self.pending.is_empty() {
            return;
        }
        let ready: Vec<PathBuf> = self
            .pending
            .iter()
            .filter(|(_, entry)| entry.due <= now)
            .map(|(p, _)| p.clone())
            .collect();

        for path in ready {
            let Some(fp) = epub_fingerprint(&path).await else {
                self.pending.remove(&path);
                self.submitted.remove(&path);
                continue;
            };
            if self.submitted.get(&path) == Some(&fp) {
                self.pending.remove(&path);
                continue;
            }

            let p_str = path.to_string_lossy().to_string();
            let dedup = format!("book_detected:{p_str}");
            let outcome = async {
                let mut tx = queue.pool().begin().await?;
                let in_book_files: bool =
                    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM book_files WHERE inbox_path = $1)")
                        .bind(&p_str)
                        .fetch_one(&mut *tx)
                        .await?;
                if in_book_files {
                    tx.rollback().await?;
                    return Ok::<_, AppError>(Some(false));
                }

                let existing = sqlx::query(
                    "SELECT file_size, mtime_secs, mtime_nanos, dev, ino, status, failed_job_id
                     FROM inbox_files
                     WHERE file_path = $1
                     FOR UPDATE",
                )
                .bind(&p_str)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some(row) = existing {
                    let rec_fp = InboxFileFingerprint {
                        file_size: row.try_get("file_size").unwrap_or(0),
                        mtime_secs: row.try_get("mtime_secs").unwrap_or(None),
                        mtime_nanos: row.try_get("mtime_nanos").unwrap_or(None),
                        dev: row.try_get("dev").unwrap_or(None),
                        ino: row.try_get("ino").unwrap_or(None),
                    };
                    let status: String = row.try_get("status").unwrap_or_default();
                    let failed_job_id: Option<i64> = row.try_get("failed_job_id").unwrap_or(None);
                    let already_handled = rec_fp == fp
                        && matches!(status.as_str(), "ingested" | "skipped")
                        || (rec_fp == fp && status == "failed" && failed_job_id.is_some());
                    if already_handled {
                        tx.rollback().await?;
                        return Ok(Some(false));
                    }
                }

                let enq = QueueClient::enqueue_tx(
                    &mut tx,
                    "book-detected",
                    "book_detected",
                    json!({ "file_path": p_str, "fingerprint": fp }),
                    Some(&dedup),
                    3,
                )
                .await?;
                if enq.is_some() {
                    books_repo::record_inbox_file_pending_tx(&mut tx, &p_str, fp, None, true).await?;
                    tx.commit().await?;
                    Ok(Some(true))
                } else {
                    tx.rollback().await?;
                    Ok(None)
                }
            }
            .await;

            match outcome {
                Ok(Some(_)) => {
                    self.pending.remove(&path);
                    self.submitted.insert(path, fp);
                }
                Ok(None) => {
                    // An older detection job still owns this path's dedup key and may have
                    // already read previous file contents. Keep this fingerprint pending
                    // until its own detection job is queued.
                    let entry = self
                        .pending
                        .entry(path.clone())
                        .or_insert(PendingEntry { due: now, attempts: 0 });
                    let delay_secs = (1u64 << entry.attempts.min(4)).min(15);
                    entry.attempts = entry.attempts.saturating_add(1);
                    entry.due = now + Duration::from_secs(delay_secs);
                }
                Err(err) => {
                    let entry = self
                        .pending
                        .entry(path.clone())
                        .or_insert(PendingEntry { due: now, attempts: 0 });
                    let backoff_secs = 2u64.saturating_mul(1u64 << entry.attempts.min(5)).min(60);
                    entry.attempts = entry.attempts.saturating_add(1);
                    entry.due = now + Duration::from_secs(backoff_secs);
                    tracing::warn!(
                        path = %path.display(),
                        attempts = entry.attempts,
                        retry_in_secs = backoff_secs,
                        "Failed to enqueue {}: {err}",
                        path.display()
                    );
                }
            }
        }
    }
}

pub async fn run(config: AppConfig, queue: QueueClient, mut shutdown: watch::Receiver<bool>) -> AppResult<()> {
    let raw_inbox = Path::new(&config.inbox_path).to_path_buf();
    tokio::fs::create_dir_all(&raw_inbox).await?;
    let inbox_dir = tokio::fs::canonicalize(&raw_inbox).await.unwrap_or(raw_inbox);

    tracing::info!("Watching inbox directory: {}", inbox_dir.display());

    let needs_rescan = Arc::new(AtomicBool::new(false));
    let needs_rescan_cb = Arc::clone(&needs_rescan);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
        Ok(event) => {
            if tx.try_send(event).is_err() {
                needs_rescan_cb.store(true, Ordering::Release);
            }
        }
        Err(_) => {
            needs_rescan_cb.store(true, Ordering::Release);
        }
    })
    .map_err(|e| AppError::msg(format!("Failed to start inbox watcher: {e}")))?;

    // Register the filesystem watch before scanning so files created during startup are not missed.
    watcher
        .watch(&inbox_dir, RecursiveMode::NonRecursive)
        .map_err(|e| AppError::msg(format!("Failed to watch inbox dir: {e}")))?;

    let mut reconciler = InboxReconciler::default();
    reconciler.reconcile(&inbox_dir, &queue).await;

    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut reconcile_tick = tokio::time::interval(RECONCILE_INTERVAL);
    reconcile_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    reconcile_tick.tick().await;

    let mut notify_open = true;
    loop {
        if *shutdown.borrow() {
            tracing::info!("Stopping inbox watcher");
            break;
        }
        tokio::select! {
            _ = wait_for_shutdown(&mut shutdown) => {
                tracing::info!("Stopping inbox watcher");
                break;
            }
            maybe_event = rx.recv(), if notify_open => {
                match maybe_event {
                    Some(event) => match event.kind {
                        EventKind::Create(_) | EventKind::Modify(_) => {
                            let due = Instant::now() + DEBOUNCE_DELAY;
                            for path in event.paths {
                                reconciler.mark_event(path, due);
                            }
                        }
                        EventKind::Remove(_) => {
                            for path in event.paths {
                                reconciler.mark_removed(&path);
                            }
                        }
                        _ => {}
                    },
                    None => {
                        tracing::error!("Filesystem notify channel closed; falling back to periodic inbox reconciliation");
                        notify_open = false;
                    }
                }
            }
            _ = reconcile_tick.tick() => {
                reconciler.reconcile(&inbox_dir, &queue).await;
            }
            _ = tick.tick() => {
                if needs_rescan.swap(false, Ordering::AcqRel) {
                    reconciler.reconcile(&inbox_dir, &queue).await;
                }
                reconciler.flush_ready(&queue, Instant::now()).await;
            }
        }
    }

    Ok(())
}

fn is_candidate_epub(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if name.starts_with('.') {
        return false;
    }
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("epub"))
}

async fn epub_fingerprint(path: &Path) -> Option<InboxFileFingerprint> {
    if !is_candidate_epub(path) {
        return None;
    }
    let meta = tokio::fs::symlink_metadata(path).await.ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    Some(books_repo::fingerprint_from_metadata(&meta))
}
