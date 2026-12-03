use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use notify::{EventKind, RecursiveMode, Watcher};
use serde_json::json;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::config::AppConfig;
use crate::error::{AppError, AppResult};
use crate::queue::{QueueClient, wait_for_shutdown};

const DEBOUNCE_DELAY: Duration = Duration::from_millis(800);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

struct PendingEntry {
    due: Instant,
    attempts: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

#[derive(Default)]
pub struct InboxReconciler {
    pending: HashMap<PathBuf, PendingEntry>,
    submitted: HashMap<PathBuf, FileFingerprint>,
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

        let Ok(mut entries) = tokio::fs::read_dir(&canonical_inbox).await else {
            return;
        };

        let mut present = HashSet::new();
        let now = Instant::now();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let Some(fp) = epub_fingerprint(&path).await else {
                continue;
            };
            present.insert(path.clone());
            let p_str = path.to_string_lossy();
            if known.contains(p_str.as_ref()) {
                continue;
            }
            if self.submitted.get(&path) == Some(&fp) {
                continue;
            }
            self.pending
                .entry(path)
                .or_insert(PendingEntry { due: now, attempts: 0 });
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
            match queue
                .enqueue(
                    "book-detected",
                    "book_detected",
                    json!({ "file_path": p_str }),
                    Some(&dedup),
                    3,
                )
                .await
            {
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
            Some(event) = rx.recv() => {
                match event.kind {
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

async fn epub_fingerprint(path: &Path) -> Option<FileFingerprint> {
    if !is_candidate_epub(path) {
        return None;
    }
    let meta = tokio::fs::metadata(path).await.ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Some(FileFingerprint {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        dev: meta.dev(),
        #[cfg(unix)]
        ino: meta.ino(),
    })
}
