//! Cask installation logic

use crate::detect_artifact_type_from_cask;
use crate::download::{download_cask_artifact, ArtifactType};
use crate::error::{Error, Result};
use crate::state::{now_timestamp, InstalledArtifact, InstalledCask, InstalledCasks};
use std::path::{Component, Path, PathBuf};
use stout_index::Cask;
use tracing::{debug, warn};

/// Options for cask installation
#[derive(Debug, Clone, Default)]
pub struct CaskInstallOptions {
    /// Force reinstall even if already installed
    pub force: bool,
    /// Skip checksum verification
    pub no_verify: bool,
    /// Custom application directory (default: /Applications)
    pub appdir: Option<PathBuf>,
    /// Dry run - don't actually install
    pub dry_run: bool,
}

/// Install a cask
pub async fn install_cask(
    cask: &Cask,
    cache_dir: &Path,
    state_path: &Path,
    options: &CaskInstallOptions,
) -> Result<PathBuf> {
    let token = &cask.token;

    // Check if already installed (advisory; the final update re-reads under lock)
    let installed_casks = InstalledCasks::load(state_path)?;
    if installed_casks.is_installed(token) && !options.force {
        return Err(Error::InstallFailed(format!(
            "{} is already installed. Use --force to reinstall.",
            token
        )));
    }

    // Get download URL
    let url = cask
        .download_url()
        .ok_or_else(|| Error::InstallFailed(format!("No download URL for cask {}", token)))?;

    // Detect artifact type from cask metadata (preferred) or URL fallback
    let artifact_type = detect_artifact_type_from_cask(cask, url);

    // Fail early for archive formats stout cannot extract (e.g. 7z).
    if artifact_type == ArtifactType::Unsupported {
        return Err(Error::UnsupportedArchive(format!(
            "{} uses an archive format that stout cannot extract",
            token
        )));
    }

    // Get expected checksum. Prefer the checksum for the architecture whose
    // URL `download_url()` selected: the top-level `sha256` may belong to the
    // index builder's architecture.
    let sha256 = if options.no_verify {
        None
    } else {
        cask.download_sha256()
    };

    debug!("Downloading {}...", token);

    // Warn if verification is disabled
    if options.no_verify {
        warn!("Checksum verification is disabled - this is a security risk");
    }

    if options.dry_run {
        debug!("[dry-run] Would download {} from {}", token, url);
        debug!("[dry-run] Would install to /Applications");
        return Ok(PathBuf::from("/Applications"));
    }

    // Download artifact
    let artifact_path =
        download_cask_artifact(url, cache_dir, token, sha256, artifact_type).await?;

    // Re-detect the type from the actual bytes: cask metadata/URLs can be wrong
    // (e.g. an updated release changes its archive extension), and magic-byte
    // detection is authoritative. Only keep the URL/metadata guess when magic
    // detection is inconclusive (`None`); an explicit magic-byte verdict of
    // `Unsupported` (e.g. 7z bytes behind a `.zip` name) must fail loudly
    // rather than silently falling back to the guessed type.
    let artifact_type = match crate::detect_artifact_type_from_magic(&artifact_path) {
        Some(ArtifactType::Unsupported) => {
            return Err(Error::UnsupportedArchive(format!(
                "{} downloaded artifact is in a format stout cannot extract",
                token
            )));
        }
        Some(t) => t,
        None => artifact_type,
    };

    // Install based on platform and artifact type
    let (install_result, mut artifacts) =
        install_artifact_recorded(cask, &artifact_path, artifact_type, options).await?;

    // Record zap paths (preferences/caches) resolved from cask metadata so that
    // `uninstall --zap` can remove them later without the cask definition.
    artifacts.extend(collect_zap_artifacts(cask));

    // Record installation
    let installed = InstalledCask {
        version: cask.version.clone(),
        installed_at: now_timestamp(),
        artifact_path: install_result.clone(),
        auto_updates: cask.auto_updates,
        artifacts,
    };

    // Re-read under the state lock so a concurrent install's entry is not
    // overwritten by the snapshot loaded before the (long) download. Merge
    // artifact lists rather than replacing them: the other process may have
    // installed paths this run did not record.
    InstalledCasks::update(state_path, |state| {
        let mut entry = installed.clone();
        if let Some(existing) = state.get(token) {
            for artifact in &existing.artifacts {
                match entry
                    .artifacts
                    .iter_mut()
                    .find(|a| a.installed_path == artifact.installed_path)
                {
                    Some(current) => {
                        // If stout created the path in either run, it owns it.
                        current.preexisting &= artifact.preexisting;
                    }
                    None => entry.artifacts.push(artifact.clone()),
                }
            }
        }
        state.add(token, entry);
    })?;

    debug!("Installed {} to {}", token, install_result.display());
    Ok(install_result)
}

/// Install an artifact based on type, returning the primary path and every
/// artifact path that was created.
async fn install_artifact_recorded(
    cask: &Cask,
    artifact_path: &Path,
    artifact_type: ArtifactType,
    options: &CaskInstallOptions,
) -> Result<(PathBuf, Vec<InstalledArtifact>)> {
    #[cfg(target_os = "macos")]
    {
        crate::macos::install_artifact(cask, artifact_path, artifact_type, options).await
    }

    #[cfg(target_os = "linux")]
    {
        crate::linux::install_artifact(cask, artifact_path, artifact_type, options).await
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (cask, artifact_path, artifact_type, options);
        Err(Error::UnsupportedPlatform(std::env::consts::OS.to_string()))
    }
}

/// Install an artifact based on type (primary path only).
#[allow(dead_code)]
async fn install_artifact(
    cask: &Cask,
    artifact_path: &Path,
    artifact_type: ArtifactType,
    options: &CaskInstallOptions,
) -> Result<PathBuf> {
    Ok(
        install_artifact_recorded(cask, artifact_path, artifact_type, options)
            .await?
            .0,
    )
}

/// Uninstall a cask
pub async fn uninstall_cask(token: &str, state_path: &Path, zap: bool) -> Result<()> {
    let installed_casks = InstalledCasks::load(state_path)?;

    // Tap-qualified names (`user/tap/foo`) are installed under the cask's bare
    // token (`foo`), matching Homebrew's Caskroom layout. Resolve the key so
    // both forms can be uninstalled.
    let key = if installed_casks.is_installed(token) {
        token.to_string()
    } else {
        match token.rsplit('/').next() {
            Some(bare) if bare != token && installed_casks.is_installed(bare) => bare.to_string(),
            _ => {
                return Err(Error::UninstallFailed(format!(
                    "{} is not installed",
                    token
                )))
            }
        }
    };

    let installed = installed_casks
        .get(&key)
        .cloned()
        .ok_or_else(|| Error::UninstallFailed(format!("{} is not installed", token)))?;

    // Collect every recorded path, plus the primary artifact path. Zap paths
    // (preferences/caches) are only touched when `zap` is requested. Paths that
    // already existed and were left untouched during install (`preexisting`)
    // are never removed: stout did not create them.
    let mut preexisting: Vec<PathBuf> = Vec::new();
    let mut targets: Vec<PathBuf> = Vec::new();
    let mut zap_count = 0usize;
    for artifact in &installed.artifacts {
        let is_zap = artifact.artifact_type == "zap";
        if is_zap {
            zap_count += 1;
        }
        if artifact.preexisting {
            preexisting.push(artifact.installed_path.clone());
            continue;
        }
        // Always remove the real artifacts; zap (preferences/caches) only when
        // explicitly requested. `--zap` is a superset, not an exclusive filter.
        if !is_zap || zap {
            targets.push(artifact.installed_path.clone());
        }
    }

    if !preexisting.contains(&installed.artifact_path) {
        targets.push(installed.artifact_path.clone());
    }

    // De-duplicate while preserving order.
    targets.sort();
    targets.dedup();

    for target in targets {
        remove_path_safely(&target)?;
    }

    // Remove from state under the lock, re-reading first so concurrent cask
    // state changes are preserved.
    InstalledCasks::update(state_path, |state| {
        state.remove(&key);
    })?;

    if zap {
        debug!(
            "Zapped {} ({} associated preference/cache path(s) recorded)",
            token, zap_count
        );
    }

    debug!("Uninstalled {}", token);
    Ok(())
}

/// Roots from which stout is allowed to remove files during uninstall.
fn removal_roots() -> Vec<PathBuf> {
    let mut roots = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/Library"),
        PathBuf::from("/usr/local"),
        PathBuf::from("/opt/homebrew"),
        PathBuf::from("/home/linuxbrew/.linuxbrew"),
    ];
    roots.extend(crate::home_artifact_roots());
    roots
}

/// Remove a file or directory only if it lives strictly inside a managed root.
fn remove_path_safely(path: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!("Path {} does not exist, skipping", path.display());
            return Ok(());
        }
        Err(e) => {
            return Err(Error::UninstallFailed(format!(
                "Failed to stat {}: {}",
                path.display(),
                e
            )))
        }
    };

    // Refuse anything containing `..`: it could lexically appear to live under
    // a managed root while resolving elsewhere.
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        warn!(
            "Refusing to remove path containing '..': {}",
            path.display()
        );
        return Ok(());
    }

    // Refuse to remove a root itself or anything outside the allow-list. This
    // prevents a placeholder such as `/Applications` stored as an artifact
    // path from wiping an entire system directory.
    let allowed = removal_roots()
        .iter()
        .any(|root| path.starts_with(root) && path != root.as_path());
    if !allowed {
        warn!(
            "Refusing to remove {} - outside managed locations",
            path.display()
        );
        return Ok(());
    }

    if metadata.file_type().is_dir() {
        debug!("Removing {}", path.display());
        std::fs::remove_dir_all(path).map_err(|e| {
            Error::UninstallFailed(format!("Failed to remove {}: {}", path.display(), e))
        })?;
    } else {
        debug!("Removing {}", path.display());
        std::fs::remove_file(path).map_err(|e| {
            Error::UninstallFailed(format!("Failed to remove {}: {}", path.display(), e))
        })?;
    }

    Ok(())
}

/// Resolve the zap (preferences/caches) paths declared by a cask.
///
/// Supports the normalized artifact form `{ "type": "zap", ... }` where paths
/// appear either as the artifact `source` or under `trash`/`delete`/`rmdir`
/// keys in the stanza.
fn collect_zap_artifacts(cask: &Cask) -> Vec<InstalledArtifact> {
    let mut out = Vec::new();

    for artifact in &cask.artifacts {
        if artifact.artifact_type != "zap" {
            continue;
        }

        let mut raw: Vec<String> = Vec::new();
        if let Some(source) = &artifact.source {
            raw.push(source.clone());
        }
        if let Some(stanza) = &artifact.stanza {
            for value in stanza {
                collect_zap_strings(value, &mut raw);
            }
        }

        for source in raw {
            if let Some(path) = expand_zap_path(&source) {
                out.push(InstalledArtifact {
                    artifact_type: "zap".to_string(),
                    source,
                    installed_path: path,
                    preexisting: false,
                });
            }
        }
    }

    out
}

/// Recursively collect path strings from a zap stanza value.
fn collect_zap_strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Array(items) => {
            for item in items {
                collect_zap_strings(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, val) in map {
                if matches!(key.as_str(), "trash" | "delete" | "rmdir") {
                    collect_zap_strings(val, out);
                }
            }
        }
        _ => {}
    }
}

/// Expand a zap path and confine it to the user's home directory.
fn expand_zap_path(source: &str) -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let home_str = home.to_string_lossy().to_string();

    let mut expanded = source.to_string();
    for pat in ["$HOME", "${HOME}", "#{HOME}"] {
        expanded = expanded.replace(pat, &home_str);
    }
    if let Some(rest) = expanded.strip_prefix("~/") {
        expanded = format!("{}/{}", home_str, rest);
    } else if expanded == "~" {
        expanded = home_str;
    }

    let path = PathBuf::from(&expanded);
    if !path.is_absolute() {
        return None;
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    // Zap entries must live under the user's home; anything else is ignored.
    if !path.starts_with(&home) {
        return None;
    }
    Some(path)
}

/// Install only the artifact (no state management) - for parallel installation
/// Returns the installed path
pub async fn install_artifact_only(
    cask: &Cask,
    artifact_path: &Path,
    artifact_type: ArtifactType,
    options: &CaskInstallOptions,
) -> Result<PathBuf> {
    if options.dry_run {
        debug!("[dry-run] Would install {} to /Applications", cask.token);
        return Ok(PathBuf::from("/Applications"));
    }

    let (install_result, _artifacts) =
        install_artifact_recorded(cask, artifact_path, artifact_type, options).await?;

    debug!("Installed {} to {}", cask.token, install_result.display());
    Ok(install_result)
}

/// Synchronous version of install_artifact_only for use with spawn_blocking
/// This is more efficient than spawn_blocking + block_on
#[cfg(target_os = "macos")]
pub fn install_artifact_sync(
    cask: &Cask,
    artifact_path: &Path,
    artifact_type: ArtifactType,
    options: &CaskInstallOptions,
) -> Result<PathBuf> {
    if options.dry_run {
        debug!("[dry-run] Would install {} to /Applications", cask.token);
        return Ok(PathBuf::from("/Applications"));
    }

    let (install_result, _artifacts) =
        crate::macos::install_artifact_sync(cask, artifact_path, artifact_type, options)?;

    debug!("Installed {} to {}", cask.token, install_result.display());
    Ok(install_result)
}

#[cfg(target_os = "linux")]
pub fn install_artifact_sync(
    cask: &Cask,
    artifact_path: &Path,
    artifact_type: ArtifactType,
    options: &CaskInstallOptions,
) -> Result<PathBuf> {
    if options.dry_run {
        debug!("[dry-run] Would install {} to /Applications", cask.token);
        return Ok(PathBuf::from("/Applications"));
    }

    let (install_result, _artifacts) =
        crate::linux::install_artifact_sync(cask, artifact_path, artifact_type, options)?;

    debug!("Installed {} to {}", cask.token, install_result.display());
    Ok(install_result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_zap_requires_home_and_no_traversal() {
        let home = dirs::home_dir().expect("home dir");
        let expanded = expand_zap_path("$HOME/Library/Caches/foo").expect("expands");
        assert!(expanded.starts_with(&home));

        assert!(expand_zap_path("~/Library/Caches/foo").is_some());
        // Outside the home directory.
        assert!(expand_zap_path("/etc/passwd").is_none());
        // Traversal.
        assert!(expand_zap_path("$HOME/../etc/passwd").is_none());
        // Relative.
        assert!(expand_zap_path("relative/path").is_none());
    }

    #[test]
    fn collect_zap_strings_gathers_only_known_keys() {
        let value = serde_json::json!({
            "trash": ["$HOME/Library/a", "$HOME/Library/b"],
            "delete": "$HOME/Library/c",
            "other": "$HOME/should/be/ignored"
        });
        let mut out = Vec::new();
        collect_zap_strings(&value, &mut out);
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|s| !s.contains("ignored")));
    }

    #[test]
    fn remove_path_safely_refuses_unmanaged_locations() {
        // A path outside every managed root must not be touched (and must not
        // error, so a stale state entry does not block uninstall).
        assert!(remove_path_safely(Path::new("/definitely/not/managed")).is_ok());
        // Managed roots themselves must not be removed.
        assert!(remove_path_safely(Path::new("/Applications")).is_ok());
    }
}
