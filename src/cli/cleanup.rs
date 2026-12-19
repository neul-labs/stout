//! Cleanup command for removing old files and cache
//!
//! Compatible with `brew cleanup` - removes stale lock files and outdated
//! downloads, and removes old versions of installed packages.

use anyhow::{Context, Result};
use clap::Args as ClapArgs;
use console::style;
use std::path::Path;
use stout_fetch::DownloadCache;
use stout_install::cellar::scan_cellar_package;
use stout_state::{version_string, InstalledPackages, Paths};

use super::CliContext;
use humansize::{format_size, BINARY};

/// Default cleanup age in days (same as Homebrew's HOMEBREW_CLEANUP_MAX_AGE_DAYS)
const DEFAULT_CLEANUP_DAYS: u64 = 120;

/// Minimum age before an old keg may be scrubbed.
///
/// A concurrent install/upgrade extracts and links its new keg before the state
/// file records it, and cleanup does not share a lock with that phase. During
/// that window the new keg looks like an "old, unlinked" version. Leave kegs
/// modified within this grace period alone so cleanup cannot delete a keg that
/// is still being installed.
const CLEANUP_KEG_GRACE_SECS: u64 = 60 * 60;

#[derive(ClapArgs)]
pub struct Args {
    /// Specific formulas/casks to clean up (default: all)
    pub formulas: Vec<String>,

    /// Remove all cache files older than specified days (0 removes everything)
    #[arg(long, value_name = "DAYS")]
    pub prune: Option<u64>,

    /// Scrub cache, removing all downloads and cask artifacts,
    /// including those for installed packages
    #[arg(long, short = 's')]
    pub scrub: bool,

    /// Only show what would be removed without actually removing
    #[arg(long, short = 'n')]
    pub dry_run: bool,

    /// Only prune symlinks and directories from prefix
    #[arg(long)]
    pub prune_prefix: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let CliContext { paths, .. } = CliContext::load()?;
    let installed = InstalledPackages::load(&paths)?;
    let mut total_freed: u64 = 0;
    let mut items_removed: usize = 0;

    crate::outln!("\n{}...", style("Cleaning up").cyan());

    // Handle --prune-prefix separately
    if args.prune_prefix {
        let freed = prune_prefix_only(&paths, args.dry_run)?;
        total_freed += freed.0;
        items_removed += freed.1;
    } else {
        // Determine max age for cleanup
        let max_age_days = args.prune.unwrap_or(DEFAULT_CLEANUP_DAYS);
        let max_age_secs = max_age_days * 24 * 60 * 60;

        // Clean download cache
        let cache = DownloadCache::new(&paths.stout_dir);

        if max_age_days == 0 || args.scrub {
            // Remove all downloads (--prune=0 or --scrub), including those for
            // installed packages: both flags mean "wipe the cache".
            let downloads_dir = paths.stout_dir.join("downloads");
            let freed = clean_files(&downloads_dir, None, args.dry_run, true)?;
            total_freed += freed.0;
            items_removed += freed.1;
        } else {
            // Remove old downloads based on age
            if args.dry_run {
                let downloads_dir = paths.stout_dir.join("downloads");
                let (size, count) = clean_files(&downloads_dir, Some(max_age_secs), true, true)?;
                total_freed += size;
                items_removed += count;
            } else {
                let freed = cache
                    .clean(max_age_secs)
                    .context("Failed to clean download cache")?;
                if freed > 0 {
                    crate::outln!(
                        "  {} Removed stale downloads: {}",
                        style("✓").green(),
                        format_size(freed, BINARY)
                    );
                    total_freed += freed;
                }
            }
        }

        // Clean cask artifact cache
        let cask_cache_dir = paths.stout_dir.join("cache").join("casks");

        if max_age_days == 0 || args.scrub {
            let freed = clean_files(&cask_cache_dir, None, args.dry_run, true)?;
            total_freed += freed.0;
            items_removed += freed.1;
        } else if args.dry_run {
            let (size, count) = clean_files(&cask_cache_dir, Some(max_age_secs), true, true)?;
            total_freed += size;
            items_removed += count;
        } else {
            let freed = clean_files(&cask_cache_dir, Some(max_age_secs), false, false)?.0;
            if freed > 0 {
                crate::outln!(
                    "  {} Removed stale cask artifacts: {}",
                    style("✓").green(),
                    format_size(freed, BINARY)
                );
                total_freed += freed;
            }
        }

        // Remove old versions from Cellar (always done by brew cleanup)
        let freed = scrub_old_versions(&paths, &installed, &args.formulas, args.dry_run)?;
        total_freed += freed.0;
        items_removed += freed.1;

        // Clean formula/cask JSON cache if scrubbing
        if args.scrub {
            let freed = clean_json_cache(&paths, args.dry_run)?;
            total_freed += freed.0;
            items_removed += freed.1;
        }
    }

    // Summary
    if args.dry_run {
        if total_freed > 0 || items_removed > 0 {
            crate::outln!(
                "\n{} Would free {} ({} items)",
                style("Dry run:").yellow(),
                format_size(total_freed, BINARY),
                items_removed
            );
        } else {
            crate::outln!("\n{}", style("Nothing to clean up.").dim());
        }
    } else if total_freed > 0 {
        crate::outln!(
            "\n{} Freed {}",
            style("Cleaned up").green().bold(),
            format_size(total_freed, BINARY)
        );
    } else {
        crate::outln!("\n{}", style("Nothing to clean up.").dim());
    }

    Ok(())
}

/// Remove files in a cache directory, optionally limited to entries older than
/// `max_age_secs`. Returns the total size and number of files selected.
///
/// `dry_run` reports what would be removed; `announce` prints per-file lines
/// (disabled when the caller already prints a summary).
fn clean_files(
    dir: &Path,
    max_age_secs: Option<u64>,
    dry_run: bool,
    announce: bool,
) -> Result<(u64, usize)> {
    if !dir.exists() {
        return Ok((0, 0));
    }

    let now = std::time::SystemTime::now();
    let mut total_size = 0u64;
    let mut count = 0usize;

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if !metadata.is_file() {
            continue;
        }

        let age = metadata
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok());
        if let Some(max_age) = max_age_secs {
            let Some(age) = age else { continue };
            if age.as_secs() <= max_age {
                continue;
            }
        }

        let filename = entry.file_name().to_string_lossy().to_string();
        let size = metadata.len();
        total_size += size;
        count += 1;

        if announce {
            match age {
                Some(age) if max_age_secs.is_some() => crate::outln!(
                    "  {} {} ({}, {} days old)",
                    style("Would remove:").yellow(),
                    filename,
                    format_size(size, BINARY),
                    age.as_secs() / 86400
                ),
                _ if dry_run => crate::outln!(
                    "  {} {} ({})",
                    style("Would remove:").yellow(),
                    filename,
                    format_size(size, BINARY)
                ),
                _ => crate::outln!(
                    "  {} Removed {} ({})",
                    style("✓").green(),
                    filename,
                    format_size(size, BINARY)
                ),
            }
        }

        if !dry_run {
            std::fs::remove_file(entry.path())?;
        }
    }

    Ok((total_size, count))
}

/// Clean formula/cask JSON cache
fn clean_json_cache(paths: &Paths, dry_run: bool) -> Result<(u64, usize)> {
    let mut total_size = 0u64;
    let mut count = 0usize;

    for subdir in &["formulas", "casks"] {
        let cache_dir = paths.stout_dir.join(subdir);
        if !cache_dir.exists() {
            continue;
        }

        let result = clean_directory(&cache_dir, dry_run)?;
        total_size += result.0;
        count += result.1;
    }

    if count > 0 && !dry_run {
        crate::outln!(
            "  {} Cleared JSON cache: {}",
            style("✓").green(),
            format_size(total_size, BINARY)
        );
    }

    Ok((total_size, count))
}

/// Whether `path` was modified less than `grace` ago.
///
/// Returns `true` (treat as recent) when the mtime cannot be read or lies in the
/// future, so an unreadable or clock-skewed keg is never deleted.
fn is_within_grace(path: &Path, now: std::time::SystemTime, grace: std::time::Duration) -> bool {
    match std::fs::metadata(path).and_then(|m| m.modified()) {
        Ok(modified) => now
            .duration_since(modified)
            .map(|age| age < grace)
            .unwrap_or(true),
        Err(_) => true,
    }
}

/// Scrub old versions from Cellar (keep only the current/linked one).
///
/// Safety: an untracked package (no state entry) is only touched when the user
/// named it explicitly, and the version to keep is unioned from the state file,
/// the active `opt/<name>` link, and `scan_cellar`. If no keep version can be
/// determined, nothing is removed. This prevents a missing state entry from
/// causing every version of a package to be deleted.
/// If formulas is non-empty, only clean those specific packages.
fn scrub_old_versions(
    paths: &Paths,
    installed: &InstalledPackages,
    formulas: &[String],
    dry_run: bool,
) -> Result<(u64, usize)> {
    scrub_old_versions_with_grace(
        paths,
        installed,
        formulas,
        dry_run,
        std::time::Duration::from_secs(CLEANUP_KEG_GRACE_SECS),
    )
}

/// [`scrub_old_versions`] with an explicit grace window (tests pass zero).
fn scrub_old_versions_with_grace(
    paths: &Paths,
    installed: &InstalledPackages,
    formulas: &[String],
    dry_run: bool,
    grace: std::time::Duration,
) -> Result<(u64, usize)> {
    let mut total_size = 0u64;
    let mut count = 0usize;
    let now = std::time::SystemTime::now();

    if !paths.cellar.exists() {
        return Ok((0, 0));
    }

    for entry in std::fs::read_dir(&paths.cellar)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }

        let pkg_name = entry.file_name().to_string_lossy().to_string();

        // If specific formulas requested, skip others
        let explicitly_named = formulas.iter().any(|f| f == &pkg_name);
        if !formulas.is_empty() && !explicitly_named {
            continue;
        }

        // Never guess for an untracked package: with no state entry the current
        // version is unknown, and deleting "everything that isn't current" would
        // wipe the whole package. Only proceed when stout tracks it, or when the
        // user explicitly named it.
        if installed.get(&pkg_name).is_none() && !explicitly_named {
            continue;
        }

        // Union every source of truth so a state/Cellar string mismatch can
        // never cause the active (linked) keg to be removed.
        let mut keep: Vec<String> = Vec::new();
        if let Some(pkg) = installed.get(&pkg_name) {
            keep.push(version_string(&pkg.version, pkg.revision));
        }
        if let Some(linked) = linked_version(paths, &pkg_name) {
            keep.push(linked);
        }
        if let Ok(Some(scanned)) = scan_cellar_package(&paths.cellar, &pkg_name) {
            keep.push(scanned.version);
        }

        // Current version unknown -> delete nothing for this package.
        if keep.is_empty() {
            continue;
        }

        // List all versions in cellar
        let pkg_dir = entry.path();
        for version_entry in std::fs::read_dir(&pkg_dir)? {
            let version_entry = version_entry?;
            if !version_entry.file_type()?.is_dir() {
                continue;
            }

            let version = version_entry.file_name().to_string_lossy().to_string();

            // Skip current / linked / latest versions
            if keep.iter().any(|k| k == &version) {
                continue;
            }

            // A keg modified inside the grace window may belong to an install
            // that has extracted but not yet linked/recorded it. Skip it (and
            // fail safe if the mtime cannot be read).
            if is_within_grace(&version_entry.path(), now, grace) {
                continue;
            }

            // This is an old version, remove it
            let size = dir_size(&version_entry.path())?;
            total_size += size;
            count += 1;

            if dry_run {
                crate::outln!(
                    "  {} {}/{} ({})",
                    style("Would remove:").yellow(),
                    pkg_name,
                    version,
                    format_size(size, BINARY)
                );
            } else {
                // Unlink first: a symlink for a file that exists in this old
                // keg but not in the current one would otherwise be left
                // dangling after the keg is gone.
                stout_install::unlink_package(version_entry.path(), &paths.prefix)
                    .with_context(|| format!("failed to unlink {}/{}", pkg_name, version))?;
                stout_install::remove_package(&paths.cellar, &pkg_name, &version)?;
                crate::outln!(
                    "  {} Removed old version: {}/{} ({})",
                    style("✓").green(),
                    pkg_name,
                    version,
                    format_size(size, BINARY)
                );
            }
        }

        // Remove package directory if empty (no versions left)
        if !dry_run && pkg_dir.read_dir()?.next().is_none() {
            let _ = std::fs::remove_dir(&pkg_dir);
        }
    }

    Ok((total_size, count))
}

/// Resolve the version directory that the active `opt/<name>` link points to.
fn linked_version(paths: &Paths, name: &str) -> Option<String> {
    let opt_link = paths.prefix.join("opt").join(name);
    let target = std::fs::read_link(&opt_link).ok()?;
    target.file_name().map(|n| n.to_string_lossy().to_string())
}

/// Prune only symlinks and directories from prefix
fn prune_prefix_only(paths: &Paths, dry_run: bool) -> Result<(u64, usize)> {
    let mut total_size = 0u64;
    let mut count = 0usize;

    // Check for broken symlinks in prefix directories
    for subdir in &["bin", "sbin", "lib", "include", "share", "etc", "opt"] {
        let dir = paths.prefix.join(subdir);
        if !dir.exists() {
            continue;
        }

        let result = prune_broken_symlinks(&dir, dry_run)?;
        total_size += result.0;
        count += result.1;
    }

    if count > 0 && !dry_run {
        crate::outln!("  {} Pruned {} broken symlinks", style("✓").green(), count);
    }

    Ok((total_size, count))
}

/// Remove broken symlinks from a directory
fn prune_broken_symlinks(dir: &Path, dry_run: bool) -> Result<(u64, usize)> {
    let mut total_size = 0u64;
    let mut count = 0usize;

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_symlink() {
            // Check if symlink target exists
            if !path.exists() {
                count += 1;
                if dry_run {
                    crate::outln!(
                        "  {} {} (broken symlink)",
                        style("Would remove:").yellow(),
                        path.display()
                    );
                } else {
                    std::fs::remove_file(&path)?;
                }
            }
        } else if path.is_dir() {
            let result = prune_broken_symlinks(&path, dry_run)?;
            total_size += result.0;
            count += result.1;

            // Remove empty directories
            if !dry_run {
                if let Ok(mut entries) = std::fs::read_dir(&path) {
                    if entries.next().is_none() {
                        let _ = std::fs::remove_dir(&path);
                    }
                }
            }
        }
    }

    Ok((total_size, count))
}

/// Clean all files in a directory
fn clean_directory(dir: &Path, dry_run: bool) -> Result<(u64, usize)> {
    let mut total_size = 0u64;
    let mut count = 0usize;

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;

        // Skip symlinks: following them could escape the cache directory and
        // delete (or count) files outside of it.
        if file_type.is_symlink() {
            continue;
        }

        if file_type.is_file() {
            let size = entry.metadata()?.len();
            total_size += size;
            count += 1;

            if !dry_run {
                std::fs::remove_file(entry.path())?;
            }
        } else if file_type.is_dir() {
            let result = clean_directory(&entry.path(), dry_run)?;
            total_size += result.0;
            count += result.1;

            if !dry_run {
                let _ = std::fs::remove_dir(entry.path());
            }
        }
    }

    Ok((total_size, count))
}

/// Calculate total size of a directory
fn dir_size(path: &Path) -> Result<u64> {
    let mut total = 0u64;

    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(0);
    }
    if meta.is_file() {
        return Ok(meta.len());
    }

    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let file_type = entry.file_type()?;

        // Skip symlinks so we never count (or later delete) files outside the
        // directory tree.
        if file_type.is_symlink() {
            continue;
        }

        if file_type.is_file() {
            total += entry.metadata()?.len();
        } else if file_type.is_dir() {
            total += dir_size(&entry.path())?;
        }
    }

    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp prefix + state dir, removed on drop.
    struct TempPaths {
        dir: std::path::PathBuf,
        paths: Paths,
    }

    impl Drop for TempPaths {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn temp_paths(tag: &str) -> TempPaths {
        let dir =
            std::env::temp_dir().join(format!("stout-cleanup-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prefix = dir.join("prefix");
        let stout = dir.join("stout");
        std::fs::create_dir_all(prefix.join("Cellar")).unwrap();
        std::fs::create_dir_all(&stout).unwrap();
        TempPaths {
            dir,
            paths: Paths::new(stout, prefix),
        }
    }

    /// CRITICAL regression: with no state entry the previous code deleted every
    /// version directory of the package. Cleanup must leave it untouched.
    #[test]
    fn cleanup_skips_untracked_cellar_packages() {
        let tp = temp_paths("untracked");
        let paths = &tp.paths;
        let pkg = paths.cellar.join("foo");
        std::fs::create_dir_all(pkg.join("1.0")).unwrap();
        std::fs::create_dir_all(pkg.join("2.0")).unwrap();

        let installed = InstalledPackages::default();
        let (freed, count) =
            scrub_old_versions_with_grace(paths, &installed, &[], false, std::time::Duration::ZERO)
                .unwrap();

        assert_eq!(count, 0);
        assert_eq!(freed, 0);
        assert!(pkg.join("1.0").exists());
        assert!(pkg.join("2.0").exists());
    }

    #[test]
    fn cleanup_removes_old_versions_when_tracked() {
        let tp = temp_paths("tracked");
        let paths = &tp.paths;
        let pkg = paths.cellar.join("foo");
        std::fs::create_dir_all(pkg.join("1.0")).unwrap();
        std::fs::create_dir_all(pkg.join("2.0")).unwrap();

        let mut installed = InstalledPackages::default();
        installed.add("foo", "2.0", 0, true);
        installed.save(paths).unwrap();

        let (_freed, count) =
            scrub_old_versions_with_grace(paths, &installed, &[], false, std::time::Duration::ZERO)
                .unwrap();

        assert_eq!(count, 1);
        assert!(!pkg.join("1.0").exists());
        assert!(pkg.join("2.0").exists());
    }

    /// Even when the state file and the on-disk Cellar disagree, the version the
    /// active `opt` link resolves to must never be deleted.
    #[test]
    fn cleanup_keeps_linked_keg_on_state_mismatch() {
        let tp = temp_paths("linked-mismatch");
        let paths = &tp.paths;
        let pkg = paths.cellar.join("foo");
        std::fs::create_dir_all(pkg.join("1.0")).unwrap();
        std::fs::create_dir_all(pkg.join("0.9")).unwrap();

        std::fs::create_dir_all(paths.prefix.join("opt")).unwrap();
        std::os::unix::fs::symlink("../Cellar/foo/0.9", paths.prefix.join("opt").join("foo"))
            .unwrap();

        let mut installed = InstalledPackages::default();
        installed.add("foo", "1.0", 0, true);
        installed.save(paths).unwrap();

        let (_freed, count) =
            scrub_old_versions_with_grace(paths, &installed, &[], false, std::time::Duration::ZERO)
                .unwrap();

        assert_eq!(count, 0);
        assert!(pkg.join("1.0").exists());
        assert!(pkg.join("0.9").exists());
    }

    /// An untracked package the user named explicitly may be cleaned, keeping
    /// the Cellar's latest version.
    #[test]
    fn cleanup_named_untracked_package_keeps_latest() {
        let tp = temp_paths("named");
        let paths = &tp.paths;
        let pkg = paths.cellar.join("foo");
        std::fs::create_dir_all(pkg.join("1.0")).unwrap();
        std::fs::create_dir_all(pkg.join("2.0")).unwrap();

        let installed = InstalledPackages::default();
        let (_freed, count) = scrub_old_versions_with_grace(
            paths,
            &installed,
            &["foo".to_string()],
            false,
            std::time::Duration::ZERO,
        )
        .unwrap();

        assert_eq!(count, 1);
        assert!(!pkg.join("1.0").exists());
        assert!(pkg.join("2.0").exists());
    }

    /// Dry-run must report what would be removed without deleting anything.
    #[test]
    fn cleanup_dry_run_reports_without_deleting() {
        let tp = temp_paths("dry-run");
        let paths = &tp.paths;
        let pkg = paths.cellar.join("foo");
        std::fs::create_dir_all(pkg.join("1.0")).unwrap();
        std::fs::create_dir_all(pkg.join("2.0")).unwrap();

        let mut installed = InstalledPackages::default();
        installed.add("foo", "2.0", 0, true);
        installed.save(paths).unwrap();

        let (_freed, count) =
            scrub_old_versions_with_grace(paths, &installed, &[], true, std::time::Duration::ZERO)
                .unwrap();

        assert_eq!(count, 1);
        assert!(pkg.join("1.0").exists());
        assert!(pkg.join("2.0").exists());
    }

    /// A keg extracted by a concurrent install/upgrade but not yet linked or
    /// recorded must not be scrubbed.
    #[test]
    fn cleanup_skips_recently_modified_keg() {
        let tp = temp_paths("grace");
        let paths = &tp.paths;
        let pkg = paths.cellar.join("foo");
        std::fs::create_dir_all(pkg.join("1.0")).unwrap();
        std::fs::create_dir_all(pkg.join("2.0")).unwrap();

        let mut installed = InstalledPackages::default();
        installed.add("foo", "2.0", 0, true);
        installed.save(paths).unwrap();

        // Freshly created kegs are inside any non-zero grace window.
        let (_freed, count) = scrub_old_versions(paths, &installed, &[], false).unwrap();

        assert_eq!(count, 0);
        assert!(pkg.join("1.0").exists());
        assert!(pkg.join("2.0").exists());
    }

    /// `--scrub`/`--prune 0` is a full cache wipe: downloads for installed
    /// formulae must be removed too.
    #[test]
    fn cleanup_scrub_removes_downloads_for_installed_packages() {
        let tp = temp_paths("scrub-downloads");
        let paths = &tp.paths;
        let downloads = paths.stout_dir.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let bottle = downloads.join("foo-1.0-arm64_sonoma.tar.gz");
        std::fs::write(&bottle, b"bottle").unwrap();

        let mut installed = InstalledPackages::default();
        installed.add("foo", "1.0", 0, true);
        installed.save(paths).unwrap();

        let (freed, count) = clean_files(&downloads, None, false, false).unwrap();

        assert_eq!(count, 1);
        assert_eq!(freed, 6);
        assert!(!bottle.exists());
    }

    /// `--scrub`/`--prune 0` is a full cache wipe: cask artifacts for installed
    /// casks must be removed too.
    #[test]
    fn cleanup_scrub_removes_artifacts_for_installed_casks() {
        let tp = temp_paths("scrub-casks");
        let paths = &tp.paths;
        let cache_dir = paths.stout_dir.join("cache").join("casks");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let dmg = cache_dir.join("firefox.dmg");
        std::fs::write(&dmg, b"dmg").unwrap();
        std::fs::write(
            paths.stout_dir.join("casks.json"),
            r#"{"casks":{"firefox":{}}}"#,
        )
        .unwrap();

        let (freed, count) = clean_files(&cache_dir, None, false, false).unwrap();

        assert_eq!(count, 1);
        assert_eq!(freed, 3);
        assert!(!dmg.exists());
    }
}
