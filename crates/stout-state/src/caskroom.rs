//! Cask scanning - detect installed Homebrew casks from the Caskroom filesystem
//!
//! Scans the Caskroom directory directly instead of shelling out to `brew`,
//! which may not be installed if stout is the primary package manager.

use crate::error::Result;
use std::path::{Path, PathBuf};

/// Information about an installed Homebrew cask
#[derive(Debug, Clone)]
pub struct InstalledBrewCask {
    pub token: String,
    pub version: Option<String>,
    pub path: PathBuf,
}

/// Detect the Caskroom path from a Homebrew prefix.
pub fn caskroom_path(prefix: &Path) -> PathBuf {
    prefix.join("Caskroom")
}

/// Scan for installed casks by reading the Caskroom directory.
///
/// Each immediate subdirectory (that is not a symlink) is a cask.
/// Version is read from the non-hidden subdirectory within each cask dir.
pub fn scan_caskroom(prefix: &Path) -> Result<Vec<InstalledBrewCask>> {
    let caskroom = caskroom_path(prefix);
    if !caskroom.exists() {
        return Ok(Vec::new());
    }

    let mut casks = Vec::new();

    let entries = std::fs::read_dir(&caskroom)?;
    for entry in entries {
        let entry = entry?;

        // Skip symlinks (renamed cask aliases)
        if entry.file_type()?.is_symlink() {
            continue;
        }

        if !entry.path().is_dir() {
            continue;
        }

        let token = match entry.file_name().into_string() {
            Ok(n) => n,
            Err(_) => continue,
        };

        // Skip hidden directories
        if token.starts_with('.') {
            continue;
        }

        // Read version from subdirectory name
        let version = read_cask_version(&entry.path());

        casks.push(InstalledBrewCask {
            token,
            version,
            path: entry.path(),
        });
    }

    casks.sort_by(|a, b| a.token.cmp(&b.token));
    Ok(casks)
}

/// Read the installed version of a cask from its subdirectories.
///
/// Picks the latest non-hidden, non-`.upgrading` subdirectory name as the version.
fn read_cask_version(cask_dir: &Path) -> Option<String> {
    let entries = std::fs::read_dir(cask_dir).ok()?;

    let mut versions: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.') && !name.ends_with(".upgrading"))
        .collect();

    versions.sort_by(|a, b| crate::compare_versions(a, b));
    versions.pop()
}

/// Register a cask in the Caskroom by creating `<prefix>/Caskroom/<token>/<version>/`.
///
/// Removes any existing token directory first (including stale version dirs
/// from prior installs or Homebrew-managed upgrades), then creates the fresh
/// entry. This ensures `scan_caskroom` sees only the current version.
pub fn register_cask_in_caskroom(prefix: &Path, token: &str, version: &str) -> std::io::Result<()> {
    validate_safe_name("cask token", token)?;
    validate_safe_name("cask version", version)?;

    let token_dir = caskroom_path(prefix).join(token);
    std::fs::create_dir_all(&token_dir)?;

    // Remove stale version directories, but never the `.metadata` directory:
    // it holds the install provenance used by uninstall/--zap.
    for entry in std::fs::read_dir(&token_dir)? {
        let entry = entry?;
        let name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(_) => continue,
        };
        if name.starts_with('.') || name == version {
            continue;
        }
        if entry.path().is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }

    std::fs::create_dir_all(token_dir.join(version))?;
    std::fs::create_dir_all(metadata_dir(prefix, token, version))?;

    // Drop metadata for versions that no longer exist in the Caskroom.
    let metadata_root = token_dir.join(".metadata");
    if let Ok(entries) = std::fs::read_dir(&metadata_root) {
        for entry in entries.flatten() {
            let name = match entry.file_name().into_string() {
                Ok(name) => name,
                Err(_) => continue,
            };
            if name != version && entry.path().is_dir() {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    Ok(())
}

/// Directory holding stout's metadata for one installed cask version.
pub fn metadata_dir(prefix: &Path, token: &str, version: &str) -> PathBuf {
    caskroom_path(prefix)
        .join(token)
        .join(".metadata")
        .join(version)
}

/// Path of the recorded install provenance for one cask version.
pub fn metadata_file(prefix: &Path, token: &str, version: &str) -> PathBuf {
    metadata_dir(prefix, token, version).join("stout-install.json")
}

/// Read the recorded install provenance, if present.
pub fn read_install_metadata(prefix: &Path, token: &str, version: &str) -> Option<String> {
    if !crate::paths::is_safe_component(token) || !crate::paths::is_safe_component(version) {
        return None;
    }
    std::fs::read_to_string(metadata_file(prefix, token, version)).ok()
}

/// Write install provenance atomically into the Caskroom.
pub fn write_install_metadata(
    prefix: &Path,
    token: &str,
    version: &str,
    contents: &str,
) -> std::io::Result<()> {
    validate_safe_name("cask token", token)?;
    validate_safe_name("cask version", version)?;
    std::fs::create_dir_all(metadata_dir(prefix, token, version))?;
    crate::io::write_atomic(metadata_file(prefix, token, version), contents)
        .map_err(std::io::Error::other)
}

/// Reject names that would escape the Caskroom when joined onto a path.
fn validate_safe_name(kind: &str, name: &str) -> std::io::Result<()> {
    if !crate::paths::is_safe_component(name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unsafe {}: '{}'", kind, name),
        ));
    }
    Ok(())
}

/// Remove a cask's entire Caskroom entry on uninstall.
///
/// Removes the token directory and all its contents (version dirs, metadata).
/// This handles cases where the tracked version doesn't match the directory
/// name (e.g., after an upgrade or external Homebrew modifications).
pub fn unregister_cask_from_caskroom(
    prefix: &Path,
    token: &str,
    version: &str,
) -> std::io::Result<()> {
    validate_safe_name("cask token", token)?;
    validate_safe_name("cask version", version)?;

    let token_dir = caskroom_path(prefix).join(token);

    if token_dir.exists() {
        std::fs::remove_dir_all(&token_dir)?;
    }

    Ok(())
}

/// Count installed casks (fast, doesn't require full parsing)
pub fn count_caskroom_casks(prefix: &Path) -> usize {
    let caskroom = caskroom_path(prefix);
    if !caskroom.exists() {
        return 0;
    }

    std::fs::read_dir(&caskroom)
        .ok()
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.path().is_dir()
                        && !e.file_type().map(|t| t.is_symlink()).unwrap_or(false)
                        && e.file_name()
                            .to_str()
                            .map(|n| !n.starts_with('.'))
                            .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_cask_version_uses_version_ordering() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("1.9")).unwrap();
        std::fs::create_dir_all(tmp.path().join("1.10")).unwrap();

        // Lexicographic ordering would pick "1.9"; version ordering must pick
        // "1.10".
        assert_eq!(read_cask_version(tmp.path()).as_deref(), Some("1.10"));
    }
}
