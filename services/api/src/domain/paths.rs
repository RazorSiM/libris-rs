use std::path::{Path, PathBuf};

use crate::error::{AppError, AppResult};

const MAX_FILENAME_BYTES: usize = 255;
const MAX_EXTENSION_BYTES: usize = 16;
const UUID_SUFFIX_BYTES: usize = 37; // "-<36-byte uuid>"

fn sanitize_component(name: &str, max_bytes: usize, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    let mut end = trimmed.floor_char_boundary(max_bytes.min(trimmed.len()));
    while end > 0 && !trimmed[..end].ends_with(|c: char| !c.is_whitespace() && c != '.') {
        let trimmed_slice = trimmed[..end].trim_end().trim_end_matches('.');
        end = trimmed_slice.len();
    }
    let slice = &trimmed[..end];
    if slice.is_empty() {
        let fb_end = fallback.floor_char_boundary(max_bytes.min(fallback.len()));
        fallback[..fb_end].to_owned()
    } else {
        slice.to_owned()
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let char_capped: String = name.chars().take(120).collect();
    sanitize_component(&char_capped, 200, "Unknown")
}

fn clean_extension(ext: &str) -> String {
    let filtered: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(MAX_EXTENSION_BYTES)
        .collect();
    if filtered.is_empty() {
        "epub".to_owned()
    } else {
        filtered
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
    let clean_ext = clean_extension(ext);
    let stem_budget = MAX_FILENAME_BYTES.saturating_sub(UUID_SUFFIX_BYTES + 1 + clean_ext.len());
    let base = sanitize_component(stem, stem_budget, "book");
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
    let author_dir = sanitize_component(author.unwrap_or("Unknown Author"), MAX_FILENAME_BYTES, "Unknown Author");
    let safe_id = sanitize_component(book_id, 64, "unknown");
    let title_budget = MAX_FILENAME_BYTES.saturating_sub(3 + safe_id.len()); // " (<id>)"
    let title_part = sanitize_component(title.unwrap_or("Untitled"), title_budget, "Untitled");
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
        match err.raw_os_error() {
            Some(libc::EEXIST) => Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, err)),
            Some(libc::ENOTSUP | libc::EINVAL) => Err(std::io::Error::new(std::io::ErrorKind::Unsupported, err)),
            _ => Err(err),
        }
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

fn publish_file_fallback_with<F>(
    src: &Path,
    dir: &Path,
    base: &str,
    clean_ext: &str,
    rename_fn: F,
) -> AppResult<PathBuf>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let already_hidden_in_dir = src.parent() == Some(dir)
        && src
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.starts_with('.'));

    if already_hidden_in_dir {
        publish_staged_with(src, None, dir, base, clean_ext, rename_fn)
    } else {
        let mut staged_guard = stage_hidden_copy(src, dir)?;
        let staged = staged_guard.0.as_ref().expect("staged path present").clone();
        let dest = publish_staged_with(&staged, Some(src), dir, base, clean_ext, rename_fn)?;
        staged_guard.0 = None;
        Ok(dest)
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) fn publish_file_fallback(src: &Path, dir: &Path, base: &str, clean_ext: &str) -> AppResult<PathBuf> {
    let clean_ext = clean_extension(clean_ext);
    let stem_budget = MAX_FILENAME_BYTES.saturating_sub(UUID_SUFFIX_BYTES + 1 + clean_ext.len());
    let base = sanitize_component(base, stem_budget, "book");
    publish_file_fallback_with(src, dir, &base, &clean_ext, rename_noreplace)
}

pub(crate) fn publish_file_no_overwrite_with<L, R>(
    src: &Path,
    dir: &Path,
    stem: &str,
    ext: &str,
    mut hard_link_fn: L,
    rename_fn: R,
) -> AppResult<PathBuf>
where
    L: FnMut(&Path, &Path) -> std::io::Result<()>,
    R: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let clean_ext = clean_extension(ext);
    let stem_budget = MAX_FILENAME_BYTES.saturating_sub(UUID_SUFFIX_BYTES + 1 + clean_ext.len());
    let base = sanitize_component(stem, stem_budget, "book");

    for name in candidate_names(&base, &clean_ext) {
        let dest = dir.join(name);
        match hard_link_fn(src, &dest) {
            Ok(()) => {
                let _ = std::fs::remove_file(src);
                return Ok(dest);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                let mut staged_guard = stage_hidden_copy(src, dir)?;
                let staged = staged_guard.0.as_ref().expect("staged path present").clone();
                for staged_name in candidate_names(&base, &clean_ext) {
                    let staged_dest = dir.join(staged_name);
                    match hard_link_fn(&staged, &staged_dest) {
                        Ok(()) => {
                            let _ = std::fs::remove_file(src);
                            return Ok(staged_dest);
                        }
                        Err(link_err) if link_err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(link_err)
                            if matches!(
                                link_err.kind(),
                                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                            ) =>
                        {
                            let published = publish_staged_with(&staged, Some(src), dir, &base, &clean_ext, rename_fn)?;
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
            // Linux filesystems without hard-link support can return EPERM (PermissionDenied)
            // in addition to EOPNOTSUPP (Unsupported).
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return publish_file_fallback_with(src, dir, &base, &clean_ext, rename_fn);
            }
            Err(e) => return Err(e.into()),
        }
    }

    Err(AppError::msg(format!(
        "Unable to allocate unique filename in {} for {base}.{clean_ext}",
        dir.display()
    )))
}

/// Atomically publish `src` into `dir` under a unique non-existing filename,
/// refusing to overwrite any existing destination file.
pub fn publish_file_no_overwrite(src: &Path, dir: &Path, stem: &str, ext: &str) -> AppResult<PathBuf> {
    publish_file_no_overwrite_with(src, dir, stem, ext, |s, d| std::fs::hard_link(s, d), rename_noreplace)
}

#[cfg(test)]
mod tests {
    use super::{
        organized_book_dir, publish_file_no_overwrite, publish_file_no_overwrite_with, publish_staged_with,
        rename_noreplace,
    };

    fn fake_rename_noreplace(src: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
        if dest.exists() {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "exists"));
        }
        std::fs::rename(src, dest)
    }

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
    fn organized_book_dir_fits_255_byte_limit_for_multibyte_titles() {
        let base = std::env::temp_dir().join(format!("libris-utf8-dir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).expect("create base dir");
        let uuid_str = "11111111-2222-4333-8444-555555555555";

        for title in ["本".repeat(80), "本".repeat(120)] {
            let author = "著".repeat(100);
            let dir = organized_book_dir(&base, Some(&author), Some(&title), uuid_str);
            for comp in dir.components() {
                assert!(comp.as_os_str().len() <= 255);
            }
            let leaf = dir.file_name().unwrap().to_str().unwrap();
            assert!(leaf.ends_with(&format!("({uuid_str})")));
            std::fs::create_dir_all(&dir).expect("create multibyte book dir on disk");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn publish_file_no_overwrite_fits_255_byte_limit_for_multibyte_stems_and_long_ext() {
        let dir = std::env::temp_dir().join(format!("libris-utf8-file-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let stem = "書".repeat(120);
        let long_ext = "epubverylongextensionname";

        let src1 = dir.join(".tmp-1");
        std::fs::write(&src1, b"one").expect("write src1");
        let dest1 = publish_file_no_overwrite(&src1, &dir, &stem, long_ext).expect("publish 1");
        assert!(dest1.file_name().unwrap().len() <= 255);

        let src2 = dir.join(".tmp-2");
        std::fs::write(&src2, b"two").expect("write src2");
        let dest2 = publish_file_no_overwrite(&src2, &dir, &stem, long_ext).expect("publish 2");
        assert!(dest2.file_name().unwrap().len() <= 255);
        assert_ne!(dest1, dest2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn publish_file_fallback_concurrent_same_stem_never_overwrites() {
        use super::publish_file_fallback;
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn publish_file_fallback_preserves_existing_and_stages_cross_dir() {
        use super::publish_file_fallback;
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
    fn publish_file_no_overwrite_falls_back_on_eperm_permission_denied() {
        let dir = std::env::temp_dir().join(format!("libris-eperm-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let existing = dir.join("book.epub");
        std::fs::write(&existing, b"existing-sentinel").expect("write existing");

        let src = dir.join(".upload-eperm.tmp");
        std::fs::write(&src, b"new-payload").expect("write src");

        let dest = publish_file_no_overwrite_with(
            &src,
            &dir,
            "book",
            "epub",
            |_s, _d| Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "EPERM")),
            fake_rename_noreplace,
        )
        .expect("EPERM hard link must fall back to rename");

        assert_eq!(dest, dir.join("book-1.epub"));
        assert_eq!(std::fs::read(&existing).expect("read existing"), b"existing-sentinel");
        assert_eq!(std::fs::read(&dest).expect("read dest"), b"new-payload");
        assert!(!src.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_file_no_overwrite_falls_back_on_unsupported() {
        let dir = std::env::temp_dir().join(format!("libris-unsup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let src = dir.join(".upload-unsup.tmp");
        std::fs::write(&src, b"payload").expect("write src");

        let dest = publish_file_no_overwrite_with(
            &src,
            &dir,
            "book",
            "epub",
            |_s, _d| Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "EOPNOTSUPP")),
            fake_rename_noreplace,
        )
        .expect("Unsupported hard link must fall back to rename");

        assert_eq!(dest, dir.join("book.epub"));
        assert_eq!(std::fs::read(&dest).expect("read dest"), b"payload");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_file_no_overwrite_cross_device_falls_back_on_eperm() {
        let base_dir = std::env::temp_dir().join(format!("libris-exdev-eperm-{}", uuid::Uuid::new_v4()));
        let src_dir = base_dir.join("src");
        let dest_dir = base_dir.join("dest");
        std::fs::create_dir_all(&src_dir).expect("create src dir");
        std::fs::create_dir_all(&dest_dir).expect("create dest dir");

        let src = src_dir.join("book.epub");
        std::fs::write(&src, b"cross-device-payload").expect("write src");

        let mut calls = 0usize;
        let dest = publish_file_no_overwrite_with(
            &src,
            &dest_dir,
            "book",
            "epub",
            |_s, _d| {
                calls += 1;
                if calls == 1 {
                    Err(std::io::Error::new(std::io::ErrorKind::CrossesDevices, "EXDEV"))
                } else {
                    Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "EPERM"))
                }
            },
            fake_rename_noreplace,
        )
        .expect("EXDEV then EPERM must fall back to rename");

        assert_eq!(dest, dest_dir.join("book.epub"));
        assert_eq!(std::fs::read(&dest).expect("read dest"), b"cross-device-payload");
        assert!(!src.exists());

        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn publish_file_no_overwrite_propagates_error_when_both_link_and_rename_fail() {
        let dir = std::env::temp_dir().join(format!("libris-both-fail-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let src = dir.join(".upload-fail.tmp");
        std::fs::write(&src, b"payload").expect("write src");

        let err = publish_file_no_overwrite_with(
            &src,
            &dir,
            "book",
            "epub",
            |_s, _d| Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "EPERM")),
            |_s, _d| Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "real EPERM")),
        )
        .expect_err("must propagate error when rename also fails");
        assert!(err.to_string().contains("real EPERM"));
        assert!(src.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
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

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn rename_noreplace_returns_unsupported_on_other_platforms() {
        let dir = std::env::temp_dir().join(format!("libris-other-plat-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let src = dir.join(".staged.tmp");
        let dest = dir.join("dest.epub");
        std::fs::write(&src, b"data").expect("write src");
        let err = rename_noreplace(&src, &dest).expect_err("must return Unsupported");
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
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
