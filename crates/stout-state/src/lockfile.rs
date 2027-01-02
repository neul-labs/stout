//! Lockfile support for reproducible environments
//!
//! The lockfile (`stout.lock`) captures the exact versions of all packages
//! installed, allowing for reproducible environments across machines.

use crate::error::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Lockfile format version
const LOCKFILE_VERSION: u32 = 1;

/// A lockfile for reproducible package installations
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lockfile {
    /// Lockfile format version
    pub version: u32,
    /// When the lockfile was created
    pub created_at: String,
    /// Platform this lockfile was created on
    pub platform: String,
    /// Locked packages
    pub packages: BTreeMap<String, LockedPackage>,
}

/// A locked package entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockedPackage {
    /// Package version
    pub version: String,
    /// Package revision
    pub revision: u32,
    /// SHA256 of the bottle (if bottle install)
    pub bottle_sha256: Option<String>,
    /// Bottle URL (if bottle install)
    pub bottle_url: Option<String>,
    /// Source SHA256 (if built from source)
    pub source_sha256: Option<String>,
    /// Source URL (if built from source)
    pub source_url: Option<String>,
    /// Whether built from source
    #[serde(default)]
    pub built_from_source: bool,
    /// Dependencies
    #[serde(default)]
    pub dependencies: Vec<String>,
}

impl crate::state_file::StateData for Lockfile {
    type Context = ();

    fn validate(&self) -> Result<()> {
        Lockfile::validate(self)
    }
}

impl Lockfile {
    fn file(
        path: &Path,
        missing: crate::state_file::Missing,
    ) -> crate::state_file::StateFile<Self> {
        let format = crate::state_file::Format::Toml;
        let privacy = crate::state_file::Privacy::Shared;
        match missing {
            crate::state_file::Missing::Default => {
                crate::state_file::StateFile::new(path.to_path_buf(), format, privacy)
            }
            crate::state_file::Missing::Error => {
                crate::state_file::StateFile::required(path.to_path_buf(), format, privacy)
            }
        }
    }

    /// Create a new empty lockfile
    pub fn new() -> Self {
        let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);

        let created_at = crate::time::now_rfc3339();

        Self {
            version: LOCKFILE_VERSION,
            created_at,
            platform,
            packages: BTreeMap::new(),
        }
    }

    /// Load a lockfile from disk
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        Self::file(path.as_ref(), crate::state_file::Missing::Error).load(&())
    }

    /// Reject lockfiles this build cannot represent faithfully.
    ///
    /// [`Lockfile::save`] always writes [`LOCKFILE_VERSION`], so loading a
    /// newer file and writing it back would silently downgrade it and drop any
    /// fields this build does not know about.
    pub fn validate(&self) -> Result<()> {
        if self.version != LOCKFILE_VERSION {
            return Err(crate::error::Error::UnsupportedLockfileVersion {
                found: self.version,
                supported: LOCKFILE_VERSION,
            });
        }
        for (name, package) in &self.packages {
            package.validate(name)?;
        }
        Ok(())
    }

    /// Load a lockfile, falling back to [`Lockfile::new`] when it does not
    /// exist yet.
    pub fn load_or_new(path: impl AsRef<Path>) -> Result<Self> {
        Self::file(path.as_ref(), crate::state_file::Missing::Default).load(&())
    }

    /// Save the lockfile to disk.
    ///
    /// Acquires the state lock for the duration of the write only. Use
    /// [`Lockfile::update`] for an atomic read-modify-write.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        Self::file(path.as_ref(), crate::state_file::Missing::Default).save(self, &())
    }

    /// Load the lockfile while holding the state lock, returning the guard
    /// alongside the loaded data.
    ///
    /// Keep the returned [`StateLock`](crate::io::StateLock) alive for the whole
    /// read-modify-write and finish with [`save_locked`](Self::save_locked).
    pub fn load_locked(path: impl AsRef<Path>) -> Result<(crate::io::StateLock, Self)> {
        Self::file(path.as_ref(), crate::state_file::Missing::Default).load_locked(&())
    }

    /// Persist the lockfile without re-acquiring the lock.
    ///
    /// `_lock` must be the guard returned by [`load_locked`](Self::load_locked)
    /// for the same path.
    pub fn save_locked(&self, path: impl AsRef<Path>, lock: &crate::io::StateLock) -> Result<()> {
        Self::file(path.as_ref(), crate::state_file::Missing::Default).save_locked(self, lock, &())
    }

    /// Atomically load, mutate and save the lockfile while holding the state
    /// lock for the entire sequence.
    ///
    /// A missing file loads as [`Lockfile::new`], so this also creates it.
    pub fn update<F>(path: impl AsRef<Path>, f: F) -> Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        Self::file(path.as_ref(), crate::state_file::Missing::Default).update(&(), f)
    }

    /// Fallible variant of [`update`](Self::update): the closure may fail (and
    /// return a value), in which case nothing is written and the error is
    /// propagated.
    pub fn update_with<F, T>(path: impl AsRef<Path>, f: F) -> Result<(Self, T)>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        Self::file(path.as_ref(), crate::state_file::Missing::Default).update_with(&(), f)
    }

    /// Async counterpart of [`load_locked`](Self::load_locked).
    pub async fn load_locked_async(path: impl AsRef<Path>) -> Result<(crate::io::StateLock, Self)> {
        Self::file(path.as_ref(), crate::state_file::Missing::Default)
            .load_locked_async(&())
            .await
    }

    /// Async counterpart of [`update`](Self::update).
    pub async fn update_async<F>(path: impl AsRef<Path>, f: F) -> Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        Self::file(path.as_ref(), crate::state_file::Missing::Default)
            .update_async(&(), f)
            .await
    }

    /// Async counterpart of [`update_with`](Self::update_with).
    pub async fn update_with_async<F, T>(path: impl AsRef<Path>, f: F) -> Result<(Self, T)>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        Self::file(path.as_ref(), crate::state_file::Missing::Default)
            .update_with_async(&(), f)
            .await
    }

    /// Add or update a package
    pub fn add_package(&mut self, name: &str, package: LockedPackage) {
        self.packages.insert(name.to_string(), package);
    }

    /// Remove a package
    pub fn remove_package(&mut self, name: &str) {
        self.packages.remove(name);
    }

    /// Get a package
    pub fn get_package(&self, name: &str) -> Option<&LockedPackage> {
        self.packages.get(name)
    }

    /// Check if a package is locked
    pub fn is_locked(&self, name: &str) -> bool {
        self.packages.contains_key(name)
    }

    /// Check if the lockfile matches the current platform
    pub fn matches_platform(&self) -> bool {
        let current = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
        self.platform == current
    }

    /// Get all package names
    pub fn package_names(&self) -> impl Iterator<Item = &str> {
        self.packages.keys().map(|s| s.as_str())
    }
}

impl Default for Lockfile {
    fn default() -> Self {
        Self::new()
    }
}

impl LockedPackage {
    /// Check that every recorded URL comes with the checksum that pins it.
    ///
    /// Without this, a hand-edited or truncated lockfile could record a bottle
    /// URL with no checksum and `lock --install` would either refuse it later
    /// or install an unverified download.
    fn validate(&self, name: &str) -> Result<()> {
        validate_url_checksum(name, "bottle", &self.bottle_url, &self.bottle_sha256)?;
        validate_url_checksum(name, "source", &self.source_url, &self.source_sha256)
    }

    /// Create a new locked package from a bottle installation
    pub fn from_bottle(
        version: &str,
        revision: u32,
        bottle_url: &str,
        bottle_sha256: &str,
        dependencies: Vec<String>,
    ) -> Self {
        Self {
            version: version.to_string(),
            revision,
            bottle_sha256: Some(bottle_sha256.to_string()),
            bottle_url: Some(bottle_url.to_string()),
            source_sha256: None,
            source_url: None,
            built_from_source: false,
            dependencies,
        }
    }

    /// Create a new locked package from a source build
    pub fn from_source(
        version: &str,
        revision: u32,
        source_url: &str,
        source_sha256: &str,
        dependencies: Vec<String>,
    ) -> Self {
        Self {
            version: version.to_string(),
            revision,
            bottle_sha256: None,
            bottle_url: None,
            source_sha256: Some(source_sha256.to_string()),
            source_url: Some(source_url.to_string()),
            built_from_source: true,
            dependencies,
        }
    }
}

/// A `(url, checksum)` pair must be either complete or absent.
fn validate_url_checksum(
    name: &str,
    kind: &str,
    url: &Option<String>,
    sha256: &Option<String>,
) -> Result<()> {
    let url = url.as_deref().filter(|s| !s.is_empty());
    let sha256 = sha256.as_deref().filter(|s| !s.is_empty());
    match (url, sha256) {
        (Some(_), Some(_)) | (None, None) => Ok(()),
        (Some(_), None) => Err(crate::error::Error::InvalidLockfile(format!(
            "'{name}' records a {kind} URL without a {kind} checksum"
        ))),
        (None, Some(_)) => Err(crate::error::Error::InvalidLockfile(format!(
            "'{name}' records a {kind} checksum without a {kind} URL"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lockfile_creation() {
        let lockfile = Lockfile::new();
        assert_eq!(lockfile.version, LOCKFILE_VERSION);
        assert!(lockfile.packages.is_empty());
        // created_at is a sortable RFC 3339 UTC timestamp, not raw epoch seconds
        assert!(lockfile.created_at.ends_with('Z'));
        assert!(lockfile.created_at.contains('T'));
    }

    #[test]
    fn test_load_rejects_newer_version() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stout.lock");
        std::fs::write(
            &path,
            r#"
version = 2
created_at = "2026-01-01T00:00:00Z"
platform = "macos-aarch64"

[packages]
"#,
        )
        .unwrap();

        let err = Lockfile::load(&path).unwrap_err();
        assert!(
            matches!(
                err,
                crate::error::Error::UnsupportedLockfileVersion {
                    found: 2,
                    supported: 1
                }
            ),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_rejects_url_without_checksum() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stout.lock");
        std::fs::write(
            &path,
            r#"
version = 1
created_at = "2026-01-01T00:00:00Z"
platform = "macos-aarch64"

[packages.jq]
version = "1.7.1"
revision = 0
bottle_url = "https://example.invalid/jq.tar.gz"
"#,
        )
        .unwrap();

        let err = Lockfile::load(&path).unwrap_err();
        assert!(
            matches!(err, crate::error::Error::InvalidLockfile(_)),
            "unexpected error: {err}"
        );
        assert!(err.to_string().contains("jq"), "{err}");
    }

    #[test]
    fn test_add_package() {
        let mut lockfile = Lockfile::new();
        let pkg = LockedPackage::from_bottle(
            "1.0.0",
            0,
            "https://example.com/pkg.tar.gz",
            "abc123",
            vec!["dep1".to_string()],
        );
        lockfile.add_package("test-pkg", pkg);
        assert!(lockfile.is_locked("test-pkg"));
    }
}
