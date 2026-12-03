use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{EventKind, RecursiveMode, Watcher};
use serde_json::json;
use tokio::time::Instant;

use crate::config::AppConfig;
use crate::error::{AppError, AppResult};
use crate::queue::QueueClient;

const DEBOUNCE_DELAY: Duration = Duration::from_millis(800);

pub async fn run(config: AppConfig, queue: QueueClient) -> AppResult<()> {
    let inbox_dir = Path::new(&config.inbox_path).to_path_buf();
    tokio::fs::create_dir_all(&inbox_dir).await?;

    tracing::info!("Watching inbox directory: {}", inbox_dir.display());

    if let Ok(mut entries) = tokio::fs::read_dir(&inbox_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if is_epub_path(&path).await {
                let p_str = path.to_string_lossy().to_string();
                let dedup = format!("book_detected:{p_str}");
                if let Err(err) = queue
                    .enqueue(
                        "book-detected",
                        "book_detected",
                        json!({ "file_path": p_str }),
                        Some(&dedup),
                        3,
                    )
                    .await
                {
                    tracing::warn!("Failed to enqueue {}: {err}", path.display());
                }
            }
        }
    }

    let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(event) = res {
            let _ = tx.try_send(event);
        }
    })
    .map_err(|e| AppError::msg(format!("Failed to start inbox watcher: {e}")))?;

    watcher
        .watch(&inbox_dir, RecursiveMode::NonRecursive)
        .map_err(|e| AppError::msg(format!("Failed to watch inbox dir: {e}")))?;

    let mut pending: HashMap<PathBuf, Instant> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Stopping inbox watcher");
                break;
            }
            Some(event) = rx.recv() => {
                if matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                    let due = Instant::now() + DEBOUNCE_DELAY;
                    for path in event.paths {
                        if is_candidate_epub(&path) {
                            pending.insert(path, due);
                        }
                    }
                }
            }
            _ = tick.tick() => {
                if pending.is_empty() {
                    continue;
                }
                let now = Instant::now();
                let ready: Vec<PathBuf> = pending
                    .iter()
                    .filter(|(_, due)| **due <= now)
                    .map(|(p, _)| p.clone())
                    .collect();
                for path in ready {
                    pending.remove(&path);
                    if is_epub_path(&path).await {
                        let p_str = path.to_string_lossy().to_string();
                        let dedup = format!("book_detected:{p_str}");
                        if let Err(err) = queue
                            .enqueue(
                                "book-detected",
                                "book_detected",
                                json!({ "file_path": p_str }),
                                Some(&dedup),
                                3,
                            )
                            .await
                        {
                            tracing::warn!("Failed to enqueue {}: {err}", path.display());
                        }
                    }
                }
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

async fn is_epub_path(path: &Path) -> bool {
    is_candidate_epub(path) && tokio::fs::metadata(path).await.is_ok_and(|m| m.is_file())
}
