//! Download cache management

use crate::error::{Error, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tracing::{debug, warn};

/// Validate a name for safe use in file paths
fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::InvalidInput("name cannot be empty".to_string()));
    }
    if name.contains("..") || name.contains('/') || name.contains('\0') {
        return Err(Error::InvalidInput(format!(
            "name '{}' contains invalid characters for file path",
            name
        )));
    }
    Ok(())
}

/// Path of the sidecar recording a cached bottle's verified digest.
fn hash_sidecar_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".sha256");
    path.with_file_name(name)
}

/// Short, filesystem-safe tag identifying a download's source or content.
///
/// Hashing the source keeps the cache key bounded and safe even when the
/// expected digest or URL comes from an untrusted index. When a checksum is
/// available it is used as the tag, so identical artifacts from different
/// sources share an entry while different content never collides.
fn source_tag(source: &str) -> String {
    let digest = Sha256::digest(source.as_bytes());
    hex::encode(&digest[..8])
}

/// Cache for downloaded bottles
pub struct DownloadCache {
    cache_dir: PathBuf,
}

impl DownloadCache {
    pub fn new(cache_dir: impl AsRef<Path>) -> Self {
        Self {
            cache_dir: cache_dir.as_ref().to_path_buf(),
        }
    }

    /// Get the cache directory
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Directory holding downloaded bottles.
    pub fn downloads_dir(&self) -> PathBuf {
        self.cache_dir.join("downloads")
    }

    /// Get the path for a cached bottle.
    ///
    /// The key includes the formula `revision` and a tag derived from `source`
    /// (the expected digest when known, otherwise the URL) so that a rebuilt
    /// bottle, or a same-name artifact from a different source, cannot collide
    /// with a previously cached one.
    pub fn bottle_path(
        &self,
        name: &str,
        version: &str,
        platform: &str,
        revision: u32,
        source: &str,
    ) -> Result<PathBuf> {
        validate_name(name)?;
        validate_name(version)?;
        validate_name(platform)?;

        Ok(self.downloads_dir().join(format!(
            "{}-{}-{}.r{}.{}.tar.gz",
            name,
            version,
            platform,
            revision,
            source_tag(source)
        )))
    }

    /// Check if a bottle is cached
    pub fn has_bottle(
        &self,
        name: &str,
        version: &str,
        platform: &str,
        revision: u32,
        source: &str,
    ) -> bool {
        self.bottle_path(name, version, platform, revision, source)
            .is_ok_and(|p| p.exists())
    }

    /// Get a cached bottle path if it exists
    pub fn get_bottle(
        &self,
        name: &str,
        version: &str,
        platform: &str,
        revision: u32,
        source: &str,
    ) -> Result<Option<PathBuf>> {
        let path = self.bottle_path(name, version, platform, revision, source)?;
        if path.exists() {
            Ok(Some(path))
        } else {
            Ok(None)
        }
    }

    /// Remove a bottle from the cache
    pub fn remove_bottle(
        &self,
        name: &str,
        version: &str,
        platform: &str,
        revision: u32,
        source: &str,
    ) -> Result<()> {
        let path = self.bottle_path(name, version, platform, revision, source)?;
        crate::verify::invalidate_verified_hash(&path);
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        let sidecar = hash_sidecar_path(&path);
        if sidecar.exists() {
            std::fs::remove_file(&sidecar)?;
        }
        Ok(())
    }

    /// Record the SHA-256 that was verified while streaming a bottle to disk.
    ///
    /// Cache hits normally re-hash the whole file to catch corruption, which
    /// makes a warm cache slower than a cold one for large bottles. Recording
    /// the digest computed during the verified download lets a hit trust the
    /// entry without reading it again.
    ///
    /// The sidecar also stores the file identity it was written for. A bottle
    /// replaced since then (new inode/ctime, even with an equal size and
    /// mtime) is not trusted, so a stale digest cannot mask new content. The
    /// sidecar is best-effort: if it is missing (older cache entry) the caller
    /// falls back to hashing the file.
    pub fn record_verified_hash(&self, path: &Path, hash: &str) -> Result<()> {
        crate::verify::record_verified_hash(path, hash)?;
        let identity = crate::verify::file_identity_token(path);
        let sidecar = hash_sidecar_path(path);
        if let Some(parent) = sidecar.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut contents = format!("{}\n", hash.to_ascii_lowercase());
        if let Some(identity) = identity {
            // Without an identity the digest cannot be safely reused across
            // runs, so leave the sidecar as a hint that always rehashes.
            contents.push_str(&identity);
            contents.push('\n');
        }
        std::fs::write(&sidecar, contents)?;
        Ok(())
    }

    /// Read the digest recorded for a cached bottle, if one is present and
    /// well formed.
    ///
    /// Returns `None` when the sidecar has no identity (written by an older
    /// version) or the identity no longer matches the file, forcing a rehash.
    pub fn recorded_hash(&self, path: &Path) -> Option<String> {
        let text = std::fs::read_to_string(hash_sidecar_path(path)).ok()?;
        let mut lines = text.lines();
        let hash = lines.next()?.trim().to_ascii_lowercase();
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let identity = lines.next()?;
        crate::verify::identity_token_matches(path, identity).then_some(hash)
    }

    /// List the entries in the downloads directory, skipping (and logging) any
    /// entry that cannot be read rather than aborting the whole traversal.
    fn download_entries(&self) -> Result<Vec<std::fs::DirEntry>> {
        let downloads_dir = self.cache_dir.join("downloads");
        if !downloads_dir.exists() {
            return Ok(Vec::new());
        }

        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&downloads_dir)? {
            match entry {
                Ok(entry) => entries.push(entry),
                Err(e) => warn!("Skipping unreadable cache entry: {}", e),
            }
        }
        Ok(entries)
    }

    /// Clean old cache entries
    pub fn clean(&self, max_age_secs: u64) -> Result<u64> {
        let now = std::time::SystemTime::now();
        let mut freed = 0u64;

        for entry in self.download_entries()? {
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(e) => {
                    warn!("Skipping cache entry {}: {}", entry.path().display(), e);
                    continue;
                }
            };

            if !metadata.is_file() {
                continue;
            }
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            let Ok(age) = now.duration_since(modified) else {
                continue;
            };
            if age.as_secs() <= max_age_secs {
                continue;
            }

            match std::fs::remove_file(entry.path()) {
                Ok(()) => {
                    freed += metadata.len();
                    debug!("Removed old cache entry: {}", entry.path().display());
                }
                Err(e) => {
                    warn!(
                        "Failed to remove cache entry {}: {}",
                        entry.path().display(),
                        e
                    );
                }
            }
        }

        Ok(freed)
    }
}
