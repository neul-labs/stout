//! Cask installation logic

use crate::detect_artifact_type_from_cask;
use crate::download::{download_cask_artifact, ArtifactType};
use crate::error::{Error, Result};
use crate::state::{now_timestamp, InstalledArtifact, InstalledCask, InstalledCasks};
use crate::uninstall::{collect_zap_artifacts, uninstall_directives};
use std::path::{Path, PathBuf};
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

/// A cask artifact that has been downloaded and verified, ready to install.
///
/// Splitting the transfer from the installation lets callers prepare several
/// casks concurrently and then hand each one to [`install_prepared_cask`].
#[derive(Debug)]
pub struct PreparedCaskInstall {
    /// The cask definition this artifact belongs to.
    pub cask: Cask,
    /// Options the install runs with (force, appdir, ...).
    pub options: CaskInstallOptions,
    /// Downloaded artifact in the cask cache.
    pub artifact_path: PathBuf,
    /// Artifact type: from metadata, confirmed against the file's magic bytes.
    pub artifact_type: ArtifactType,
    /// Paths the install is expected to write. Two installs whose destination
    /// sets overlap must not run concurrently.
    pub destinations: Vec<PathBuf>,
    /// Installing needs an interactive terminal (sudo prompt for a PKG
    /// installer, license prompt for an SLA-licensed DMG), so it has to run
    /// alone: two prompts cannot share one terminal.
    pub requires_terminal: bool,
}

impl PreparedCaskInstall {
    /// Cask token.
    pub fn token(&self) -> &str {
        &self.cask.token
    }

    /// Paths the install is expected to write.
    pub fn destinations(&self) -> &[PathBuf] {
        &self.destinations
    }

    /// Whether installing needs an exclusive terminal.
    pub fn requires_terminal(&self) -> bool {
        self.requires_terminal
    }

    /// Whether this is a dry run (nothing was downloaded).
    pub fn is_dry_run(&self) -> bool {
        self.options.dry_run
    }
}

/// Download and verify a cask's artifact without installing it.
pub async fn prepare_cask_install(
    cask: &Cask,
    paths: &stout_state::Paths,
    options: &CaskInstallOptions,
) -> Result<PreparedCaskInstall> {
    prepare_cask_install_with_progress(cask, paths, options, None).await
}

/// [`prepare_cask_install`] with a caller-supplied progress reporter, so a
/// concurrent batch can share one reporter instead of one group per cask.
pub async fn prepare_cask_install_with_progress(
    cask: &Cask,
    paths: &stout_state::Paths,
    options: &CaskInstallOptions,
    progress: Option<&stout_fetch::ProgressReporter>,
) -> Result<PreparedCaskInstall> {
    let token = &cask.token;
    let cache_dir = paths.stout_dir.join("cache").join("casks");

    // Refuse to download a cask whose `depends_on macos:` constraint this
    // machine does not meet. Checking before the transfer avoids pulling an
    // artifact that could never be installed.
    ensure_macos_requirement(cask)?;

    // Check if already installed (advisory; the final update re-reads under lock)
    let installed_casks = InstalledCasks::load(paths)?;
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

    if options.dry_run {
        debug!(
            "[dry-run] Would download {} from {}",
            token,
            stout_util::redact_url(&url)
        );
        debug!("[dry-run] Would install to /Applications");
        return Ok(PreparedCaskInstall {
            cask: cask.clone(),
            options: options.clone(),
            artifact_path: PathBuf::from("/Applications"),
            artifact_type,
            destinations: Vec::new(),
            requires_terminal: false,
        });
    }

    // `--no-verify` is an explicit opt-out: it must be distinguishable from
    // metadata that simply has no checksum, which is a hard error below.
    let sha256 = if options.no_verify {
        Some("no_check")
    } else {
        cask.download_sha256()
    };

    // Warn if verification is disabled
    if options.no_verify {
        warn!("Checksum verification is disabled - this is a security risk");
    }

    debug!("Downloading {}...", token);

    // Download artifact
    let artifact_path =
        download_cask_artifact(url, &cache_dir, token, sha256, artifact_type, progress).await?;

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

    let appdir = options
        .appdir
        .clone()
        .unwrap_or_else(|| PathBuf::from("/Applications"));

    Ok(PreparedCaskInstall {
        cask: cask.clone(),
        options: options.clone(),
        destinations: install_destinations(cask, &appdir),
        requires_terminal: artifact_requires_terminal(artifact_type, &artifact_path),
        artifact_path,
        artifact_type,
    })
}

/// Reject a cask whose `depends_on macos:` constraint the current system
/// fails.
fn ensure_macos_requirement(cask: &Cask) -> Result<()> {
    ensure_macos_requirement_with(cask, stout_util::current_macos_version())
}

fn ensure_macos_requirement_with(cask: &Cask, current: Option<(u32, u32)>) -> Result<()> {
    let Some(requirement) = cask.depends_on.macos.as_ref() else {
        return Ok(());
    };
    // Homebrew encodes "macOS only" (no minimum) as an empty requirement.
    if requirement.is_unconstrained() {
        return Ok(());
    }

    match current {
        Some(version) if requirement.satisfied_by(version) => Ok(()),
        Some(version) => Err(Error::UnsupportedPlatform(format!(
            "{} requires macOS {}; this machine is running {}.{}",
            cask.token, requirement, version.0, version.1
        ))),
        None => Err(Error::UnsupportedPlatform(format!(
            "{} requires macOS {}",
            cask.token, requirement
        ))),
    }
}

/// Everything an artifact install produced, as recorded for uninstall.
#[derive(Debug, Default)]
pub(crate) struct ArtifactInstall {
    /// Primary installed path (an application bundle, a binary, ...).
    pub path: PathBuf,
    /// Every path the install created (or deliberately left alone).
    pub artifacts: Vec<InstalledArtifact>,
    /// `pkgutil` receipt ids registered by a PKG installer.
    pub pkg_receipts: Vec<String>,
}

impl From<(PathBuf, Vec<InstalledArtifact>)> for ArtifactInstall {
    fn from((path, artifacts): (PathBuf, Vec<InstalledArtifact>)) -> Self {
        Self {
            path,
            artifacts,
            pkg_receipts: Vec::new(),
        }
    }
}

/// Install a previously prepared cask artifact and record it in the state file.
pub async fn install_prepared_cask(
    prepared: PreparedCaskInstall,
    paths: &stout_state::Paths,
) -> Result<PathBuf> {
    let PreparedCaskInstall {
        cask,
        options,
        artifact_path,
        artifact_type,
        ..
    } = prepared;

    if options.dry_run {
        debug!("[dry-run] Would install {} to /Applications", cask.token);
        return Ok(PathBuf::from("/Applications"));
    }

    let token = cask.token.clone();

    // Snapshot the `uninstall: delete:` paths before installing. Only paths
    // that did not already exist and are present afterwards were created by
    // this install; they become the provenance used by uninstall.
    let appdir = options
        .appdir
        .clone()
        .unwrap_or_else(|| PathBuf::from("/Applications"));
    let delete_paths: Vec<(PathBuf, bool)> =
        uninstall_directives(&cask, &paths.prefix, &appdir)
            .delete
            .into_iter()
            .map(|path| {
                let preexisting = path.symlink_metadata().is_ok();
                (path, preexisting)
            })
            .collect();

    // Install based on platform and artifact type. The actual installation is
    // fully synchronous (hdiutil polling, multi-GB copies, interactive
    // prompts), so run it on the blocking pool: otherwise it blocks a tokio
    // worker for up to the DMG attach timeout and the caller's
    // `tokio::time::timeout` can never fire.
    let cask_owned = cask.clone();
    let options_owned = options.clone();
    let artifact_path_owned = artifact_path.clone();
    let install = tokio::task::spawn_blocking(move || {
        install_artifact_sync_platform(
            &cask_owned,
            &artifact_path_owned,
            artifact_type,
            &options_owned,
        )
    })
    .await
    .map_err(|e| Error::InstallFailed(format!("cask install task failed: {}", e)))??;

    let install_result = install.path;
    let pkg_receipts = install.pkg_receipts;
    let mut artifacts = install.artifacts;

    // Record `uninstall: delete:` paths that exist now so uninstall can prove
    // this cask created them instead of trusting the live (mutable) definition.
    for (path, preexisting) in delete_paths {
        if path.symlink_metadata().is_err() {
            continue;
        }
        if artifacts.iter().any(|artifact| artifact.installed_path == path) {
            continue;
        }
        artifacts.push(InstalledArtifact {
            artifact_type: "uninstall".to_string(),
            source: String::new(),
            installed_path: path,
            preexisting,
        });
    }

    // Record zap paths (preferences/caches) resolved from cask metadata so that
    // `uninstall --zap` can remove them later without the cask definition.
    artifacts.extend(collect_zap_artifacts(&cask));

    // Record installation
    let installed = InstalledCask {
        version: cask.version.clone(),
        installed_at: now_timestamp(),
        artifact_path: install_result.clone(),
        auto_updates: cask.auto_updates,
        artifacts,
        pkg_receipts,
    };

    // Re-read under the state lock so a concurrent install's entry is not
    // overwritten by the snapshot loaded before the (long) download. Merge
    // artifact lists rather than replacing them: the other process may have
    // installed paths this run did not record.
    InstalledCasks::update_async(paths, |state| {
        let mut entry = installed.clone();
        if let Some(existing) = state.get(&token) {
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
            for receipt in &existing.pkg_receipts {
                if !entry.pkg_receipts.contains(receipt) {
                    entry.pkg_receipts.push(receipt.clone());
                }
            }
        }
        state.add(&token, entry);
    })
    .await?;

    debug!("Installed {} to {}", token, install_result.display());
    Ok(install_result)
}

/// Install a cask: download, verify, install, and record it.
///
/// Callers installing several casks should use [`prepare_cask_install`] +
/// [`install_prepared_cask`] so the transfers can overlap.
pub async fn install_cask(
    cask: &Cask,
    paths: &stout_state::Paths,
    options: &CaskInstallOptions,
) -> Result<PathBuf> {
    let prepared = prepare_cask_install(cask, paths, options).await?;
    install_prepared_cask(prepared, paths).await
}

/// Whether installing this artifact needs an interactive terminal.
#[cfg(target_os = "macos")]
fn artifact_requires_terminal(artifact_type: ArtifactType, artifact_path: &Path) -> bool {
    match artifact_type {
        // `sudo -v` / `sudo installer` prompt for a password when the sudo
        // timestamp is cold, and concurrent prompts would fight over the tty.
        ArtifactType::Pkg => true,
        // SLA-licensed images make `hdiutil attach` wait for a license
        // response on the terminal.
        ArtifactType::Dmg => crate::macos::dmg_has_license_agreement(artifact_path),
        _ => false,
    }
}

#[cfg(not(target_os = "macos"))]
fn artifact_requires_terminal(_artifact_type: ArtifactType, _artifact_path: &Path) -> bool {
    false
}

/// Paths an install of `cask` is expected to write.
///
/// Used to keep two installs that target the same destination (two casks that
/// both provide `Foo.app`, a shared binary, ...) from running concurrently.
pub fn install_destinations(cask: &Cask, appdir: &Path) -> Vec<PathBuf> {
    let prefix = stout_state::detect_homebrew_prefix();
    derive_installed_artifacts(cask, &prefix, appdir)
        .into_iter()
        .map(|artifact| artifact.installed_path)
        .collect()
}

/// Dispatch to the platform's synchronous artifact installer.
fn install_artifact_sync_platform(
    cask: &Cask,
    artifact_path: &Path,
    artifact_type: ArtifactType,
    options: &CaskInstallOptions,
) -> Result<ArtifactInstall> {
    #[cfg(target_os = "macos")]
    {
        crate::macos::install_artifact_sync(cask, artifact_path, artifact_type, options)
    }

    #[cfg(target_os = "linux")]
    {
        crate::linux::install_artifact_sync(cask, artifact_path, artifact_type, options)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (cask, artifact_path, artifact_type, options);
        Err(Error::UnsupportedPlatform(std::env::consts::OS.to_string()))
    }
}

/// Derive uninstall targets for a cask that stout did not install.
///
/// Like [`derive_installed_artifacts`], but the `~/Applications` fallback is
/// only included when the primary appdir path is absent.
pub(crate) fn derive_installed_artifacts_for_uninstall(
    cask: &Cask,
    prefix: &Path,
    appdir: &Path,
) -> Vec<InstalledArtifact> {
    #[cfg(target_os = "macos")]
    {
        crate::macos::derive_installed_artifacts_for_uninstall(cask, prefix, appdir)
    }

    #[cfg(target_os = "linux")]
    {
        crate::linux::derive_installed_artifacts(cask, prefix, appdir)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (cask, prefix, appdir);
        Vec::new()
    }
}

/// Derive the paths a cask would install without installing it.
///
/// Used to uninstall casks that stout did not install (e.g. Homebrew-managed
/// casks), where no per-artifact metadata exists.
pub(crate) fn derive_installed_artifacts(
    cask: &Cask,
    prefix: &Path,
    appdir: &Path,
) -> Vec<InstalledArtifact> {
    #[cfg(target_os = "macos")]
    {
        crate::macos::derive_installed_artifacts(cask, prefix, appdir)
    }

    #[cfg(target_os = "linux")]
    {
        crate::linux::derive_installed_artifacts(cask, prefix, appdir)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (cask, prefix, appdir);
        Vec::new()
    }
}

#[cfg(test)]
mod derivation_tests {
    use super::*;
    use std::collections::HashMap;
    use stout_index::{Cask, CaskArtifact, CaskDependsOn, CaskSha256};

    fn cask(artifacts: Vec<CaskArtifact>) -> Cask {
        Cask {
            token: "firefox".to_string(),
            name: vec!["Firefox".to_string()],
            version: "120.0".to_string(),
            desc: None,
            homepage: None,
            tap: "homebrew/cask".to_string(),
            url: None,
            sha256: CaskSha256::NoCheck,
            artifacts,
            depends_on: CaskDependsOn::default(),
            caveats: None,
            auto_updates: false,
            deprecated: false,
            disabled: false,
            container: None,
            url_specs: HashMap::new(),
        }
    }

    #[cfg(target_os = "macos")]
    fn artifact(kind: &str, source: &str) -> CaskArtifact {
        CaskArtifact {
            artifact_type: kind.to_string(),
            source: Some(source.to_string()),
            stanza: None,
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn derives_app_binary_font_and_generic_paths() {
        let cask = cask(vec![
            artifact("app", "Firefox.app"),
            artifact("binary", "Firefox.app/Contents/MacOS/firefox"),
            artifact("font", "SomeFont.ttf"),
            CaskArtifact {
                artifact_type: "artifact".to_string(),
                source: Some("bundle".to_string()),
                stanza: Some(vec![serde_json::json!({
                    "target": "$HOMEBREW_PREFIX/share/firefox"
                })]),
            },
            artifact("pkg", "Firefox.pkg"),
        ]);

        let paths = derive_installed_artifacts(
            &cask,
            Path::new("/opt/homebrew"),
            Path::new("/Applications"),
        );

        assert!(paths
            .iter()
            .any(|a| a.installed_path == Path::new("/Applications/Firefox.app")));
        assert!(paths
            .iter()
            .any(|a| a.installed_path == Path::new("/opt/homebrew/bin/firefox")));
        assert!(paths
            .iter()
            .any(|a| a.installed_path.ends_with("Library/Fonts/SomeFont.ttf")));
        assert!(paths
            .iter()
            .any(|a| a.installed_path == Path::new("/opt/homebrew/share/firefox")));
        assert!(
            !paths.iter().any(|a| a.artifact_type == "pkg"),
            "pkg payloads cannot be derived safely"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn uninstall_derivation_skips_unrelated_home_app() {
        let tmp = tempfile::tempdir().unwrap();
        let appdir = tmp.path().join("Applications");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(appdir.join("Firefox.app")).unwrap();
        std::fs::create_dir_all(home.join("Applications/Firefox.app")).unwrap();

        let cask = cask(vec![artifact("app", "Firefox.app")]);
        let prefix = Path::new("/opt/homebrew");

        // The lock derivation still lists both candidate destinations.
        let all = crate::macos::derive_installed_artifacts_with(
            &cask,
            prefix,
            &appdir,
            Some(home.clone()),
            false,
        );
        assert!(all
            .iter()
            .any(|a| a.installed_path == home.join("Applications/Firefox.app")));

        // Uninstall only removes the existing primary path.
        let uninstall = crate::macos::derive_installed_artifacts_with(
            &cask,
            prefix,
            &appdir,
            Some(home.clone()),
            true,
        );
        assert!(uninstall
            .iter()
            .any(|a| a.installed_path == appdir.join("Firefox.app")));
        assert!(!uninstall
            .iter()
            .any(|a| a.installed_path == home.join("Applications/Firefox.app")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn uninstall_derivation_uses_home_app_when_primary_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let appdir = tmp.path().join("Applications");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&appdir).unwrap();
        std::fs::create_dir_all(home.join("Applications/Firefox.app")).unwrap();

        let cask = cask(vec![artifact("app", "Firefox.app")]);
        let derived = crate::macos::derive_installed_artifacts_with(
            &cask,
            Path::new("/opt/homebrew"),
            &appdir,
            Some(home.clone()),
            true,
        );
        assert!(derived
            .iter()
            .any(|a| a.installed_path == home.join("Applications/Firefox.app")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn install_destinations_match_the_derived_artifact_paths() {
        let cask = cask(vec![
            artifact("app", "Firefox.app"),
            artifact("binary", "Firefox.app/Contents/MacOS/firefox"),
        ]);

        let destinations = install_destinations(&cask, Path::new("/Applications"));
        let derived = derive_installed_artifacts(
            &cask,
            &stout_state::detect_homebrew_prefix(),
            Path::new("/Applications"),
        )
        .into_iter()
        .map(|artifact| artifact.installed_path)
        .collect::<Vec<_>>();

        assert_eq!(destinations, derived);
        assert!(destinations.contains(&Path::new("/Applications/Firefox.app").to_path_buf()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn derives_zap_paths_from_the_definition() {
        let cask = cask(vec![CaskArtifact {
            artifact_type: "zap".to_string(),
            source: Some("~/Library/Caches/org.mozilla.firefox".to_string()),
            stanza: None,
        }]);

        let paths = collect_zap_artifacts(&cask);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].artifact_type, "zap");
        assert!(paths[0]
            .installed_path
            .ends_with("Library/Caches/org.mozilla.firefox"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn derives_appimage_and_bin_paths() {
        let cask = cask(vec![]);
        let paths = derive_installed_artifacts(
            &cask,
            Path::new("/home/user/.local/stout"),
            Path::new("/home/user/Applications"),
        );
        assert!(paths.iter().any(|a| a
            .installed_path
            .ends_with("stout/appimages/firefox.AppImage")));
        assert!(paths
            .iter()
            .any(|a| a.installed_path.ends_with(".local/bin/firefox")));
    }
}

#[cfg(test)]
mod macos_requirement_tests {
    use super::ensure_macos_requirement_with;
    use stout_index::{Cask, CaskDependsOn, CaskSha256, MacOsRequirement};

    fn cask(macos: Option<MacOsRequirement>) -> Cask {
        Cask {
            token: "example".to_string(),
            name: Vec::new(),
            version: "1.0".to_string(),
            desc: None,
            homepage: None,
            tap: String::new(),
            url: None,
            sha256: CaskSha256::NoCheck,
            artifacts: Vec::new(),
            depends_on: CaskDependsOn {
                formula: Vec::new(),
                cask: Vec::new(),
                macos,
            },
            caveats: None,
            auto_updates: false,
            deprecated: false,
            disabled: false,
            container: None,
            url_specs: Default::default(),
        }
    }

    #[test]
    fn no_requirement_always_passes() {
        assert!(ensure_macos_requirement_with(&cask(None), None).is_ok());
    }

    #[test]
    fn unconstrained_requirement_passes_off_macos() {
        let empty = MacOsRequirement::ComparisonList(Default::default());
        assert!(ensure_macos_requirement_with(&cask(Some(empty)), None).is_ok());
    }

    #[test]
    fn bare_version_is_a_minimum() {
        let cask = cask(Some(MacOsRequirement::Version("big_sur".to_string())));
        assert!(ensure_macos_requirement_with(&cask, Some((11, 0))).is_ok());
        assert!(ensure_macos_requirement_with(&cask, Some((14, 5))).is_ok());
        assert!(ensure_macos_requirement_with(&cask, Some((10, 15))).is_err());
    }

    #[test]
    fn version_list_is_an_exact_set() {
        let cask = cask(Some(MacOsRequirement::Versions(vec![
            "catalina".to_string(),
            "big_sur".to_string(),
        ])));
        assert!(ensure_macos_requirement_with(&cask, Some((10, 15))).is_ok());
        assert!(ensure_macos_requirement_with(&cask, Some((11, 0))).is_ok());
        // Homebrew strips the minor from Big Sur onward: 11.7 is still Big Sur.
        assert!(ensure_macos_requirement_with(&cask, Some((11, 7))).is_ok());
        assert!(ensure_macos_requirement_with(&cask, Some((12, 0))).is_err());
        assert!(ensure_macos_requirement_with(&cask, Some((12, 4))).is_err());
        // Pre-Big Sur releases keep their minor version (10.15 is Catalina).
        assert!(ensure_macos_requirement_with(&cask, Some((10, 16))).is_err());
    }

    #[test]
    fn comparison_list_matches_minor_versions_of_the_same_major() {
        // Homebrew API data for `depends_on macos: [:big_sur, ..., :golden_gate]`
        // is `{ "==": ["11", ..., "27"] }`; a machine running 27.2 satisfies it.
        let mut comparisons = std::collections::HashMap::new();
        comparisons.insert(
            "==".to_string(),
            ["11", "12", "13", "14", "15", "26", "27"]
                .map(str::to_string)
                .to_vec(),
        );
        let cask = cask(Some(MacOsRequirement::ComparisonList(comparisons)));

        assert!(ensure_macos_requirement_with(&cask, Some((27, 2))).is_ok());
        assert!(ensure_macos_requirement_with(&cask, Some((15, 6))).is_ok());
        assert!(ensure_macos_requirement_with(&cask, Some((28, 0))).is_err());
    }

    #[test]
    fn comparison_list_is_honoured() {
        let mut comparisons = std::collections::HashMap::new();
        comparisons.insert(">=".to_string(), vec!["12".to_string()]);
        let cask = cask(Some(MacOsRequirement::ComparisonList(comparisons)));

        assert!(ensure_macos_requirement_with(&cask, Some((14, 5))).is_ok());
        assert!(ensure_macos_requirement_with(&cask, Some((11, 0))).is_err());
    }

    #[test]
    fn required_cask_fails_off_macos() {
        let cask = cask(Some(MacOsRequirement::Version("big_sur".to_string())));
        assert!(ensure_macos_requirement_with(&cask, None).is_err());
    }
}
