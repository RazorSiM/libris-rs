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
    let safe_id = sanitize_filename(book_id);
    library_root.join(author_dir).join(format!("{title_part} ({safe_id})"))
}

struct TempCleanup(Option<PathBuf>);

impl Drop for TempCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn rename_noreplace(src: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let src_c = CString::new(src.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let dest_c = CString::new(dest.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;

        const RENAME_NOREPLACE: libc::c_uint = 1;
        // SAFETY: src_c and dest_c are valid NUL-terminated C strings for the duration of the syscall.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                src_c.as_ptr(),
                libc::AT_FDCWD,
                dest_c.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EEXIST) => Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, err)),
            Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => {
                Err(std::io::Error::new(std::io::ErrorKind::Unsupported, err))
            }
            _ => Err(err),
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let src_c = CString::new(src.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let dest_c = CString::new(dest.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;

        // SAFETY: src_c and dest_c are valid NUL-terminated C strings for the duration of the call.
        let rc = unsafe { libc::renamex_np(src_c.as_ptr(), dest_c.as_ptr(), libc::RENAME_EXCL) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::EEXIST) => Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, err)),
            Some(libc::ENOTSUP | libc::EINVAL) => Err(std::io::Error::new(std::io::ErrorKind::Unsupported, err)),
            _ => Err(err),
        };
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (src, dest);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Atomic no-replace rename is not supported on this platform",
        ))
    }
}

fn candidate_names(base: &str, clean_ext: &str) -> impl Iterator<Item = String> {
    let base_owned = base.to_owned();
    let ext_owned = clean_ext.to_owned();
    std::iter::once(format!("{base_owned}.{ext_owned}"))
        .chain((1..10_000).map({
            let base = base_owned.clone();
            let ext = ext_owned.clone();
            move |n| format!("{base}-{n}.{ext}")
        }))
        .chain((0..16).map(move |_| format!("{base_owned}-{}.{ext_owned}", uuid::Uuid::new_v4())))
}

fn stage_hidden_copy(src: &Path, dir: &Path) -> AppResult<TempCleanup> {
    let staged = dir.join(format!(".publish-{}.tmp", uuid::Uuid::new_v4()));
    let guard = TempCleanup(Some(staged.clone()));
    let mut input = std::fs::File::open(src)?;
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&staged)?;
    std::io::copy(&mut input, &mut out)?;
    std::io::Write::flush(&mut out)?;
    drop(out);
    Ok(guard)
}

fn publish_staged_with<F>(
    staged: &Path,
    original_src: Option<&Path>,
    dir: &Path,
    base: &str,
    clean_ext: &str,
    mut rename_fn: F,
) -> AppResult<PathBuf>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    for name in candidate_names(base, clean_ext) {
        let dest = dir.join(name);
        match rename_fn(staged, &dest) {
            Ok(()) => {
                if let Some(orig) = original_src {
                    let _ = std::fs::remove_file(orig);
                }
                return Ok(dest);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                return Err(AppError::msg(format!(
                    "Filesystem at {} supports neither hard links nor atomic no-replace rename: {e}",
                    dir.display()
                )));
            }
            Err(e) => return Err(e.into()),
        }
    }

    Err(AppError::msg(format!(
        "Unable to allocate unique filename in {} for {base}.{clean_ext}",
        dir.display()
    )))
}

fn publish_staged_via_fallback(
    staged: &Path,
    original_src: Option<&Path>,
    dir: &Path,
    base: &str,
    clean_ext: &str,
) -> AppResult<PathBuf> {
    publish_staged_with(staged, original_src, dir, base, clean_ext, rename_noreplace)
}

pub(crate) fn publish_file_fallback(src: &Path, dir: &Path, base: &str, clean_ext: &str) -> AppResult<PathBuf> {
    let already_hidden_in_dir = src.parent() == Some(dir)
        && src
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.starts_with('.'));

    if already_hidden_in_dir {
        publish_staged_via_fallback(src, None, dir, base, clean_ext)
    } else {
        let mut staged_guard = stage_hidden_copy(src, dir)?;
        let staged = staged_guard.0.as_ref().expect("staged path present").clone();
        let dest = publish_staged_via_fallback(&staged, Some(src), dir, base, clean_ext)?;
        staged_guard.0 = None;
        Ok(dest)
    }
}

/// Atomically publish `src` into `dir` under a unique non-existing filename,
/// refusing to overwrite any existing destination file.
pub fn publish_file_no_overwrite(src: &Path, dir: &Path, stem: &str, ext: &str) -> AppResult<PathBuf> {
    let base = sanitize_filename(stem);
    let clean_ext: String = ext.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let clean_ext = if clean_ext.is_empty() {
        "epub"
    } else {
        clean_ext.as_str()
    };

    for name in candidate_names(&base, clean_ext) {
        let dest = dir.join(name);
        match std::fs::hard_link(src, &dest) {
            Ok(()) => {
                let _ = std::fs::remove_file(src);
                return Ok(dest);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                let mut staged_guard = stage_hidden_copy(src, dir)?;
                let staged = staged_guard.0.as_ref().expect("staged path present").clone();
                for staged_name in candidate_names(&base, clean_ext) {
                    let staged_dest = dir.join(staged_name);
                    match std::fs::hard_link(&staged, &staged_dest) {
                        Ok(()) => {
                            let _ = std::fs::remove_file(src);
                            return Ok(staged_dest);
                        }
                        Err(link_err) if link_err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(link_err) if link_err.kind() == std::io::ErrorKind::Unsupported => {
                            let published = publish_staged_via_fallback(&staged, Some(src), dir, &base, clean_ext)?;
                            staged_guard.0 = None;
                            return Ok(published);
                        }
                        Err(link_err) => return Err(link_err.into()),
                    }
                }
                return Err(AppError::msg(format!(
                    "Unable to allocate unique filename in {} for {base}.{clean_ext}",
                    dir.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                return publish_file_fallback(src, dir, &base, clean_ext);
            }
            Err(e) => return Err(e.into()),
        }
    }

    Err(AppError::msg(format!(
        "Unable to allocate unique filename in {} for {base}.{clean_ext}",
        dir.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::{
        organized_book_dir, publish_file_fallback, publish_file_no_overwrite, publish_staged_with, rename_noreplace,
    };

    #[test]
    fn publish_file_no_overwrite_concurrent_same_stem_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("libris-paths-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let mut sources = Vec::new();
        for i in 0..8 {
            let src = dir.join(format!(".tmp-src-{i}"));
            std::fs::write(&src, format!("payload-{i}")).expect("write src");
            sources.push((i, src));
        }

        let results: Vec<std::path::PathBuf> = std::thread::scope(|s| {
            let handles: Vec<_> = sources
                .iter()
                .map(|(_, src)| s.spawn(|| publish_file_no_overwrite(src, &dir, "same", "epub")))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("thread join").expect("publish"))
                .collect()
        });

        let unique: std::collections::HashSet<_> = results.iter().collect();
        assert_eq!(unique.len(), 8);

        let mut contents: Vec<String> = results
            .iter()
            .map(|p| std::fs::read_to_string(p).expect("read dest"))
            .collect();
        contents.sort();
        let expected: Vec<String> = (0..8).map(|i| format!("payload-{i}")).collect();
        assert_eq!(contents, expected);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn organized_book_dir_distinguishes_same_uuid_prefix() {
        let root = std::path::Path::new("/library");
        let dir_a = organized_book_dir(
            root,
            Some("Frank Herbert"),
            Some("Dune"),
            "11111111-0000-4000-8000-000000000001",
        );
        let dir_b = organized_book_dir(
            root,
            Some("Frank Herbert"),
            Some("Dune"),
            "11111111-0000-4000-8000-000000000002",
        );
        assert_ne!(dir_a, dir_b);
    }

    #[test]
    fn publish_file_fallback_concurrent_same_stem_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("libris-fallback-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let mut sources = Vec::new();
        for i in 0..8 {
            let src = dir.join(format!(".tmp-src-{i}"));
            std::fs::write(&src, format!("payload-{i}")).expect("write src");
            sources.push((i, src));
        }

        let results: Vec<std::path::PathBuf> = std::thread::scope(|s| {
            let handles: Vec<_> = sources
                .iter()
                .map(|(_, src)| s.spawn(|| publish_file_fallback(src, &dir, "same", "epub")))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("thread join").expect("publish fallback"))
                .collect()
        });

        let unique: std::collections::HashSet<_> = results.iter().collect();
        assert_eq!(unique.len(), 8);

        let mut contents: Vec<String> = results
            .iter()
            .map(|p| std::fs::read_to_string(p).expect("read dest"))
            .collect();
        contents.sort();
        let expected: Vec<String> = (0..8).map(|i| format!("payload-{i}")).collect();
        assert_eq!(contents, expected);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_file_fallback_preserves_existing_and_stages_cross_dir() {
        let base_dir = std::env::temp_dir().join(format!("libris-fallback-cross-{}", uuid::Uuid::new_v4()));
        let src_dir = base_dir.join("src");
        let dest_dir = base_dir.join("dest");
        std::fs::create_dir_all(&src_dir).expect("create src dir");
        std::fs::create_dir_all(&dest_dir).expect("create dest dir");

        let existing = dest_dir.join("same.epub");
        std::fs::write(&existing, b"existing-sentinel").expect("write sentinel");

        let src = src_dir.join("incoming.epub");
        std::fs::write(&src, b"new-payload").expect("write incoming");

        let published = publish_file_fallback(&src, &dest_dir, "same", "epub").expect("publish");
        assert_eq!(published, dest_dir.join("same-1.epub"));
        assert_eq!(std::fs::read(&existing).expect("read sentinel"), b"existing-sentinel");
        assert_eq!(std::fs::read(&published).expect("read published"), b"new-payload");
        assert!(!src.exists());

        // A failing source copy must leave zero new .epub files in dest_dir.
        let missing = src_dir.join("does-not-exist.epub");
        assert!(publish_file_fallback(&missing, &dest_dir, "missing", "epub").is_err());
        assert!(!dest_dir.join("missing.epub").exists());

        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn rename_noreplace_refuses_to_overwrite_existing_file() {
        let dir = std::env::temp_dir().join(format!("libris-noreplace-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let src = dir.join(".staged.tmp");
        let dest = dir.join("existing.epub");
        std::fs::write(&src, b"new-bytes").expect("write src");
        std::fs::write(&dest, b"existing-bytes").expect("write dest");

        let err = rename_noreplace(&src, &dest).expect_err("must not overwrite existing file");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&dest).expect("read dest"), b"existing-bytes");
        assert_eq!(std::fs::read(&src).expect("read src"), b"new-bytes");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_staged_with_errors_when_atomic_noreplace_unsupported() {
        let dir = std::env::temp_dir().join(format!("libris-unsupported-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let staged = dir.join(".publish-staged.tmp");
        let existing = dir.join("book.epub");
        std::fs::write(&staged, b"staged-bytes").expect("write staged");
        std::fs::write(&existing, b"existing-bytes").expect("write existing");

        let err = publish_staged_with(&staged, None, &dir, "book", "epub", |_s, _d| {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "renameat2 unsupported",
            ))
        })
        .expect_err("must fail when atomic no-replace is unsupported");
        assert!(
            err.to_string()
                .contains("supports neither hard links nor atomic no-replace")
        );
        assert_eq!(std::fs::read(&existing).expect("read existing"), b"existing-bytes");
        assert!(!dir.join("book-1.epub").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
