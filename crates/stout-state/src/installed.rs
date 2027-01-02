//! Installed packages tracking

use crate::error::Result;
use crate::paths::Paths;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Information about an installed package
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledPackage {
    pub version: String,
    #[serde(default)]
    pub revision: u32,
    pub installed_at: String,
    #[serde(default = "default_installed_by")]
    pub installed_by: String,
    #[serde(default)]
    pub requested: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// Full commit SHA for HEAD installations
    #[serde(default)]
    pub head_sha: Option<String>,
    /// Quick flag for HEAD detection
    #[serde(default)]
    pub is_head: bool,
    /// SHA256 of the installed bottle (for reinstall optimization)
    #[serde(default)]
    pub bottle_sha256: Option<String>,
    /// Homebrew version scheme the installed version was published under.
    #[serde(default)]
    pub version_scheme: u32,
}

fn default_installed_by() -> String {
    "stout".to_string()
}

impl InstalledPackage {
    /// Check if this is a HEAD installation
    pub fn is_head_install(&self) -> bool {
        self.is_head || self.version.starts_with("HEAD")
    }

    /// Get the short SHA for display (from version string)
    pub fn short_sha(&self) -> Option<&str> {
        if self.version.starts_with("HEAD-") {
            Some(&self.version[5..])
        } else {
            None
        }
    }
}

/// Collection of installed packages.
///
/// Serialised to `installed.toml` in the flat, SPEC-documented layout where each
/// package is a top-level table:
///
/// ```toml
/// [wget]
/// version = "1.24.5"
/// ```
///
/// Older stout versions wrote a nested `[packages.wget]` layout; [`Load`]ing a
/// file in that shape is still supported via the manual `Deserialize` impl
/// below.
#[derive(Debug, Default, Clone, Serialize)]
pub struct InstalledPackages {
    #[serde(flatten)]
    pub packages: HashMap<String, InstalledPackage>,
}

impl<'de> Deserialize<'de> for InstalledPackages {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;

        let value = toml::Value::deserialize(deserializer)?;
        let table = match value {
            toml::Value::Table(table) => table,
            _ => return Err(D::Error::custom("installed.toml must be a table")),
        };

        // Legacy nested form: a single `packages` key holding the package map.
        // An empty `[packages]` table is also the legacy form (the previous
        // release serialized an empty installed set this way). Otherwise only
        // treat it as legacy when every entry is itself a table, so a package
        // literally named `packages` is still parsed correctly.
        if table.len() == 1 {
            if let Some(toml::Value::Table(inner)) = table.get("packages") {
                if inner.is_empty() || inner.values().all(toml::Value::is_table) {
                    let packages = HashMap::<String, InstalledPackage>::deserialize(
                        toml::Value::Table(inner.clone()),
                    )
                    .map_err(D::Error::custom)?;
                    return Ok(InstalledPackages { packages });
                }
            }
        }

        let packages = HashMap::<String, InstalledPackage>::deserialize(toml::Value::Table(table))
            .map_err(D::Error::custom)?;
        Ok(InstalledPackages { packages })
    }
}

impl crate::state_file::StateData for InstalledPackages {
    type Context = Paths;

    fn reconcile(&mut self, paths: &Paths) {
        self.reconcile_with_cellar(paths);
    }
}

impl InstalledPackages {
    fn file(paths: &Paths) -> crate::state_file::StateFile<Self> {
        crate::state_file::StateFile::new(
            paths.installed_file(),
            crate::state_file::Format::Toml,
            crate::state_file::Privacy::Shared,
        )
    }

    /// Load installed packages from file and reconcile with the Cellar.
    ///
    /// The Cellar is the source of truth: kegs present on disk are added or
    /// updated from their `INSTALL_RECEIPT.json`, and state entries whose keg
    /// has disappeared are dropped. `installed.toml` is retained only as a
    /// cache and as the overlay for fields receipts cannot express (pinned
    /// status, HEAD SHA, bottle hash).
    ///
    /// Reconciliation is skipped when the Cellar directory does not exist, so
    /// tests and fresh prefixes keep the previous behaviour.
    pub fn load(paths: &Paths) -> Result<Self> {
        Self::file(paths).load(paths)
    }

    /// Load exactly what is persisted, without reconciling against the Cellar.
    ///
    /// Drift detection and import need the stored view so untracked or missing
    /// kegs are visible; [`InstalledPackages::load`] intentionally reconciles
    /// and would hide them.
    pub fn load_stored(paths: &Paths) -> Result<Self> {
        Self::file(paths).load_stored()
    }

    /// State keys that correspond to a Cellar directory name.
    ///
    /// Tap formulae are installed into `Cellar/<basename>` but tracked under
    /// their tap-qualified name (`user/tap/<basename>`), so matching the bare
    /// Cellar name alone would drop them from state during reconciliation.
    fn state_keys_for(&self, cellar_name: &str) -> Vec<String> {
        let mut keys = Vec::new();
        if self.packages.contains_key(cellar_name) {
            keys.push(cellar_name.to_string());
        }
        let suffix = format!("/{cellar_name}");
        let mut tap_keys: Vec<&String> = self
            .packages
            .keys()
            .filter(|key| key.ends_with(&suffix))
            .collect();
        tap_keys.sort();
        for key in tap_keys {
            if !keys.iter().any(|existing| existing == key) {
                keys.push(key.clone());
            }
        }
        keys
    }

    /// Preferred state key for a package discovered in the Cellar.
    fn state_key_for(&self, cellar_name: &str) -> String {
        self.state_keys_for(cellar_name)
            .into_iter()
            .next()
            .unwrap_or_else(|| cellar_name.to_string())
    }

    /// Merge the on-disk Cellar into this in-memory state.
    fn reconcile_with_cellar(&mut self, paths: &Paths) {
        if !paths.cellar.is_dir() {
            return;
        }

        let scan = match crate::cellar::scan_cellar_detailed(&paths.cellar) {
            Ok(scan) => scan,
            Err(err) => {
                // Without a complete scan we cannot tell an absent keg from an
                // unreadable one, so leave the recorded state untouched rather
                // than dropping entries that are still installed.
                tracing::debug!("skipping Cellar reconciliation: {}", err);
                return;
            }
        };

        // A keg that exists but could not be read must not be treated as
        // removed: dropping the entry would lose `pinned` and install
        // provenance that receipts cannot reconstruct.
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for name in scan.unreadable {
            for key in self.state_keys_for(&name) {
                seen.insert(key);
            }
            seen.insert(name);
        }
        for pkg in scan.packages {
            let state_key = self.state_key_for(&pkg.name);
            seen.insert(state_key.clone());
            let existing = self.packages.get(&state_key).cloned();
            let (version, revision) = crate::version::split_version_revision(&pkg.version);

            let (installed_at, requested, dependencies, installed_by) = match pkg.receipt {
                Some(receipt) => (
                    receipt
                        .install_time
                        .map(crate::cellar::timestamp_to_iso)
                        .or_else(|| existing.as_ref().map(|p| p.installed_at.clone()))
                        .unwrap_or_else(crate::time::now_rfc3339),
                    // An absent key means the receipt predates it; keep what
                    // we recorded rather than relabelling a dependency as
                    // explicitly requested (which would hide it from
                    // `autoremove`).
                    receipt
                        .installed_on_request
                        .or_else(|| existing.as_ref().map(|p| p.requested))
                        .unwrap_or(true),
                    if receipt.runtime_dependencies.is_empty() {
                        existing
                            .as_ref()
                            .map(|p| p.dependencies.clone())
                            .unwrap_or_default()
                    } else {
                        receipt
                            .runtime_dependencies
                            .into_iter()
                            .map(|dep| dep.full_name)
                            .collect()
                    },
                    existing
                        .as_ref()
                        .map(|p| p.installed_by.clone())
                        .unwrap_or_else(|| "brew".to_string()),
                ),
                None => (
                    existing
                        .as_ref()
                        .map(|p| p.installed_at.clone())
                        .unwrap_or_else(crate::time::now_rfc3339),
                    existing.as_ref().map(|p| p.requested).unwrap_or(true),
                    existing
                        .as_ref()
                        .map(|p| p.dependencies.clone())
                        .unwrap_or_default(),
                    existing
                        .as_ref()
                        .map(|p| p.installed_by.clone())
                        .unwrap_or_else(|| "brew".to_string()),
                ),
            };

            // Preserve overlay fields that receipts do not record.
            let pinned = existing.as_ref().map(|p| p.pinned).unwrap_or(false);
            let head_sha = existing.as_ref().and_then(|p| p.head_sha.clone());
            let is_head = existing.as_ref().map(|p| p.is_head).unwrap_or(false);
            let bottle_sha256 = existing.as_ref().and_then(|p| p.bottle_sha256.clone());
            let version_scheme = existing.as_ref().map(|p| p.version_scheme).unwrap_or(0);

            // HEAD kegs are named `HEAD-<sha>` (or a plain version); keep the
            // recorded HEAD version rather than splitting it as a release.
            let (version, revision) = match (is_head, existing.as_ref()) {
                (true, Some(existing)) => (existing.version.clone(), existing.revision),
                _ => (version, revision),
            };

            self.packages.insert(
                state_key,
                InstalledPackage {
                    version,
                    revision,
                    installed_at,
                    installed_by,
                    requested,
                    pinned,
                    dependencies,
                    head_sha,
                    is_head,
                    bottle_sha256,
                    version_scheme,
                },
            );
        }

        // Drop entries whose keg is gone.
        self.packages.retain(|name, _| seen.contains(name));
    }

    /// Save installed packages to file.
    ///
    /// Acquires the state lock for the duration of the write. Callers that need
    /// an atomic read-modify-write (load, mutate, save) must *not* hold a lock
    /// and then call this method — that would double-lock and time out. Use
    /// [`InstalledPackages::update`] (or [`load_locked`](Self::load_locked) plus
    /// [`save_locked`](Self::save_locked)) instead.
    pub fn save(&self, paths: &Paths) -> Result<()> {
        Self::file(paths).save(self, paths)
    }

    /// Load the installed-package state while holding the state lock, returning
    /// the guard alongside the loaded data.
    ///
    /// Keep the returned [`StateLock`](crate::io::StateLock) alive for the whole
    /// read-modify-write and finish with [`save_locked`](Self::save_locked); do
    /// not call [`save`](Self::save) while the guard is held (that would
    /// double-lock the same file and time out with
    /// [`Error::LockBusy`](crate::Error::LockBusy)).
    pub fn load_locked(paths: &Paths) -> Result<(crate::io::StateLock, Self)> {
        Self::file(paths).load_locked(paths)
    }

    /// Persist the state without re-acquiring the lock.
    ///
    /// `_lock` must be the guard returned by [`load_locked`](Self::load_locked)
    /// for the same paths; it is accepted (rather than left implicit) to make
    /// that requirement explicit and prevent accidental double-locking.
    pub fn save_locked(&self, paths: &Paths, lock: &crate::io::StateLock) -> Result<()> {
        Self::file(paths).save_locked(self, lock, paths)
    }

    /// Atomically load, mutate and save the installed-package state while
    /// holding the state lock for the entire sequence.
    ///
    /// This is the sound primitive for concurrent updates: because the lock is
    /// taken before the load and released only after the write, two concurrent
    /// runs cannot interleave their read-modify-write cycles and lose an
    /// update. The closure receives the freshly loaded state and may mutate it
    /// freely; the mutated state is persisted and returned.
    ///
    /// ```no_run
    /// # use stout_state::{InstalledPackages, Paths};
    /// # fn example(paths: &Paths) -> stout_state::Result<()> {
    /// InstalledPackages::update(paths, |state| {
    ///     state.add("jq", "1.7.1", 0, true);
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn update<F>(paths: &Paths, f: F) -> Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        Self::file(paths).update(paths, f)
    }

    /// Fallible variant of [`update`](Self::update): the closure may fail (and
    /// return a value), in which case nothing is written and the error is
    /// propagated.
    ///
    /// ```no_run
    /// # use stout_state::{InstalledPackages, Paths};
    /// # fn example(paths: &Paths) -> stout_state::Result<()> {
    /// let (state, count) = InstalledPackages::update_with(paths, |state| {
    ///     state.add("jq", "1.7.1", 0, true);
    ///     Ok(state.count())
    /// })?;
    /// assert_eq!(count, state.count());
    /// # Ok(())
    /// # }
    /// ```
    pub fn update_with<F, T>(paths: &Paths, f: F) -> Result<(Self, T)>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        Self::file(paths).update_with(paths, f)
    }

    /// Async counterpart of [`load_locked`](Self::load_locked).
    pub async fn load_locked_async(paths: &Paths) -> Result<(crate::io::StateLock, Self)> {
        Self::file(paths).load_locked_async(paths).await
    }

    /// Async counterpart of [`update`](Self::update): the lock is awaited on the
    /// blocking pool instead of parking a runtime worker thread.
    pub async fn update_async<F>(paths: &Paths, f: F) -> Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        Self::file(paths).update_async(paths, f).await
    }

    /// Async counterpart of [`update_with`](Self::update_with).
    pub async fn update_with_async<F, T>(paths: &Paths, f: F) -> Result<(Self, T)>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        Self::file(paths).update_with_async(paths, f).await
    }

    /// Add or update a package
    pub fn add(&mut self, name: &str, version: &str, revision: u32, requested: bool) {
        self.add_with_deps(name, version, revision, requested, Vec::new());
    }

    /// Add or update a package with dependencies
    pub fn add_with_deps(
        &mut self,
        name: &str,
        version: &str,
        revision: u32,
        requested: bool,
        dependencies: Vec<String>,
    ) {
        let now = crate::time::now_rfc3339();
        self.add_imported(
            name,
            version,
            revision,
            requested,
            "stout",
            &now,
            dependencies,
        );
    }

    /// Re-add an installed package at a new version, preserving the previous
    /// entry's provenance and dependency list.
    ///
    /// Used by upgrade, switch, and rollback. If the package was not tracked,
    /// this falls back to a fresh `stout` entry (matching `add`).
    pub fn set_installed_version(
        &mut self,
        name: &str,
        version: &str,
        revision: u32,
        requested: bool,
    ) {
        match self.get(name).cloned() {
            Some(existing) => self.add_imported(
                name,
                version,
                revision,
                requested,
                &existing.installed_by,
                &existing.installed_at,
                existing.dependencies.clone(),
            ),
            None => self.add(name, version, revision, requested),
        }
    }

    /// Record the Homebrew version scheme associated with the installed version.
    pub fn set_version_scheme(&mut self, name: &str, version_scheme: u32) {
        if let Some(pkg) = self.packages.get_mut(name) {
            pkg.version_scheme = version_scheme;
        }
    }

    /// Add or update a package with full metadata (used by import/sync)
    #[allow(clippy::too_many_arguments)]
    pub fn add_imported(
        &mut self,
        name: &str,
        version: &str,
        revision: u32,
        requested: bool,
        installed_by: &str,
        installed_at: &str,
        dependencies: Vec<String>,
    ) {
        // Preserve pinned status and version scheme if updating an existing
        // package. Callers that know the new scheme set it explicitly.
        let (pinned, version_scheme) = self
            .packages
            .get(name)
            .map(|p| (p.pinned, p.version_scheme))
            .unwrap_or((false, 0));
        self.packages.insert(
            name.to_string(),
            InstalledPackage {
                version: version.to_string(),
                revision,
                installed_at: installed_at.to_string(),
                installed_by: installed_by.to_string(),
                requested,
                pinned,
                dependencies,
                head_sha: None,
                is_head: version.starts_with("HEAD"),
                bottle_sha256: None,
                version_scheme,
            },
        );
    }

    /// Add a HEAD package with SHA tracking
    pub fn add_head(
        &mut self,
        name: &str,
        short_sha: &str,
        full_sha: &str,
        requested: bool,
        dependencies: Vec<String>,
    ) {
        let now = crate::time::now_rfc3339();
        // Preserve pinned status if updating existing package
        let pinned = self.packages.get(name).map(|p| p.pinned).unwrap_or(false);
        self.packages.insert(
            name.to_string(),
            InstalledPackage {
                version: format!("HEAD-{}", short_sha),
                revision: 0,
                installed_at: now,
                installed_by: "stout".to_string(),
                requested,
                pinned,
                dependencies,
                head_sha: Some(full_sha.to_string()),
                is_head: true,
                bottle_sha256: None,
                version_scheme: 0,
            },
        );
    }

    /// Pin a package to prevent upgrades
    pub fn pin(&mut self, name: &str) -> bool {
        if let Some(pkg) = self.packages.get_mut(name) {
            pkg.pinned = true;
            true
        } else {
            false
        }
    }

    /// Unpin a package to allow upgrades
    pub fn unpin(&mut self, name: &str) -> bool {
        if let Some(pkg) = self.packages.get_mut(name) {
            pkg.pinned = false;
            true
        } else {
            false
        }
    }

    /// Check if a package is pinned
    pub fn is_pinned(&self, name: &str) -> bool {
        self.packages.get(name).map(|p| p.pinned).unwrap_or(false)
    }

    /// List pinned packages
    pub fn pinned(&self) -> impl Iterator<Item = (&String, &InstalledPackage)> {
        self.packages.iter().filter(|(_, p)| p.pinned)
    }

    /// Remove a package
    pub fn remove(&mut self, name: &str) -> Option<InstalledPackage> {
        self.packages.remove(name)
    }

    /// Get a package
    pub fn get(&self, name: &str) -> Option<&InstalledPackage> {
        self.packages.get(name)
    }

    /// Check if a package is installed
    pub fn is_installed(&self, name: &str) -> bool {
        self.packages.contains_key(name)
    }

    /// Check if a specific version is installed
    pub fn is_version_installed(&self, name: &str, version: &str) -> bool {
        self.packages
            .get(name)
            .map(|p| p.version == version)
            .unwrap_or(false)
    }

    /// Get all installed package names
    pub fn names(&self) -> impl Iterator<Item = &String> {
        self.packages.keys()
    }

    /// Get count of installed packages
    pub fn count(&self) -> usize {
        self.packages.len()
    }

    /// List packages that were explicitly requested (not dependencies)
    pub fn requested(&self) -> impl Iterator<Item = (&String, &InstalledPackage)> {
        self.packages.iter().filter(|(_, p)| p.requested)
    }

    /// List packages that are dependencies
    pub fn dependencies(&self) -> impl Iterator<Item = (&String, &InstalledPackage)> {
        self.packages.iter().filter(|(_, p)| !p.requested)
    }

    /// Iterate over all installed packages
    pub fn iter(&self) -> impl Iterator<Item = (&String, &InstalledPackage)> {
        self.packages.iter()
    }
}
