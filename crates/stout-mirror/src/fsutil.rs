//! Shared filesystem and path-safety helpers.
//!
//! Centralizes atomic writes and path traversal validation so that mirror
//! generation and mirror consumption agree on what constitutes a safe path.

use crate::error::{Error, Result};
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};

/// Reject a relative path that could escape its root.
///
/// Rejects absolute paths, parent (`..`) components, and Windows-style prefix
/// components. A single `.` (current dir) component is also rejected to keep
/// stored paths canonical.
pub fn validate_relative_path(rel: &str) -> Result<()> {
    if rel.is_empty() {
        return Err(Error::UnsafePath("empty path".to_string()));
    }

    let path = Path::new(rel);

    if path.is_absolute() {
        return Err(Error::UnsafePath(format!(
            "absolute path not allowed: {rel}"
        )));
    }

    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {
                return Err(Error::UnsafePath(format!(
                    "'.' component not allowed in path: {rel}"
                )));
            }
            Component::ParentDir => {
                return Err(Error::UnsafePath(format!(
                    "parent ('..') component not allowed in path: {rel}"
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(Error::UnsafePath(format!(
                    "absolute/prefix component not allowed in path: {rel}"
                )));
            }
        }
    }

    Ok(())
}

/// Join an untrusted relative path onto a trusted root, refusing to escape it.
///
/// The relative path is validated with [`validate_relative_path`] and the
/// resulting path is confined to `root` (lexically; symlinks in the mirror are
/// the caller's responsibility).
pub fn safe_join(root: &Path, rel: &str) -> Result<PathBuf> {
    validate_relative_path(rel)?;
    let joined = root.join(rel);

    // Defense in depth: the normalized join must remain under the root.
    let normalized = normalize_lexically(&joined);
    let normalized_root = normalize_lexically(root);
    if !normalized.starts_with(&normalized_root) {
        return Err(Error::UnsafePath(format!(
            "path escapes mirror root: {rel}"
        )));
    }

    Ok(joined)
}

/// Best-effort lexical normalization (does not touch the filesystem).
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Write bytes to `path` atomically via a temporary file in the same directory.
///
/// Delegates to [`stout_state::write_atomic`] so every crate shares a single
/// crash-safe writer (temp file + fsync + rename + parent-directory fsync).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    stout_state::write_atomic(path, bytes).map_err(Error::from)
}

/// Compress `bytes` with zstd and write the result to `path` atomically.
pub fn write_zstd_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let compressed = zstd::encode_all(bytes, 19)?;
    write_atomic(path, &compressed)
}

/// Calculate the SHA256 hash of a file.
///
/// Streams the file through a fixed-size buffer so multi-gigabyte bottles never
/// have to be resident in memory.
pub fn sha256_file(path: &Path) -> Result<String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Calculate the SHA256 hash of a byte slice.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_relative_path() {
        assert!(validate_relative_path("formulas/data/j/jq.json.zst").is_ok());
    }

    #[test]
    fn rejects_parent_traversal() {
        assert!(validate_relative_path("../../etc/passwd").is_err());
        assert!(validate_relative_path("formulas/../../secret").is_err());
    }

    #[test]
    fn rejects_absolute_paths() {
        assert!(validate_relative_path("/etc/passwd").is_err());
    }

    #[test]
    fn rejects_empty_and_curdir() {
        assert!(validate_relative_path("").is_err());
        assert!(validate_relative_path("./manifest.json").is_err());
    }

    #[test]
    fn safe_join_confines_to_root() {
        let root = Path::new("/tmp/mirror");
        assert_eq!(
            safe_join(root, "formulas/bottles/jq.bottle.tar.gz").unwrap(),
            PathBuf::from("/tmp/mirror/formulas/bottles/jq.bottle.tar.gz")
        );
        assert!(safe_join(root, "../escape").is_err());
    }

    #[test]
    fn atomic_write_replaces_existing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/file.txt");
        write_atomic(&path, b"first").unwrap();
        write_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
    }

    #[test]
    fn zstd_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.json.zst");
        let payload = br#"{"hello":"world"}"#;
        write_zstd_atomic(&path, payload).unwrap();
        let decoded = zstd::decode_all(std::fs::read(&path).unwrap().as_slice()).unwrap();
        assert_eq!(decoded, payload);
    }
}
