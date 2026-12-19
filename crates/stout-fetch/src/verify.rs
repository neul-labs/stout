//! Checksum verification

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

/// Identity of a file at a point in time.
///
/// A digest is only reusable while the file identity is unchanged. On Unix the
/// identity includes `ctime`, which cannot be set by userspace, so a file that
/// is rewritten and then given back its old size and mtime still invalidates
/// the cache. On other platforms the size/mtime pair is the best available
/// signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    size: u64,
    mtime_ns: u128,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_ns: u128,
}

impl FileIdentity {
    fn of(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                size: metadata.size(),
                mtime_ns: (metadata.mtime() as i128 * 1_000_000_000 + metadata.mtime_nsec() as i128)
                    as u128,
                dev: metadata.dev(),
                ino: metadata.ino(),
                ctime_ns: (metadata.ctime() as i128 * 1_000_000_000 + metadata.ctime_nsec() as i128)
                    as u128,
            }
        }
        #[cfg(not(unix))]
        {
            let modified = metadata.modified().ok();
            let mtime_ns = modified
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            Self {
                size: metadata.len(),
                mtime_ns,
            }
        }
    }

    fn of_path(path: &Path) -> Result<Self> {
        let metadata = std::fs::metadata(path).map_err(Error::Io)?;
        Ok(Self::of(&metadata))
    }

    /// Serialise the identity for the persistent cache sidecar.
    pub(crate) fn token(&self) -> String {
        #[cfg(unix)]
        {
            format!(
                "{}:{}:{}:{}:{}",
                self.dev, self.ino, self.size, self.mtime_ns, self.ctime_ns
            )
        }
        #[cfg(not(unix))]
        {
            format!("{}:{}", self.size, self.mtime_ns)
        }
    }

    /// Parse a token written by [`FileIdentity::token`].
    pub(crate) fn parse(token: &str) -> Option<Self> {
        #[cfg(unix)]
        {
            let mut parts = token.split(':');
            let dev = parts.next()?.parse().ok()?;
            let ino = parts.next()?.parse().ok()?;
            let size = parts.next()?.parse().ok()?;
            let mtime_ns = parts.next()?.parse().ok()?;
            let ctime_ns = parts.next()?.parse().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some(Self {
                size,
                mtime_ns,
                dev,
                ino,
                ctime_ns,
            })
        }
        #[cfg(not(unix))]
        {
            let mut parts = token.split(':');
            let size = parts.next()?.parse().ok()?;
            let mtime_ns = parts.next()?.parse().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some(Self { size, mtime_ns })
        }
    }
}

static VERIFIED_DIGESTS: LazyLock<Mutex<HashMap<PathBuf, (FileIdentity, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Per-path count of body hashes (tests only), so a cache-hit assertion is
/// not disturbed by unrelated tests hashing other files concurrently.
#[cfg(test)]
static HASHED_PATHS: LazyLock<Mutex<HashMap<PathBuf, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
fn note_hash(path: &Path) {
    *HASHED_PATHS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(path.to_path_buf())
        .or_default() += 1;
}

fn hash_file(path: &Path) -> Result<String> {
    #[cfg(test)]
    note_hash(path);
    Ok(stout_util::sha256_file(path)?)
}

fn cache_lock() -> std::sync::MutexGuard<'static, HashMap<PathBuf, (FileIdentity, String)>> {
    VERIFIED_DIGESTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Verify a file's SHA256 checksum
pub fn verify_sha256(path: impl AsRef<Path>, expected: &str) -> Result<()> {
    let path = path.as_ref();
    let actual = stout_util::sha256_file(path)?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(Error::ChecksumMismatch {
            path: path.display().to_string(),
            expected: expected.to_string(),
            actual,
        });
    }
    Ok(())
}

/// Verify a file's SHA256 checksum, reusing a digest computed earlier in this
/// process when the file identity is unchanged.
///
/// An empty expected digest is always rejected: there is nothing to verify,
/// and a cached digest must never stand in for a missing checksum.
pub fn verify_sha256_cached(path: impl AsRef<Path>, expected: &str) -> Result<()> {
    let path = path.as_ref();
    if expected.is_empty() {
        return Err(Error::MissingChecksum {
            path: path.display().to_string(),
        });
    }

    let identity = FileIdentity::of_path(path)?;

    let cached_digest = {
        let cache = cache_lock();
        cache
            .get(path)
            .filter(|(cached_identity, _)| *cached_identity == identity)
            .map(|(_, digest)| digest.clone())
    };
    if let Some(digest) = cached_digest {
        if digest.eq_ignore_ascii_case(expected) {
            return Ok(());
        }
        // The file is unchanged but does not match the expected digest. Drop
        // the entry so a later attempt rehashes rather than trusting a digest
        // that was already contradicted.
        invalidate_verified_hash(path);
        return Err(Error::ChecksumMismatch {
            path: path.display().to_string(),
            expected: expected.to_string(),
            actual: digest,
        });
    }

    let actual = hash_file(path)?;
    if !actual.eq_ignore_ascii_case(expected) {
        invalidate_verified_hash(path);
        return Err(Error::ChecksumMismatch {
            path: path.display().to_string(),
            expected: expected.to_string(),
            actual,
        });
    }

    cache_lock().insert(path.to_path_buf(), (identity, actual));
    Ok(())
}

/// Remember a digest that was computed while streaming the file to disk.
///
/// The identity is captured after the write completes, so a subsequent
/// `verify_sha256_cached` can reuse the digest without reading the body again.
pub fn record_verified_hash(path: impl AsRef<Path>, hash: &str) -> Result<()> {
    let path = path.as_ref();
    if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::InvalidInput(format!(
            "invalid sha256 '{hash}' for cached file"
        )));
    }
    let identity = FileIdentity::of_path(path)?;
    cache_lock().insert(path.to_path_buf(), (identity, hash.to_ascii_lowercase()));
    Ok(())
}

/// Drop any remembered digest for `path`.
pub fn invalidate_verified_hash(path: impl AsRef<Path>) {
    cache_lock().remove(path.as_ref());
}

/// Serialise the current identity of `path` for a persistent sidecar.
///
/// Returns `None` when the file cannot be inspected; callers then skip writing
/// a reusable sidecar rather than writing one that can never validate.
pub(crate) fn file_identity_token(path: &Path) -> Option<String> {
    FileIdentity::of_path(path).ok().map(|id| id.token())
}

/// Whether `token` still describes the file at `path`.
pub(crate) fn identity_token_matches(path: &Path, token: &str) -> bool {
    let Some(expected) = FileIdentity::parse(token) else {
        return false;
    };
    FileIdentity::of_path(path).is_ok_and(|actual| actual == expected)
}

/// Calculate SHA256 of bytes
#[allow(dead_code)] // used by tests and external callers
pub fn sha256_bytes(data: &[u8]) -> String {
    stout_util::sha256_bytes(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sha256_bytes() {
        let hash = sha256_bytes(b"hello world");
        assert_eq!(
            hash,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    fn hash_count(path: &Path) -> u64 {
        HASHED_PATHS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    fn reset_hash_count(path: &Path) {
        HASHED_PATHS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(path);
    }

    #[test]
    fn cached_digest_avoids_rehashing_unchanged_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bottle");
        std::fs::write(&path, b"unchanged bytes").unwrap();
        let digest = sha256_bytes(b"unchanged bytes");

        reset_hash_count(&path);
        verify_sha256_cached(&path, &digest).unwrap();
        assert_eq!(hash_count(&path), 1);

        verify_sha256_cached(&path, &digest).unwrap();
        assert_eq!(
            hash_count(&path),
            1,
            "second verification must reuse the digest"
        );
    }

    #[test]
    fn recorded_digest_is_reused_without_reading_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bottle");
        std::fs::write(&path, b"streamed bytes").unwrap();

        record_verified_hash(&path, &sha256_bytes(b"streamed bytes")).unwrap();
        reset_hash_count(&path);
        verify_sha256_cached(&path, &sha256_bytes(b"streamed bytes")).unwrap();
        assert_eq!(hash_count(&path), 0);
    }

    #[cfg(unix)]
    #[test]
    fn replaced_file_with_same_size_and_mtime_is_rehashed() {
        use std::time::{Duration, SystemTime};

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bottle");
        let original = b"original";
        std::fs::write(&path, original).unwrap();
        let original_modified = std::fs::metadata(&path).unwrap().modified().unwrap();

        let digest = sha256_bytes(original);
        verify_sha256_cached(&path, &digest).unwrap();

        // Same length, and restore the timestamp: only the inode identity
        // (notably ctime) distinguishes the rewrite.
        std::fs::write(&path, b"tampered").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(original_modified)
                .set_accessed(SystemTime::now() - Duration::from_secs(1)),
        )
        .unwrap();

        let err = verify_sha256_cached(&path, &digest).unwrap_err();
        assert!(matches!(err, Error::ChecksumMismatch { .. }));
    }

    #[test]
    fn mismatch_invalidates_cached_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bottle");
        std::fs::write(&path, b"real bytes").unwrap();

        let wrong = sha256_bytes(b"other bytes");
        assert!(verify_sha256_cached(&path, &wrong).is_err());

        // The bad outcome must not poison later verification.
        verify_sha256_cached(&path, &sha256_bytes(b"real bytes")).unwrap();
    }

    #[test]
    fn empty_expected_checksum_is_never_accepted() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bottle");
        std::fs::write(&path, b"bytes").unwrap();

        assert!(matches!(
            verify_sha256_cached(&path, ""),
            Err(Error::MissingChecksum { .. })
        ));
    }
}
