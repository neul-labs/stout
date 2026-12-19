//! macOS-specific cask installation

use crate::download::ArtifactType;
use crate::error::{Error, Result};
use crate::install::{ArtifactInstall, CaskInstallOptions};
use crate::state::InstalledArtifact;
use crate::{
    is_within, remove_temp_dir, validate_archive_members, validate_token, verify_extracted_tree,
    verify_extracted_tree_allowing, TempDirGuard,
};
use console::style;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use stout_index::Cask;
use tracing::{debug, warn};

/// Roots that cask artifacts are allowed to be installed into / removed from.
fn allowed_roots(appdir: &Path, prefix: &Path) -> Vec<PathBuf> {
    let mut roots = vec![
        appdir.to_path_buf(),
        prefix.to_path_buf(),
        PathBuf::from("/Applications"),
        PathBuf::from("/Library"),
        PathBuf::from("/usr/local"),
        PathBuf::from("/opt/homebrew"),
    ];
    roots.extend(crate::home_artifact_roots());
    roots
}

/// Safely join an untrusted relative path onto `root`.
///
/// Rejects absolute paths, NUL bytes and `..` traversal, then asserts the
/// result stays within `root`.
fn safe_join(root: &Path, rel: &str) -> Result<PathBuf> {
    if rel.is_empty() {
        return Err(Error::InvalidInput(
            "empty artifact source path".to_string(),
        ));
    }
    if rel.contains('\0') {
        return Err(Error::InvalidInput(
            "artifact source contains NUL byte".to_string(),
        ));
    }
    let rel_path = Path::new(rel);
    for comp in rel_path.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::InvalidInput(format!(
                    "unsafe artifact source path: {}",
                    rel
                )));
            }
            _ => {}
        }
    }
    let joined = root.join(rel_path);
    if !is_within(&joined, root) {
        return Err(Error::InvalidInput(format!(
            "artifact source escapes extraction directory: {}",
            rel
        )));
    }
    Ok(joined)
}

/// Validate a destination path derived from cask metadata before copying into
/// or removing from it: reject `..` and require an allowed root.
fn confine_dest(dest: &Path, allowed: &[PathBuf]) -> Result<()> {
    if dest.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(Error::InvalidInput(format!(
            "refusing path containing '..': {}",
            dest.display()
        )));
    }
    // Resolve the parent for real: a symlinked ancestor could otherwise make a
    // path outside the allowlist appear to be inside it.
    let parent = dest.parent().unwrap_or_else(|| Path::new("/"));
    let parent_real =
        std::fs::canonicalize(parent).unwrap_or_else(|_| crate::normalize_lexical(parent));
    let Some(name) = dest.file_name() else {
        return Err(Error::InvalidInput(format!(
            "refusing path without a name: {}",
            dest.display()
        )));
    };
    let candidate = parent_real.join(name);

    // Never treat an allowlisted root itself as a removable/copyable target:
    // a cask `target` stanza of `/Applications` must not delete the directory.
    let roots: Vec<PathBuf> = allowed
        .iter()
        .map(|root| std::fs::canonicalize(root).unwrap_or_else(|_| crate::normalize_lexical(root)))
        .collect();
    if roots.contains(&candidate) {
        return Err(Error::InvalidInput(format!(
            "refusing to operate on allowlist root itself: {}",
            dest.display()
        )));
    }
    if !roots.iter().any(|root| candidate.starts_with(root)) {
        return Err(Error::InvalidInput(format!(
            "refusing to install outside allowed directories: {}",
            dest.display()
        )));
    }
    Ok(())
}

/// Build a unique per-token temp directory, validating the token first.
///
/// The directory name is random rather than `stout-<token>` so another local
/// user cannot pre-create it (as a symlink or with planted contents) and
/// influence what gets installed. Callers wrap the returned path in
/// [`TempDirGuard`] for cleanup.
fn token_temp_dir(token: &str) -> Result<PathBuf> {
    validate_token(token)?;
    let base = std::env::temp_dir();
    let path = tempfile::Builder::new()
        .prefix(&format!("stout-{}-", token))
        .tempdir_in(&base)?
        .keep();
    if !is_within(&path, &base) || path == base {
        let _ = remove_temp_dir(&path);
        return Err(Error::InvalidInput(format!(
            "unsafe temp directory for token '{}'",
            token
        )));
    }
    Ok(path)
}

/// Expand `$HOMEBREW_PREFIX` / `${HOMEBREW_PREFIX}` / `#{HOMEBREW_PREFIX}`, `$HOME`
/// and `#{appdir}` (the configured application directory).
fn expand_vars(s: &str, prefix: &Path, appdir: &Path) -> String {
    let mut out = s.to_string();
    let prefix_str = prefix.to_string_lossy().to_string();
    for pat in [
        "$HOMEBREW_PREFIX",
        "${HOMEBREW_PREFIX}",
        "#{HOMEBREW_PREFIX}",
    ] {
        out = out.replace(pat, &prefix_str);
    }
    if out.contains("$HOME") || out.contains("${HOME}") || out.contains("#{HOME}") {
        if let Some(home) = dirs::home_dir() {
            let home_str = home.to_string_lossy().to_string();
            for pat in ["$HOME", "${HOME}", "#{HOME}"] {
                out = out.replace(pat, &home_str);
            }
        }
    }
    // `#{appdir}` must resolve to the configured application directory, not a
    // hardcoded /Applications, so generic artifacts land in the right place
    // under a custom appdir.
    out = out.replace("#{appdir}", &appdir.to_string_lossy());
    // staged_path is the extraction dir — empty for expanded targets
    out = out.replace("#{staged_path}", "");
    // Clean double slashes
    while out.contains("//") {
        out = out.replace("//", "/");
    }
    out
}

fn extract_target_from_stanza(stanza: &Option<Vec<serde_json::Value>>) -> Option<String> {
    let vals = stanza.as_ref()?;
    for v in vals {
        if let Some(obj) = v.as_object() {
            if let Some(t) = obj.get("target").and_then(|x| x.as_str()) {
                return Some(t.to_string());
            }
        }
        // Also handle case where stanza is array of strings? not needed
    }
    None
}

/// Infer the generic artifact target from binary sources that share a common
/// prefix like `$HOMEBREW_PREFIX/share/.../latest/bin/X`.
fn infer_share_target(cask: &Cask, prefix: &Path, appdir: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for artifact in &cask.artifacts {
        if artifact.artifact_type != "binary" {
            continue;
        }
        if let Some(src) = &artifact.source {
            if src.contains("share/") || src.contains("/share") {
                let expanded = expand_vars(src, prefix, appdir);
                let p = PathBuf::from(&expanded);
                // Expect pattern .../bin/<file> → target is grandparent of bin
                if let Some(parent) = p.parent() {
                    if parent.file_name().map(|n| n == "bin").unwrap_or(false) {
                        if let Some(grand) = parent.parent() {
                            candidates.push(grand.to_path_buf());
                        }
                    }
                }
            }
        }
    }
    if candidates.is_empty() {
        return None;
    }
    // Check all candidates agree; otherwise pick first
    let first = &candidates[0];
    if candidates.iter().all(|c| c == first) {
        return Some(first.clone());
    }
    // Fallback: longest common prefix among candidates (parent dirs)
    Some(first.clone())
}

/// Synchronous version for use with spawn_blocking.
///
/// Returns the primary installed path together with every artifact path that
/// was created (and any `pkgutil` receipts a PKG installer registered), so the
/// caller can record them all for uninstall.
pub fn install_artifact_sync(
    cask: &Cask,
    artifact_path: &Path,
    artifact_type: ArtifactType,
    options: &CaskInstallOptions,
) -> Result<ArtifactInstall> {
    // Validate the token before it is ever used to build a path.
    validate_token(&cask.token)?;

    match artifact_type {
        ArtifactType::Dmg => {
            install_from_dmg_sync(cask, artifact_path, options).map(ArtifactInstall::from)
        }
        ArtifactType::Pkg => {
            let (path, artifacts, pkg_receipts) =
                install_from_pkg_sync(cask, artifact_path, options)?;
            Ok(ArtifactInstall {
                path,
                artifacts,
                pkg_receipts,
            })
        }
        ArtifactType::Zip => {
            install_from_zip_sync(cask, artifact_path, options).map(ArtifactInstall::from)
        }
        ArtifactType::TarGz | ArtifactType::TarBz2 | ArtifactType::TarXz => {
            install_from_archive_sync(cask, artifact_path, artifact_type, options)
                .map(ArtifactInstall::from)
        }
        ArtifactType::AppImage => Err(Error::UnsupportedPlatform(
            "AppImage is not supported on macOS".to_string(),
        )),
        ArtifactType::Unsupported => Err(Error::UnsupportedArchive(format!(
            "{} uses an archive format that stout cannot extract",
            cask.token
        ))),
    }
}

/// Install from DMG (synchronous)
fn install_from_dmg_sync(
    cask: &Cask,
    dmg_path: &Path,
    options: &CaskInstallOptions,
) -> Result<(PathBuf, Vec<InstalledArtifact>)> {
    debug!("Mounting DMG for {}...", cask.token);
    let mut mounted = mount_dmg(dmg_path)?;
    let mount_point = mounted.mount_point().to_path_buf();
    debug!("DMG mounted, installing artifacts for {}...", cask.token);

    // Install based on cask artifacts metadata. Verify the mounted tree first:
    // a malicious DMG can contain a symlink that points outside the mount,
    // which `exists`/`fs::copy` would otherwise happily follow. Mounted images
    // legitimately carry a top-level `Applications` symlink pointing at the
    // real install destination (the drag-and-drop hint), so that destination is
    // allowlisted while every other escape is still rejected.
    let appdir = options
        .appdir
        .clone()
        .unwrap_or_else(|| PathBuf::from("/Applications"));
    let result = verify_extracted_tree_allowing(&mount_point, &[appdir])
        .and_then(|_| install_cask_artifacts(cask, &mount_point, options));

    // Always try to unmount, even on error. The RAII guard would do this on
    // drop, but detaching here keeps the error visible.
    if let Err(e) = mounted.detach() {
        warn!("Failed to unmount DMG: {}", e);
    }

    result
}

/// Install from PKG (synchronous)
fn install_from_pkg_sync(
    cask: &Cask,
    pkg_path: &Path,
    options: &CaskInstallOptions,
) -> Result<(PathBuf, Vec<InstalledArtifact>, Vec<String>)> {
    debug!("Installing package {}...", pkg_path.display());

    // Security: Verify PKG file exists and is a regular file before running installer
    if !pkg_path.exists() {
        return Err(Error::InstallFailed(format!(
            "PKG file not found: {}",
            pkg_path.display()
        )));
    }
    if !pkg_path.is_file() {
        return Err(Error::InstallFailed(format!(
            "PKG path is not a file: {}",
            pkg_path.display()
        )));
    }

    // The app directory the user asked for, and the candidate app paths this
    // cask may produce. Capture which of them already exist *before* running
    // the installer: anything that was already there must never be removed by
    // uninstall (it may belong to another app that happens to share a name).
    let appdir = options
        .appdir
        .clone()
        .unwrap_or_else(|| PathBuf::from("/Applications"));

    let mut declared_apps: Vec<(String, PathBuf)> = Vec::new();
    for artifact in &cask.artifacts {
        if artifact.artifact_type != "app" {
            continue;
        }
        let Some(source) = &artifact.source else {
            continue;
        };
        // Reject `..` traversal in the app source before joining.
        if Path::new(source)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            warn!("Skipping unsafe PKG app artifact source: {}", source);
            continue;
        }
        let dest = appdir.join(source.trim_start_matches('/'));
        if !is_within(&dest, &appdir) {
            warn!(
                "Skipping PKG app artifact escaping {}: {}",
                appdir.display(),
                source
            );
            continue;
        }
        declared_apps.push((source.clone(), dest));
    }

    // Fallback names for PKGs that do not declare app artifacts. These are
    // only claimed if they appeared during this install.
    let mut guessed_apps: Vec<(String, PathBuf)> = Vec::new();
    {
        let app_names = vec![
            format!(
                "{}.app",
                cask.token.split('-').next().unwrap_or(&cask.token)
            ),
            {
                let mut chars = cask.token.chars();
                let first = chars.next().unwrap_or('a').to_uppercase();
                format!("{}{}.app", first, chars.as_str())
            },
        ];
        for app_name in app_names {
            guessed_apps.push((app_name.clone(), appdir.join(&app_name)));
        }
        // `name` entries are the human-readable bundle names (`Microsoft Teams`
        // -> `Microsoft Teams.app`), which the token-based guesses miss.
        for name in &cask.name {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let app_name = format!("{}.app", name);
            guessed_apps.push((app_name.clone(), appdir.join(app_name)));
        }
    }

    let existed_before: HashSet<PathBuf> = declared_apps
        .iter()
        .chain(guessed_apps.iter())
        .map(|(_, path)| path.clone())
        .filter(|path| path.exists())
        .collect();

    // Snapshot what the app directory holds *and* which receipts the system has
    // before handing control to the installer. The differences afterwards are
    // the only trustworthy record of what the PKG installed.
    let apps_before: HashSet<PathBuf> = app_bundles(&appdir).into_iter().collect();
    let receipts_before = crate::uninstall::pkgutil_receipts();

    // Notify the user that admin privileges are needed and for which app
    eprintln!(
        "  {} {} needs admin privileges to install {} (PKG installer)",
        style("→").cyan(),
        style("stout").bold(),
        style(&cask.token).cyan(),
    );
    std::io::stderr().flush().ok();

    // Pre-authenticate with sudo -v so credentials are cached for the session
    // via sudo's built-in timestamp mechanism (~5 min default). Subsequent PKG
    // installs within the same session will not re-prompt.
    let status = stout_util::tool_command("sudo")
        .arg("-v")
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .status()
        .map_err(|e| Error::CommandFailed {
            cmd: "sudo".to_string(),
            message: format!("failed to obtain admin privileges: {}", e),
        })?;

    if !status.success() {
        return Err(Error::InstallFailed(
            "Authentication cancelled — admin privileges required to install PKG packages"
                .to_string(),
        ));
    }

    // PKG installation requires sudo — use installer command. Sudo credentials
    // were cached above so this won't re-prompt for a password. Discard stdout
    // to suppress installer's verbose progress output.
    let mut child = stout_util::tool_command("sudo")
        .args(["installer", "-pkg"])
        .arg(pkg_path)
        .args(["-target", "/"])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .map_err(|e| Error::CommandFailed {
            cmd: "installer".to_string(),
            message: e.to_string(),
        })?;

    let status = child.wait().map_err(|e| Error::CommandFailed {
        cmd: "installer".to_string(),
        message: e.to_string(),
    })?;

    if !status.success() {
        return Err(Error::InstallFailed(format!(
            "Package installation failed with exit code {}",
            status.code().unwrap_or(-1)
        )));
    }

    // Record the app artifacts that actually exist now, under the configured
    // appdir. `preexisting` reflects the pre-install snapshot, not a guess.
    let discovered_apps: Vec<PathBuf> = app_bundles(&appdir)
        .into_iter()
        .filter(|path| !apps_before.contains(path))
        .collect();
    let pkg_receipts = match (receipts_before, crate::uninstall::pkgutil_receipts()) {
        (Some(before), Some(after)) => {
            let mut new: Vec<String> = after.difference(&before).cloned().collect();
            new.sort();
            new
        }
        _ => Vec::new(),
    };

    let mut last_installed: Option<PathBuf> = None;
    let mut artifacts: Vec<InstalledArtifact> = Vec::new();

    let record = |source: &str, dest: &Path, artifacts: &mut Vec<InstalledArtifact>| {
        debug!("Removing quarantine from {}", dest.display());
        if let Err(e) = remove_quarantine(dest) {
            warn!("Failed to remove quarantine from {}: {}", dest.display(), e);
        }
        artifacts.push(InstalledArtifact {
            artifact_type: "app".to_string(),
            source: source.to_string(),
            installed_path: dest.to_path_buf(),
            preexisting: existed_before.contains(dest),
        });
    };

    for (source, dest) in &declared_apps {
        if dest.exists() {
            record(source, dest, &mut artifacts);
            last_installed = Some(dest.clone());
        }
    }

    // Bundles that appeared during this install. PKG casks usually declare no
    // `app` artifact (microsoft-teams installs `Microsoft Teams.app` from
    // `MicrosoftTeams.pkg`), so the before/after snapshot is the only reliable
    // record of what landed in the app directory.
    for dest in &discovered_apps {
        if artifacts.iter().any(|a| &a.installed_path == dest) {
            continue;
        }
        let source = dest
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        record(&source, dest, &mut artifacts);
        if last_installed.is_none() {
            last_installed = Some(dest.clone());
        }
    }

    // Only fall back to guessed names when nothing better was found.
    if last_installed.is_none() {
        for (source, dest) in &guessed_apps {
            if dest.exists() {
                record(source, dest, &mut artifacts);
                last_installed = Some(dest.clone());
                break;
            }
        }
    }

    // Return the installed path or the appdir itself.
    let path = last_installed.unwrap_or(appdir);
    Ok((path, artifacts, pkg_receipts))
}

/// `.app` bundles at the top level of `dir` (empty when it does not exist).
fn app_bundles(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut bundles: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        })
        .collect();
    bundles.sort();
    bundles
}

/// Install from ZIP (synchronous)
fn install_from_zip_sync(
    cask: &Cask,
    zip_path: &Path,
    options: &CaskInstallOptions,
) -> Result<(PathBuf, Vec<InstalledArtifact>)> {
    let token = &cask.token;
    let temp_dir = token_temp_dir(token)?;

    // Clean up temp dir from any previous failed attempt
    if temp_dir.exists() {
        let _ = remove_temp_dir(&temp_dir);
    }
    std::fs::create_dir_all(&temp_dir)?;

    // Use RAII guard for automatic cleanup
    let _guard = TempDirGuard(temp_dir.clone());

    // Extract ZIP
    debug!("Extracting ZIP for {}...", token);

    // Reject hostile member names before extracting anything.
    validate_archive_members("unzip", &["-Z1"], zip_path, &temp_dir)?;

    let output = stout_util::tool_command("unzip")
        .args(["-q", "-o"])
        .arg(zip_path)
        .args(["-d"])
        .arg(&temp_dir)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| Error::CommandFailed {
            cmd: "unzip".to_string(),
            message: e.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::InstallFailed(format!("Unzip failed: {}", stderr)));
    }

    // Refuse symlinks that point outside the extraction directory.
    verify_extracted_tree(&temp_dir)?;

    debug!("ZIP extracted, installing artifacts for {}...", token);

    // Install based on cask artifacts metadata
    install_cask_artifacts(cask, &temp_dir, options)
}

/// Install artifacts based on cask metadata
/// Removes artifacts a failed install already wrote.
///
/// Cask installs are not transactional: the app bundle is copied in phase 2
/// before a phase-3 binary copy can fail. Without this guard the copied app
/// stays on disk with no Caskroom/state entry, so `stout uninstall` refuses
/// to touch it and it becomes a permanent orphan. Every recorded path that
/// stout created (not one that pre-existed) is removed unless the install
/// completes and calls [`commit`](Self::commit).
struct ArtifactRecorder {
    items: Vec<InstalledArtifact>,
    /// Paths created by this install, removed in reverse order on failure.
    ///
    /// Tracked separately from `items` so a path can be registered immediately
    /// after it is copied, before a later step (`remove_quarantine`, chmod)
    /// can fail and return early.
    created: Vec<PathBuf>,
    committed: bool,
}

impl ArtifactRecorder {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            created: Vec::new(),
            committed: false,
        }
    }

    /// Register a path as created by this install so a failure removes it.
    fn track(&mut self, path: &Path) {
        self.created.push(path.to_path_buf());
    }

    fn record(&mut self, artifact: InstalledArtifact) {
        if !artifact.preexisting {
            self.track(&artifact.installed_path);
        }
        self.items.push(artifact);
    }

    fn commit(&mut self) {
        self.committed = true;
        self.created.clear();
    }
}

impl Drop for ArtifactRecorder {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // A path can be tracked twice (copied, then recorded); removing a
        // missing path is a no-op.
        for path in self.created.iter().rev() {
            remove_created(path);
        }
    }
}

/// Remove a path created by a failed install, without following symlinks.
fn remove_created(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            if let Err(e) = std::fs::remove_dir_all(path) {
                warn!("rollback: failed to remove {}: {}", path.display(), e);
            }
        }
        Ok(_) => {
            if let Err(e) = std::fs::remove_file(path) {
                warn!("rollback: failed to remove {}: {}", path.display(), e);
            }
        }
        Err(_) => {}
    }
}

fn install_cask_artifacts(
    cask: &Cask,
    extracted_dir: &Path,
    options: &CaskInstallOptions,
) -> Result<(PathBuf, Vec<InstalledArtifact>)> {
    let appdir = options
        .appdir
        .clone()
        .unwrap_or_else(|| PathBuf::from("/Applications"));
    let prefix = stout_state::detect_homebrew_prefix();
    // Derive the bin directory from the detected prefix instead of hardcoding
    // the Apple-silicon Homebrew path (which breaks Intel/multi-prefix setups).
    let bindir = prefix.join("bin");
    let allowed = allowed_roots(&appdir, &prefix);

    let mut last_installed: Option<PathBuf> = None;
    let mut generic_install_path: Option<PathBuf> = None;
    let mut artifacts = ArtifactRecorder::new();

    // Phase 1: handle generic artifacts (artifact, suite, font, etc.) before binaries.
    // These move files/dirs from the extracted archive to their final locations
    // (typically under $HOMEBREW_PREFIX/share/...). Binaries often point inside
    // those moved locations, so this must happen first.
    for artifact in &cask.artifacts {
        match artifact.artifact_type.as_str() {
            "artifact" | "suite" => {
                if let Some(source) = &artifact.source {
                    let src_path = safe_join(extracted_dir, source)?;
                    if !src_path.exists() {
                        debug!("Generic artifact source not found: {}", src_path.display());
                        continue;
                    }
                    // Resolve target path from stanza if present
                    let target_str = extract_target_from_stanza(&artifact.stanza).or_else(|| {
                        // Fallback: infer from binary common prefix for casks like
                        // android-commandlinetools where the index omits artifact data
                        infer_share_target(cask, &prefix, &appdir)
                            .map(|p| p.to_string_lossy().to_string())
                    });
                    let target_str = match target_str {
                        Some(t) => t,
                        None => {
                            debug!("No target for generic artifact {}", source);
                            continue;
                        }
                    };
                    let expanded = expand_vars(&target_str, &prefix, &appdir);
                    let dest = PathBuf::from(&expanded);
                    // Never write outside the allow-listed roots.
                    confine_dest(&dest, &allowed)?;

                    // If dest is the target directory itself (e.g. .../latest), move src there
                    // Create parent dirs
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    if dest.exists() && !options.force {
                        debug!("{} already exists, skipping", dest.display());
                        artifacts.record(InstalledArtifact {
                            artifact_type: artifact.artifact_type.clone(),
                            source: source.clone(),
                            installed_path: dest.clone(),
                            preexisting: true,
                        });
                        last_installed = Some(dest.clone());
                        generic_install_path = Some(dest);
                        continue;
                    }
                    if dest.exists() {
                        debug!("Removing existing {}", dest.display());
                        if dest.is_dir() {
                            std::fs::remove_dir_all(&dest)?;
                        } else {
                            std::fs::remove_file(&dest)?;
                        }
                    }
                    debug!(
                        "Installing generic artifact {} -> {}",
                        src_path.display(),
                        dest.display()
                    );
                    if src_path.is_dir() {
                        copy_dir_all(&src_path, &dest)?;
                    } else {
                        if let Some(parent) = dest.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        copy_file(&src_path, &dest)?;
                    }
                    // Track before the remaining steps so a failure there still
                    // rolls the copy back.
                    artifacts.track(&dest);
                    remove_quarantine(&dest)?;
                    artifacts.record(InstalledArtifact {
                        artifact_type: artifact.artifact_type.clone(),
                        source: source.clone(),
                        installed_path: dest.clone(),
                        preexisting: false,
                    });
                    last_installed = Some(dest.clone());
                    generic_install_path = Some(dest);
                }
            }
            "font" => {
                if let Some(source) = &artifact.source {
                    let src_path = safe_join(extracted_dir, source)?;
                    if !src_path.exists() {
                        // Search recursively for font file
                        if let Some(found) = find_file_recursive(extracted_dir, source)? {
                            let font_dir = dirs::home_dir()
                                .unwrap_or_else(|| PathBuf::from("~"))
                                .join("Library/Fonts");
                            std::fs::create_dir_all(&font_dir)?;
                            let dest = font_dir.join(found.file_name().unwrap());
                            let preexisting = dest.exists() && !options.force;
                            if dest.exists() && options.force {
                                std::fs::remove_file(&dest)?;
                            }
                            if !dest.exists() {
                                copy_file(&found, &dest)?;
                                artifacts.track(&dest);
                            }
                            artifacts.record(InstalledArtifact {
                                artifact_type: artifact.artifact_type.clone(),
                                source: source.clone(),
                                installed_path: dest.clone(),
                                preexisting,
                            });
                            last_installed = Some(dest);
                        }
                        continue;
                    }
                    let font_dir = dirs::home_dir()
                        .unwrap_or_else(|| PathBuf::from("~"))
                        .join("Library/Fonts");
                    std::fs::create_dir_all(&font_dir)?;
                    let dest = font_dir.join(src_path.file_name().unwrap());
                    let preexisting = dest.exists() && !options.force;
                    if dest.exists() && options.force {
                        std::fs::remove_file(&dest)?;
                    }
                    if dest.exists() {
                        debug!("{} already exists, skipping", dest.display());
                    } else {
                        debug!("Installing font {} to {}", source, font_dir.display());
                        copy_file(&src_path, &dest)?;
                        artifacts.track(&dest);
                    }
                    artifacts.record(InstalledArtifact {
                        artifact_type: artifact.artifact_type.clone(),
                        source: source.clone(),
                        installed_path: dest.clone(),
                        preexisting,
                    });
                    last_installed = Some(dest);
                }
            }
            "prefpane" | "qlplugin" | "mdimporter" | "dictionary" | "colorpicker"
            | "input_method" | "internet_plugin" | "audio_unit_plugin" | "vst_plugin"
            | "vst3_plugin" | "screen_saver" | "service" | "keyboard_layout" => {
                if let Some(source) = &artifact.source {
                    let src_path = safe_join(extracted_dir, source)?;
                    if !src_path.exists() {
                        continue;
                    }
                    // Generic fallback: move to appropriate system location.
                    // Use Homebrew's default destinations where possible.
                    let dest_base: Option<PathBuf> = match artifact.artifact_type.as_str() {
                        "prefpane" => dirs::home_dir().map(|h| h.join("Library/PreferencePanes")),
                        "qlplugin" => dirs::home_dir().map(|h| h.join("Library/QuickLook")),
                        "mdimporter" => dirs::home_dir().map(|h| h.join("Library/Spotlight")),
                        "dictionary" => dirs::home_dir().map(|h| h.join("Library/Dictionaries")),
                        "screen_saver" => dirs::home_dir().map(|h| h.join("Library/Screen Savers")),
                        "colorpicker" => dirs::home_dir().map(|h| h.join("Library/ColorPickers")),
                        _ => None,
                    };
                    if let Some(base) = dest_base {
                        std::fs::create_dir_all(&base)?;
                        let dest = base.join(src_path.file_name().unwrap());
                        confine_dest(&dest, &allowed)?;
                        // Like the generic-artifact branch, never clobber an
                        // existing path without --force: record it as
                        // preexisting so uninstall leaves it alone.
                        if dest.exists() && !options.force {
                            debug!("{} already exists, skipping", dest.display());
                            artifacts.record(InstalledArtifact {
                                artifact_type: artifact.artifact_type.clone(),
                                source: source.clone(),
                                installed_path: dest.clone(),
                                preexisting: true,
                            });
                            last_installed = Some(dest);
                            continue;
                        }
                        if dest.exists() {
                            if dest.is_dir() {
                                std::fs::remove_dir_all(&dest)?;
                            } else {
                                std::fs::remove_file(&dest)?;
                            }
                        }
                        if src_path.is_dir() {
                            copy_dir_all(&src_path, &dest)?;
                        } else {
                            copy_file(&src_path, &dest)?;
                        }
                        artifacts.track(&dest);
                        artifacts.record(InstalledArtifact {
                            artifact_type: artifact.artifact_type.clone(),
                            source: source.clone(),
                            installed_path: dest.clone(),
                            preexisting: false,
                        });
                        last_installed = Some(dest);
                        continue;
                    }
                    // Unknown generic type — treat like artifact with inferred share
                    debug!(
                        "Generic artifact type {} source {}",
                        artifact.artifact_type, source
                    );
                }
            }
            _ => {}
        }
    }

    // Phase 1b: fallback for casks where generic artifact metadata is missing
    // (e.g. android-commandlinetools index omits artifact stanza). If we still
    // haven't installed anything and the cask has share-targeted binaries, infer
    // the artifact target and move the top-level directory.
    if last_installed.is_none() {
        if let Some(share_target) = infer_share_target(cask, &prefix, &appdir) {
            let entries: Vec<_> = std::fs::read_dir(extracted_dir)
                .map(|rd| rd.filter_map(|e| e.ok()).collect())
                .unwrap_or_default();
            // Filter to real dirs/files, skip resource forks
            let candidates: Vec<_> = entries
                .iter()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .get(0..2)
                        .map(|s| s != "._")
                        .unwrap_or(true)
                })
                .collect();
            // The artifact source is typically the single top-level dir in the zip
            let src_opt: Option<PathBuf> = if candidates.len() == 1 && candidates[0].path().is_dir()
            {
                Some(candidates[0].path())
            } else {
                // Try to find a dir matching the last component of a binary-expanded path
                // e.g. for android-commandlinetools, binaries point to .../latest/bin/X,
                // the top-level dir is "cmdline-tools" which after move becomes "latest"
                candidates
                    .iter()
                    .find(|e| e.path().is_dir())
                    .map(|e| e.path())
            };
            if let Some(src_path) = src_opt {
                confine_dest(&share_target, &allowed)?;
                if src_path.exists() && !share_target.exists() {
                    // Destination for android-commandlinetools is .../latest; src is .../cmdline-tools
                    // Copy src dir to share_target
                    debug!(
                        "Fallback: moving generic dir {} -> {}",
                        src_path.display(),
                        share_target.display()
                    );
                    if let Some(parent) = share_target.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    if src_path.is_dir() {
                        copy_dir_all(&src_path, &share_target)?;
                    } else {
                        copy_file(&src_path, &share_target)?;
                    }
                    artifacts.track(&share_target);
                    remove_quarantine(&share_target)?;
                    artifacts.record(InstalledArtifact {
                        artifact_type: "artifact".to_string(),
                        source: cask.token.clone(),
                        installed_path: share_target.clone(),
                        preexisting: false,
                    });
                    last_installed = Some(share_target.clone());
                    generic_install_path = Some(share_target);
                } else if share_target.exists() {
                    artifacts.record(InstalledArtifact {
                        artifact_type: "artifact".to_string(),
                        source: cask.token.clone(),
                        installed_path: share_target.clone(),
                        preexisting: true,
                    });
                    last_installed = Some(share_target.clone());
                    generic_install_path = Some(share_target);
                }
            }
        }
    }

    // Phase 2: handle app bundles
    for artifact in &cask.artifacts {
        if artifact.artifact_type != "app" {
            continue;
        }
        if let Some(source) = &artifact.source {
            let app_path = safe_join(extracted_dir, source)?;
            if app_path.exists() {
                let app_name = app_path.file_name().unwrap().to_string_lossy().to_string();
                let dest = appdir.join(&app_name);
                confine_dest(&dest, &allowed)?;

                // Remove existing if force
                let preexisting = dest.exists() && !options.force;
                if dest.exists() && options.force {
                    debug!("Removing existing {}", dest.display());
                    std::fs::remove_dir_all(&dest)?;
                }

                if dest.exists() && !options.force {
                    debug!("{} already exists, skipping", dest.display());
                } else {
                    debug!("Installing {} to {}", app_name, appdir.display());
                    copy_dir_all(&app_path, &dest)?;
                    artifacts.track(&dest);
                    remove_quarantine(&dest)?;
                }
                artifacts.record(InstalledArtifact {
                    artifact_type: artifact.artifact_type.clone(),
                    source: source.clone(),
                    installed_path: dest.clone(),
                    preexisting,
                });
                last_installed = Some(dest);
            }
        }
    }

    // Phase 3: handle binaries (after generic artifacts have been moved)
    for artifact in &cask.artifacts {
        if artifact.artifact_type != "binary" {
            continue;
        }
        if let Some(source) = &artifact.source {
            // Try 1: expanded $HOMEBREW_PREFIX path (share or staged after move)
            let expanded_str = expand_vars(source, &prefix, &appdir);
            let expanded_path = PathBuf::from(&expanded_str);
            let mut binary_path: Option<PathBuf> = None;

            if expanded_path.is_absolute() && expanded_path.exists() {
                // Sources outside the extraction dir must live in an allowed root.
                if allowed.iter().any(|r| is_within(&expanded_path, r)) {
                    binary_path = Some(expanded_path);
                }
            } else {
                // Try 2: Caskroom-style stripped prefix → archive-relative
                let relative = strip_cask_source_prefix(source, &cask.token, &cask.version);
                let candidate = safe_join(extracted_dir, relative)?;
                if candidate.exists() {
                    binary_path = Some(candidate);
                } else {
                    // Try 3: treat source as archive-relative directly (handles staged_path stripped)
                    let candidate2 = safe_join(extracted_dir, source.trim_start_matches('/'))?;
                    if candidate2.exists() {
                        binary_path = Some(candidate2);
                    } else {
                        // Try 4: expand_vars result may be inside extracted_dir after stripping prefix
                        // e.g. "$HOMEBREW_PREFIX/share/..." trimmed after prefix
                        let rel_from_prefix = expanded_str
                            .trim_start_matches(&prefix.to_string_lossy().to_string())
                            .trim_start_matches('/');
                        let candidate3 = safe_join(extracted_dir, rel_from_prefix)?;
                        if candidate3.exists() {
                            binary_path = Some(candidate3);
                        } else {
                            // Try 5: search for binary by name anywhere in extracted_dir or share target
                            if let Some(share_target) = infer_share_target(cask, &prefix, &appdir) {
                                if share_target.exists() {
                                    let name = Path::new(source).file_name().unwrap_or_default();
                                    if let Some(found) =
                                        find_file_recursive(&share_target, &name.to_string_lossy())?
                                    {
                                        binary_path = Some(found);
                                    }
                                }
                            }
                            if binary_path.is_none() {
                                let name = Path::new(source)
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .to_string();
                                if let Some(found) = find_file_recursive(extracted_dir, &name)? {
                                    binary_path = Some(found);
                                }
                            }
                        }
                    }
                }
            }

            if let Some(bin_path) = binary_path {
                if bin_path.exists() {
                    let binary_name = bin_path.file_name().unwrap().to_string_lossy().to_string();
                    let dest = bindir.join(&binary_name);
                    confine_dest(&dest, &allowed)?;

                    // Remove existing if force
                    let preexisting = dest.exists() && !options.force;
                    if dest.exists() && options.force {
                        std::fs::remove_file(&dest)?;
                    }

                    if dest.exists() {
                        debug!("{} already exists, skipping", dest.display());
                    } else {
                        // Ensure bindir exists (may not exist on clean installs)
                        let _ = std::fs::create_dir_all(&bindir);
                        debug!("Installing binary {} to {}", binary_name, bindir.display());
                        if let Some(parent) = dest.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        copy_file(&bin_path, &dest)?;
                        artifacts.track(&dest);

                        // Make executable
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            std::fs::set_permissions(
                                &dest,
                                std::fs::Permissions::from_mode(0o755),
                            )?;
                        }
                    }
                    artifacts.record(InstalledArtifact {
                        artifact_type: artifact.artifact_type.clone(),
                        source: source.clone(),
                        installed_path: dest.clone(),
                        preexisting,
                    });
                    last_installed = Some(dest);
                }
            }
        }
    }

    // If no artifacts were processed, fall back to finding .app bundles
    if last_installed.is_none() {
        if let Ok(app_bundle) = find_app_in_dir(extracted_dir) {
            let app_name = app_bundle
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let dest = appdir.join(&app_name);
            confine_dest(&dest, &allowed)?;

            let preexisting = dest.exists() && !options.force;
            if dest.exists() && options.force {
                debug!("Removing existing {}", dest.display());
                std::fs::remove_dir_all(&dest)?;
            }

            if !dest.exists() {
                debug!("Installing {} to {}", app_name, appdir.display());
                copy_dir_all(&app_bundle, &dest)?;
                artifacts.track(&dest);
                remove_quarantine(&dest)?;
                last_installed = Some(dest.clone());
            }
            artifacts.record(InstalledArtifact {
                artifact_type: "app".to_string(),
                source: app_name,
                installed_path: dest,
                preexisting,
            });
        }
    }

    // Prefer generic artifact target as the primary install path (e.g. share dir)
    // for casks that have both a generic artifact and binaries.
    let primary = if let Some(generic) = generic_install_path {
        generic
    } else {
        last_installed.ok_or_else(|| {
            Error::ArtifactNotFound(format!("No installable artifacts found in {}", cask.token))
        })?
    };

    artifacts.commit();
    Ok((primary, std::mem::take(&mut artifacts.items)))
}

/// Derive the paths a cask would install without actually installing it.
///
/// Used when uninstalling a cask that stout did not install (for example one
/// installed by Homebrew), where no per-artifact metadata exists. Paths that
/// cannot be derived safely (PKG payloads) are omitted.
pub(crate) fn derive_installed_artifacts(
    cask: &Cask,
    prefix: &Path,
    appdir: &Path,
) -> Vec<InstalledArtifact> {
    derive_installed_artifacts_with(cask, prefix, appdir, dirs::home_dir(), false)
}

/// Derive uninstall targets. Unlike [`derive_installed_artifacts`], the
/// `~/Applications` fallback is only included when the primary appdir path is
/// absent, so removing a cask installed by Homebrew cannot delete an unrelated
/// bundle of the same name from the fallback location.
pub(crate) fn derive_installed_artifacts_for_uninstall(
    cask: &Cask,
    prefix: &Path,
    appdir: &Path,
) -> Vec<InstalledArtifact> {
    derive_installed_artifacts_with(cask, prefix, appdir, dirs::home_dir(), true)
}

pub(crate) fn derive_installed_artifacts_with(
    cask: &Cask,
    prefix: &Path,
    appdir: &Path,
    home: Option<PathBuf>,
    home_fallback_only_if_missing: bool,
) -> Vec<InstalledArtifact> {
    fn record(out: &mut Vec<InstalledArtifact>, artifact_type: &str, source: &str, path: PathBuf) {
        out.push(InstalledArtifact {
            artifact_type: artifact_type.to_string(),
            source: source.to_string(),
            installed_path: path,
            preexisting: false,
        });
    }

    fn source_name(source: &str) -> Option<String> {
        Path::new(source)
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.to_string())
    }

    let mut out = Vec::new();
    let bindir = prefix.join("bin");

    for artifact in &cask.artifacts {
        let Some(source) = artifact.source.as_deref() else {
            continue;
        };
        let name = source_name(source);
        match artifact.artifact_type.as_str() {
            "app" => {
                if let Some(name) = name {
                    let app_path = appdir.join(&name);
                    let app_exists = app_path.exists();
                    record(&mut out, "app", source, app_path.clone());
                    // Homebrew falls back to ~/Applications when /Applications
                    // is not writable. When deriving uninstall targets, only
                    // consider that fallback if the primary path is absent:
                    // otherwise a same-named but unrelated bundle in
                    // ~/Applications would be deleted too.
                    if let Some(home) = &home {
                        let home_app = home.join("Applications").join(&name);
                        if home_app != app_path
                            && (!home_fallback_only_if_missing || !app_exists)
                            && home_app.exists()
                        {
                            record(&mut out, "app", source, home_app);
                        }
                    }
                }
            }
            "binary" => {
                if let Some(name) = name {
                    record(&mut out, "binary", source, bindir.join(name));
                }
            }
            "font" => {
                if let (Some(home), Some(name)) = (&home, name) {
                    record(
                        &mut out,
                        "font",
                        source,
                        home.join("Library/Fonts").join(name),
                    );
                }
            }
            "prefpane" | "qlplugin" | "mdimporter" | "dictionary" | "colorpicker"
            | "input_method" | "internet_plugin" | "audio_unit_plugin" | "vst_plugin"
            | "vst3_plugin" | "screen_saver" | "service" | "keyboard_layout" => {
                let subdir = match artifact.artifact_type.as_str() {
                    "prefpane" => "Library/PreferencePanes",
                    "qlplugin" => "Library/QuickLook",
                    "mdimporter" => "Library/Spotlight",
                    "dictionary" => "Library/Dictionaries",
                    "colorpicker" => "Library/ColorPickers",
                    "input_method" => "Library/Input Methods",
                    "internet_plugin" => "Library/Internet Plug-Ins",
                    "audio_unit_plugin" => "Library/Audio/Plug-Ins/Components",
                    "vst_plugin" => "Library/Audio/Plug-Ins/VST",
                    "vst3_plugin" => "Library/Audio/Plug-Ins/VST3",
                    "screen_saver" => "Library/Screen Savers",
                    "service" => "Library/Services",
                    "keyboard_layout" => "Library/Keyboard Layouts",
                    _ => unreachable!(),
                };
                if let (Some(home), Some(name)) = (&home, name) {
                    record(
                        &mut out,
                        &artifact.artifact_type,
                        source,
                        home.join(subdir).join(name),
                    );
                }
            }
            "artifact" | "suite" => {
                let target = extract_target_from_stanza(&artifact.stanza).or_else(|| {
                    infer_share_target(cask, prefix, appdir)
                        .map(|path| path.to_string_lossy().to_string())
                });
                if let Some(target) = target {
                    let dest = PathBuf::from(expand_vars(&target, prefix, appdir));
                    record(&mut out, &artifact.artifact_type, source, dest);
                }
            }
            "pkg" => {
                warn!(
                    "cannot derive installed files for pkg artifact '{}' without stout metadata",
                    source
                );
            }
            _ => {}
        }
    }

    out
}

/// Install from tar.gz, tar.bz2, or tar.xz (synchronous)
fn install_from_archive_sync(
    cask: &Cask,
    archive_path: &Path,
    artifact_type: ArtifactType,
    options: &CaskInstallOptions,
) -> Result<(PathBuf, Vec<InstalledArtifact>)> {
    let token = &cask.token;
    let temp_dir = token_temp_dir(token)?;

    // Clean up temp dir from any previous failed attempt
    if temp_dir.exists() {
        let _ = remove_temp_dir(&temp_dir);
    }
    std::fs::create_dir_all(&temp_dir)?;

    // Use RAII guard for automatic cleanup
    let _guard = TempDirGuard(temp_dir.clone());

    // Extract archive
    debug!("Extracting archive for {}...", token);

    if artifact_type == ArtifactType::TarGz {
        // In-process, symlink-aware extraction (see
        // `extract_tar_gz_safely`); `Archive::unpack` alone does not validate
        // symlink targets.
        crate::extract_tar_gz_safely(archive_path, &temp_dir)?;
        verify_extracted_tree(&temp_dir)?;
    } else {
        // tar.bz2: validate member names before extracting, then verify the
        // extracted tree afterwards.
        validate_archive_members("tar", &["-tf"], archive_path, &temp_dir)?;
        let output = stout_util::tool_command("tar")
            .args(["-xf"])
            .arg(archive_path)
            .args(["-C"])
            .arg(&temp_dir)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| Error::CommandFailed {
                cmd: "tar".to_string(),
                message: e.to_string(),
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(Error::InstallFailed(format!("Extract failed: {}", stderr)));
        }
        verify_extracted_tree(&temp_dir)?;
    }

    // Install based on cask artifacts metadata
    install_cask_artifacts(cask, &temp_dir, options)
}

/// Read a `<key>name</key>` boolean from an XML plist.
///
/// `hdiutil imageinfo -plist` emits every documented property, including
/// `Software License Agreement` with a `<false/>` value for ordinary images,
/// so the key's presence says nothing; only its value does.
fn plist_bool(xml: &str, key: &str) -> Option<bool> {
    let needle = format!("<key>{}</key>", key);
    let rest = xml.split_once(&needle)?.1.trim_start();
    if rest.starts_with("<true/>") {
        Some(true)
    } else if rest.starts_with("<false/>") {
        Some(false)
    } else {
        None
    }
}

/// Detect whether a DMG carries a Software License Agreement by inspecting the
/// output of `hdiutil imageinfo` for the documented
/// `Software License Agreement` plist property.
///
/// Such images make `hdiutil attach` block on an interactive prompt, so the
/// caller must attach with inherited stdio. This is an explicit metadata check,
/// not a timing guess.
pub(crate) fn dmg_has_license_agreement(dmg_path: &Path) -> bool {
    let output = stout_util::tool_command("hdiutil")
        .args(["imageinfo", "-plist"])
        .arg(dmg_path)
        .stdin(std::process::Stdio::null())
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            plist_bool(&stdout, "Software License Agreement").unwrap_or(false)
        }
        _ => false,
    }
}

/// Wait for a spawned child to exit, killing it and reporting a timeout error
/// if it outlives `timeout`.
fn wait_for_child(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
) -> Result<std::process::ExitStatus> {
    let start = std::time::Instant::now();
    loop {
        match child.try_wait().map_err(|e| Error::CommandFailed {
            cmd: "hdiutil attach".to_string(),
            message: e.to_string(),
        })? {
            Some(status) => return Ok(status),
            None => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::MountFailed(format!(
                        "hdiutil attach timed out after {}s \
                         (license agreement or security dialog may be blocking)",
                        timeout.as_secs()
                    )));
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
}

/// Mount a DMG file
fn mount_dmg(dmg_path: &Path) -> Result<MountedDmg> {
    let stem = dmg_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    // The stem becomes a directory name under the temp dir - reject anything
    // that could escape it before it is ever joined or removed.
    if stem.is_empty() || stem == ".." || stem.contains('/') || stem.contains('\0') {
        return Err(Error::InvalidInput(format!(
            "unsafe DMG filename: {}",
            dmg_path.display()
        )));
    }
    let mount_point = tempfile::Builder::new()
        .prefix("stout-mount-")
        .tempdir_in(std::env::temp_dir())?
        .keep();
    if mount_point == std::env::temp_dir() || !is_within(&mount_point, &std::env::temp_dir()) {
        let _ = remove_temp_dir(&mount_point);
        return Err(Error::InvalidInput(format!(
            "unsafe DMG mount point: {}",
            mount_point.display()
        )));
    }

    debug!(
        "Mounting {} at {}",
        dmg_path.display(),
        mount_point.display()
    );

    // Remove quarantine from the DMG before mounting to prevent macOS from
    // blocking the attach with a Gatekeeper verification dialog.
    let _ = stout_util::tool_command("xattr")
        .args(["-rd", "com.apple.quarantine"])
        .arg(dmg_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();

    // An SLA-licensed DMG makes `hdiutil attach` block on an interactive
    // license prompt. Detect that from the image's own metadata up front
    // instead of guessing from elapsed time: a large but promptless DMG must
    // never be killed and retried just because it took longer than a few
    // seconds.
    let has_sla = dmg_has_license_agreement(dmg_path);

    const ATTACH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

    let mut child = if has_sla {
        // SLA-licensed DMG — the attach needs a response to the license
        // prompt. Without a terminal, fail immediately instead of inheriting
        // stdio and blocking until the attach timeout.
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            // Nothing was attached, so the temp mount point is safe to remove.
            let _ = remove_temp_dir(&mount_point);
            return Err(Error::MountFailed(format!(
                "{} contains a software license agreement; run stout \
                 interactively to accept it",
                dmg_path.display()
            )));
        }
        eprintln!(
            "  {} Interactive license agreement detected — \
             please respond to the prompt below.",
            console::style("⚠").yellow()
        );
        stout_util::tool_command("hdiutil")
            .args([
                "attach",
                "-nobrowse",
                "-readonly",
                "-noverify",
                "-mountpoint",
            ])
            .arg(&mount_point)
            .arg(dmg_path)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            // Inherit rather than pipe: the license prompt goes to stderr and
            // must be visible, and an unread pipe would deadlock `hdiutil`
            // once the 64 KiB buffer fills.
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .map_err(|e| Error::CommandFailed {
                cmd: "hdiutil attach".to_string(),
                message: e.to_string(),
            })?
    } else {
        // Mount quietly (stdout suppressed). Most DMGs mount without
        // interaction and the disk info output is noisy.
        stout_util::tool_command("hdiutil")
            .args([
                "attach",
                "-nobrowse",
                "-readonly",
                "-noverify",
                "-mountpoint",
            ])
            .arg(&mount_point)
            .arg(dmg_path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| Error::CommandFailed {
                cmd: "hdiutil attach".to_string(),
                message: e.to_string(),
            })?
    };

    let status = match wait_for_child(&mut child, ATTACH_TIMEOUT) {
        Ok(status) => status,
        Err(e) => {
            let _ = remove_temp_dir(&mount_point);
            return Err(e);
        }
    };

    if !status.success() {
        let _ = remove_temp_dir(&mount_point);
        return Err(Error::MountFailed(
            "hdiutil attach failed (non-zero exit)".to_string(),
        ));
    }

    Ok(MountedDmg {
        mount_point,
        detached: false,
    })
}

/// A mounted DMG.
///
/// The guard detaches the volume and removes its mount point when dropped, so
/// a panic or an early `?` return in the artifact installer cannot leak a
/// mounted volume and its temp directory.
struct MountedDmg {
    mount_point: PathBuf,
    detached: bool,
}

impl MountedDmg {
    fn mount_point(&self) -> &Path {
        &self.mount_point
    }

    /// Detach the volume and remove the mount point.
    ///
    /// Idempotent: the [`Drop`] impl performs the same work if this is never
    /// called (for example after a panic).
    fn detach(&mut self) -> Result<()> {
        if self.detached {
            return Ok(());
        }
        detach_volume(&self.mount_point)?;
        self.detached = true;
        // The mount point is a unique temp directory created by `mount_dmg`.
        if let Err(e) = remove_temp_dir(&self.mount_point) {
            debug!("Failed to remove DMG mount point: {}", e);
        }
        Ok(())
    }
}

impl Drop for MountedDmg {
    fn drop(&mut self) {
        if self.detached {
            return;
        }
        if let Err(e) = detach_volume(&self.mount_point) {
            // The volume is still attached: never recurse into a mounted
            // image. Removing the mount point now would delete files from the
            // mounted filesystem (or fail halfway through).
            warn!(
                "Failed to detach DMG at {}: {}",
                self.mount_point.display(),
                e
            );
            return;
        }
        let _ = remove_temp_dir(&self.mount_point);
    }
}

/// Detach `mount_point`, retrying with `-force` if a plain detach fails.
fn detach_volume(mount_point: &Path) -> Result<()> {
    debug!("Unmounting {}", mount_point.display());

    for args in [vec!["detach", "-quiet"], vec!["detach", "-force", "-quiet"]] {
        let output = stout_util::tool_command("hdiutil")
            .args(&args)
            .arg(mount_point)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| Error::CommandFailed {
                cmd: "hdiutil detach".to_string(),
                message: e.to_string(),
            })?;

        if output.status.success() {
            return Ok(());
        }
        if args.len() == 2 {
            // First attempt failed; retry with `-force` before giving up.
            debug!(
                "hdiutil detach failed ({}); retrying with -force",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }

    Err(Error::MountFailed(format!(
        "could not detach {}",
        mount_point.display()
    )))
}

/// Find a .app bundle in a directory
fn find_app_in_dir(dir: &Path) -> Result<PathBuf> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();

        // Skip macOS resource fork files (._*)
        if let Some(name) = path.file_name() {
            if name.to_string_lossy().starts_with("._") {
                continue;
            }
        }

        if path.extension().map(|e| e == "app").unwrap_or(false) {
            return Ok(path);
        }

        // Check one level deeper
        if path.is_dir() {
            for subentry in std::fs::read_dir(&path)? {
                let subentry = subentry?;
                let subpath = subentry.path();

                // Skip macOS resource fork files (._*)
                if let Some(name) = subpath.file_name() {
                    if name.to_string_lossy().starts_with("._") {
                        continue;
                    }
                }

                if subpath.extension().map(|e| e == "app").unwrap_or(false) {
                    return Ok(subpath);
                }
            }
        }
    }

    Err(Error::ArtifactNotFound(
        "No .app bundle found in artifact".to_string(),
    ))
}

/// Copy a file, refusing to follow a symlink used as the source.
///
/// Metadata in a DMG or archive can contain a symlink to a directory outside
/// the extraction root. Following it would copy (or recursively duplicate)
/// unrelated data, so only regular files are accepted here.
fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(src)
        .map_err(|e| Error::InstallFailed(format!("failed to stat {}: {}", src.display(), e)))?;
    if metadata.file_type().is_symlink() {
        return Err(Error::InstallFailed(format!(
            "refusing to copy symlink {}",
            src.display()
        )));
    }
    std::fs::copy(src, dst)?;
    Ok(())
}

/// Refuse a copy whose destination lives inside its source. Combined with the
/// symlink check this stops a crafted DMG from making `ditto` recursively copy
/// `/Applications` into its own subtree.
fn refuse_recursive_copy(src: &Path, dst: &Path) -> Result<()> {
    let Ok(real_src) = std::fs::canonicalize(src) else {
        return Ok(());
    };
    let Some(parent) = dst.parent() else {
        return Ok(());
    };
    let Ok(real_parent) = std::fs::canonicalize(parent) else {
        return Ok(());
    };
    let real_dst = real_parent.join(dst.file_name().unwrap_or_default());
    if real_dst.starts_with(&real_src) {
        return Err(Error::InstallFailed(format!(
            "refusing to copy {} into its own subtree at {}",
            src.display(),
            dst.display()
        )));
    }
    Ok(())
}

/// Copy a directory recursively, preserving macOS extended attributes
/// (code signatures, resource forks, ACLs, etc.)
fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    // Never copy through a symlink: a DMG could point one at the destination
    // and make `ditto` copy the destination into itself.
    let metadata = std::fs::symlink_metadata(src)
        .map_err(|e| Error::InstallFailed(format!("failed to stat {}: {}", src.display(), e)))?;
    if metadata.file_type().is_symlink() {
        return Err(Error::InstallFailed(format!(
            "refusing to copy symlink {}",
            src.display()
        )));
    }
    refuse_recursive_copy(src, dst)?;

    // Use ditto on macOS to preserve extended attributes, resource forks, and ACLs.
    // std::fs::copy does NOT preserve these, which breaks code signatures on .app bundles.
    let output = stout_util::tool_command("ditto")
        .arg(src)
        .arg(dst)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| Error::CommandFailed {
            cmd: "ditto".to_string(),
            message: e.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::InstallFailed(format!(
            "Failed to copy {}: {}",
            src.display(),
            stderr
        )));
    }

    Ok(())
}

/// Remove quarantine attribute from a path (recursive)
fn remove_quarantine(path: &Path) -> Result<()> {
    debug!("Removing quarantine from {}", path.display());

    let _ = stout_util::tool_command("xattr")
        .args(["-rd", "com.apple.quarantine"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();

    Ok(())
}

/// Strip Homebrew's Caskroom prefix from a binary artifact source path.
///
/// Homebrew cask binary stanzas record the full Caskroom path, e.g.
///   `$HOMEBREW_PREFIX/Caskroom/android-platform-tools/37.0.0/platform-tools/adb`
/// stout extracts archives into a temp dir, so only the archive-relative part
/// (`platform-tools/adb`) is meaningful.
fn strip_cask_source_prefix<'a>(source: &'a str, token: &str, version: &str) -> &'a str {
    let marker = format!("{}/{}/", token, version);
    if let Some(pos) = source.find(marker.as_str()) {
        return &source[pos + marker.len()..];
    }
    source
}

/// Recursively find a file by name somewhere under `dir`
fn find_file_recursive(dir: &Path, name: &str) -> Result<Option<PathBuf>> {
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() && entry.file_name().to_string_lossy() == name {
            return Ok(Some(entry.path().to_path_buf()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate_archive_member;

    #[test]
    fn safe_join_rejects_traversal_and_absolute() {
        let root = Path::new("/tmp/stout-root");
        assert!(safe_join(root, "a/b/c").unwrap().starts_with(root));
        assert!(safe_join(root, "../etc").is_err());
        assert!(safe_join(root, "a/../../etc").is_err());
        assert!(safe_join(root, "/etc/passwd").is_err());
        assert!(safe_join(root, "").is_err());
    }

    #[test]
    fn allowed_roots_exclude_sensitive_home_paths() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let roots = allowed_roots(
            &PathBuf::from("/Applications"),
            &PathBuf::from("/opt/homebrew"),
        );

        // Sensitive home locations are no longer allowlisted.
        assert!(confine_dest(&home.join(".ssh/authorized_keys"), &roots).is_err());
        assert!(confine_dest(&home.join("Documents/notes.txt"), &roots).is_err());
        assert!(confine_dest(&home.join(".zshrc"), &roots).is_err());

        // Legitimate cask destinations remain allowed.
        assert!(confine_dest(&home.join("Library/Fonts/Example.ttf"), &roots).is_ok());
        assert!(confine_dest(&home.join(".local/bin/tool"), &roots).is_ok());
    }

    #[test]
    fn confine_dest_requires_allowed_root() {
        let allowed = vec![
            PathBuf::from("/opt/homebrew"),
            PathBuf::from("/Applications"),
        ];
        assert!(confine_dest(Path::new("/opt/homebrew/share/x"), &allowed).is_ok());
        assert!(confine_dest(Path::new("/Applications/Thing.app"), &allowed).is_ok());
        assert!(confine_dest(Path::new("/etc/passwd"), &allowed).is_err());
        assert!(confine_dest(Path::new("/opt/homebrew/../etc"), &allowed).is_err());
    }

    #[test]
    fn plist_bool_reads_license_agreement_value() {
        // `hdiutil imageinfo -plist` always includes the key; only the value
        // distinguishes an SLA-licensed image from an ordinary one.
        let without = "<dict>\n\t<key>Software License Agreement</key>\n\t<false/>\n</dict>";
        assert_eq!(
            plist_bool(without, "Software License Agreement"),
            Some(false)
        );

        let with = "<dict>\n\t<key>Software License Agreement</key>\n\t<true/>\n</dict>";
        assert_eq!(plist_bool(with, "Software License Agreement"), Some(true));

        assert_eq!(
            plist_bool("<dict></dict>", "Software License Agreement"),
            None
        );
        assert_eq!(
            plist_bool("<key>Other</key><true/>", "Software License Agreement"),
            None
        );
    }

    #[test]
    fn validate_archive_member_rejects_escapes() {
        let root = Path::new("/tmp/stout-root");
        assert!(validate_archive_member("a/b", root).is_ok());
        assert!(validate_archive_member("../evil", root).is_err());
        assert!(validate_archive_member("/etc/passwd", root).is_err());
        assert!(validate_archive_member("a/../../evil", root).is_err());
    }

    #[test]
    fn token_temp_dir_validates_token() {
        let dir = token_temp_dir("firefox").unwrap();
        // Unique per call: two calls must not share a directory.
        let other = token_temp_dir("firefox").unwrap();
        assert_ne!(dir, other);
        let _ = remove_temp_dir(&dir);
        let _ = remove_temp_dir(&other);
        assert!(token_temp_dir("../evil").is_err());
        assert!(token_temp_dir("a/b").is_err());
        assert!(token_temp_dir("").is_err());
    }

    #[test]
    fn remove_temp_dir_refuses_outside_temp() {
        assert!(remove_temp_dir(Path::new("/etc")).is_err());
        assert!(remove_temp_dir(&std::env::temp_dir()).is_err());
    }

    fn recorded(path: PathBuf, preexisting: bool) -> InstalledArtifact {
        InstalledArtifact {
            artifact_type: "app".to_string(),
            source: "Src.app".to_string(),
            installed_path: path,
            preexisting,
        }
    }

    #[test]
    fn copy_guards_refuse_symlink_and_recursive_sources() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        symlink(&real, &link).unwrap();
        let dest = tmp.path().join("dest");

        assert!(copy_dir_all(&link, &dest).is_err());
        assert!(copy_file(&link, &dest).is_err());
        assert!(copy_dir_all(&real, &real.join("child")).is_err());
    }

    #[test]
    fn artifact_recorder_rolls_back_only_created_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let created_file = tmp.path().join("created.bin");
        let created_dir = tmp.path().join("Created.app");
        let kept = tmp.path().join("Kept.app");

        std::fs::write(&created_file, b"bin").unwrap();
        std::fs::create_dir_all(created_dir.join("Contents")).unwrap();
        std::fs::create_dir_all(&kept).unwrap();

        {
            let mut recorder = ArtifactRecorder::new();
            recorder.record(recorded(created_file.clone(), false));
            recorder.record(recorded(created_dir.clone(), false));
            recorder.record(recorded(kept.clone(), true));
            // Dropped without `commit`, simulating a failed phase 3.
        }

        assert!(!created_file.exists(), "copied file must be rolled back");
        assert!(!created_dir.exists(), "copied bundle must be rolled back");
        assert!(kept.exists(), "a pre-existing path must never be removed");
    }

    #[test]
    fn artifact_recorder_rolls_back_paths_tracked_before_record() {
        let tmp = tempfile::tempdir().unwrap();
        let copied = tmp.path().join("Copied.app");
        std::fs::create_dir_all(&copied).unwrap();

        {
            let mut recorder = ArtifactRecorder::new();
            // Simulates a copy followed by a failing `remove_quarantine`, i.e.
            // before the artifact is described and recorded.
            recorder.track(&copied);
        }

        assert!(!copied.exists(), "a tracked copy must be rolled back");
    }

    #[test]
    fn artifact_recorder_commit_keeps_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("Installed.app");
        std::fs::create_dir_all(&path).unwrap();

        {
            let mut recorder = ArtifactRecorder::new();
            recorder.record(recorded(path.clone(), false));
            recorder.commit();
        }

        assert!(path.exists(), "a committed install must keep its paths");
    }
}
