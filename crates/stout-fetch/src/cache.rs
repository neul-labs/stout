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
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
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
