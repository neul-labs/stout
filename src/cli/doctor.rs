//! Doctor command - check system health

use super::CliContext;
use anyhow::Result;
use clap::Args as ClapArgs;
use console::style;
use std::io::Write;
#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};
use stout_index::Database;
use stout_install::cellar::{scan_cellar, CellarPackage};
use stout_install::{relocate_bottle, scan_unrelocated_files};
use stout_state::{Config, InstalledPackages, Paths};

#[derive(ClapArgs)]
pub struct Args {
    /// Apply local, unprivileged repairs. Network installs/reinstalls and
    /// ownership changes via sudo additionally require --yes.
    #[arg(long)]
    pub fix: bool,

    /// Consent to the privileged/network parts of --fix: downloading packages,
    /// reinstalling kegs, and running `sudo chown`. Without it those steps are
    /// reported but not performed, so --fix stays safe in a pipeline.
    #[arg(long)]
    pub yes: bool,
}

/// Results from fixing upgrade-related issues
#[derive(Debug, Default)]
pub struct UpgradeFixResults {
    pub placeholders_fixed: usize,
    pub signatures_fixed: usize,
    pub packages_reinstalled: Vec<String>,
    /// Packages whose placeholder scan or relocation failed.
    ///
    /// An I/O error here used to be counted as "nothing to fix", which let
    /// doctor report a clean bill of health for an unreadable keg.
    pub scan_failures: Vec<String>,
    #[cfg(target_os = "macos")]
    pub packages_with_broken_sigs: Vec<(String, usize)>, // (pkg_name, broken_count)
}

/// Check and optionally fix issues: unresolved placeholders and invalid code signatures.
/// If packages is empty, checks/fixes all packages in Cellar (used by doctor).
/// If packages is non-empty, checks/fixes only those packages (used by upgrade).
/// If should_fix is false, only scans and counts issues without modifying files.
/// If should_fix is true, applies local repairs. Packages with unfixable
/// signatures are reinstalled only when allow_network is also true.
pub async fn fix_upgrade_issues(
    packages: Vec<String>,
    paths: &Paths,
    should_fix: bool,
) -> Result<UpgradeFixResults> {
    let cellar_packages = scan_cellar(&paths.cellar)?;
    fix_upgrade_issues_with_cellar(packages, &cellar_packages, paths, should_fix, should_fix).await
}

/// [`fix_upgrade_issues`] with a pre-scanned Cellar, so callers that already
/// hold the package list (for example `doctor`) do not walk it twice.
pub async fn fix_upgrade_issues_with_cellar(
    packages: Vec<String>,
    cellar_packages: &[CellarPackage],
    paths: &Paths,
    should_fix: bool,
    // Only consulted by the macOS signature-reinstall path.
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] allow_network: bool,
) -> Result<UpgradeFixResults> {
    use rayon::prelude::*;

    let mut results = UpgradeFixResults::default();

    // Resolve the requested names once: the previous nested `find` made this
    // O(packages × cellar) and it ran again for every check below.
    let by_name: std::collections::HashMap<&str, &CellarPackage> = cellar_packages
        .iter()
        .map(|p| (p.name.as_str(), p))
        .collect();
    let targets: Vec<&CellarPackage> = if packages.is_empty() {
        cellar_packages.iter().collect()
    } else {
        packages
            .iter()
            .filter_map(|name| by_name.get(name.as_str()).copied())
            .collect()
    };

    // Check/fix unresolved placeholders. Kegs are independent, so process them
    // concurrently instead of one at a time; both helpers also parallelize
    // within a keg, and rayon shares the same pool for the nested work.
    let placeholder_results: Vec<(usize, Option<String>)> = targets
        .par_iter()
        .map(|pkg| {
            if should_fix {
                match relocate_bottle(&pkg.path, &paths.prefix) {
                    Ok(report) => (report.changed_count(), None),
                    Err(e) => (0, Some(format!("could not relocate {}: {}", pkg.name, e))),
                }
            } else {
                // When not fixing, scan for unresolved placeholders without
                // modifying them.
                match scan_unrelocated_files(&pkg.path) {
                    Ok(unrelocated) => (unrelocated.len(), None),
                    Err(e) => (0, Some(format!("could not scan {}: {}", pkg.name, e))),
                }
            }
        })
        .collect();
    for (count, failure) in placeholder_results {
        results.placeholders_fixed += count;
        if let Some(failure) = failure {
            results.scan_failures.push(failure);
        }
    }

    // Check/fix code signatures on macOS and reinstall if necessary
    #[cfg(target_os = "macos")]
    {
        // Signature state for one keg, gathered in parallel.
        struct SignatureCheck {
            fixed: usize,
            broken: Option<(String, usize)>,
            needs_reinstall: bool,
        }

        let checks: Vec<SignatureCheck> = targets
            .par_iter()
            .map(|pkg| {
                if should_fix {
                    let (fixed, still_broken) = check_and_fix_signatures(&pkg.path);
                    let needs_reinstall = !still_broken.is_empty();
                    SignatureCheck {
                        fixed,
                        broken: needs_reinstall.then(|| (pkg.name.clone(), still_broken.len())),
                        needs_reinstall,
                    }
                } else {
                    // When not fixing, only scan for broken signatures
                    let broken_count = find_broken_signatures(&pkg.path).len();
                    SignatureCheck {
                        fixed: 0,
                        broken: (broken_count > 0).then(|| (pkg.name.clone(), broken_count)),
                        needs_reinstall: false,
                    }
                }
            })
            .collect();

        let mut packages_to_reinstall = Vec::new();
        for check in checks {
            results.signatures_fixed += check.fixed;
            if let Some(entry) = check.broken {
                if check.needs_reinstall {
                    packages_to_reinstall.push(entry.0.clone());
                }
                results.packages_with_broken_sigs.push(entry);
            }
        }

        // Reinstall packages that still have broken signatures (only when fixing)
        if should_fix && allow_network && !packages_to_reinstall.is_empty() {
            let reinstall_args = crate::cli::reinstall::Args {
                formulas: packages_to_reinstall.clone(),
                build_from_source: false,
                head: false,
                keep_bottles: false,
            };
            match crate::cli::reinstall::run(reinstall_args).await {
                Ok(_) => {
                    results.packages_reinstalled = packages_to_reinstall;
                }
                Err(e) => {
                    return Err(e);
                }
            }
        }
    }

    Ok(results)
}

/// Find all Mach-O binary files in a package directory.
#[cfg(target_os = "macos")]
fn walk_macho_files(pkg_path: &std::path::Path) -> Vec<std::path::PathBuf> {
    use walkdir::WalkDir;

    WalkDir::new(pkg_path)
        .into_iter()
        .filter_entry(|e| e.file_name().to_str().is_some_and(|n| !n.starts_with('.')))
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let metadata = std::fs::symlink_metadata(entry.path()).ok()?;
            if !metadata.is_file() {
                return None;
            }
            if !is_macho_file(entry.path()) {
                return None;
            }
            Some(entry.path().to_path_buf())
        })
        .collect()
}

/// Find all files with invalid code signatures in a package directory.
#[cfg(target_os = "macos")]
fn find_broken_signatures(pkg_path: &std::path::Path) -> Vec<std::path::PathBuf> {
    use rayon::prelude::*;

    // `verify_codesign` shells out to `codesign` (~40ms per call), so a keg
    // with thousands of Mach-O files is dominated by these spawns. Check files
    // concurrently; rayon spreads them across the pool.
    walk_macho_files(pkg_path)
        .into_par_iter()
        .filter(|path| !verify_codesign(path))
        .collect()
}

/// Check and fix code signatures for a package directory.
/// Returns (fixed_count, still_broken_files)
#[cfg(target_os = "macos")]
fn check_and_fix_signatures(pkg_path: &std::path::Path) -> (usize, Vec<std::path::PathBuf>) {
    use rayon::prelude::*;

    let broken = find_broken_signatures(pkg_path);

    let mut fixed = 0usize;
    let mut still_broken = Vec::new();

    for (file, resigned) in broken
        .into_par_iter()
        .map(|file| {
            let resigned = resign_file(&file);
            (file, resigned)
        })
        .collect::<Vec<_>>()
    {
        if resigned {
            fixed += 1;
        } else {
            still_broken.push(file);
        }
    }

    (fixed, still_broken)
}

/// Restore ownership of root-owned managed paths to the invoking user.
/// Returns `(fixed, failed)`.
///
/// When running as root (e.g. `sudo stout doctor --fix --yes`) this chowns
/// directly; otherwise it invokes `sudo chown` (prompting for a password if
/// needed). Only reached when the caller consented via `--yes`.
#[cfg(unix)]
fn fix_ownership(
    root_owned: &[std::path::PathBuf],
) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
    let (uid, gid) = match invoking_user_ids() {
        Some(ids) => ids,
        None => return (Vec::new(), root_owned.to_vec()),
    };
    let running_as_root = current_uid().map(|u| u == 0).unwrap_or(false);

    // Explain the password prompt before sudo emits it. Without this the
    // prompt appears mid-line with no indication of what is being authorised.
    if !running_as_root && !root_owned.is_empty() {
        crate::outln!();
        crate::outln!(
            "    {} {} path(s) are owned by root. Restoring ownership to {}:{} requires administrator access.",
            style("!").yellow(),
            root_owned.len(),
            uid,
            gid
        );
        for path in root_owned {
            crate::outln!("      {}", style(path.display().to_string()).dim());
        }
        crate::outln!(
            "    {} sudo will ask for your password to run: chown -R {}:{} <path>",
            style("!").yellow(),
            uid,
            gid
        );
        // Flush before sudo writes its prompt to the same terminal.
        let _ = std::io::stdout().flush();
    }

    let mut fixed = Vec::new();
    let mut failed = Vec::new();
    for path in root_owned {
        let mut cmd = if running_as_root {
            stout_util::tool_command("chown")
        } else {
            let mut c = stout_util::tool_command("sudo");
            c.arg("chown");
            c
        };
        match cmd
            .arg("-R")
            .arg(format!("{}:{}", uid, gid))
            .arg(path)
            .status()
        {
            Ok(status) if status.success() => fixed.push(path.clone()),
            _ => failed.push(path.clone()),
        }
    }
    (fixed, failed)
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    let out = stout_util::tool_command("id").arg("-u").output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(unix)]
fn current_gid() -> Option<u32> {
    let out = stout_util::tool_command("id").arg("-g").output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// The uid/gid ownership should be restored to: the user that invoked sudo, or
/// the current user if not running under sudo.
#[cfg(unix)]
fn invoking_user_ids() -> Option<(u32, u32)> {
    let uid = std::env::var("SUDO_UID")
        .ok()
        .and_then(|s| s.parse().ok())
        .or_else(current_uid)?;
    let gid = std::env::var("SUDO_GID")
        .ok()
        .and_then(|s| s.parse().ok())
        .or_else(current_gid)?;
    Some((uid, gid))
}

pub async fn run(args: Args) -> Result<()> {
    let CliContext { paths, .. } = CliContext::load()?;

    crate::outln!("\n{}", style("stout doctor").cyan().bold());
    crate::outln!("{}\n", style("Checking system health...").dim());

    let mut issues = 0;

    // Check stout directory
    crate::outprint!("  Checking stout directory... ");
    if paths.stout_dir.exists() {
        crate::outln!("{}", style("✓").green());
    } else {
        crate::outln!(
            "{} (will be created on first use)",
            style("missing").yellow()
        );
    }

    // Check config. The loader now rejects unknown keys, but we scan first so
    // a typo is reported as a list of offending keys rather than a raw parse
    // error.
    crate::outprint!("  Checking configuration... ");
    match stout_state::unknown_keys(&paths) {
        Ok(unknown) if !unknown.is_empty() => {
            crate::outln!("{}", style("✗").red());
            crate::outln!(
                "    {} {} unrecognized key{} in {}",
                style("!").yellow(),
                unknown.len(),
                if unknown.len() == 1 { "" } else { "s" },
                paths.config_file().display()
            );
            for key in &unknown {
                crate::outln!("      {} {}", style("•").dim(), style(key).yellow());
            }
            crate::outln!("    {}", style("Remove them or fix the spelling.").dim());
            issues += 1;
        }
        Ok(_) => match Config::load(&paths) {
            Ok(_) => crate::outln!("{}", style("✓").green()),
            Err(e) => {
                crate::outln!("{}", style("✗").red());
                crate::outln!("    {}", style(format!("Error: {}", e)).red());
                issues += 1;
            }
        },
        Err(e) => {
            crate::outln!("{}", style("✗").red());
            crate::outln!("    {} could not scan config: {}", style("!").yellow(), e);
            issues += 1;
        }
    }

    // Check index
    crate::outprint!("  Checking formula index... ");
    match Database::open(paths.index_db()) {
        Ok(db) => match db.is_initialized() {
            Ok(true) => match db.formula_count() {
                Ok(count) => crate::outln!("{} ({} formulas)", style("✓").green(), count),
                Err(e) => {
                    crate::outln!("{}", style("✗").red());
                    crate::outln!(
                        "    {}",
                        style(format!("Error reading formula count: {}", e)).red()
                    );
                    issues += 1;
                }
            },
            Ok(false) => {
                crate::outln!("{}", style("not initialized").yellow());
                crate::outln!("    {}", style("Run 'stout update' to initialize").dim());
            }
            Err(e) => {
                crate::outln!("{}", style("✗").red());
                crate::outln!(
                    "    {}",
                    style(format!("Error checking index state: {}", e)).red()
                );
                issues += 1;
            }
        },
        Err(e) => {
            crate::outln!("{}", style("✗").red());
            crate::outln!("    {}", style(format!("Error: {}", e)).red());
            issues += 1;
        }
    }

    // Check Homebrew prefix
    crate::outprint!("  Checking Homebrew prefix... ");
    if paths.prefix.exists() {
        crate::outln!("{} ({})", style("✓").green(), paths.prefix.display());
    } else {
        crate::outln!("{}", style("not found").yellow());
        crate::outln!(
            "    {}",
            style(format!("Expected at: {}", paths.prefix.display())).dim()
        );
    }

    // Check Cellar
    crate::outprint!("  Checking Cellar... ");
    if paths.cellar.exists() {
        match std::fs::read_dir(&paths.cellar) {
            Ok(dir) => {
                let count = dir.count();
                crate::outln!("{} ({} packages)", style("✓").green(), count);
            }
            Err(e) => {
                crate::outln!("{}", style("✗").red());
                crate::outln!(
                    "    {}",
                    style(format!("Error reading Cellar: {}", e)).red()
                );
                issues += 1;
            }
        }
    } else {
        crate::outln!("{}", style("not found").yellow());
    }

    // Check for dangling symlinks in the link farm (bin, sbin, lib, share, opt)
    crate::outprint!("  Checking for broken symlinks... ");
    std::io::stdout().flush().ok();
    let link_roots: Vec<std::path::PathBuf> = ["bin", "sbin", "lib", "share", "opt"]
        .iter()
        .map(|dir| paths.prefix.join(dir))
        .collect();
    let dangling = find_dangling_symlinks(&link_roots);
    if dangling.is_empty() {
        crate::outln!("{}", style("✓").green());
    } else {
        crate::outln!("{} ({} broken)", style("!").yellow(), dangling.len());
        for path in dangling.iter().take(20) {
            crate::outln!("    {}", style(path.display().to_string()).dim());
        }
        if dangling.len() > 20 {
            crate::outln!(
                "    {}",
                style(format!("... and {} more", dangling.len() - 20)).dim()
            );
        }
        crate::outln!(
            "    {}",
            style("Reinstall or relink the owning package, or remove the stale link").dim()
        );
        issues += 1;
    }

    // Check installed state
    crate::outprint!("  Checking installed packages state... ");
    match InstalledPackages::load(&paths) {
        Ok(installed) => {
            crate::outln!("{} ({} tracked)", style("✓").green(), installed.count());
        }
        Err(e) => {
            crate::outln!("{}", style("✗").red());
            crate::outln!("    {}", style(format!("Error: {}", e)).red());
            issues += 1;
        }
    }

    // Check for root-owned managed paths (e.g. left behind by a `sudo stout` run)
    #[cfg(unix)]
    {
        crate::outprint!("  Checking file ownership... ");
        std::io::stdout().flush().ok();
        let root_owned = paths.root_owned_paths();
        if root_owned.is_empty() {
            crate::outln!("{}", style("✓").green());
        } else if args.fix && args.yes {
            let (fixed, failed) = fix_ownership(&root_owned);
            for path in &fixed {
                crate::outln!(
                    "    {} Restored ownership of {}",
                    style("✓").green(),
                    path.display()
                );
            }
            for path in &failed {
                crate::outln!(
                    "    {} Could not fix {} (run 'sudo chown -R $(whoami) {}')",
                    style("✗").red(),
                    path.display(),
                    path.display()
                );
                issues += 1;
            }
        } else if args.fix {
            // `--fix` alone must not escalate privileges in a pipeline.
            crate::outln!("{} ({} root-owned)", style("!").yellow(), root_owned.len());
            for path in &root_owned {
                crate::outln!("    {}", style(path.display().to_string()).dim());
            }
            crate::outln!(
                "    {}",
                style("Re-run with 'stout doctor --fix --yes' to restore ownership via sudo").dim()
            );
            issues += 1;
        } else {
            crate::outln!("{} ({} root-owned)", style("!").yellow(), root_owned.len());
            for path in &root_owned {
                crate::outln!("    {}", style(path.display().to_string()).dim());
            }
            crate::outln!(
                "    {}",
                style("Run 'stout doctor --fix --yes' to restore ownership").dim()
            );
            issues += 1;
        }
    }

    // Scan Cellar once for both drift and placeholder checks.
    //
    // `None` means there is no Cellar; `Some(Err(_))` means it exists but
    // could not be read, which must be reported rather than folded into
    // "nothing installed".
    let cellar_scan = if paths.cellar.exists() {
        Some(scan_cellar(&paths.cellar))
    } else {
        None
    };

    // Check for Homebrew drift (Cellar + Caskroom)
    crate::outprint!("  Checking for Homebrew drift... ");
    std::io::stdout().flush().ok();
    match &cellar_scan {
        Some(Ok(_)) => {
            match InstalledPackages::load(&paths) {
                Ok(installed) => match crate::cli::sync::detect_drift(&installed, &paths) {
                    Err(e) => {
                        crate::outln!("{}", style("✗").red());
                        crate::outln!(
                            "    {}",
                            style(format!("Error detecting drift: {}", e)).red()
                        );
                        issues += 1;
                    }
                    Ok(changes) if changes.is_empty() => {
                        crate::outln!("{}", style("✓").green());
                    }
                    Ok(changes) if args.fix => {
                        crate::outln!();
                        // Apply the very list that was just detected so the
                        // reported drift and the applied changes agree.
                        match crate::cli::sync::apply_drift_changes(&paths, &changes).await {
                            Ok(descriptions) if !descriptions.is_empty() => {
                                for desc in &descriptions {
                                    crate::outln!("    {} {}", style("✓").green(), desc);
                                }
                            }
                            Ok(_) => {
                                crate::outln!("    {} no changes needed", style("✓").green());
                            }
                            Err(e) => {
                                crate::outln!("    {} sync failed: {}", style("✗").red(), e);
                                issues += 1;
                            }
                        }
                    }
                    Ok(changes) => {
                        use crate::cli::sync::DriftChange;

                        let (mut added, mut removed, mut changed) = (0usize, 0usize, 0usize);
                        for change in &changes {
                            match change {
                                DriftChange::FormulaAdded { .. }
                                | DriftChange::CaskAdded { .. } => added += 1,
                                DriftChange::FormulaRemoved { .. }
                                | DriftChange::CaskRemoved { .. } => removed += 1,
                                DriftChange::FormulaVersionChanged { .. }
                                | DriftChange::CaskVersionChanged { .. } => changed += 1,
                            }
                        }
                        let total_drift = changes.len();
                        crate::outln!("{}", style(format!("{} drifted", total_drift)).yellow());
                        if added > 0 {
                            crate::outln!(
                                "    {} {} in Homebrew but not tracked",
                                style(format!("{}", added)).yellow(),
                                if added == 1 { "package" } else { "packages" }
                            );
                        }
                        if removed > 0 {
                            crate::outln!(
                                "    {} {} tracked but not in Homebrew",
                                style(format!("{}", removed)).yellow(),
                                if removed == 1 { "package" } else { "packages" }
                            );
                        }
                        if changed > 0 {
                            crate::outln!(
                                "    {} {} with version mismatch",
                                style(format!("{}", changed)).yellow(),
                                if changed == 1 { "package" } else { "packages" }
                            );
                        }
                        crate::outln!(
                            "    {}",
                            style("Run 'stout sync' or 'stout doctor --fix' to reconcile").dim()
                        );
                        issues += 1;
                    }
                },
                Err(e) => {
                    crate::outln!("{}", style("✗").red());
                    crate::outln!(
                        "    {}",
                        style(format!("Error reading installed state: {}", e)).red()
                    );
                    issues += 1;
                }
            }
        }
        Some(Err(e)) => {
            crate::outln!("{}", style("✗").red());
            crate::outln!(
                "    {}",
                style(format!("Error scanning Cellar: {}", e)).red()
            );
            issues += 1;
        }
        None => {
            crate::outln!("{}", style("skipped (no Cellar)").dim());
        }
    }

    // Check patchelf on Linux (required for ELF binary relocation)
    #[cfg(target_os = "linux")]
    {
        crate::outprint!("  Checking patchelf (ELF relocator)... ");
        if std::process::Command::new("patchelf")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            crate::outln!("{}", style("✓").green());
        } else {
            crate::outln!("{}", style("✗ not found").red());
            crate::outln!(
                "    {}",
                style("patchelf is required for Homebrew bottles to work on Linux").yellow()
            );
            crate::outln!(
                "    {}",
                style("Install with: sudo apt install patchelf").dim()
            );
            issues += 1;
        }
    }

    // Check for unresolved placeholders and invalid signatures
    crate::outprint!("  Checking for unresolved placeholders... ");
    std::io::stdout().flush().ok();
    match &cellar_scan {
        None => {
            crate::outln!("{}", style("skipped (no Cellar)").dim());
        }
        Some(Err(e)) => {
            crate::outln!("{}", style("✗").red());
            crate::outln!(
                "    {}",
                style(format!("Error scanning Cellar: {}", e)).red()
            );
            issues += 1;
        }
        Some(Ok(cellar_packages)) => {
            crate::outln!();
            // Use fix_upgrade_issues_with_cellar with should_fix flag to control
            // behavior, reusing the Cellar scan done above.
            match fix_upgrade_issues_with_cellar(
                vec![],
                cellar_packages,
                &paths,
                args.fix,
                args.fix && args.yes,
            )
            .await
            {
                Ok(results) => {
                    for failure in &results.scan_failures {
                        crate::outln!("    {} {}", style("✗").red(), failure);
                    }
                    if !results.scan_failures.is_empty() {
                        issues += 1;
                    }
                    if args.fix {
                        // Report what was fixed
                        if results.placeholders_fixed > 0 {
                            crate::outln!(
                                "    {} Relocated {} placeholder files",
                                style("✓").green(),
                                results.placeholders_fixed
                            );
                        }
                        if results.signatures_fixed > 0 {
                            crate::outln!(
                                "    {} Re-signed {} files",
                                style("✓").green(),
                                results.signatures_fixed
                            );
                        }
                        if !results.packages_reinstalled.is_empty() {
                            crate::outln!(
                                "    {} Reinstalled {} corrupted package(s)",
                                style("✓").green(),
                                results.packages_reinstalled.len()
                            );
                        }
                        if results.placeholders_fixed == 0
                            && results.signatures_fixed == 0
                            && results.packages_reinstalled.is_empty()
                        {
                            crate::outln!("    {} No issues found", style("✓").green());
                        }
                    } else {
                        // Report what needs fixing
                        if results.placeholders_fixed == 0 {
                            crate::outln!(
                                "    {} No unresolved placeholders found",
                                style("✓").green()
                            );
                        } else {
                            crate::outln!(
                                "    {} {} unresolved placeholders",
                                style("⚠").yellow(),
                                results.placeholders_fixed
                            );
                            issues += 1;
                        }

                        // Report signature issues (macOS only)
                        #[cfg(target_os = "macos")]
                        {
                            if results.packages_with_broken_sigs.is_empty() {
                                crate::outln!(
                                    "    {} No invalid signatures found",
                                    style("✓").green()
                                );
                            } else {
                                let total_sigs: usize = results
                                    .packages_with_broken_sigs
                                    .iter()
                                    .map(|(_, c)| c)
                                    .sum();
                                crate::outln!(
                                    "    {} {} files with invalid signatures",
                                    style("⚠").yellow(),
                                    total_sigs
                                );
                                for (name, count) in &results.packages_with_broken_sigs {
                                    crate::outln!(
                                        "      {} {} ({} files)",
                                        style("•").dim(),
                                        name,
                                        count
                                    );
                                }
                                issues += 1;
                            }
                        }

                        #[cfg(target_os = "macos")]
                        let has_broken_sigs = !results.packages_with_broken_sigs.is_empty();
                        #[cfg(not(target_os = "macos"))]
                        let has_broken_sigs = false;

                        if results.placeholders_fixed > 0 || has_broken_sigs {
                            crate::outln!(
                                "    {}",
                                style("Run 'stout doctor --fix' to fix all issues").dim()
                            );
                        }
                    }
                }
                Err(e) => {
                    crate::outln!("    {} Failed to check issues: {}", style("✗").red(), e);
                    issues += 1;
                }
            }
        }
    }

    // Code signatures check is now integrated above (macOS only)

    // Check dynamic library dependencies (macOS only)
    #[cfg(target_os = "macos")]
    {
        use rayon::prelude::*;

        crate::outprint!("  Checking dynamic library dependencies... ");
        std::io::stdout().flush().ok();

        match &cellar_scan {
            Some(Ok(cellar_packages)) => {
                // A keg is immutable after install, so reuse `otool -L` output
                // from previous runs. Entries are keyed by keg path and
                // invalidated by a fingerprint of its Mach-O files.
                let cache_path = paths.stout_dir.join(super::linkage_cache::CACHE_FILE);
                let mut cache = super::linkage_cache::LinkageCache::load(&cache_path);
                let scanned: std::sync::Mutex<Vec<(String, super::linkage_cache::KegLinkage)>> =
                    std::sync::Mutex::new(Vec::new());

                // (pkg_name, [unique missing dylib paths])
                let affected: Vec<(String, Vec<String>)> = cellar_packages
                    .par_iter()
                    .filter_map(|pkg| {
                        let mut machos = walk_macho_files(&pkg.path);
                        machos.sort();
                        let keg_key = pkg.path.to_string_lossy().into_owned();
                        let fingerprint = super::linkage_cache::fingerprint(&machos);
                        let entry = match cache
                            .get(&pkg.path)
                            .filter(|entry| entry.fingerprint == fingerprint)
                        {
                            Some(entry) => entry.clone(),
                            None => {
                                let mut files = std::collections::BTreeMap::new();
                                for file in &machos {
                                    let relative = file
                                        .strip_prefix(&pkg.path)
                                        .unwrap_or(file)
                                        .to_string_lossy()
                                        .into_owned();
                                    files.insert(relative, macho_dylibs(file, &paths.prefix));
                                }
                                let entry = super::linkage_cache::KegLinkage { fingerprint, files };
                                if let Ok(mut scanned) = scanned.lock() {
                                    scanned.push((keg_key, entry.clone()));
                                }
                                entry
                            }
                        };

                        let mut seen = std::collections::HashSet::new();
                        for dylibs in entry.files.values() {
                            for dylib in dylibs {
                                if !Path::new(dylib).exists()
                                    && !is_python_ext_false_positive(dylib)
                                {
                                    seen.insert(dylib.clone());
                                }
                            }
                        }
                        if seen.is_empty() {
                            None
                        } else {
                            let mut missing: Vec<String> = seen.into_iter().collect();
                            missing.sort();
                            Some((pkg.name.clone(), missing))
                        }
                    })
                    .collect();

                let mut changed = false;
                if let Ok(scanned) = scanned.into_inner() {
                    for (keg, entry) in scanned {
                        cache.insert(Path::new(&keg), entry);
                        changed = true;
                    }
                }
                if cache.prune_missing() {
                    changed = true;
                }
                if changed {
                    if let Err(e) = cache.save(&cache_path) {
                        tracing::warn!(
                            "Failed to save linkage cache {}: {}",
                            cache_path.display(),
                            e
                        );
                    }
                }

                if affected.is_empty() {
                    crate::outln!("{}", style("✓").green());
                } else if args.fix {
                    crate::outln!();
                    // Group the missing dylibs by the package that should provide
                    // them, preserving a stable order for output.
                    let mut missing_by_pkg: std::collections::BTreeMap<String, Vec<String>> =
                        std::collections::BTreeMap::new();
                    for (_, dylibs) in &affected {
                        for dylib in dylibs {
                            if let Some(pkg) = package_from_dylib_path(dylib, &paths.prefix) {
                                missing_by_pkg.entry(pkg).or_default().push(dylib.clone());
                            }
                        }
                    }

                    // Packages already in the Cellar usually just lost their
                    // `opt` symlink (for example an interrupted link step). Repair
                    // the symlink instead of asking `install` for a package it
                    // will skip as "already installed".
                    let mut to_install = Vec::new();
                    let mut repaired = Vec::new();
                    for (pkg, dylibs) in &missing_by_pkg {
                        if repair_opt_link(pkg, dylibs, &paths.prefix, cellar_packages) {
                            repaired.push(pkg.clone());
                        } else {
                            to_install.push(pkg.clone());
                        }
                    }
                    for pkg in &repaired {
                        crate::outln!("    {} Repaired opt link for {}", style("✓").green(), pkg);
                    }

                    if !to_install.is_empty() {
                        crate::outln!(
                            "    {} Installing {} missing {}...",
                            style("→").cyan(),
                            to_install.len(),
                            if to_install.len() == 1 {
                                "dependency"
                            } else {
                                "dependencies"
                            }
                        );
                        for pkg in &to_install {
                            crate::outln!("      {} {}", style("•").dim(), pkg);
                        }
                        // Downloading and installing is a network action; do not
                        // let a non-interactive `--fix` fetch packages silently.
                        if args.yes {
                            let install_args = crate::cli::install::Args {
                                formulas: to_install.clone(),
                                ..Default::default()
                            };
                            if let Err(e) = crate::cli::install::run(install_args).await {
                                crate::outln!("    {} Install failed: {}", style("✗").red(), e);
                                issues += 1;
                            }
                        } else {
                            crate::outln!(
                                "    {}",
                                style("Re-run with 'stout doctor --fix --yes' to install them")
                                    .dim()
                            );
                            issues += 1;
                        }
                    }

                    // Verify against the filesystem: installing an already-present
                    // package does not necessarily fix a stale soname reference.
                    let still_missing: Vec<&String> = affected
                        .iter()
                        .flat_map(|(_, dylibs)| dylibs.iter())
                        .filter(|dylib| !Path::new(dylib.as_str()).exists())
                        .collect();

                    if still_missing.is_empty() {
                        if repaired.is_empty() && to_install.is_empty() {
                            crate::outln!(
                                "    {} could not determine packages to install",
                                style("✗").red()
                            );
                            issues += 1;
                        }
                    } else {
                        crate::outln!(
                            "    {} {} dylib(s) still missing after repair",
                            style("⚠").yellow(),
                            still_missing.len()
                        );
                        for dylib in &still_missing {
                            crate::outln!("      {} {}", style("•").dim(), dylib);
                        }
                        let dependents: Vec<&str> = affected
                            .iter()
                            .filter(|(_, dylibs)| dylibs.iter().any(|d| still_missing.contains(&d)))
                            .map(|(name, _)| name.as_str())
                            .collect();
                        crate::outln!(
                            "    {}",
                            style(format!(
                                "Reinstall the affected package(s) with 'stout reinstall {}' (the dependency soname may have changed)",
                                dependents.join(" ")
                            ))
                            .dim()
                        );
                        issues += 1;
                    }
                } else {
                    let total_missing: usize = affected.iter().map(|(_, m)| m.len()).sum();
                    crate::outln!(
                        "{}",
                        style(format!(
                            "{} missing dylib(s) across {} package(s)",
                            total_missing,
                            affected.len()
                        ))
                        .yellow()
                    );
                    for (name, missing) in &affected {
                        crate::outln!(
                            "    {} {} ({} missing dylib(s))",
                            style("⚠").yellow(),
                            name,
                            missing.len()
                        );
                        for dylib in missing {
                            crate::outln!("      {} {}", style("•").dim(), dylib);
                        }
                    }
                    crate::outln!(
                        "    {}",
                        style("Run 'stout doctor --fix --yes' to install missing dependencies, or 'stout upgrade <package>' if the dependency soname changed").dim()
                    );
                    issues += 1;
                }
            }
            // The drift check above already reported the scan error.
            Some(Err(_)) => {
                crate::outln!("{}", style("skipped (Cellar unreadable)").dim());
            }
            None => {
                crate::outln!("{}", style("skipped (no Cellar)").dim());
            }
        }
    }

    // Summary
    crate::outln!();
    if issues == 0 {
        crate::outln!("{}", style("Your system is ready to brew!").green().bold());
        crate::outln!();
        return Ok(());
    }

    crate::outln!(
        "{}",
        style(format!("Found {} issue(s)", issues)).yellow().bold()
    );
    crate::outln!();

    // Scripts use `stout doctor && ...` to gate on a healthy prefix, so a
    // reported issue must also fail the command.
    anyhow::bail!("doctor found {issues} issue(s)")
}

#[cfg(target_os = "macos")]
fn is_macho_file(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 4];
    if std::io::Read::read_exact(&mut file, &mut buf).is_err() {
        return false;
    }
    let magic = u32::from_be_bytes(buf);
    // Mach-O magic numbers (both endianness covered by BE read):
    // 0xFEEDFACE - 32-bit
    // 0xFEEDFACF - 64-bit
    // 0xCEFAEDFE - 32-bit little-endian (shows as 0xCEFAEDFE in BE)
    // 0xCFFAEDFE - 64-bit little-endian (shows as 0xCFFAEDFE in BE)
    matches!(magic, 0xFEEDFACE | 0xFEEDFACF | 0xCEFAEDFE | 0xCFFAEDFE)
}

#[cfg(target_os = "macos")]
fn verify_codesign(path: &Path) -> bool {
    let Ok(output) = std::process::Command::new("codesign")
        .arg("-v")
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
    else {
        return true; // can't check, assume OK
    };

    if output.status.success() {
        return true;
    }

    // "not signed at all" is normal for object files, scripts, etc.
    // Only flag if the binary HAS a signature that is actually invalid.
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("code object is not signed at all") {
        return true; // unsigned is fine
    }
    false // signature present but invalid
}

/// Install names recorded by `otool -L` for a Mach-O file.
///
/// Only absolute paths under the Homebrew prefix are returned: `@rpath`,
/// `@loader_path` and system libraries cannot be checked from here.
#[cfg(target_os = "macos")]
fn macho_dylibs(path: &Path, prefix: &std::path::Path) -> Vec<String> {
    let output = match std::process::Command::new("otool")
        .arg("-L")
        .arg(path)
        .output()
    {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };

    let prefix_str = prefix.to_string_lossy();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut seen = std::collections::HashSet::new();
    let mut dylibs = Vec::new();

    for line in stdout.lines().skip(1) {
        let line = line.trim();
        // Lines look like: "/path/to/lib.dylib (compatibility version X, current version Y)"
        if line.starts_with('@') {
            continue;
        }
        let dylib_path = line.find(" (").map_or(line, |idx| &line[..idx]);
        if !dylib_path.starts_with(prefix_str.as_ref()) {
            continue;
        }
        if seen.insert(dylib_path.to_string()) {
            dylibs.push(dylib_path.to_string());
        }
    }

    dylibs
}

/// Python C extensions embed the dotted module name in their install name, e.g.
/// `cryptography.hazmat.bindings._rust.abi3.so` when the actual file on disk is
/// `_rust.abi3.so` in the same directory.  Detect this by looking for `._` in the
/// filename and checking whether the suffix (the real filename) exists.
#[cfg(target_os = "macos")]
fn is_python_ext_false_positive(dylib_path: &str) -> bool {
    let path = std::path::Path::new(dylib_path);
    let parent = match path.parent() {
        Some(p) if p.exists() => p,
        _ => return false,
    };
    let filename = match path.file_name().and_then(|n| n.to_str()) {
        Some(f) => f,
        None => return false,
    };
    // e.g. "cryptography.hazmat.bindings._rust.abi3.so" → look for "._" marker
    if let Some(pos) = filename.find("._") {
        let real_name = &filename[pos + 1..]; // "_rust.abi3.so"
        return parent.join(real_name).exists();
    }
    false
}

/// Extract the Homebrew formula name from a dylib path under the prefix.
///
/// `/opt/homebrew/opt/capstone/lib/libcapstone.5.dylib`  → `capstone`
/// `/opt/homebrew/Cellar/simdjson/4.6.1/lib/…`           → `simdjson`
#[cfg(target_os = "macos")]
fn package_from_dylib_path(dylib_path: &str, prefix: &std::path::Path) -> Option<String> {
    let prefix_str = prefix.to_string_lossy();
    for subdir in &["opt", "Cellar"] {
        let needle = format!("{}/{}/", prefix_str, subdir);
        if let Some(rest) = dylib_path.strip_prefix(needle.as_str()) {
            return rest.split('/').next().map(|s| s.to_string());
        }
    }
    None
}

/// Return the path of `dylib_path` below `<prefix>/opt/<pkg>/`.
///
/// Used to check whether an already-installed keg can satisfy a missing dylib
/// before attempting an install.
#[cfg(target_os = "macos")]
fn opt_relative_path(dylib_path: &str, prefix: &Path, pkg: &str) -> Option<PathBuf> {
    let needle = format!("{}/opt/{}/", prefix.to_string_lossy(), pkg);
    dylib_path.strip_prefix(needle.as_str()).map(PathBuf::from)
}

/// Repair `<prefix>/opt/<pkg>` when every missing dylib can be satisfied by a
/// keg already in the Cellar.
///
/// This handles packages that are installed but whose `opt` symlink was lost
/// (for example after an interrupted link step), and aliases whose keg lives
/// under a different Cellar name (for example `ruby@4.0` → `Cellar/ruby`).
/// Returns `true` when all the dylibs now resolve through the link.
#[cfg(target_os = "macos")]
fn repair_opt_link(
    pkg: &str,
    dylibs: &[String],
    prefix: &Path,
    cellar_packages: &[CellarPackage],
) -> bool {
    use std::os::unix::fs::symlink;

    if !stout_state::is_safe_component(pkg) {
        return false;
    }

    // Prefer the keg whose Cellar name matches the requested package; otherwise
    // accept any keg that contains all the referenced files.
    let mut fallback: Option<&CellarPackage> = None;
    let mut matched: Option<&CellarPackage> = None;
    for candidate in cellar_packages {
        let satisfies = dylibs.iter().all(|dylib| {
            opt_relative_path(dylib, prefix, pkg)
                .map(|rel| candidate.path.join(rel).exists())
                .unwrap_or(false)
        });
        if !satisfies {
            continue;
        }
        if candidate.name == pkg {
            matched = Some(candidate);
            break;
        }
        if fallback.is_none() {
            fallback = Some(candidate);
        }
    }
    let Some(keg) = matched.or(fallback) else {
        return false;
    };

    let opt_dir = prefix.join("opt");
    let opt_link = opt_dir.join(pkg);
    let relative = match keg.path.strip_prefix(prefix) {
        Ok(rel) => Path::new("..").join(rel),
        Err(_) => keg.path.clone(),
    };

    match std::fs::read_link(&opt_link) {
        Ok(existing) => {
            let resolved = opt_dir.join(&existing);
            let points_to_keg = match (resolved.canonicalize(), keg.path.canonicalize()) {
                (Ok(a), Ok(b)) => a == b,
                _ => resolved == keg.path,
            };
            if points_to_keg {
                return true;
            }
            // Only repoint a link owned by the same Cellar package (a stale
            // version). A link owned by another package is a conflict.
            let same_package = resolved.parent().and_then(|p| p.file_name())
                == keg.path.parent().and_then(|p| p.file_name());
            if !same_package || std::fs::remove_file(&opt_link).is_err() {
                return false;
            }
        }
        Err(_) => match std::fs::symlink_metadata(&opt_link) {
            // A broken symlink can be replaced; a regular file must not be.
            Ok(meta) if meta.file_type().is_symlink() => {
                if std::fs::remove_file(&opt_link).is_err() {
                    return false;
                }
            }
            Ok(_) => return false,
            Err(_) => {}
        },
    }

    if std::fs::create_dir_all(&opt_dir).is_err() {
        return false;
    }
    symlink(&relative, &opt_link).is_ok() && opt_link.exists()
}

#[cfg(target_os = "macos")]
fn resign_file(path: &Path) -> bool {
    std::process::Command::new("codesign")
        .arg("--force")
        .arg("--sign")
        .arg("-")
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(all(test, target_os = "macos"))]
mod opt_link_tests {
    use super::*;

    fn package(name: &str, version: &str, path: PathBuf) -> CellarPackage {
        CellarPackage {
            name: name.to_string(),
            version: version.to_string(),
            path,
            receipt: None,
        }
    }

    #[test]
    fn repairs_missing_opt_link_for_installed_keg() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path();
        let keg = prefix.join("Cellar/brotli/1.2.1");
        std::fs::create_dir_all(keg.join("lib")).unwrap();
        std::fs::write(keg.join("lib/libbrotli.1.dylib"), b"").unwrap();

        let dylib = format!("{}/opt/brotli/lib/libbrotli.1.dylib", prefix.display());
        let packages = vec![package("brotli", "1.2.1", keg.clone())];

        assert!(repair_opt_link(
            "brotli",
            std::slice::from_ref(&dylib),
            prefix,
            &packages
        ));
        assert!(Path::new(&dylib).exists());
        assert_eq!(
            std::fs::read_link(prefix.join("opt/brotli")).unwrap(),
            Path::new("../Cellar/brotli/1.2.1")
        );
    }

    #[test]
    fn repairs_opt_link_through_formula_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path();
        let keg = prefix.join("Cellar/ruby/4.0.9");
        std::fs::create_dir_all(keg.join("lib")).unwrap();
        std::fs::write(keg.join("lib/libruby.4.0.dylib"), b"").unwrap();

        let dylib = format!("{}/opt/ruby@4.0/lib/libruby.4.0.dylib", prefix.display());
        let packages = vec![package("ruby", "4.0.9", keg.clone())];

        assert!(repair_opt_link(
            "ruby@4.0",
            std::slice::from_ref(&dylib),
            prefix,
            &packages
        ));
        assert!(Path::new(&dylib).exists());
    }

    #[test]
    fn does_not_claim_repair_when_keg_lacks_the_dylib() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path();
        let keg = prefix.join("Cellar/brotli/1.2.1");
        std::fs::create_dir_all(keg.join("lib")).unwrap();

        let dylib = format!("{}/opt/brotli/lib/libbrotli.1.dylib", prefix.display());
        let packages = vec![package("brotli", "1.2.1", keg)];

        assert!(!repair_opt_link("brotli", &[dylib], prefix, &packages));
    }
}

/// Collect symlinks under `roots` whose targets do not exist.
///
/// Directory symlinks are not descended into, which avoids cycles and keeps
/// the scan bounded. A dangling root itself is reported too.
fn find_dangling_symlinks(roots: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(file_type) if file_type.is_symlink() => {
                    if !path.exists() {
                        out.push(path);
                    }
                }
                Ok(file_type) if file_type.is_dir() => walk(&path, out),
                _ => {}
            }
        }
    }

    let mut out = Vec::new();
    for root in roots {
        match std::fs::symlink_metadata(root) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if !root.exists() {
                    out.push(root.clone());
                }
            }
            Ok(meta) if meta.is_dir() => walk(root, &mut out),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod scan_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    #[tokio::test]
    async fn unreadable_keg_is_reported_not_counted_as_clean() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

        // An unreadable keg makes the placeholder scan fail.
        let keg = paths.cellar.join("ghost/1.0.0");
        std::fs::create_dir_all(&keg).unwrap();
        let mut perms = std::fs::metadata(&keg).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&keg, perms).unwrap();

        let packages = vec![CellarPackage {
            name: "ghost".to_string(),
            version: "1.0.0".to_string(),
            path: keg.clone(),
            receipt: None,
        }];

        let results = fix_upgrade_issues_with_cellar(vec![], &packages, &paths, false, false)
            .await
            .unwrap();

        // Restore so the tempdir can be removed.
        std::fs::set_permissions(&keg, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(results.placeholders_fixed, 0);
        assert_eq!(
            results.scan_failures.len(),
            1,
            "{:?}",
            results.scan_failures
        );
        assert!(results.scan_failures[0].contains("ghost"));
    }

    #[test]
    fn detects_dangling_symlinks_in_link_farm() {
        let tmp = tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        std::fs::create_dir_all(prefix.join("lib")).unwrap();

        let live = prefix.join("lib/live");
        std::fs::write(&live, "x").unwrap();
        std::os::unix::fs::symlink(&live, prefix.join("bin/live")).unwrap();
        std::os::unix::fs::symlink(prefix.join("lib/missing"), prefix.join("bin/dead")).unwrap();

        let roots = vec![prefix.join("bin"), prefix.join("lib")];
        let dangling = find_dangling_symlinks(&roots);
        assert_eq!(dangling.len(), 1, "{dangling:?}");
        assert!(dangling[0].ends_with("bin/dead"));
    }
}
