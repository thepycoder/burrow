//! Files uploaded by clients that don't share the daemon's disk (a phone).
//! Each is stored as `<data dir>/uploads/<ulid>/<name>`; every `claude` the
//! daemon starts may read that folder without a permission prompt
//! (`--add-dir`). Folders older than [`RETENTION`] are deleted at startup.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use base64::Engine;
use burrow_protocol::MAX_UPLOAD_BYTES;

/// How long uploads are kept: long enough for a conversation to come back
/// to a file, short enough that disk use stays bounded.
pub const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Longest stored file name, in bytes (well under any filesystem's limit).
const MAX_NAME_BYTES: usize = 120;

/// Longest extension kept intact when a long name is shortened.
const MAX_EXT_BYTES: usize = 16;

#[derive(Debug)]
pub enum UploadError {
    /// The client sent something we refuse: too large, or not base64.
    Invalid(String),
    /// Writing the file failed.
    Io(std::io::Error),
}

impl From<std::io::Error> for UploadError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Decodes standard base64, refusing more than [`MAX_UPLOAD_BYTES`] before
/// allocating anything for it.
pub fn decode(data: &str) -> Result<Vec<u8>, UploadError> {
    let too_large = || {
        UploadError::Invalid(format!(
            "the file is larger than {} MiB",
            MAX_UPLOAD_BYTES / (1024 * 1024)
        ))
    };
    // Every 4 base64 characters carry 3 bytes.
    if data.len() > MAX_UPLOAD_BYTES.div_ceil(3) * 4 {
        return Err(too_large());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| UploadError::Invalid(format!("the file data is not base64: {e}")))?;
    if bytes.len() > MAX_UPLOAD_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

/// A safe file name for an upload: the part after the last path separator,
/// without control characters or leading dots (no hidden files, no `..`),
/// shortened to [`MAX_NAME_BYTES`] keeping its extension; "upload" when
/// nothing is left.
pub fn sanitize_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = base.chars().filter(|c| !c.is_control()).collect();
    // Dots and spaces together, so ". .bashrc" or " .." keep none.
    let clean = clean
        .trim_start_matches(|c: char| c == '.' || c.is_whitespace())
        .trim_end();
    if clean.is_empty() {
        return "upload".into();
    }
    shorten(clean, MAX_NAME_BYTES)
}

/// Cuts `name` to at most `max` bytes on a char boundary, keeping a short
/// extension intact.
fn shorten(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= MAX_EXT_BYTES + 1 => name.split_at(i),
        _ => (name, ""),
    };
    let mut cut = max - ext.len();
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{ext}", &stem[..cut])
}

/// Decodes `data` and writes it to `<dir>/<ulid>/<sanitized name>`, so equal
/// names never collide. Returns the file's path. Blocking: run it off the
/// async executor.
pub fn store(dir: &Path, name: &str, data: &str) -> Result<PathBuf, UploadError> {
    let bytes = decode(data)?;
    let folder = dir.join(ulid::Ulid::new().to_string());
    std::fs::create_dir_all(&folder)?;
    let path = folder.join(sanitize_name(name));
    if let Err(e) = std::fs::write(&path, bytes) {
        // No empty folder left behind.
        let _ = std::fs::remove_dir_all(&folder);
        return Err(e.into());
    }
    Ok(path)
}

/// Deletes upload folders older than [`RETENTION`] (a folder's ULID name
/// carries its upload time); anything else in `dir` is left alone. Returns
/// how many were deleted.
pub fn prune(dir: &Path, now: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            let expired = e
                .file_name()
                .to_str()
                .and_then(|n| ulid::Ulid::from_string(n).ok())
                .is_some_and(|u| {
                    now.duration_since(u.datetime())
                        .is_ok_and(|age| age > RETENTION)
                });
            expired && std::fs::remove_dir_all(e.path()).is_ok()
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_basenames() {
        assert_eq!(sanitize_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_name(r"C:\Users\me\photo.jpg"), "photo.jpg");
        assert_eq!(sanitize_name(".bashrc"), "bashrc");
        assert_eq!(sanitize_name("..."), "upload");
        assert_eq!(sanitize_name(". .."), "upload");
        assert_eq!(sanitize_name(" . ."), "upload");
        assert_eq!(sanitize_name(". .bashrc"), "bashrc");
        assert_eq!(sanitize_name("dir/"), "upload");
        assert_eq!(sanitize_name(""), "upload");
        assert_eq!(sanitize_name("a\nb\u{0}c.txt"), "abc.txt");
        assert_eq!(sanitize_name("  notes v2.md "), "notes v2.md");
        assert_eq!(sanitize_name("café ☕.png"), "café ☕.png");
    }

    #[test]
    fn long_names_keep_their_extension() {
        let long = format!("{}.tar.gz", "x".repeat(300));
        let s = sanitize_name(&long);
        assert_eq!(s.len(), MAX_NAME_BYTES);
        assert!(s.ends_with("x.gz"), "{s}");
        // Shortened on a char boundary.
        let s = sanitize_name(&format!("{}.pdf", "é".repeat(200)));
        assert!(s.len() <= MAX_NAME_BYTES && s.ends_with("é.pdf"), "{s}");
        // A long "extension" is just part of the name.
        let s = sanitize_name(&format!("a.{}", "y".repeat(200)));
        assert_eq!(s.len(), MAX_NAME_BYTES);
    }

    #[test]
    fn decode_checks_size_and_alphabet() {
        assert_eq!(decode("aGk=").unwrap(), b"hi");
        assert!(matches!(
            decode("not base64!"),
            Err(UploadError::Invalid(_))
        ));
        let too_big = "A".repeat(MAX_UPLOAD_BYTES.div_ceil(3) * 4 + 4);
        assert!(matches!(decode(&too_big), Err(UploadError::Invalid(m)) if m.contains("larger")));
    }

    #[test]
    fn store_writes_under_a_fresh_folder() {
        let dir = tempfile::tempdir().unwrap();
        let a = store(dir.path(), "../a.txt", "aGk=").unwrap();
        let b = store(dir.path(), "a.txt", "aGk=").unwrap();
        assert_ne!(a, b, "same name, separate folders");
        assert!(a.starts_with(dir.path()) && a.ends_with("a.txt"));
        assert_eq!(std::fs::read(&a).unwrap(), b"hi");
    }

    #[test]
    fn prune_deletes_only_old_upload_folders() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let old = ulid::Ulid::from_datetime(now - RETENTION - Duration::from_secs(60));
        let fresh = ulid::Ulid::from_datetime(now - Duration::from_secs(60));
        for name in [old.to_string(), fresh.to_string(), "mine".to_string()] {
            std::fs::create_dir_all(dir.path().join(name).join("sub")).unwrap();
        }
        assert_eq!(prune(dir.path(), now), 1);
        assert!(!dir.path().join(old.to_string()).exists());
        assert!(dir.path().join(fresh.to_string()).exists());
        assert!(dir.path().join("mine").exists(), "not ours: kept");
        assert_eq!(prune(&dir.path().join("missing"), now), 0);
    }
}
