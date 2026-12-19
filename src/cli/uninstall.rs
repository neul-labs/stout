//! Uninstall command

use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;
use stout_index::{Database, DependencyType};
use stout_install::{remove_package, scan_cellar, scan_cellar_package, unlink_package};
use stout_state::{Config, InstalledPackages, Paths};

use super::services;
use super::CliContext;

#[derive(ClapArgs)]
pub struct Args {
    /// Packages to uninstall (formulas or casks)
    #[arg(value_name = "PACKAGES")]
    pub formulas: Vec<String>,

    /// Remove even if other packages depend on it, or remove untracked Cellar packages
    #[arg(long, short = 'f')]
    pub force: bool,

    /// Show what would be done without doing it
    #[arg(long)]
    pub dry_run: bool,

    /// Treat all packages as casks
    #[arg(long)]
    pub cask: bool,

    /// Treat all packages as formulas
    #[arg(long, conflicts_with = "cask")]
    pub formula: bool,

    /// Remove all associated files (casks only; currently removes only the app)
    #[arg(long)]
    pub zap: bool,
}

/// Find all packages that depend on the given package.
pub(crate) fn find_dependents(
    name: &str,
    installed: &InstalledPackages,
    paths: &Paths,
    db: Option<&Database>,
) -> Vec<String> {
    let cellar_packages = scan_cellar(&paths.cellar).unwrap_or_default();
    find_dependents_with_cellar(name, installed, &cellar_packages, db)
}

/// Find all packages that depend on `name`, reusing a pre-scanned Cellar.
///
/// Callers that check many packages (e.g. `autoremove`) should scan the Cellar
/// once and use this instead of [`find_dependents`], which walks the Cellar on
/// every call.
pub(crate) fn find_dependents_with_cellar(
    name: &str,
    installed: &InstalledPackages,
    cellar_packages: &[stout_install::CellarPackage],
    db: Option<&Database>,
) -> Vec<String> {
    let mut dependents = HashSet::new();

    // Source 1: stout-tracked packages
    for (dep_name, dep_pkg) in installed.iter() {
        if dep_name != name && dep_pkg.dependencies.iter().any(|d| d == name) {
            dependents.insert(dep_name.clone());
        }
    }

    // Source 2: Database (if provided)
    if let Some(database) = db {
        if let Ok(db_dependents) =
            database.get_dependents(name, DependencyType::default_dependent_types())
        {
            for dep in db_dependents {
                // Only count as a dependent if it's actually installed
                if installed.is_installed(&dep.formula)
                    || paths_cellar_has(cellar_packages, &dep.formula)
                {
                    dependents.insert(dep.formula);
                }
            }
        }
    }

    // Source 3: Cellar receipts (fallback for untracked packages)
    for pkg in cellar_packages {
        if pkg.name == name {
            continue;
        }
        if let Some(receipt) = &pkg.receipt {
            if receipt
                .runtime_dependencies
                .iter()
                .any(|d| d.full_name == name)
            {
                dependents.insert(pkg.name.clone());
            }
        }
    }

    let mut result: Vec<String> = dependents.into_iter().collect();
    result.sort();
    result
}

fn paths_cellar_has(cellar_packages: &[stout_install::CellarPackage], name: &str) -> bool {
    cellar_packages.iter().any(|pkg| pkg.name == name)
}

/// Whether `name` refers to a tracked cask.
///
/// Tap-qualified casks (`user/tap/foo`) are tracked under their bare token
/// (`foo`), so accept either form.
fn cask_is_installed(state: &stout_cask::InstalledCasks, name: &str) -> bool {
    if state.is_installed(name) {
        return true;
    }
    name.rsplit('/')
        .next()
        .is_some_and(|bare| bare != name && state.is_installed(bare))
}

pub async fn run(args: Args) -> Result<()> {
    if args.formulas.is_empty() {
        bail!("No packages specified");
    }

    let CliContext { paths, config } = CliContext::load()?;
    let mut installed = InstalledPackages::load(&paths)?;
    let db = Database::open(paths.index_db()).ok();

    for name in &args.formulas {
        // Determine if this is a formula or cask
        let is_formula_installed = installed.get(name).is_some();
        let is_cask_installed = !args.formula
            && stout_cask::InstalledCasks::load(&paths)
                .ok()
                .is_some_and(|c| cask_is_installed(&c, name));

        let mut removed_from_state = false;
        if args.cask {
            uninstall_cask(name, &paths, &config, db.as_ref(), args.zap, args.dry_run).await?;
        } else if args.formula || is_formula_installed {
            removed_from_state = uninstall_formula(
                name,
                &mut installed,
                &paths,
                db.as_ref(),
                args.force,
                args.dry_run,
            )?;
        } else if is_cask_installed {
            uninstall_cask(name, &paths, &config, db.as_ref(), args.zap, args.dry_run).await?;
        } else {
            bail!("{} is not installed", name);
        }

        // Persist after each package so a later failure (or an early bail on a
        // missing package) can never leave already-removed packages still
        // listed in installed.toml.
        //
        // The update re-reads the file under the state lock, so a package
        // recorded by a concurrent run is not dropped, and only the packages
        // actually removed here are dropped.
        if !args.dry_run && removed_from_state {
            installed = InstalledPackages::update_async(&paths, |state| {
                state.remove(name);
            })
            .await?;
        }
    }

    Ok(())
}

/// Remove a formula from the Cellar and the in-memory state snapshot.
///
/// Returns `true` when the entry was dropped from the state snapshot (the
/// caller persists that removal under the state lock).
fn uninstall_formula(
    name: &str,
    installed: &mut InstalledPackages,
    paths: &Paths,
    db: Option<&Database>,
    force: bool,
    dry_run: bool,
) -> Result<bool> {
    let pkg = match installed.get(name) {
        Some(pkg) => pkg.clone(),
        None => {
            // Targeted sync: check if already removed from Cellar
            if let Some(cellar_pkg) = scan_cellar_package(&paths.cellar, name)? {
                // Check dependents even for untracked packages
                let dependents = find_dependents(name, installed, paths, db);
                if !dependents.is_empty() && !force {
                    bail!(
                        "{} is a dependency of: {}\n  Use --force to remove anyway",
                        name,
                        dependents.join(", ")
                    );
                }

                if !dependents.is_empty() {
                    crate::outln!(
                        "  {} {} is a dependency of: {}",
                        style("⚠").yellow(),
                        name,
                        dependents.join(", ")
                    );
                }

                if force {
                    // Package in Cellar but not tracked — force remove
                    if dry_run {
                        crate::outln!(
                            "Would uninstall {} {} {}",
                            style(name).green(),
                            style(&cellar_pkg.version).dim(),
                            style("(untracked, force)").yellow()
                        );
                        return Ok(false);
                    }

                    crate::outln!(
                        "{}...",
                        style(format!("Uninstalling {} {}", name, cellar_pkg.version)).cyan()
                    );

                    let install_path = paths.package_path(name, &cellar_pkg.version)?;
                    services::stop_package_service(name, &install_path);
                    unlink_package(&install_path, &paths.prefix)
                        .with_context(|| format!("failed to unlink {}", name))?;
                    remove_package(&paths.cellar, name, &cellar_pkg.version)
                        .with_context(|| format!("failed to remove {}", name))?;

                    crate::outln!(
                        "  {} {} {} {}",
                        style("⚠").yellow(),
                        name,
                        cellar_pkg.version,
                        style("(was not tracked by stout, removed from Cellar)").yellow()
                    );
                    // Never tracked, so there is no state entry to drop.
                    return Ok(false);
                } else {
                    bail!(
                        "{} is not tracked by stout (use --force to remove from Cellar)",
                        name
                    );
                }
            }

            bail!("{} is not installed", name);
        }
    };

    // Targeted sync: check if already removed from Cellar externally
    let version = stout_state::version_string(&pkg.version, pkg.revision);
    let install_path = paths.package_path(name, &version)?;
    if !install_path.exists() {
        // Package was removed externally — clean up state
        installed.remove(name);
        crate::outln!(
            "  {} {} {} {}",
            style("✓").green(),
            name,
            pkg.version,
            style("(already removed from Cellar, cleaned up state)").dim()
        );
        return Ok(true);
    }

    // Dependency safety check: find all packages that depend on this one
    let dependents = find_dependents(name, installed, paths, db);

    if !dependents.is_empty() && !force {
        bail!(
            "{} is a dependency of: {}\n  Use --force to remove anyway",
            name,
            dependents.join(", ")
        );
    }

    if !dependents.is_empty() {
        crate::outln!(
            "  {} {} is a dependency of: {}",
            style("⚠").yellow(),
            name,
            dependents.join(", ")
        );
    }

    if dry_run {
        crate::outln!(
            "Would uninstall {} {}",
            style(name).green(),
            style(&pkg.version).dim()
        );
        return Ok(false);
    }

    crate::outln!(
        "{}...",
        style(format!("Uninstalling {} {}", name, pkg.version)).cyan()
    );

    // Stop service if one is running
    services::stop_package_service(name, &install_path);

    // Unlink
    unlink_package(&install_path, &paths.prefix)?;

    // Remove from Cellar
    remove_package(&paths.cellar, name, &version)?;

    // Update the in-memory snapshot; the caller persists it under the lock.
    installed.remove(name);

    crate::outln!("  {} {} {}", style("✓").green(), name, pkg.version);
    Ok(true)
}

/// What `--zap` does not do yet. Shown whenever `--zap` is used so users know
/// preferences, caches and support files are left behind.
const ZAP_LIMITATION: &str =
    "only removes the app; preferences, caches and support files are not removed yet";

async fn uninstall_cask(
    name: &str,
    paths: &stout_state::Paths,
    config: &Config,
    db: Option<&Database>,
    zap: bool,
    dry_run: bool,
) -> Result<()> {
    let installed_casks = stout_cask::InstalledCasks::load(paths)?;

    match installed_casks.get(name) {
        Some(cask) => {
            // Metadata records exactly what was installed. Without it (e.g. a
            // cask installed by Homebrew), resolve the definition so we can
            // derive the artifact paths, as `brew uninstall --cask` does.
            let needs_definition = cask.artifacts.iter().all(|a| a.artifact_type == "zap")
                || (zap && !cask.artifacts.iter().any(|a| a.artifact_type == "zap"))
                // A PKG install records the app bundle it produced, but the
                // rest of its payload (daemons, receipt ids) only exists in
                // the cask's `uninstall` stanza.
                || !cask.pkg_receipts.is_empty();
            let definition = if needs_definition {
                resolve_cask_definition(name, db, config, paths).await
            } else {
                None
            };

            if cask.artifacts.is_empty() && definition.is_none() {
                crate::errln!(
                    "{} no install metadata for {}; only the Caskroom entry will be removed (application files may remain)",
                    style("warning:").yellow().bold(),
                    name
                );
            }
            if let Some(definition) = &definition {
                // A PKG writes paths far beyond the app bundle. The cask's
                // `uninstall` stanza is what tells us which ones; without it,
                // the payload genuinely cannot be derived.
                let has_pkg = definition
                    .artifacts
                    .iter()
                    .any(|a| a.artifact_type == "pkg");
                let has_uninstall_stanza = definition
                    .artifacts
                    .iter()
                    .any(|a| a.artifact_type == "uninstall");
                if has_pkg && !has_uninstall_stanza {
                    crate::errln!(
                        "{} {} installs a PKG with no uninstall stanza; some files may need to be removed manually",
                        style("warning:").yellow().bold(),
                        name
                    );
                }
            }
            if dry_run {
                crate::outln!(
                    "Would uninstall {} {}{}",
                    style(name).green(),
                    style(&cask.version).dim(),
                    if zap {
                        style(format!(" (zap: {})", ZAP_LIMITATION))
                            .yellow()
                            .to_string()
                    } else {
                        String::new()
                    }
                );
                return Ok(());
            }

            if zap {
                crate::errln!("{} --zap {}", style("warning:").yellow(), ZAP_LIMITATION);
            }

            crate::outln!(
                "{}...",
                style(format!("Uninstalling {} {}", name, cask.version)).cyan()
            );

            let report = stout_cask::uninstall_cask(name, paths, zap, definition.as_ref()).await?;

            report_uninstall(name, &cask.version, &report)?;
        }
        None => {
            bail!("cask {} is not installed", name);
        }
    }

    Ok(())
}

/// Print what an uninstall did and fail when it could remove nothing.
///
/// A cask used to be reported as uninstalled even when every recorded path was
/// refused, leaving the application installed while stout forgot about it.
fn report_uninstall(name: &str, version: &str, report: &stout_cask::UninstallReport) -> Result<()> {
    let warning = style("warning:").yellow().bold();
    for (path, reason) in &report.left_behind {
        crate::errln!("{} left {} in place: {}", warning, path.display(), reason);
    }
    for (entry, reason) in &report.skipped {
        crate::errln!(
            "{} skipped uninstall directive '{}': {}",
            warning,
            entry,
            reason
        );
    }
    for (receipt, reason) in &report.failed_receipts {
        crate::errln!(
            "{} could not forget PKG receipt {}: {}",
            warning,
            receipt,
            reason
        );
    }

    let leftover = report.left_behind.len() + report.skipped.len() + report.failed_receipts.len();
    if report.did_nothing() && leftover > 0 {
        bail!(
            "{} was removed from stout's state, but no files could be removed",
            name
        );
    }

    if leftover > 0 {
        crate::outln!(
            "  {} {} {} ({} item(s) left in place)",
            style("!").yellow().bold(),
            name,
            version,
            leftover
        );
    } else {
        crate::outln!("  {} {} {}", style("✓").green(), name, version);
    }
    Ok(())
}

/// Resolve a cask definition for uninstall when no stout metadata is available.
///
/// Uses the same index/tap resolution as install, with a short timeout so an
/// offline uninstall cannot hang.
async fn resolve_cask_definition(
    token: &str,
    db: Option<&Database>,
    config: &Config,
    paths: &Paths,
) -> Option<stout_index::Cask> {
    let db = db?;
    let tokens = [token.to_string()];
    let resolve = super::install::resolve_casks(&tokens, db, config, paths);
    match tokio::time::timeout(std::time::Duration::from_secs(15), resolve).await {
        Ok(downloads) => downloads.into_iter().find_map(|download| download.cask),
        Err(_) => {
            tracing::warn!("timed out resolving cask '{}' for uninstall", token);
            None
        }
    }
}

#[cfg(test)]
mod zap_tests {
    use super::ZAP_LIMITATION;

    #[test]
    fn zap_limitation_names_what_is_left_behind() {
        for left_behind in ["preferences", "caches", "support files"] {
            assert!(ZAP_LIMITATION.contains(left_behind), "{ZAP_LIMITATION}");
        }
    }
}
