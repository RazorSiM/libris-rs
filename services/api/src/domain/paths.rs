use std::path::{Path, PathBuf};

use crate::error::{AppError, AppResult};

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "Unknown".to_owned()
    } else {
        trimmed.chars().take(120).collect()
    }
}

pub fn assert_path_within_root(root: &Path, candidate: &Path) -> AppResult<PathBuf> {
    let canonical_root =
        std::fs::canonicalize(root).map_err(|e| AppError::msg(format!("Invalid root path {}: {e}", root.display())))?;
    let canonical_target = std::fs::canonicalize(candidate)
        .map_err(|e| AppError::msg(format!("Invalid target path {}: {e}", candidate.display())))?;

    if !canonical_target.starts_with(&canonical_root) {
        return Err(AppError::msg(format!(
            "Path {} escapes root {}",
            canonical_target.display(),
            canonical_root.display()
        )));
    }
    Ok(canonical_target)
}

pub fn next_available_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let base = sanitize_filename(stem);
    let clean_ext: String = ext.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let clean_ext = if clean_ext.is_empty() {
        "epub"
    } else {
        clean_ext.as_str()
    };
    let mut candidate = dir.join(format!("{base}.{clean_ext}"));
    if !candidate.exists() {
        return candidate;
    }
    for n in 1..10_000 {
        candidate = dir.join(format!("{base}-{n}.{clean_ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{base}-{}.{}", uuid::Uuid::new_v4(), clean_ext))
}

pub fn organized_book_dir(library_root: &Path, author: Option<&str>, title: Option<&str>, book_id: &str) -> PathBuf {
    let author_dir = sanitize_filename(author.unwrap_or("Unknown Author"));
    let title_part = sanitize_filename(title.unwrap_or("Untitled"));
    let short_id: String = book_id.chars().take(8).collect();
    library_root.join(author_dir).join(format!("{title_part} ({short_id})"))
}
