//! Cask uninstall: artifact removal and the `uninstall` stanza.
//!
//! Homebrew casks describe how to undo an install in two places: the artifact
//! paths stout recorded at install time, and the cask's `uninstall` stanza
//! (`delete`, `trash`, `rmdir`, `pkgutil`, `launchctl`, `quit`). PKG casks such
//! as `microsoft-teams` rely almost entirely on the stanza: the installer
//! writes paths far beyond `appdir`, and only `pkgutil` can clear the system
//! receipts.

use crate::error::{Error, Result};
use crate::install::derive_installed_artifacts_for_uninstall;
use crate::state::{InstalledArtifact, InstalledCasks};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use stout_index::Cask;
use tracing::debug;
#[cfg(target_os = "macos")]
use tracing::warn;

/// Directives declared by a cask's `uninstall` stanza.
#[derive(Debug, Default, Clone)]
pub struct UninstallDirectives {
    /// Paths the cask declares it created.
    pub delete: Vec<PathBuf>,
    /// Paths to move to the Trash (reported as left in place when that is
    /// impossible; never deleted permanently).
    pub trash: Vec<PathBuf>,
    /// Directories to remove when empty.
    pub rmdir: Vec<PathBuf>,
    /// `pkgutil` receipt ids to forget.
    pub pkgutil: Vec<String>,
    /// `launchctl` service labels to unload.
    pub launchctl: Vec<String>,
    /// Application names or bundle ids to quit before removal.
    pub quit: Vec<String>,
    /// Entries that cannot be honored, with the reason.
    pub skipped: Vec<(String, String)>,
}

/// What an uninstall actually did.
#[derive(Debug, Default)]
pub struct UninstallReport {
    /// Paths that were removed.
    pub removed: Vec<PathBuf>,
    /// Recorded paths that were already gone.
    pub missing: Vec<PathBuf>,
    /// Paths that were deliberately left in place, with the reason.
    pub left_behind: Vec<(PathBuf, String)>,
    /// Uninstall directives that could not be processed, with the reason.
    pub skipped: Vec<(String, String)>,
    /// `pkgutil` receipts that were forgotten.
    pub forgotten_receipts: Vec<String>,
    /// `pkgutil` receipts that could not be forgotten, with the reason.
    pub failed_receipts: Vec<(String, String)>,
}

impl UninstallReport {
    /// True when nothing was deliberately left behind.
    pub fn complete(&self) -> bool {
        self.left_behind.is_empty() && self.skipped.is_empty() && self.failed_receipts.is_empty()
    }

    /// True when nothing at all was removed or forgotten.
    pub fn did_nothing(&self) -> bool {
        self.removed.is_empty() && self.forgotten_receipts.is_empty()
    }
}

/// Collect the `uninstall` directives declared by a cask definition.
///
/// Paths are expanded (`$HOME`, `~`, `#{HOMEBREW_PREFIX}`, `#{appdir}`) but not
/// resolved: existence is checked at removal time.
pub fn uninstall_directives(cask: &Cask, prefix: &Path, appdir: &Path) -> UninstallDirectives {
    let mut out = UninstallDirectives::default();

    for artifact in &cask.artifacts {
        if artifact.artifact_type != "uninstall" {
            continue;
        }
        for value in artifact.stanza.iter().flatten() {
            collect_directives(&mut out, value, prefix, appdir);
        }
        // A normalized single-string form (`{"type":"uninstall","source":"..."}`)
        // is ambiguous, so only the stanza is interpreted.
    }

    out
}

/// Walk one `uninstall` stanza object, filling `out`.
fn collect_directives(
    out: &mut UninstallDirectives,
    value: &serde_json::Value,
    prefix: &Path,
    appdir: &Path,
) {
    let Some(object) = value.as_object() else {
        return;
    };

    for (key, val) in object {
        match key.as_str() {
            "delete" | "trash" | "rmdir" => {
                for raw in json_strings(val) {
                    match expand_directive_path(&raw, prefix, appdir) {
                        Ok(path) => match key.as_str() {
                            "delete" => out.delete.push(path),
                            "trash" => out.trash.push(path),
                            _ => out.rmdir.push(path),
                        },
                        Err(reason) => out.skipped.push((raw, reason)),
                    }
                }
            }
            "pkgutil" => out.pkgutil.extend(json_strings(val)),
            "launchctl" => out.launchctl.extend(json_strings(val)),
            "quit" => out.quit.extend(json_strings(val)),
            // `script` runs arbitrary Ruby and `signal` targets a PID that has
            // almost certainly changed since install. Running either from an
            // untrusted cask definition is not worth the risk.
            "script" | "signal" => out.skipped.push((
                format!("{}: {}", key, render_value(val)),
                "unsupported directive".to_string(),
            )),
            other => {
                if !val.is_null() {
                    out.skipped.push((
                        format!("{}: {}", other, render_value(val)),
                        "unknown directive".to_string(),
                    ));
                }
            }
        }
    }
}

fn render_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Flatten a JSON string, or array of strings/arrays, into strings.
fn json_strings(value: &serde_json::Value) -> Vec<String> {
    fn walk(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, &mut out);
    out
}

/// Expand the variables a cask may use in an `uninstall` path.
fn expand_directive_path(
    raw: &str,
    prefix: &Path,
    appdir: &Path,
) -> std::result::Result<PathBuf, String> {
    let mut expanded = raw.trim().to_string();
    if expanded.is_empty() {
        return Err("empty path".to_string());
    }

    let prefix_str = prefix.to_string_lossy().to_string();
    for pat in [
        "$HOMEBREW_PREFIX",
        "${HOMEBREW_PREFIX}",
        "#{HOMEBREW_PREFIX}",
    ] {
        expanded = expanded.replace(pat, &prefix_str);
    }
    expanded = expanded.replace("#{appdir}", &appdir.to_string_lossy());

    if let Some(home) = dirs::home_dir() {
        let home_str = home.to_string_lossy().to_string();
        for pat in ["$HOME", "${HOME}", "#{HOME}"] {
            expanded = expanded.replace(pat, &home_str);
        }
        if expanded == "~" {
            expanded = home_str.clone();
        } else if let Some(rest) = expanded.strip_prefix("~/") {
            expanded = format!("{}/{}", home_str, rest);
        }
    }

    // Globs would have to be expanded against the filesystem, which is far too
    // easy to get wrong on a delete path. Report them instead of guessing.
    if expanded.contains(['*', '?', '[']) {
        return Err("glob patterns are not supported".to_string());
    }
    // Ruby interpolation we cannot resolve (`#{app}` and friends).
    if expanded.contains("#{") || expanded.contains("$(") {
        return Err("unresolved interpolation".to_string());
    }
    if expanded.contains('\0') {
        return Err("NUL byte in path".to_string());
    }

    let path = PathBuf::from(&expanded);
    if !path.is_absolute() {
        return Err("not an absolute path".to_string());
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("path contains '..'".to_string());
    }
    Ok(path)
}

/// Outcome of trying to remove one path.
enum Removal {
    Removed,
    Missing,
    Left(String),
}

/// Subdirectories of `/Library` a cask may own files in.
///
/// The whole of `/Library` used to be allowed, which includes keychains, TCC
/// state and other system-critical stores. Removal is limited to the
/// directories casks actually install payloads into.
const SYSTEM_REMOVAL_SUBDIRS: &[&str] = &[
    "Application Support",
    "Audio/Plug-Ins",
    "Caches",
    "ColorSync/Profiles",
    "Extensions",
    "Frameworks",
    "Internet Plug-Ins",
    "LaunchAgents",
    "LaunchDaemons",
    "Logs",
    "Preferences",
    "PrivilegedHelperTools",
    "QuickLook",
    "Receipts",
    "ScriptingAdditions",
    "Spotlight",
];

/// Home-directory locations a cask may own files in.
///
/// `~/Library` as a whole is not allowed: it contains keychains, messages and
/// other user data no cask has any business deleting.
const HOME_REMOVAL_SUBDIRS: &[&str] = &[
    "Library/Application Support",
    "Library/Caches",
    "Library/Containers",
    "Library/Group Containers",
    "Library/LaunchAgents",
    "Library/Logs",
    "Library/Preferences",
    "Library/Saved Application State",
    "Library/WebKit",
    "Applications",
    "bin",
    ".local/bin",
    ".local/share",
];

/// Roots from which stout is allowed to remove files during uninstall.
fn removal_roots(prefix: &Path) -> Vec<PathBuf> {
    let mut roots = vec![prefix.to_path_buf(), PathBuf::from("/Applications")];
    roots.extend(
        SYSTEM_REMOVAL_SUBDIRS
            .iter()
            .map(|sub| Path::new("/Library").join(sub)),
    );
    if let Some(home) = dirs::home_dir() {
        roots.extend(HOME_REMOVAL_SUBDIRS.iter().map(|sub| home.join(sub)));
    }
    roots
}

/// Check that `path` may be removed: inside a managed root, no `..`, and not
/// the managed root itself.
fn check_removable(path: &Path, prefix: &Path) -> std::result::Result<(), String> {
    // Refuse anything containing `..`: it could lexically appear to live under
    // a managed root while resolving elsewhere.
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("path contains '..'".to_string());
    }
    let Some(name) = path.file_name() else {
        return Err("path has no file name".to_string());
    };

    // Resolve the parent for real: a symlinked ancestor could otherwise make a
    // dangerous target appear to live under an allowlisted root. The final
    // component is deliberately not followed, so a symlink artifact removes the
    // link itself rather than its target.
    let parent = path.parent().unwrap_or_else(|| Path::new("/"));
    let parent_real =
        std::fs::canonicalize(parent).unwrap_or_else(|_| crate::normalize_lexical(parent));
    let candidate = parent_real.join(name);

    let allowed = removal_roots(prefix).iter().any(|root| {
        let root_real =
            std::fs::canonicalize(root).unwrap_or_else(|_| crate::normalize_lexical(root));
        candidate.starts_with(&root_real) && candidate != root_real
    });
    if !allowed {
        return Err("outside managed locations".to_string());
    }
    Ok(())
}

/// Whether a removal target is vouched for by this cask's definition.
///
/// The install metadata is user-writable, so only paths inside stout's prefix,
/// paths derived from the definition, or (for PKG casks) bundles under the app
/// directory may be removed. This is also what gates `sudo` escalation.
fn is_proven_removal_path(
    path: &Path,
    prefix: &Path,
    appdir: &Path,
    trusted: &HashSet<PathBuf>,
    has_pkg_artifact: bool,
) -> bool {
    path.starts_with(prefix)
        || trusted.contains(path)
        || (has_pkg_artifact && path.starts_with(appdir))
}

/// Remove a file or directory only if it lives strictly inside a managed root.
///
/// A refused path is reported, never silently dropped: printing success while
/// the application is still installed is the bug this function exists to
/// prevent.
fn remove_path_safely(path: &Path, prefix: &Path, allow_sudo: bool) -> Removal {
    // Check containment before touching the filesystem: a refused path must not
    // even be stat'ed, and the reason must survive the path being absent.
    if let Err(reason) = check_removable(path, prefix) {
        return Removal::Left(reason);
    }

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Removal::Missing,
        Err(e) => {
            return Removal::Left(format!("cannot stat: {}", e));
        }
    };

    remove_tree(path, &metadata, allow_sudo)
}

/// Delete `path`, escalating to `sudo` when the filesystem refuses.
///
/// PKG payloads land in root-owned locations (`/Library/Application Support`,
/// `/Library/Logs`, ...), so a plain `remove_dir_all` fails there.
///
/// `allow_sudo` is derived from the cask definition: a path recorded in the
/// user-writable install metadata but not vouched for by that definition is
/// never removed as root.
fn remove_tree(path: &Path, metadata: &std::fs::Metadata, allow_sudo: bool) -> Removal {
    let result = if metadata.file_type().is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };

    match result {
        Ok(()) => {
            debug!("Removed {}", path.display());
            Removal::Removed
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            if !allow_sudo {
                return Removal::Left(
                    "permission denied; refusing to sudo-remove a path not proven \
                     installed by this cask"
                        .to_string(),
                );
            }
            if !confirm_sudo_removal(path) {
                return Removal::Left(
                    "removal needs root privileges and was not confirmed".to_string(),
                );
            }
            match sudo_remove(path) {
                Ok(()) => {
                    debug!("Removed {} (sudo)", path.display());
                    Removal::Removed
                }
                Err(reason) => Removal::Left(reason),
            }
        }
        Err(e) => Removal::Left(format!("cannot remove: {}", e)),
    }
}

/// Ask before removing a path as root.
///
/// Any path outside the stout prefix is presented explicitly: a cask
/// definition or tampered install metadata must not be able to turn a plain
/// `stout uninstall` into a silent `sudo rm -rf`.
fn confirm_sudo_removal(path: &Path) -> bool {
    use std::io::{BufRead, IsTerminal, Write};

    if !std::io::stdin().is_terminal() {
        return false;
    }
    eprint!("Remove {} as root? [y/N] ", path.display());
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().lock().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// `sudo rm -rf -- <path>`, used only after a permission-denied failure.
fn sudo_remove(path: &Path) -> std::result::Result<(), String> {
    let status = stout_util::tool_command("sudo")
        .args(["rm", "-rf", "--"])
        .arg(path)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .status()
        .map_err(|e| format!("failed to run sudo: {}", e))?;
    if status.success() {
        Ok(())
    } else {
        Err("removal needs root privileges (sudo failed or was cancelled)".to_string())
    }
}

/// Move `path` to the Trash. Never falls back to permanent deletion: when the
/// Trash is unavailable the path is reported as left in place so the caller
/// does not believe it was trashed.
fn trash_path(path: &Path, prefix: &Path) -> Removal {
    if let Err(reason) = check_removable(path, prefix) {
        return Removal::Left(reason);
    }
    if !path.exists() {
        return Removal::Missing;
    }

    let Some(home) = dirs::home_dir() else {
        return Removal::Left("cannot locate the home directory for the Trash".to_string());
    };

    // macOS uses `~/.Trash`; elsewhere follow the XDG spec and keep the
    // `.trashinfo` metadata that file managers and `gio trash --list` read.
    #[cfg(target_os = "macos")]
    let (trash, write_info) = (home.join(".Trash"), false);
    #[cfg(not(target_os = "macos"))]
    let (trash, write_info) = {
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local").join("share"));
        (data_home.join("Trash").join("files"), true)
    };

    // `path` already passed the containment check, so moving it into the
    // unmanaged Trash directory is safe.
    if path.starts_with(&trash) {
        return Removal::Left("path is already in the Trash".to_string());
    }
    if let Err(e) = std::fs::create_dir_all(&trash) {
        return Removal::Left(format!("cannot create the Trash directory: {}", e));
    }
    let Some(name) = path.file_name() else {
        return Removal::Left("path has no file name".to_string());
    };

    let mut dest = trash.join(name);
    if dest.exists() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        dest = trash.join(format!("{} {}.trashed", name.to_string_lossy(), stamp));
    }

    let original = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());

    if let Err(e) = std::fs::rename(path, &dest) {
        return Removal::Left(format!("cannot move to the Trash: {}", e));
    }
    debug!("Moved {} to {}", path.display(), dest.display());

    if write_info {
        if let (Some(trash_root), Some(dest_name)) = (trash.parent(), dest.file_name()) {
            let info_dir = trash_root.join("info");
            let info_path = info_dir.join(format!("{}.trashinfo", dest_name.to_string_lossy()));
            let contents = format!(
                "[Trash Info]\nPath={}\nDeletionDate={}\n",
                original.display(),
                stout_state::now_rfc3339()
            );
            let written = std::fs::create_dir_all(&info_dir)
                .and_then(|()| std::fs::write(&info_path, contents));
            if let Err(e) = written {
                debug!("could not write {}: {}", info_path.display(), e);
            }
        }
    }

    Removal::Removed
}

/// Remove `path` only when it is an empty directory.
fn rmdir_path(path: &Path, prefix: &Path) -> Removal {
    if let Err(reason) = check_removable(path, prefix) {
        return Removal::Left(reason);
    }
    match std::fs::remove_dir(path) {
        Ok(()) => Removal::Removed,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Removal::Missing,
        Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
            Removal::Left("directory is not empty".to_string())
        }
        Err(e) => Removal::Left(format!("cannot remove directory: {}", e)),
    }
}

/// Uninstall a cask, honoring the `uninstall` stanza and every recorded path.
pub async fn uninstall_cask(
    token: &str,
    paths: &stout_state::Paths,
    zap: bool,
    definition: Option<&Cask>,
) -> Result<UninstallReport> {
    let installed_casks = InstalledCasks::load(paths)?;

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

    let appdir = PathBuf::from("/Applications");
    let directives = match definition {
        Some(cask) => uninstall_directives(cask, &paths.prefix, &appdir),
        None => UninstallDirectives::default(),
    };

    // Build the set of paths the cask definition proves it owns. The recorded
    // metadata lives in a user-writable `stout-install.json`, so it must not be
    // able to direct removals at locations the definition does not vouch for.
    let derived_artifacts = definition
        .map(|cask| derive_installed_artifacts_for_uninstall(cask, &paths.prefix, &appdir))
        .unwrap_or_default();
    let has_pkg_artifact = definition
        .map(|cask| {
            cask.artifacts
                .iter()
                .any(|artifact| artifact.artifact_type == "pkg")
        })
        .unwrap_or(false);
    let mut trusted: HashSet<PathBuf> = derived_artifacts
        .iter()
        .map(|artifact| artifact.installed_path.clone())
        .collect();
    // Only paths recorded at install time are provenance for a `sudo` removal.
    // The live cask definition is deliberately excluded: a compromised tap can
    // rewrite its `uninstall:` stanza after the fact.
    trusted.extend(
        installed
            .artifacts
            .iter()
            .filter(|artifact| artifact.artifact_type == "uninstall")
            .map(|artifact| artifact.installed_path.clone()),
    );
    if let Some(cask) = definition {
        trusted.extend(
            collect_zap_artifacts(cask)
                .into_iter()
                .map(|artifact| artifact.installed_path),
        );
    }
    // PKG casks often declare no `app` artifact; the concrete bundle names are
    // discovered from the app directory at install time. Trust appdir entries
    // for those casks, since the definition proves a PKG payload was installed.
    let is_trusted = |path: &Path| {
        is_proven_removal_path(path, &paths.prefix, &appdir, &trusted, has_pkg_artifact)
    };

    let mut report = UninstallReport {
        skipped: directives.skipped.clone(),
        ..UninstallReport::default()
    };

    // Prefer the provenance recorded at install time. When there is none
    // (for example a cask installed by Homebrew), derive the paths from the
    // cask definition instead. This is what `brew uninstall --cask` does.
    let mut artifacts = installed.artifacts.clone();
    let mut primary_path = installed.artifact_path.clone();

    let has_install_artifacts = artifacts
        .iter()
        .any(|artifact| artifact.artifact_type != "zap");
    if !has_install_artifacts {
        if !derived_artifacts.is_empty() {
            primary_path = derived_artifacts[0].installed_path.clone();
            artifacts.extend(derived_artifacts.iter().cloned());
        }
    }

    // Quit the app and unload launch daemons before touching their files:
    // deleting a running bundle leaves the process with unlinked code.
    // Validation against the installed artifacts keeps a crafted `launchctl`
    // stanza from stopping arbitrary system services as root.
    run_quit_directives(&directives, &artifacts);

    // Older metadata may not record zap targets; derive them on demand.
    if zap && !artifacts.iter().any(|a| a.artifact_type == "zap") {
        if let Some(cask) = definition {
            artifacts.extend(collect_zap_artifacts(cask));
        }
    }

    // Collect every recorded path, plus the primary artifact path. Zap paths
    // (preferences/caches) are only touched when `zap` is requested. Paths that
    // already existed and were left untouched during install (`preexisting`)
    // are never removed: stout did not create them.
    let mut preexisting: Vec<PathBuf> = Vec::new();
    let mut targets: Vec<PathBuf> = Vec::new();
    let mut zap_count = 0usize;
    for artifact in &artifacts {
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
            let path = &artifact.installed_path;
            if is_trusted(path) {
                targets.push(path.clone());
            } else {
                // The metadata file is user-writable; never let it remove a
                // path the cask definition does not vouch for.
                report.left_behind.push((
                    path.clone(),
                    "not verified against cask definition".to_string(),
                ));
            }
        }
    }

    // The primary path is only meaningful when something was recorded for it.
    // A PKG cask with no matching `app` artifact used to record `appdir` here,
    // which then looked like an attempt to delete all of `/Applications`.
    if !preexisting.contains(&primary_path)
        && !primary_path.as_os_str().is_empty()
        && check_removable(&primary_path, &paths.prefix).is_ok()
        && is_trusted(&primary_path)
    {
        targets.push(primary_path.clone());
    }

    // `delete` paths from the uninstall stanza are only honoured when the
    // install recorded that this cask created them. The stanza itself is not
    // provenance: a third-party or compromised tap can add new paths to an
    // already-installed cask's definition.

    // De-duplicate while preserving order.
    targets.sort();
    targets.dedup();

    for target in targets {
        let allow_sudo = is_trusted(&target);
        let outcome = remove_path_safely(&target, &paths.prefix, allow_sudo);
        record(&mut report, target, outcome);
    }
    for target in &directives.trash {
        record(
            &mut report,
            target.clone(),
            trash_path(target, &paths.prefix),
        );
    }
    for target in &directives.rmdir {
        record(
            &mut report,
            target.clone(),
            rmdir_path(target, &paths.prefix),
        );
    }

    forget_receipts(&installed.pkg_receipts, &directives.pkgutil, &mut report);

    // Remove the Caskroom entry (including our metadata) *before* the state
    // update: the Caskroom is the source of truth, so if this fails we must
    // abort while the cask is still recorded as installed rather than report
    // success and leave the entry to be resurrected by the next `load`.
    //
    // A failure of the state update afterwards is self-healing: the Caskroom
    // entry is gone, so reconcile-on-load drops the stale cache entry instead
    // of reviving it.
    stout_state::caskroom::unregister_cask_from_caskroom(&paths.prefix, &key, &installed.version)
        .map_err(|e| {
        Error::UninstallFailed(format!("failed to remove {} from the Caskroom: {}", key, e))
    })?;

    // Remove from state under the lock, re-reading first so concurrent cask
    // state changes are preserved.
    InstalledCasks::update_async(paths, |state| {
        state.remove(&key);
    })
    .await?;

    if zap {
        debug!(
            "Zapped {} ({} associated preference/cache path(s) recorded)",
            token, zap_count
        );
    }

    debug!(
        "Uninstalled {} ({} path(s) removed, {} left in place)",
        token,
        report.removed.len(),
        report.left_behind.len()
    );
    Ok(report)
}

fn record(report: &mut UninstallReport, path: PathBuf, outcome: Removal) {
    match outcome {
        Removal::Removed => report.removed.push(path),
        Removal::Missing => report.missing.push(path),
        Removal::Left(reason) => report.left_behind.push((path, reason)),
    }
}

/// Run `quit` and `launchctl` directives. Both are best effort: the app may
/// not be running, and the service may not be loaded.
fn run_quit_directives(
    directives: &UninstallDirectives,
    installed_artifacts: &[InstalledArtifact],
) {
    #[cfg(target_os = "macos")]
    {
        for app in &directives.quit {
            if let Err(reason) = quit_application(app) {
                debug!("Could not quit {}: {}", app, reason);
            }
        }
        for label in &directives.launchctl {
            // A crafted cask could name any label; only unload a service whose
            // plist this cask actually installed.
            if validate_launchctl_label(label).is_err()
                || !launchctl_label_is_installed(label, installed_artifacts)
            {
                warn!(
                    "Refusing to unload launchd service {} that this cask did not install",
                    label
                );
                continue;
            }
            if let Err(reason) = unload_service(label) {
                debug!("Could not unload launchd service {}: {}", label, reason);
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (directives, installed_artifacts);
    }
}

/// Whether a `launchctl` label corresponds to a plist recorded as an artifact
/// of this cask.
#[cfg(target_os = "macos")]
fn launchctl_label_is_installed(label: &str, artifacts: &[InstalledArtifact]) -> bool {
    let plist = format!("{}.plist", label.trim());
    artifacts.iter().any(|artifact| {
        artifact
            .installed_path
            .file_name()
            .map(|name| name == std::ffi::OsStr::new(&plist))
            .unwrap_or(false)
    })
}

/// launchd labels are reverse-DNS identifiers. Reject anything that could be
/// interpreted as a path or a different domain (e.g. `system/foo`).
#[cfg(target_os = "macos")]
fn validate_launchctl_label(label: &str) -> std::result::Result<(), String> {
    let label = label.trim();
    if label.is_empty()
        || label.len() > 255
        || !label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err("invalid launchctl label".to_string());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn quit_application(spec: &str) -> std::result::Result<(), String> {
    let spec = spec.trim();
    if spec.is_empty() || spec.contains('\0') {
        return Err("invalid application name".to_string());
    }
    let script = format!("tell application \"{}\" to quit", spec.replace('"', ""));
    let output = stout_util::tool_command("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

#[cfg(target_os = "macos")]
fn unload_service(label: &str) -> std::result::Result<(), String> {
    validate_launchctl_label(label)?;
    let label = label.trim();
    let launchctl = stout_util::trusted_tool_path("launchctl")
        .unwrap_or_else(|| PathBuf::from("/bin/launchctl"));
    let status = stout_util::tool_command("sudo")
        .arg(launchctl)
        .args(["bootout", &format!("system/{}", label)])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .status()
        .map_err(|e| format!("failed to run launchctl: {}", e))?;
    if status.success() {
        Ok(())
    } else {
        Err("launchctl bootout failed".to_string())
    }
}

/// Forget the PKG receipts recorded at install time plus any the stanza names.
fn forget_receipts(recorded: &[String], declared: &[String], report: &mut UninstallReport) {
    // The `uninstall` stanza is metadata from a possibly untrusted cask. Only
    // forget receipts that stout itself recorded at install time; honoring
    // arbitrary declared ids as root would let a cask erase unrelated receipt
    // state (e.g. `com.apple.pkg.CLTools_Executables`).
    for id in declared {
        if !recorded.contains(id) {
            debug!("Not forgetting unrecorded pkgutil receipt {}", id);
        }
    }
    let ids = recorded.to_vec();
    if ids.is_empty() {
        return;
    }

    #[cfg(target_os = "macos")]
    {
        let installed = pkgutil_receipts();
        for id in ids {
            match &installed {
                // Only forget receipts that actually exist: `pkgutil --forget`
                // on an unknown id is noise, not a failure.
                Some(known) if !known.contains(&id) => {
                    debug!("No pkgutil receipt for {}", id);
                }
                _ => match forget_receipt(&id) {
                    Ok(()) => report.forgotten_receipts.push(id),
                    Err(reason) => report.failed_receipts.push((id, reason)),
                },
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (report, ids);
    }
}

/// Receipt ids registered with the system, or `None` when `pkgutil` fails.
#[cfg(target_os = "macos")]
pub(crate) fn pkgutil_receipts() -> Option<std::collections::HashSet<String>> {
    let output = stout_util::tool_command("pkgutil")
        .arg("--pkgs")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

#[cfg(target_os = "macos")]
fn forget_receipt(id: &str) -> std::result::Result<(), String> {
    if id.is_empty() || id.contains(char::is_whitespace) || id.contains('\0') {
        return Err("invalid receipt id".to_string());
    }
    let pkgutil = stout_util::trusted_tool_path("pkgutil")
        .unwrap_or_else(|| PathBuf::from("/usr/sbin/pkgutil"));
    let output = stout_util::tool_command("sudo")
        .arg(pkgutil)
        .args(["--forget", id])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .output()
        .map_err(|e| format!("failed to run pkgutil: {}", e))?;
    if output.status.success() {
        Ok(())
    } else {
        Err("pkgutil --forget failed (sudo denied?)".to_string())
    }
}

/// Resolve the zap (preferences/caches) paths declared by a cask.
///
/// Supports the normalized artifact form `{ "type": "zap", ... }` where paths
/// appear either as the artifact `source` or under `trash`/`delete`/`rmdir`
/// keys in the stanza.
pub(crate) fn collect_zap_artifacts(cask: &Cask) -> Vec<InstalledArtifact> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;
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

    #[test]
    fn forget_receipts_ignores_declared_ids() {
        let mut report = UninstallReport::default();
        forget_receipts(
            &[],
            &["com.apple.pkg.CLTools_Executables".to_string()],
            &mut report,
        );
        assert!(report.forgotten_receipts.is_empty());
        assert!(report.failed_receipts.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launchctl_label_requires_a_recorded_plist() {
        let installed = vec![InstalledArtifact {
            artifact_type: "artifact".to_string(),
            source: "com.example.daemon.plist".to_string(),
            installed_path: PathBuf::from("/Library/LaunchDaemons/com.example.daemon.plist"),
            preexisting: false,
        }];
        assert!(launchctl_label_is_installed(
            "com.example.daemon",
            &installed
        ));
        assert!(!launchctl_label_is_installed(
            "com.apple.pkg.CLTools_Executables",
            &installed
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launchctl_labels_reject_domains_and_paths() {
        assert!(validate_launchctl_label("com.example.daemon").is_ok());
        assert!(validate_launchctl_label("system/com.example").is_err());
        assert!(validate_launchctl_label("com.example service").is_err());
        assert!(validate_launchctl_label("").is_err());
    }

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
    fn proven_removal_path_rejects_planted_metadata_targets() {
        let prefix = Path::new("/opt/homebrew");
        let appdir = Path::new("/Applications");
        let mut trusted = HashSet::new();
        trusted.insert(PathBuf::from("/Applications/Firefox.app"));

        // Derived app path: proven.
        assert!(is_proven_removal_path(
            Path::new("/Applications/Firefox.app"),
            prefix,
            appdir,
            &trusted,
            false
        ));
        // Anything stout owns under the prefix: proven.
        assert!(is_proven_removal_path(
            Path::new("/opt/homebrew/bin/jq"),
            prefix,
            appdir,
            &trusted,
            false
        ));
        // A root-owned location planted in user-writable metadata: never.
        assert!(!is_proven_removal_path(
            Path::new("/Library/LaunchDaemons/com.evil.plist"),
            prefix,
            appdir,
            &trusted,
            false
        ));
        // A PKG cask may install bundles into the app directory...
        assert!(is_proven_removal_path(
            Path::new("/Applications/Microsoft Teams.app"),
            prefix,
            appdir,
            &trusted,
            true
        ));
        // ...but still not arbitrary /Library payloads from metadata.
        assert!(!is_proven_removal_path(
            Path::new("/Library/LaunchDaemons/com.evil.plist"),
            prefix,
            appdir,
            &trusted,
            true
        ));
    }

    #[test]
    fn removal_roots_are_enumerated() {
        let prefix = Path::new("/opt/homebrew");

        // Broad directories that contain user or system secrets are not roots.
        assert!(check_removable(Path::new("/Library/Keychains/login.keychain"), prefix).is_err());
        assert!(check_removable(Path::new("/Library"), prefix).is_err());
        // Enumerated payload directories still work.
        assert!(check_removable(Path::new("/Library/Logs/Microsoft/Teams"), prefix).is_ok());
        assert!(check_removable(Path::new("/Applications/Foo.app"), prefix).is_ok());

        if let Some(home) = dirs::home_dir() {
            assert!(
                check_removable(&home.join("Library/Keychains/login.keychain"), prefix).is_err()
            );
            assert!(check_removable(&home.join("Library/Caches/Foo"), prefix).is_ok());
            assert!(check_removable(&home.join(".ssh/id_ed25519"), prefix).is_err());
        }
    }

    #[test]
    fn remove_path_safely_refuses_unmanaged_locations() {
        // A path outside every managed root must not be touched.
        assert!(matches!(
            remove_path_safely(
                Path::new("/definitely/not/managed"),
                Path::new("/opt/homebrew"),
                false
            ),
            Removal::Left(_)
        ));
        // Managed roots themselves must not be removed.
        assert!(matches!(
            remove_path_safely(
                Path::new("/Applications"),
                Path::new("/opt/homebrew"),
                false
            ),
            Removal::Left(_)
        ));
        // A missing path is not an error.
        assert!(matches!(
            remove_path_safely(
                Path::new("/Applications/Definitely Not Installed.app"),
                Path::new("/opt/homebrew"),
                false
            ),
            Removal::Missing
        ));
    }

    #[test]
    fn directives_cover_pkg_cask_stanza() {
        // Shape of the real microsoft-teams stanza.
        let artifacts = vec![CaskArtifact {
            artifact_type: "uninstall".to_string(),
            source: None,
            stanza: Some(vec![serde_json::json!({
                "delete": [
                    "/Applications/Microsoft Teams.app",
                    "/Library/Logs/Microsoft/Teams"
                ],
                "launchctl": "com.microsoft.teams.TeamsUpdaterDaemon",
                "pkgutil": ["com.microsoft.MSTeamsAudioDevice", "com.microsoft.teams2"],
                "quit": "com.microsoft.autoupdate2"
            })]),
        }];

        let directives = uninstall_directives(
            &cask(artifacts),
            Path::new("/opt/homebrew"),
            Path::new("/Applications"),
        );

        assert_eq!(directives.delete.len(), 2);
        assert_eq!(
            directives.delete[0],
            PathBuf::from("/Applications/Microsoft Teams.app")
        );
        assert_eq!(directives.pkgutil.len(), 2);
        assert_eq!(
            directives.quit,
            vec!["com.microsoft.autoupdate2".to_string()]
        );
        assert_eq!(
            directives.launchctl,
            vec!["com.microsoft.teams.TeamsUpdaterDaemon".to_string()]
        );
        assert!(directives.skipped.is_empty());
    }

    #[test]
    fn directive_paths_expand_variables() {
        let home = dirs::home_dir().expect("home dir");
        let expanded = expand_directive_path(
            "$HOME/Library/Application Support/Foo",
            Path::new("/opt/homebrew"),
            Path::new("/Applications"),
        )
        .expect("expands");
        assert_eq!(expanded, home.join("Library/Application Support/Foo"));

        let appdir = expand_directive_path(
            "#{appdir}/Foo.app",
            Path::new("/opt/homebrew"),
            Path::new("/Applications"),
        )
        .expect("expands");
        assert_eq!(appdir, PathBuf::from("/Applications/Foo.app"));

        // Unresolvable Ruby interpolation and globs are reported, not guessed.
        assert!(expand_directive_path(
            "/Applications/#{app}.app",
            Path::new("/opt/homebrew"),
            Path::new("/Applications")
        )
        .is_err());
        assert!(expand_directive_path(
            "$HOME/Library/*.plist",
            Path::new("/opt/homebrew"),
            Path::new("/Applications")
        )
        .is_err());
        assert!(expand_directive_path(
            "relative/path",
            Path::new("/opt/homebrew"),
            Path::new("/Applications")
        )
        .is_err());
    }

    #[test]
    fn unsupported_directives_are_reported_not_executed() {
        let artifacts = vec![CaskArtifact {
            artifact_type: "uninstall".to_string(),
            source: None,
            stanza: Some(vec![serde_json::json!({
                "script": "sudo rm -rf /",
                "signal": ["TERM", 1234]
            })]),
        }];

        let directives = uninstall_directives(
            &cask(artifacts),
            Path::new("/opt/homebrew"),
            Path::new("/Applications"),
        );
        assert_eq!(directives.skipped.len(), 2);
        assert!(directives.delete.is_empty());
    }
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn uninstall_derives_paths_for_a_cask_without_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = stout_state::Paths::new(tmp.path().join("stout"), tmp.path().join("prefix"));
        let token = "stout-test-nonexistent";

        // Simulate a cask installed outside stout: Caskroom entry, no metadata.
        std::fs::create_dir_all(
            stout_state::caskroom::caskroom_path(&paths.prefix)
                .join(token)
                .join("1.0"),
        )
        .unwrap();
        std::fs::create_dir_all(paths.prefix.join("bin")).unwrap();
        let binary = paths.prefix.join("bin").join(token);
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();

        let mut definition = cask(vec![artifact("binary", token)]);
        definition.token = token.to_string();

        uninstall_cask(token, &paths, false, Some(&definition))
            .await
            .unwrap();

        assert!(!binary.exists(), "derived binary path should be removed");
        assert!(
            !stout_state::caskroom::caskroom_path(&paths.prefix)
                .join(token)
                .exists(),
            "Caskroom entry should be removed"
        );
        assert!(!InstalledCasks::load(&paths).unwrap().is_installed(token));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn uninstall_fails_when_the_caskroom_entry_cannot_be_removed() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let paths = stout_state::Paths::new(tmp.path().join("stout"), tmp.path().join("prefix"));
        let token = "stout-test-locked";

        let token_dir = stout_state::caskroom::caskroom_path(&paths.prefix).join(token);
        std::fs::create_dir_all(token_dir.join("1.0")).unwrap();
        std::fs::create_dir_all(paths.prefix.join("bin")).unwrap();
        let binary = paths.prefix.join("bin").join(token);
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();

        // A cask is only "installed" while its Caskroom entry exists, so make
        // that entry impossible to remove.
        std::fs::set_permissions(&token_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let mut definition = cask(vec![artifact("binary", token)]);
        definition.token = token.to_string();

        let err = uninstall_cask(token, &paths, false, Some(&definition))
            .await
            .expect_err("a failed Caskroom removal must not report success");
        assert!(
            err.to_string().contains("Caskroom"),
            "unexpected error: {err}"
        );

        // The failure must not have been recorded as a successful uninstall:
        // the cask is still installed, so it can be retried.
        std::fs::set_permissions(&token_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(InstalledCasks::load(&paths).unwrap().is_installed(token));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn uninstall_removes_recorded_delete_paths_not_live_definition_ones() {
        use crate::state::InstalledCask;

        let tmp = tempfile::tempdir().unwrap();
        let paths = stout_state::Paths::new(tmp.path().join("stout"), tmp.path().join("prefix"));
        let token = "stout-test-pkg";

        // Simulate an installed PKG cask: Caskroom entry, payload in the prefix.
        std::fs::create_dir_all(
            stout_state::caskroom::caskroom_path(&paths.prefix)
                .join(token)
                .join("1.0"),
        )
        .unwrap();
        let payload = paths
            .prefix
            .join("Library/Application Support/Teams/TeamsUpdaterDaemon");
        std::fs::create_dir_all(payload.parent().unwrap()).unwrap();
        std::fs::write(&payload, b"payload").unwrap();

        // A path the live definition names, but that install never recorded.
        let unrecorded = paths
            .prefix
            .join("Library/Application Support/Teams/Injected");
        std::fs::write(&unrecorded, b"attacker").unwrap();

        // Provenance recorded at install time: only `payload` was created.
        InstalledCasks::update(&paths, |state| {
            state.add(
                token,
                InstalledCask {
                    version: "1.0".to_string(),
                    installed_at: "0".to_string(),
                    artifact_path: payload.clone(),
                    auto_updates: false,
                    artifacts: vec![InstalledArtifact {
                        artifact_type: "uninstall".to_string(),
                        source: String::new(),
                        installed_path: payload.clone(),
                        preexisting: false,
                    }],
                    pkg_receipts: vec![],
                },
            );
        })
        .unwrap();

        let definition = cask(vec![
            artifact("pkg", "Teams.pkg"),
            CaskArtifact {
                artifact_type: "uninstall".to_string(),
                source: None,
                stanza: Some(vec![serde_json::json!({
                    "delete": [
                        payload.to_string_lossy().to_string(),
                        unrecorded.to_string_lossy().to_string(),
                    ],
                    "pkgutil": ["com.example.teams.definitely.not.installed"],
                })]),
            },
        ]);

        let report = uninstall_cask(token, &paths, false, Some(&definition))
            .await
            .unwrap();

        assert!(!payload.exists(), "recorded delete path should be removed");
        assert!(report.removed.contains(&payload));
        assert!(
            unrecorded.exists(),
            "a delete path added after install must not be removed"
        );
        // The receipt does not exist on this machine, so forgetting it is a
        // no-op rather than a failure (and never asks for sudo).
        assert!(report.failed_receipts.is_empty());
        assert!(!InstalledCasks::load(&paths).unwrap().is_installed(token));
    }
}
