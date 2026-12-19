//! Parallel installation support
//!
//! Provides concurrent extraction and linking of multiple packages
//! for faster installation times.

use crate::error::Result;
use crate::extract::{
    extract_bottle_pending_checked, relocate_bottle_with_manifest, PendingBottle, RelocationReport,
};
use crate::link::{link_package, LinkResult};
#[cfg(test)]
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

/// Configuration for parallel installation
#[derive(Debug, Clone)]
pub struct ParallelConfig {
    /// Maximum number of concurrent extractions
    pub max_concurrent_extractions: usize,
    /// Maximum number of concurrent linking operations
    pub max_concurrent_links: usize,
}

impl Default for ParallelConfig {
    fn default() -> Self {
        // Default to number of CPUs for extractions (CPU-bound)
        // and 4 for links (mostly I/O bound, can conflict)
        let cpus = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(4);
        Self {
            max_concurrent_extractions: cpus,
            max_concurrent_links: 4,
        }
    }
}

/// Result of a single package installation
#[derive(Debug)]
pub struct PackageInstallResult {
    /// Package name
    pub name: String,
    /// Path where package was installed in Cellar
    pub install_path: PathBuf,
    /// Linked files
    pub linked_files: Vec<PathBuf>,
    /// Files that were overwritten due to conflicts
    pub overwritten_files: Vec<PathBuf>,
    /// Files rewritten during placeholder relocation.
    pub relocation: RelocationReport,
}

/// Parallel installer for multiple packages
#[derive(Clone)]
pub struct ParallelInstaller {
    config: ParallelConfig,
    extract_semaphore: Arc<Semaphore>,
    link_semaphore: Arc<Semaphore>,
}

impl ParallelInstaller {
    /// Create a new parallel installer with default configuration
    pub fn new() -> Self {
        Self::with_config(ParallelConfig::default())
    }

    /// Create with custom configuration
    pub fn with_config(config: ParallelConfig) -> Self {
        let extract_semaphore = Arc::new(Semaphore::new(config.max_concurrent_extractions));
        let link_semaphore = Arc::new(Semaphore::new(config.max_concurrent_links));

        Self {
            config,
            extract_semaphore,
            link_semaphore,
        }
    }

    /// Maximum number of bottles extracted concurrently.
    pub fn max_concurrent_extractions(&self) -> usize {
        self.config.max_concurrent_extractions.max(1)
    }

    /// Extract a single bottle, applying manifest hints and relocation.
    pub async fn extract_bottle_with_manifest(
        &self,
        bottle: BottleInfo,
        manifest: Option<stout_fetch::BottleManifest>,
        cellar: &Path,
        prefix: &Path,
    ) -> Result<PendingBottle> {
        let _permit = self
            .extract_semaphore
            .acquire()
            .await
            .map_err(|e| crate::error::Error::Other(format!("Semaphore error: {}", e)))?;

        let name = bottle.name.clone();
        let expected_name = name.clone();
        let expected_version = bottle.version.clone();
        let bottle_path = bottle.bottle_path.clone();
        let cellar = cellar.to_path_buf();
        let prefix = prefix.to_path_buf();

        let pending = tokio::task::spawn_blocking(move || {
            let mut pending = extract_bottle_pending_checked(
                &bottle_path,
                &cellar,
                &expected_name,
                &expected_version,
            )?;
            let report = relocate_bottle_with_manifest(pending.path(), &prefix, manifest.as_ref())?;
            pending.set_relocation(report);
            Ok::<_, crate::error::Error>(pending)
        })
        .await
        .map_err(|e| crate::error::Error::Other(format!("Task join error: {}", e)))??;

        debug!("Extracted {} to {}", name, pending.path().display());
        Ok(pending)
    }

    /// Extract multiple bottles in parallel
    ///
    /// Returns a vector of (name, install_path) pairs in the same order as input
    pub async fn extract_bottles(
        &self,
        bottles: Vec<BottleInfo>,
        cellar: &Path,
        prefix: &Path,
    ) -> Result<Vec<(String, PendingBottle)>> {
        let manifests = vec![None; bottles.len()];
        self.extract_bottles_with_manifests(bottles, manifests, cellar, prefix)
            .await
    }

    /// Extract multiple bottles in parallel using per-bottle manifest hints.
    ///
    /// `manifests` is aligned with `bottles`; `None` selects the full-keg
    /// relocation scan for that bottle. Returns results in input order.
    pub async fn extract_bottles_with_manifests(
        &self,
        bottles: Vec<BottleInfo>,
        manifests: Vec<Option<stout_fetch::BottleManifest>>,
        cellar: &Path,
        prefix: &Path,
    ) -> Result<Vec<(String, PendingBottle)>> {
        info!(
            "Extracting {} bottles with {} concurrent workers",
            bottles.len(),
            self.config.max_concurrent_extractions
        );

        let cellar = cellar.to_path_buf();
        let prefix = prefix.to_path_buf();
        let semaphore: Arc<Semaphore> = Arc::clone(&self.extract_semaphore);
        // Set as soon as one worker fails. Queued workers check it before they
        // start extracting so we stop writing kegs we are about to delete.
        let failed = Arc::new(AtomicBool::new(false));
        let mut join_set = JoinSet::new();

        // Store results by original index to avoid name-based reordering, which
        // is O(n^2) and ambiguous when package names repeat.
        // Pending extractions: each one removes its keg (and restores any
        // replaced version) if it is dropped without being committed.
        let mut slots: Vec<Option<(String, PendingBottle)>> =
            (0..bottles.len()).map(|_| None).collect();

        for (idx, bottle) in bottles.into_iter().enumerate() {
            let cellar = cellar.clone();
            let prefix = prefix.clone();
            let semaphore = Arc::clone(&semaphore);
            let failed = Arc::clone(&failed);
            let manifest = manifests.get(idx).cloned().flatten();

            join_set.spawn(async move {
                // Acquire semaphore permit
                let _permit = semaphore
                    .acquire()
                    .await
                    .map_err(|e| crate::error::Error::Other(format!("Semaphore error: {}", e)))?;

                if failed.load(Ordering::Acquire) {
                    debug!(
                        "Skipping extraction of {} after another bottle failed",
                        bottle.name
                    );
                    return Ok::<_, crate::error::Error>(None);
                }

                // Run blocking extraction in a spawn_blocking
                let name = bottle.name.clone();
                let expected_name = name.clone();
                let expected_version = bottle.version.clone();
                let bottle_path = bottle.bottle_path.clone();
                let cellar_clone = cellar.clone();
                let prefix_clone = prefix.clone();

                let pending = tokio::task::spawn_blocking(move || {
                    let mut pending = extract_bottle_pending_checked(
                        &bottle_path,
                        &cellar_clone,
                        &expected_name,
                        &expected_version,
                    )?;
                    // Relocate Homebrew placeholders to actual paths. On
                    // failure `pending` is dropped, removing the freshly
                    // extracted keg and restoring any replaced version.
                    let report = relocate_bottle_with_manifest(
                        pending.path(),
                        &prefix_clone,
                        manifest.as_ref(),
                    )?;
                    pending.set_relocation(report);
                    Ok::<_, crate::error::Error>(pending)
                })
                .await
                .map_err(|e| crate::error::Error::Other(format!("Task join error: {}", e)))??;

                debug!("Extracted {} to {}", name, pending.path().display());
                Ok(Some((idx, name, pending)))
            });
        }

        // Collect every result instead of returning on the first error: the
        // extractions run on the blocking pool and cannot be cancelled, so
        // aborting would leave kegs behind that we could not track down and
        // delete afterwards. Every successfully returned path lands in `slots`
        // and is therefore known to the rollback below.
        let mut first_error: Option<crate::error::Error> = None;
        while let Some(result) = join_set.join_next().await {
            let outcome = match result {
                Ok(Ok(Some((idx, name, pending)))) => {
                    slots[idx] = Some((name, pending));
                    continue;
                }
                Ok(Ok(None)) => continue,
                Ok(Err(e)) => e,
                Err(e) => crate::error::Error::Other(format!("Task panic: {}", e)),
            };

            failed.store(true, Ordering::Release);
            if first_error.is_none() {
                first_error = Some(outcome);
            } else {
                warn!("Additional extraction failure: {}", outcome);
            }
        }

        if let Some(err) = first_error {
            // All spawned tasks have finished (none are abortable while running
            // on the blocking pool). Dropping the pending extractions removes
            // only kegs created by this call and restores replaced versions.
            drop(slots);
            return Err(err);
        }

        let ordered: Vec<(String, PendingBottle)> = slots.into_iter().flatten().collect();

        info!("Extracted {} bottles", ordered.len());
        Ok(ordered)
    }

    /// Extract bottles in parallel, reporting each package independently.
    ///
    /// Unlike [`extract_bottles`](Self::extract_bottles), a failure does not
    /// abort the batch: the failing package's keg (and any replaced version) is
    /// rolled back when its `Result` is dropped, while the remaining
    /// extractions proceed. `upgrade` uses this so it can report per-package
    /// errors and still upgrade the rest.
    ///
    /// The returned vector is aligned with `bottles` (same order).
    pub async fn extract_bottles_individually(
        &self,
        bottles: Vec<BottleInfo>,
        cellar: &Path,
        prefix: &Path,
    ) -> Vec<Result<PendingBottle>> {
        let manifests = vec![None; bottles.len()];
        self.extract_bottles_individually_with_manifests(bottles, manifests, cellar, prefix)
            .await
    }

    /// Extract bottles individually using per-bottle manifest hints.
    pub async fn extract_bottles_individually_with_manifests(
        &self,
        bottles: Vec<BottleInfo>,
        manifests: Vec<Option<stout_fetch::BottleManifest>>,
        cellar: &Path,
        prefix: &Path,
    ) -> Vec<Result<PendingBottle>> {
        info!(
            "Extracting {} bottles with {} concurrent workers (independent)",
            bottles.len(),
            self.config.max_concurrent_extractions
        );

        let cellar = cellar.to_path_buf();
        let prefix = prefix.to_path_buf();
        let semaphore: Arc<Semaphore> = Arc::clone(&self.extract_semaphore);
        let mut join_set = JoinSet::new();
        let mut slots: Vec<Option<Result<PendingBottle>>> =
            (0..bottles.len()).map(|_| None).collect();

        for (idx, bottle) in bottles.into_iter().enumerate() {
            let cellar = cellar.clone();
            let prefix = prefix.clone();
            let semaphore = Arc::clone(&semaphore);
            let manifest = manifests.get(idx).cloned().flatten();

            join_set.spawn(async move {
                let result = async {
                    let _permit = semaphore.acquire().await.map_err(|e| {
                        crate::error::Error::Other(format!("Semaphore error: {}", e))
                    })?;

                    let name = bottle.name.clone();
                    let expected_name = name.clone();
                    let expected_version = bottle.version.clone();
                    let bottle_path = bottle.bottle_path.clone();
                    let pending = tokio::task::spawn_blocking(move || {
                        let mut pending = extract_bottle_pending_checked(
                            &bottle_path,
                            &cellar,
                            &expected_name,
                            &expected_version,
                        )?;
                        let report = relocate_bottle_with_manifest(
                            pending.path(),
                            &prefix,
                            manifest.as_ref(),
                        )?;
                        pending.set_relocation(report);
                        Ok::<_, crate::error::Error>(pending)
                    })
                    .await
                    .map_err(|e| crate::error::Error::Other(format!("Task join error: {}", e)))??;

                    debug!("Extracted {} to {}", name, pending.path().display());
                    Ok::<_, crate::error::Error>(pending)
                }
                .await;
                (idx, result)
            });
        }

        let mut panic_error: Option<String> = None;
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((idx, result)) => slots[idx] = Some(result),
                Err(e) => panic_error = Some(format!("Task panic: {}", e)),
            }
        }

        slots
            .into_iter()
            .enumerate()
            .map(|(idx, slot)| {
                slot.unwrap_or_else(|| {
                    Err(crate::error::Error::Other(
                        panic_error.clone().unwrap_or_else(|| {
                            format!("extraction task for index {idx} did not complete")
                        }),
                    ))
                })
            })
            .collect()
    }

    /// Link multiple packages in parallel
    ///
    /// Note: Linking can have conflicts if packages try to link the same file,
    /// so we use a smaller concurrency limit by default.
    pub async fn link_packages(
        &self,
        packages: Vec<LinkInfo>,
        prefix: &Path,
    ) -> Result<Vec<(String, LinkResult)>> {
        info!(
            "Linking {} packages with {} concurrent workers",
            packages.len(),
            self.config.max_concurrent_links
        );

        let prefix = prefix.to_path_buf();
        let semaphore: Arc<Semaphore> = Arc::clone(&self.link_semaphore);
        // Set as soon as one worker fails: queued workers then skip linking so
        // we are not unlinking links created after the rollback started.
        let failed = Arc::new(AtomicBool::new(false));
        let mut join_set = JoinSet::new();

        // Each entry keeps the install path so a failed batch can be unlinked.
        let mut slots: Vec<Option<(String, PathBuf, LinkResult)>> =
            (0..packages.len()).map(|_| None).collect();

        for (idx, pkg) in packages.into_iter().enumerate() {
            let prefix = prefix.clone();
            let semaphore = Arc::clone(&semaphore);
            let failed = Arc::clone(&failed);

            join_set.spawn(async move {
                let _permit = semaphore
                    .acquire()
                    .await
                    .map_err(|e| crate::error::Error::Other(format!("Semaphore error: {}", e)))?;

                if failed.load(Ordering::Acquire) {
                    debug!("Skipping link of {} after another package failed", pkg.name);
                    return Ok::<_, crate::error::Error>(None);
                }

                let name = pkg.name.clone();
                let install_path = pkg.install_path.clone();
                let prefix_clone = prefix.clone();
                let link_install_path = install_path.clone();

                let result = tokio::task::spawn_blocking(move || {
                    match link_package(&link_install_path, &prefix_clone, false) {
                        Ok(result) => Ok(result),
                        Err(e) => {
                            // `link_package` may have created some links before
                            // failing. Remove them so the rollback cannot leave
                            // dangling symlinks pointing at a removed keg.
                            match crate::link::unlink_package(&link_install_path, &prefix_clone) {
                                Ok(unlinked) => debug!(
                                    "Unlinked {} partial link(s) for {} after failure",
                                    unlinked.len(),
                                    link_install_path.display()
                                ),
                                Err(unlink_err) => warn!(
                                    "Failed to remove partial links for {}: {}",
                                    link_install_path.display(),
                                    unlink_err
                                ),
                            }
                            Err(e)
                        }
                    }
                })
                .await
                .map_err(|e| crate::error::Error::Other(format!("Task join error: {}", e)))??;

                debug!("Linked {} ({} files)", name, result.linked.len());
                Ok(Some((idx, name, install_path, result)))
            });
        }

        // Drain everything before rolling back: linking runs on the blocking
        // pool, so a link created by an in-flight task would otherwise survive
        // the unlink pass below.
        let mut first_error: Option<crate::error::Error> = None;
        while let Some(result) = join_set.join_next().await {
            let outcome = match result {
                Ok(Ok(Some((idx, name, install_path, link_result)))) => {
                    slots[idx] = Some((name, install_path, link_result));
                    continue;
                }
                Ok(Ok(None)) => continue,
                Ok(Err(e)) => e,
                Err(e) => crate::error::Error::Other(format!("Task panic: {}", e)),
            };

            failed.store(true, Ordering::Release);
            if first_error.is_none() {
                first_error = Some(outcome);
            } else {
                warn!("Additional link failure: {}", outcome);
            }
        }

        if let Some(err) = first_error {
            // Roll back the links created by the packages that did succeed so
            // the prefix does not keep a partial batch of symlinks.
            for (name, install_path, _) in slots.iter().flatten() {
                match crate::link::unlink_package(install_path, &prefix) {
                    Ok(unlinked) => {
                        debug!(
                            "Unlinked {} ({} files) after link failure",
                            name,
                            unlinked.len()
                        )
                    }
                    Err(e) => warn!(
                        "Failed to unlink {} at {} during rollback: {}",
                        name,
                        install_path.display(),
                        e
                    ),
                }
            }
            return Err(err);
        }

        let ordered: Vec<(String, LinkResult)> = slots
            .into_iter()
            .flatten()
            .map(|(name, _, link_result)| (name, link_result))
            .collect();

        info!("Linked {} packages", ordered.len());
        Ok(ordered)
    }

    /// Install multiple packages in parallel (extract then link)
    ///
    /// Extracts all bottles in parallel first, then links in parallel.
    /// This two-phase approach avoids potential conflicts.
    pub async fn install_bottles(
        &self,
        bottles: Vec<BottleInfo>,
        cellar: &Path,
        prefix: &Path,
    ) -> Result<Vec<PackageInstallResult>> {
        let manifests = vec![None; bottles.len()];
        self.install_bottles_with_manifests(bottles, manifests, cellar, prefix)
            .await
    }

    /// Install multiple packages in parallel using per-bottle manifest hints.
    pub async fn install_bottles_with_manifests(
        &self,
        bottles: Vec<BottleInfo>,
        manifests: Vec<Option<stout_fetch::BottleManifest>>,
        cellar: &Path,
        prefix: &Path,
    ) -> Result<Vec<PackageInstallResult>> {
        // Phase 1: Extract all bottles in parallel
        let extracted = self
            .extract_bottles_with_manifests(bottles, manifests, cellar, prefix)
            .await?;

        // Phase 2: Link all packages in parallel
        let link_infos: Vec<LinkInfo> = extracted
            .iter()
            .map(|(name, pending)| LinkInfo {
                name: name.clone(),
                install_path: pending.path().to_path_buf(),
            })
            .collect();

        let linked = match self.link_packages(link_infos, prefix).await {
            Ok(linked) => linked,
            Err(e) => {
                // `link_packages` already unlinked whatever it managed to link.
                // Dropping the pending extractions rolls the kegs (and any
                // replaced previous versions) back exactly.
                drop(extracted);
                return Err(e);
            }
        };

        // Linking succeeded: commit every extraction, discarding the backups
        // of any replaced versions.
        let results: Vec<PackageInstallResult> = extracted
            .into_iter()
            .zip(linked)
            .map(|((name, pending), (_, link_result))| {
                let install_path = pending.path().to_path_buf();
                let relocation = pending.relocation().clone();
                pending.commit();
                PackageInstallResult {
                    name,
                    install_path,
                    linked_files: link_result.linked,
                    overwritten_files: link_result.overwritten,
                    relocation,
                }
            })
            .collect();

        Ok(results)
    }
}

/// Remove keg directories created by this installer invocation.
///
/// Only paths returned by a successful `extract_bottle` call during the current
/// invocation are passed in. Extract creates those kegs, so removing them is
/// safe; a keg that existed before the call never appears here and is never
/// deleted. Removal errors are logged and otherwise ignored: the original
/// failure is more important than a leftover directory.
#[cfg(test)]
fn remove_kegs(kegs: &[(String, PathBuf)]) {
    let mut seen: HashSet<&Path> = HashSet::new();
    for (name, path) in kegs {
        if !seen.insert(path.as_path()) {
            continue;
        }
        match std::fs::remove_dir_all(path) {
            Ok(()) => debug!("Removed keg {} at {}", name, path.display()),
            Err(e) => warn!("Failed to remove keg {} at {}: {}", name, path.display(), e),
        }
    }
}

impl Default for ParallelInstaller {
    fn default() -> Self {
        Self::new()
    }
}

/// Information about a bottle to extract
#[derive(Debug, Clone)]
pub struct BottleInfo {
    /// Package name
    pub name: String,
    /// Package version (bare, without revision)
    pub version: String,
    /// Path to the downloaded bottle tarball
    pub bottle_path: PathBuf,
}

/// Information about a package to link
#[derive(Debug, Clone)]
pub struct LinkInfo {
    /// Package name
    pub name: String,
    /// Path to the installed package in Cellar
    pub install_path: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create_bottle;
    use tempfile::tempdir;

    #[test]
    fn test_parallel_config_default() {
        let config = ParallelConfig::default();
        assert!(config.max_concurrent_extractions >= 1);
        assert!(config.max_concurrent_links >= 1);
    }

    /// Serial configuration so tests have a deterministic task order.
    fn serial_installer() -> ParallelInstaller {
        ParallelInstaller::with_config(ParallelConfig {
            max_concurrent_extractions: 1,
            max_concurrent_links: 1,
        })
    }

    fn write_fake_keg(install_path: &Path) {
        std::fs::create_dir_all(install_path.join("bin")).unwrap();
        std::fs::write(install_path.join("bin/tool"), "#!/bin/sh\nexit 0\n").unwrap();
    }

    #[test]
    fn remove_kegs_removes_only_listed_kegs() {
        let tmp = tempdir().unwrap();
        let cellar = tmp.path().join("Cellar");
        let first = cellar.join("alpha/1.0");
        let second = cellar.join("beta/2.0");
        let untouched = cellar.join("gamma/3.0");
        for keg in [&first, &second, &untouched] {
            write_fake_keg(keg);
        }

        remove_kegs(&[
            ("alpha".to_string(), first.clone()),
            ("beta".to_string(), second.clone()),
        ]);

        assert!(!first.exists(), "listed keg must be removed");
        assert!(!second.exists(), "listed keg must be removed");
        assert!(
            untouched.join("bin/tool").exists(),
            "keg not created by this call must survive"
        );
        assert!(cellar.exists(), "the Cellar itself must not be removed");
    }

    #[test]
    fn remove_kegs_ignores_missing_and_duplicate_paths() {
        let tmp = tempdir().unwrap();
        let keg = tmp.path().join("Cellar/alpha/1.0");
        write_fake_keg(&keg);
        let missing = tmp.path().join("Cellar/beta/2.0");

        // No panic, no removal of paths that do not exist, duplicates tolerated.
        remove_kegs(&[
            ("alpha".to_string(), keg.clone()),
            ("alpha".to_string(), keg.clone()),
            ("beta".to_string(), missing.clone()),
        ]);

        assert!(!keg.exists());
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn extract_failure_removes_kegs_created_by_this_call() {
        let tmp = tempdir().unwrap();
        let source_keg = tmp.path().join("source/alpha/1.0");
        write_fake_keg(&source_keg);

        let good_bottle = tmp.path().join("alpha-1.0.bottle.tar.gz");
        create_bottle(&source_keg, &good_bottle, "alpha", "1.0").unwrap();

        let broken_bottle = tmp.path().join("broken-1.0.bottle.tar.gz");
        std::fs::write(&broken_bottle, b"not a bottle archive").unwrap();

        let cellar = tmp.path().join("Cellar");
        let prefix = tmp.path().join("prefix");
        std::fs::create_dir_all(&prefix).unwrap();

        let err = serial_installer()
            .extract_bottles(
                vec![
                    BottleInfo {
                        name: "alpha".to_string(),
                        version: "1.0".to_string(),
                        bottle_path: good_bottle,
                    },
                    BottleInfo {
                        name: "broken".to_string(),
                        version: "1.0".to_string(),
                        bottle_path: broken_bottle,
                    },
                ],
                &cellar,
                &prefix,
            )
            .await
            .unwrap_err();

        assert!(
            cellar.join("alpha/1.0").symlink_metadata().is_err(),
            "keg extracted by the failed call must be removed (error: {err})"
        );
    }

    #[tokio::test]
    async fn individual_extraction_reports_each_package_without_aborting() {
        let tmp = tempdir().unwrap();
        let source_keg = tmp.path().join("source/alpha/1.0");
        write_fake_keg(&source_keg);

        let good_bottle = tmp.path().join("alpha-1.0.bottle.tar.gz");
        create_bottle(&source_keg, &good_bottle, "alpha", "1.0").unwrap();

        let broken_bottle = tmp.path().join("broken-1.0.bottle.tar.gz");
        std::fs::write(&broken_bottle, b"not a bottle archive").unwrap();

        let cellar = tmp.path().join("Cellar");
        let prefix = tmp.path().join("prefix");
        std::fs::create_dir_all(&prefix).unwrap();

        let mut results = serial_installer()
            .extract_bottles_individually(
                vec![
                    BottleInfo {
                        name: "alpha".to_string(),
                        version: "1.0".to_string(),
                        bottle_path: good_bottle,
                    },
                    BottleInfo {
                        name: "broken".to_string(),
                        version: "1.0".to_string(),
                        bottle_path: broken_bottle,
                    },
                ],
                &cellar,
                &prefix,
            )
            .await;

        // The failure is reported, but the good extraction is still returned.
        assert_eq!(results.len(), 2);
        assert!(
            results[1].is_err(),
            "the broken bottle must be reported as a failure"
        );
        let pending = results.swap_remove(0).expect("alpha extraction succeeds");
        assert!(pending.path().join("bin/tool").exists());
        pending.commit();
        assert!(
            cellar.join("broken").symlink_metadata().is_err(),
            "a failed package must not leave a keg behind"
        );
    }

    #[tokio::test]
    async fn extract_success_keeps_kegs() {
        let tmp = tempdir().unwrap();
        let source_keg = tmp.path().join("source/alpha/1.0");
        write_fake_keg(&source_keg);
        let bottle = tmp.path().join("alpha-1.0.bottle.tar.gz");
        create_bottle(&source_keg, &bottle, "alpha", "1.0").unwrap();

        let cellar = tmp.path().join("Cellar");
        let prefix = tmp.path().join("prefix");
        std::fs::create_dir_all(&prefix).unwrap();

        let extracted = serial_installer()
            .extract_bottles(
                vec![BottleInfo {
                    name: "alpha".to_string(),
                    version: "1.0".to_string(),
                    bottle_path: bottle,
                }],
                &cellar,
                &prefix,
            )
            .await
            .unwrap();

        assert_eq!(extracted.len(), 1);
        let (name, pending) = extracted.into_iter().next().unwrap();
        assert_eq!(name, "alpha");
        let install_path = pending.path().to_path_buf();
        assert!(install_path.join("bin/tool").exists());
        pending.commit();
        assert!(install_path.join("bin/tool").exists());
    }

    #[tokio::test]
    async fn batch_failure_restores_a_replaced_keg() {
        let tmp = tempdir().unwrap();
        let source_keg = tmp.path().join("source/alpha/1.0");
        write_fake_keg(&source_keg);
        let good_bottle = tmp.path().join("alpha-1.0.bottle.tar.gz");
        create_bottle(&source_keg, &good_bottle, "alpha", "1.0").unwrap();

        let broken_bottle = tmp.path().join("broken-1.0.bottle.tar.gz");
        std::fs::write(&broken_bottle, b"not a bottle archive").unwrap();

        let cellar = tmp.path().join("Cellar");
        let prefix = tmp.path().join("prefix");
        std::fs::create_dir_all(&prefix).unwrap();

        // The package was installed before this batch and must survive the
        // failed upgrade: extraction moved it aside, and the pending bottle
        // restores it when the batch fails.
        let existing = cellar.join("alpha/1.0");
        std::fs::create_dir_all(existing.join("bin")).unwrap();
        std::fs::write(existing.join("bin/tool"), "old").unwrap();

        serial_installer()
            .extract_bottles(
                vec![
                    BottleInfo {
                        name: "alpha".to_string(),
                        version: "1.0".to_string(),
                        bottle_path: good_bottle,
                    },
                    BottleInfo {
                        name: "broken".to_string(),
                        version: "1.0".to_string(),
                        bottle_path: broken_bottle,
                    },
                ],
                &cellar,
                &prefix,
            )
            .await
            .unwrap_err();

        assert_eq!(
            std::fs::read_to_string(existing.join("bin/tool")).unwrap(),
            "old",
            "the previous keg must be restored after a failed batch"
        );
    }

    #[tokio::test]
    async fn link_failure_unlinks_packages_linked_by_this_call() {
        let tmp = tempdir().unwrap();
        let cellar = tmp.path().join("Cellar");
        let prefix = tmp.path().join("prefix");

        let good = cellar.join("good/1.0");
        write_fake_keg(&good);

        // An unsafe package name (a backslash) makes `link_package` fail, which
        // must roll back the links created for the package that succeeded.
        let bad = cellar.join("bad\\name").join("1.0");

        let err = serial_installer()
            .link_packages(
                vec![
                    LinkInfo {
                        name: "good".to_string(),
                        install_path: good.clone(),
                    },
                    LinkInfo {
                        name: "bad".to_string(),
                        install_path: bad,
                    },
                ],
                &prefix,
            )
            .await
            .unwrap_err();

        assert!(
            matches!(err, crate::error::Error::LinkFailed(_)),
            "expected a link failure, got: {err}"
        );
        assert!(
            prefix.join("bin/tool").symlink_metadata().is_err(),
            "rollback must remove links created by this call"
        );
        assert!(
            prefix.join("opt/good").symlink_metadata().is_err(),
            "rollback must remove the opt link created by this call"
        );
    }

    #[tokio::test]
    async fn link_success_keeps_links() {
        let tmp = tempdir().unwrap();
        let cellar = tmp.path().join("Cellar");
        let prefix = tmp.path().join("prefix");

        let good = cellar.join("good/1.0");
        write_fake_keg(&good);

        let linked = serial_installer()
            .link_packages(
                vec![LinkInfo {
                    name: "good".to_string(),
                    install_path: good,
                }],
                &prefix,
            )
            .await
            .unwrap();

        assert_eq!(linked.len(), 1);
        assert!(prefix.join("bin/tool").symlink_metadata().is_ok());
        assert!(prefix.join("opt/good").symlink_metadata().is_ok());
    }
}
