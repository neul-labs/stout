//! Cellar scanning and Homebrew receipt parsing
//!
//! Provides utilities for discovering packages installed in the Homebrew Cellar
//! and parsing their INSTALL_RECEIPT.json files.

use crate::compare_versions;
use crate::error::Result;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use tracing::{debug, warn};

/// Parsed data from a Homebrew INSTALL_RECEIPT.json
#[derive(Debug, Clone)]
pub struct BrewReceipt {
    /// Whether the user asked for this formula explicitly.
    ///
    /// `None` when the receipt predates the key (Homebrew only started writing
    /// it long after receipts existed), which is *not* the same as `false`:
    /// the caller decides what to fall back to.
    pub installed_on_request: Option<bool>,
    pub install_time: Option<u64>,
    pub runtime_dependencies: Vec<BrewRuntimeDep>,
    pub source_tap: Option<String>,
    pub poured_from_bottle: Option<bool>,
}

/// A runtime dependency from a Homebrew receipt
#[derive(Debug, Clone)]
pub struct BrewRuntimeDep {
    pub full_name: String,
    pub version: String,
}

/// A package discovered in the Cellar
#[derive(Debug, Clone)]
pub struct CellarPackage {
    pub name: String,
    pub version: String,
    pub path: PathBuf,
    pub receipt: Option<BrewReceipt>,
}

// Internal serde structures for permissive parsing of INSTALL_RECEIPT.json
#[derive(Deserialize)]
struct RawReceipt {
    #[serde(default)]
    installed_on_request: Option<bool>,
    #[serde(default)]
    install_time: Option<serde_json::Value>,
    #[serde(default)]
    runtime_dependencies: Option<serde_json::Value>,
    #[serde(default)]
    source: Option<RawSource>,
    #[serde(default)]
    poured_from_bottle: Option<bool>,
}

#[derive(Deserialize)]
struct RawSource {
    #[serde(default)]
    tap: Option<String>,
}

#[derive(Deserialize)]
struct RawRuntimeDep {
    #[serde(default)]
    full_name: Option<String>,
    #[serde(default)]
    version: Option<String>,
}

/// Parse a Homebrew INSTALL_RECEIPT.json file.
///
/// Uses permissive parsing with serde defaults to handle variation
/// across Homebrew versions.
pub fn parse_brew_receipt(path: &Path) -> Result<BrewReceipt> {
    let json = std::fs::read_to_string(path)?;
    let raw: RawReceipt = serde_json::from_str(&json)?;

    let install_time = raw.install_time.and_then(|v| match v {
        serde_json::Value::Number(n) => n.as_u64(),
        _ => None,
    });

    let runtime_dependencies = match raw.runtime_dependencies {
        Some(serde_json::Value::Array(arr)) => arr
            .into_iter()
            .filter_map(|v| {
                let dep: RawRuntimeDep = serde_json::from_value(v).ok()?;
                Some(BrewRuntimeDep {
                    full_name: dep.full_name?,
                    version: dep.version.unwrap_or_default(),
                })
            })
            .collect(),
        _ => Vec::new(),
    };

    Ok(BrewReceipt {
        installed_on_request: raw.installed_on_request,
        install_time,
        runtime_dependencies,
        source_tap: raw.source.and_then(|s| s.tap),
        poured_from_bottle: raw.poured_from_bottle,
    })
}

/// Result of a Cellar scan.
#[derive(Debug, Default)]
pub struct CellarScan {
    /// Packages that were read successfully.
    pub packages: Vec<CellarPackage>,
    /// Package directory names that exist but could not be scanned.
    ///
    /// A caller that reconciles state against the Cellar must keep these
    /// entries: failing to read a keg is not evidence that it is gone.
    pub unreadable: Vec<String>,
}

/// One Cellar directory entry.
///
/// Decoupled from [`std::fs::DirEntry`] so a failing entry iterator can be
/// injected in tests.
struct CellarEntry {
    path: PathBuf,
    name: String,
}

impl From<std::fs::DirEntry> for CellarEntry {
    fn from(entry: std::fs::DirEntry) -> Self {
        Self {
            path: entry.path(),
            name: entry.file_name().to_string_lossy().to_string(),
        }
    }
}

/// Scan the Cellar directory and return all discovered packages.
///
/// For each package, selects the linked version (if any) or the latest version.
///
/// Returns an error when the Cellar cannot be listed, including when a single
/// directory entry cannot be read: the scan is then incomplete, and a caller
/// that reconciles state against it must not treat the packages it could not
/// see as removed.
pub fn scan_cellar(cellar: &Path) -> Result<Vec<CellarPackage>> {
    Ok(scan_cellar_detailed(cellar)?.packages)
}

/// Like [`scan_cellar`], but also reports package directories that could not
/// be read instead of silently omitting them.
pub fn scan_cellar_detailed(cellar: &Path) -> Result<CellarScan> {
    if !cellar.exists() {
        return Ok(CellarScan::default());
    }
    let entries = std::fs::read_dir(cellar)?;
    scan_entries(entries.map(|entry| entry.map(CellarEntry::from)))
}

/// Scan entries from [`std::fs::read_dir`], or an iterator a test injected.
fn scan_entries<I>(entries: I) -> Result<CellarScan>
where
    I: IntoIterator<Item = std::io::Result<CellarEntry>>,
{
    let mut packages = Vec::new();
    let mut unreadable = Vec::new();

    for entry in entries {
        // An entry that cannot be read hides a package that may still be
        // installed. Fail the whole scan rather than skipping it: a reconciler
        // cannot tell the skipped keg from a removed one and would drop its
        // state, including `pinned`.
        let CellarEntry { path, name } = entry?;

        // Skip hidden directories and reject unsafe names
        if name.starts_with('.') || !is_safe_package_name(&name) {
            continue;
        }

        // A failed stat says nothing about whether the keg is still there, but
        // the name is known from the listing: report it rather than dropping
        // it, or a reconciler reads the failure as "removed".
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(e) => {
                warn!("Failed to stat {}: {}", name, e);
                unreadable.push(name);
                continue;
            }
        };

        // Symlinked kegs are not traversed (that would follow the link out of
        // the Cellar), but they are still present on disk: report them so a
        // reconciler keeps their state instead of deleting the entry.
        if metadata.file_type().is_symlink() {
            if path.is_dir() {
                debug!("Skipping symlink in Cellar: {}", path.display());
                unreadable.push(name);
            }
            continue;
        }

        if !metadata.is_dir() {
            continue;
        }

        match scan_package_versions(&path, &name) {
            Ok(Some(pkg)) => packages.push(pkg),
            Ok(None) => {
                // The directory is there but has no scannable version: an
                // interrupted install that never extracted a keg, an emptied
                // keg, or a keg whose version dir is a symlink (skipped in
                // `scan_package_versions`). Same rule as the error arm below:
                // a directory that exists is not evidence the package was
                // removed, so report it and let the reconciler keep the state.
                debug!("No scannable versions for {}: keeping recorded state", name);
                unreadable.push(name);
            }
            Err(e) => {
                // The package directory is present but unreadable (for example
                // a root-owned keg). Treating it as absent would make
                // reconcile-on-load delete its state, including `pinned`.
                warn!("Failed to scan {}: {}", name, e);
                unreadable.push(name);
            }
        }
    }

    packages.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(CellarScan {
        packages,
        unreadable,
    })
}

/// Scan a single package in the Cellar by name.
pub fn scan_cellar_package(cellar: &Path, name: &str) -> Result<Option<CellarPackage>> {
    if !is_safe_package_name(name) {
        return Ok(None);
    }
    let pkg_dir = cellar.join(name);
    if !pkg_dir.is_dir() {
        return Ok(None);
    }
    scan_package_versions(&pkg_dir, name)
}

/// Reject package names that could escape the Cellar directory.
fn is_safe_package_name(name: &str) -> bool {
    crate::paths::is_safe_component(name)
}

/// Scan version subdirectories for a single package, picking the best version.
fn scan_package_versions(pkg_dir: &Path, name: &str) -> Result<Option<CellarPackage>> {
    let mut versions: Vec<String> = Vec::new();

    let entries = std::fs::read_dir(pkg_dir)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();

        // Skip symlinks to prevent directory traversal
        if path.symlink_metadata()?.file_type().is_symlink() {
            continue;
        }

        if !path.is_dir() {
            continue;
        }
        if let Ok(v) = entry.file_name().into_string() {
            if !v.starts_with('.') {
                versions.push(v);
            }
        }
    }

    if versions.is_empty() {
        return Ok(None);
    }

    // Prefer the version linked under `<prefix>/opt/<name>` — Homebrew keeps a
    // stable `opt` symlink pointing at the currently-linked version.
    let mut version: Option<String> = None;
    if let Some(prefix) = pkg_dir.parent().and_then(|p| p.parent()) {
        let opt_link = prefix.join("opt").join(name);
        if let Ok(target) = std::fs::read_link(&opt_link) {
            if let Some(linked) = target.file_name().and_then(|n| n.to_str()) {
                if versions.iter().any(|known| known == linked) {
                    version = Some(linked.to_string());
                }
            }
        }
    }

    // Otherwise pick the newest version using version-aware comparison.
    let version = version.unwrap_or_else(|| {
        let mut sorted = versions.clone();
        sorted.sort_by(|a, b| compare_versions(a, b));
        sorted.pop().expect("versions is non-empty")
    });

    let version_path = pkg_dir.join(&version);
    let receipt_path = version_path.join("INSTALL_RECEIPT.json");

    let receipt = if receipt_path.exists() {
        match parse_brew_receipt(&receipt_path) {
            Ok(r) => Some(r),
            Err(e) => {
                warn!("Failed to parse receipt for {}/{}: {}", name, version, e);
                None
            }
        }
    } else {
        None
    };

    Ok(Some(CellarPackage {
        name: name.to_string(),
        version,
        path: version_path,
        receipt,
    }))
}

/// Count packages in the Cellar without fully parsing them.
pub fn count_cellar_packages(cellar: &Path) -> usize {
    if !cellar.exists() {
        return 0;
    }

    std::fs::read_dir(cellar)
        .ok()
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    // Match the filter used by `scan_cellar_detailed` so the
                    // count agrees with the number of tracked packages: no
                    // symlinks, no hidden or unsafe names.
                    e.file_type().map(|t| t.is_dir()).unwrap_or(false)
                        && e.file_name()
                            .to_str()
                            .map(|n| !n.starts_with('.') && is_safe_package_name(n))
                            .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0)
}

/// Convert a Unix timestamp to an ISO 8601 string.
pub fn timestamp_to_iso(ts: u64) -> String {
    // One converter for every legacy epoch value, range-checked so a receipt
    // with a nonsense (or millisecond) timestamp cannot panic the caller.
    crate::time::rfc3339_from_unix(ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cellar() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cellar = dir.path().join("Cellar");
        std::fs::create_dir_all(&cellar).unwrap();
        (dir, cellar)
    }

    #[test]
    fn scan_reports_package_dir_without_versions_as_unreadable() {
        let (_dir, cellar) = temp_cellar();
        std::fs::create_dir_all(cellar.join("wget")).unwrap();

        let scan = scan_cellar_detailed(&cellar).unwrap();
        assert!(scan.packages.is_empty());
        assert_eq!(scan.unreadable, vec!["wget".to_string()]);
    }

    #[test]
    fn scan_reports_symlinked_version_dir_as_unreadable() {
        let (dir, cellar) = temp_cellar();
        std::fs::create_dir_all(cellar.join("wget")).unwrap();
        let elsewhere = dir.path().join("elsewhere/keg");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, cellar.join("wget").join("1.24.5")).unwrap();

        let scan = scan_cellar_detailed(&cellar).unwrap();
        assert!(scan.packages.is_empty());
        assert_eq!(scan.unreadable, vec!["wget".to_string()]);
    }

    #[test]
    fn scan_fails_when_an_entry_cannot_be_read() {
        // A reconciler cannot tell an unreadable entry from a removed keg, so
        // the scan must fail instead of returning a package list that hides it.
        let entries = vec![
            Ok(CellarEntry {
                path: PathBuf::from("/nonexistent/wget"),
                name: "wget".to_string(),
            }),
            Err(std::io::Error::other("permission denied")),
        ];

        assert!(scan_entries(entries).is_err());
    }

    #[test]
    fn scan_reports_entry_whose_metadata_cannot_be_read() {
        // Listing the Cellar worked, so the name is known, but `stat` on the
        // entry failed. `is_dir()` cannot answer either, so the name must be
        // reported on the error alone: a reconciler that never sees it treats
        // the keg as removed and drops its state, including `pinned`.
        let entries = vec![Ok(CellarEntry {
            path: PathBuf::from("/nonexistent/cellar/wget"),
            name: "wget".to_string(),
        })];

        let scan = scan_entries(entries).unwrap();
        assert!(scan.packages.is_empty());
        assert_eq!(scan.unreadable, vec!["wget".to_string()]);
    }

    #[test]
    fn scan_returns_the_keg_for_a_versioned_package() {
        let (_dir, cellar) = temp_cellar();
        std::fs::create_dir_all(cellar.join("wget/1.24.5")).unwrap();

        let scan = scan_cellar_detailed(&cellar).unwrap();
        assert_eq!(scan.packages.len(), 1);
        assert_eq!(scan.packages[0].name, "wget");
        assert_eq!(scan.packages[0].version, "1.24.5");
        assert!(scan.unreadable.is_empty());
    }
}
