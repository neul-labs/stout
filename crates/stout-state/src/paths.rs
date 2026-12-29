//! Path management

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// True when `s` is usable as a single path component beneath a trusted root.
pub fn is_safe_component(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
        && !Path::new(s).is_absolute()
}

/// Map a state key to the Cellar directory name it is installed under.
///
/// Tap formulae are tracked in state under their tap-qualified name
/// (`user/tap/wget`) but installed into `Cellar/<basename>`, mirroring the
/// `state_keys_for` matching in `InstalledPackages`. Bare names are returned
/// unchanged.
pub fn cellar_dir_name(state_name: &str) -> &str {
    state_name
        .rsplit_once('/')
        .map_or(state_name, |(_, base)| base)
}

/// True when `path` is strictly inside `root` and contains no `.`/`..`
/// components. A path equal to `root` is rejected so recursive operations can
/// never be pointed at an entire shared directory.
fn is_strictly_inside(path: &Path, root: &Path) -> bool {
    if !path.starts_with(root) || path == root {
        return false;
    }
    path.components()
        .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

/// True when any component of `path` below `root` is a symlink.
///
/// `is_strictly_inside` is lexical; this prevents a path that only looks
/// contained from resolving outside the trusted root through a symlinked
/// intermediate directory.
fn has_symlink_component(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return true;
    };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        if let Ok(meta) = std::fs::symlink_metadata(&current) {
            if meta.file_type().is_symlink() {
                return true;
            }
        }
    }
    false
}

/// Create `path` (and any missing parents) and make it owner-only.
///
/// Existing directories are tightened too, so state written by an older stout
/// build is not left world-readable.
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        // Create with owner-only mode directly: creating with the umask and
        // chmodding afterwards would leave the directory world-traversable
        // in between (and permanently, if the process died before the chmod).
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        // An existing directory left root-owned (for example by an earlier
        // `sudo stout` run) cannot be chmodded by its user. Leave it for
        // `fix_ownership_if_root` to report/fix instead of failing every
        // command before it gets that far.
        if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)) {
            if err.kind() != std::io::ErrorKind::PermissionDenied {
                return Err(err);
            }
        }
    }
    Ok(())
}

/// Directories owned by root as a matter of OS policy. Their ownership is
/// expected and must never be "fixed", nor used to suggest a recursive chown.
#[cfg(unix)]
fn is_os_owned_root(path: &Path) -> bool {
    const OS_ROOTS: &[&str] = &[
        "/",
        "/Applications",
        "/Applications/Utilities",
        "/Library",
        "/System",
        "/usr",
        "/bin",
        "/sbin",
        "/private",
        "/var",
        "/opt/homebrew",
    ];
    OS_ROOTS.iter().any(|root| path == Path::new(root))
}

/// Standard paths for stout
#[derive(Debug, Clone)]
pub struct Paths {
    /// stout config and cache directory (~/.stout)
    pub stout_dir: PathBuf,
    /// Homebrew prefix (/opt/homebrew or /usr/local)
    pub prefix: PathBuf,
    /// Cellar directory
    pub cellar: PathBuf,
}

impl Paths {
    /// Create paths with custom locations
    pub fn new(stout_dir: PathBuf, prefix: PathBuf) -> Self {
        let cellar = prefix.join("Cellar");
        Self {
            stout_dir,
            prefix,
            cellar,
        }
    }

    /// Config file path
    pub fn config_file(&self) -> PathBuf {
        self.stout_dir.join("config.toml")
    }

    /// Index database path
    pub fn index_db(&self) -> PathBuf {
        self.stout_dir.join("index.db")
    }

    /// Manifest file path
    pub fn manifest(&self) -> PathBuf {
        self.stout_dir.join("manifest.json")
    }

    /// Installed packages file
    pub fn installed_file(&self) -> PathBuf {
        self.stout_dir.join("state").join("installed.toml")
    }

    /// Target path for the prefix-wide mutation lock.
    ///
    /// Destructive install/uninstall work happens in the Cellar (under
    /// `prefix`), while the per-file state locks only cover the load ->
    /// mutate -> write of a single TOML file. Commands that change the prefix
    /// therefore take this lock for their whole run, so two processes cannot
    /// interleave keg extraction, linking and removal. The `.lock` file lives
    /// in the prefix (not `stout_dir`) so users sharing a prefix with separate
    /// state directories are still serialised.
    pub fn operation_lock(&self) -> PathBuf {
        self.prefix.join(".stout-operation")
    }

    /// Package history file
    pub fn history_file(&self) -> PathBuf {
        self.stout_dir.join("state").join("history.json")
    }

    /// Formula cache directory.
    ///
    /// Must match `IndexSync`'s cache layout (`<stout_dir>/formulas`); the
    /// accessor previously pointed at an unused `<stout_dir>/cache/formulas`.
    pub fn formula_cache(&self) -> PathBuf {
        self.stout_dir.join("formulas")
    }

    /// Download cache directory.
    ///
    /// Must match `DownloadCache::downloads_dir()` for a cache rooted at
    /// `stout_dir` (`<stout_dir>/downloads`).
    pub fn download_cache(&self) -> PathBuf {
        self.stout_dir.join("downloads")
    }

    /// Ensure all directories exist.
    ///
    /// The stout directory and its `state` subdirectory are made owner-only
    /// (0700): `config.toml` and `taps.toml` hold trusted keys and tap URLs
    /// that may embed access tokens. Cache directories stay traversable so
    /// they can be shared (for example as a mirror source).
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        create_private_dir(&self.stout_dir)?;
        create_private_dir(&self.stout_dir.join("state"))?;
        std::fs::create_dir_all(self.formula_cache())?;
        std::fs::create_dir_all(self.download_cache())?;
        #[cfg(unix)]
        self.fix_ownership_if_root();
        Ok(())
    }

    /// All paths stout manages for a user: the state directory, plus every
    /// formula Cellar path and cask artifact path currently recorded as installed.
    ///
    /// Used by `fix_ownership_if_root` so that files accidentally created as
    /// root by a `sudo stout` run can be returned to the owning user.
    pub(crate) fn managed_paths(&self) -> Vec<PathBuf> {
        let mut paths = vec![self.stout_dir.clone()];

        // Formula installs live in the Cellar, keyed by package/version in state
        if let Ok(installed) = crate::installed::InstalledPackages::load(self) {
            for (name, pkg) in installed.iter() {
                // Names/versions come from mutable state. Never turn a crafted
                // `../..` or absolute value into a recursive chown target.
                // Tap-qualified keys map to their basename Cellar directory.
                let name = cellar_dir_name(name);
                if !is_safe_component(name) || !is_safe_component(&pkg.version) {
                    continue;
                }
                // Use the composed bare-version+revision name so rehydrated
                // (`_N`) kegs are found rather than a nonexistent bare path.
                let version = crate::installed_version_string(&pkg.version, pkg.revision);
                if !is_safe_component(&version) {
                    continue;
                }
                if let Ok(path) = self.package_path(name, &version) {
                    if !has_symlink_component(&self.cellar, &path) {
                        paths.push(path);
                    }
                }
            }
        }

        // Cask artifacts are recorded in casks.json with an artifact_path.
        // Only accept paths that are *inside* a directory stout legitimately
        // owns. `casks.json` is user-writable, so accepting broad roots such as
        // `$HOME` or `/Applications` lets a crafted entry turn the automatic
        // root `chown -R` below into a way to take ownership of arbitrary
        // root-owned apps. System-wide cask apps are therefore never chowned
        // automatically.
        let allowed_roots: Vec<PathBuf> = [Some(self.prefix.clone()), Some(self.stout_dir.clone())]
            .into_iter()
            .flatten()
            .collect();

        let casks_file = self.stout_dir.join("casks.json");
        if let Ok(contents) = std::fs::read_to_string(&casks_file) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents) {
                if let Some(casks) = value.get("casks").and_then(|c| c.as_object()) {
                    for cask in casks.values() {
                        if let Some(artifact) = cask.get("artifact_path").and_then(|p| p.as_str()) {
                            let artifact = PathBuf::from(artifact);
                            if artifact.is_absolute()
                                && allowed_roots.iter().any(|root| {
                                    is_strictly_inside(&artifact, root)
                                        && !has_symlink_component(root, &artifact)
                                })
                            {
                                paths.push(artifact);
                            }
                        }
                    }
                }
            }
        }

        paths
    }

    /// Paths stout manages that are owned by root (and so unusable by the
    /// current user), deduplicated and with OS-owned roots filtered out.
    ///
    /// `/Applications` and similar directories are root-owned by design on
    /// macOS, so they are never reported; only the individual artifacts stout
    /// recorded inside them are.
    #[cfg(unix)]
    pub fn root_owned_paths(&self) -> Vec<PathBuf> {
        use std::collections::HashSet;

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for path in self.managed_paths() {
            // Only absolute paths can be safely passed to `chown` (a relative
            // one could begin with `-`, and BSD chown has no `--`).
            if !path.is_absolute() || is_os_owned_root(&path) {
                continue;
            }
            let owned_by_root = match std::fs::symlink_metadata(&path) {
                // Never dereference a symlink target for a recursive chown.
                Ok(meta) if meta.file_type().is_symlink() => false,
                Ok(meta) => meta.uid() == 0,
                Err(_) => false,
            };
            if owned_by_root && seen.insert(path.clone()) {
                out.push(path);
            }
        }
        out
    }

    /// If stout-created paths are owned by root, fix ownership.
    ///
    /// When running stout via sudo, its state files (~/.stout/) and anything
    /// installed during that run (Cellar formulas, cask apps in /Applications)
    /// become root-owned. Later runs without sudo then hit permission errors.
    /// This detects that case, and either auto-fixes (if still root via sudo)
    /// or warns, covering every path stout records as installed.
    #[cfg(unix)]
    fn fix_ownership_if_root(&self) {
        let root_owned = self.root_owned_paths();

        if root_owned.is_empty() {
            return;
        }

        // Running as root — chown each root-owned path back to the original user
        if let (Ok(sudo_uid), Ok(sudo_gid)) = (std::env::var("SUDO_UID"), std::env::var("SUDO_GID"))
        {
            if let (Ok(uid), Ok(gid)) = (sudo_uid.parse::<u32>(), sudo_gid.parse::<u32>()) {
                if uid != 0 {
                    for path in &root_owned {
                        let status = stout_util::tool_command("chown")
                            .arg("-R")
                            .arg(format!("{}:{}", uid, gid))
                            .arg(path)
                            .output();
                        match status {
                            Ok(out) if out.status.success() => {
                                eprintln!("  Fixed ownership of {}", path.display());
                            }
                            Ok(out) => {
                                let stderr = String::from_utf8_lossy(&out.stderr);
                                eprintln!(
                                    "warning: failed to fix ownership of {}: {}",
                                    path.display(),
                                    stderr.trim()
                                );
                            }
                            Err(e) => {
                                eprintln!(
                                    "warning: failed to run chown for {}: {}",
                                    path.display(),
                                    e
                                );
                            }
                        }
                    }
                    return;
                }
            }
        }

        // Paths are root-owned but we're not root via sudo — warn, and point the
        // user at `stout doctor --fix` (which can run the chown with sudo).
        for path in &root_owned {
            eprintln!("warning: {} is owned by root.", path.display());
        }
        if root_owned.len() == 1 {
            eprintln!(
                "  Run 'sudo chown -R $(whoami) {}' or 'stout doctor --fix' to restore ownership.",
                root_owned[0].display()
            );
        } else {
            eprintln!(
                "  Run 'stout doctor --fix' to restore ownership of the {} paths above.",
                root_owned.len()
            );
        }
    }

    /// Get the install path for a package.
    ///
    /// Both components are validated with [`is_safe_component`] so a crafted
    /// name/version (`../..`, an absolute path, ...) can never escape the
    /// Cellar. Callers that source these values from mutable state or raw CLI
    /// input must handle the error rather than joining blindly.
    pub fn package_path(&self, name: &str, version: &str) -> crate::Result<PathBuf> {
        if !is_safe_component(name) {
            return Err(crate::Error::State(format!(
                "invalid package name: {name:?}"
            )));
        }
        if !is_safe_component(version) {
            return Err(crate::Error::State(format!(
                "invalid version for {name}: {version:?}"
            )));
        }
        Ok(self.cellar.join(name).join(version))
    }

    /// Like [`Paths::package_path`] but for a state key.
    ///
    /// State keys may be tap-qualified (`user/tap/wget`) while the Cellar
    /// directory is the package's basename; see [`cellar_dir_name`]. Call
    /// this whenever `name` comes from persisted state rather than a bare
    /// formula name.
    pub fn package_path_for_state_key(&self, name: &str, version: &str) -> crate::Result<PathBuf> {
        self.package_path(cellar_dir_name(name), version)
    }

    /// Check if a package is installed
    pub fn is_installed(&self, name: &str, version: &str) -> bool {
        self.package_path(name, version)
            .map(|path| path.exists())
            .unwrap_or(false)
    }

    /// List installed versions of a package
    pub fn installed_versions(&self, name: &str) -> Vec<String> {
        if !is_safe_component(name) {
            return Vec::new();
        }
        let pkg_dir = self.cellar.join(name);
        if !pkg_dir.exists() {
            return Vec::new();
        }

        std::fs::read_dir(&pkg_dir)
            .ok()
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Detect the Homebrew prefix based on platform.
///
/// Shared by the state, config, and cask layers so they cannot disagree about
/// where Homebrew lives.
pub fn detect_homebrew_prefix() -> PathBuf {
    // Check common locations for existing Homebrew installations
    let candidates = [
        "/opt/homebrew",              // macOS ARM
        "/usr/local",                 // macOS Intel / Linux
        "/home/linuxbrew/.linuxbrew", // Linux
    ];

    for path in candidates {
        let p = Path::new(path);
        if p.join("Cellar").exists() {
            return p.to_path_buf();
        }
    }

    // For new installs, use platform-appropriate location
    #[cfg(target_os = "macos")]
    {
        // macOS: use /opt/homebrew (ARM) or /usr/local (Intel)
        #[cfg(target_arch = "aarch64")]
        return PathBuf::from("/opt/homebrew");
        #[cfg(not(target_arch = "aarch64"))]
        return PathBuf::from("/usr/local");
    }

    #[cfg(target_os = "linux")]
    {
        // Linux: use ~/.local/stout for user-level installs (no sudo required)
        if let Some(home) = dirs::home_dir() {
            return home.join(".local").join("stout");
        }
        // Fallback to linuxbrew location
        PathBuf::from("/home/linuxbrew/.linuxbrew")
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        PathBuf::from("/opt/homebrew")
    }
}

impl Default for Paths {
    fn default() -> Self {
        let stout_dir = dirs::home_dir()
            .map(|h| h.join(".stout"))
            .unwrap_or_else(|| PathBuf::from(".stout"));

        // Honour the global `--prefix` / `STOUT_PREFIX` override. Reject
        // relative paths and `/` so a stray value cannot make stout operate on
        // the filesystem root.
        let prefix = std::env::var_os("STOUT_PREFIX")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p != Path::new("/"))
            .unwrap_or_else(detect_homebrew_prefix);
        let cellar = prefix.join("Cellar");

        Self {
            stout_dir,
            prefix,
            cellar,
        }
    }
}
