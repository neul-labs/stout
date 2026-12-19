//! Autoremove command - uninstall packages that were only installed as dependencies
//! and are no longer needed by any installed package.

use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;
use stout_index::Database;
use stout_install::{scan_cellar, unlink_package};
use stout_state::InstalledPackages;

use super::services;
use super::CliContext;

#[derive(ClapArgs)]
pub struct Args {
    /// Only show what would be removed without actually removing
    #[arg(long, short = 'n')]
    pub dry_run: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let CliContext { paths, .. } = CliContext::load()?;
    let installed = InstalledPackages::load(&paths)?;

    crate::output::say(format!(
        "\n{}...",
        style("Checking for unused dependencies").cyan()
    ));

    let db = Database::open(paths.index_db()).ok();

    // Find orphaned packages (installed as a dependency, not explicitly
    // requested, and not needed by any installed or untracked consumer).
    //
    // Scan the Cellar once (receipts are read for every keg) and resolve to a
    // fixed point: a package protected only by another orphan must also be
    // removed in this run.
    let cellar_packages = scan_cellar(&paths.cellar).unwrap_or_default();
    let mut candidates: Vec<String> = installed
        .iter()
        .filter(|(_, pkg)| !pkg.requested)
        .map(|(name, _)| name.clone())
        .collect();
    let mut orphans: Vec<String> = Vec::new();

    loop {
        let mut remaining: Vec<String> = Vec::new();
        let mut changed = false;
        for name in candidates {
            let dependents = super::uninstall::find_dependents_with_cellar(
                &name,
                &installed,
                &cellar_packages,
                db.as_ref(),
            );
            if dependents.iter().any(|dep| !orphans.contains(dep)) {
                remaining.push(name);
            } else {
                orphans.push(name);
                changed = true;
            }
        }
        candidates = remaining;
        if !changed {
            break;
        }
    }

    if orphans.is_empty() {
        crate::output::say(format!(
            "\n{}",
            style("No unused dependencies to remove.").green()
        ));
        return Ok(());
    }

    // Sort for consistent output
    orphans.sort();

    crate::output::say(format!(
        "\n{} {} unused dependencies:",
        style("==>").blue().bold(),
        orphans.len()
    ));

    for name in &orphans {
        let pkg = installed.get(name).with_context(|| {
            format!(
                "package '{}' was in orphan list but not found in installed",
                name
            )
        })?;
        crate::output::say(format!(
            "  {} {} {}",
            style("•").dim(),
            name,
            style(&pkg.version).dim()
        ));
    }

    if args.dry_run {
        crate::output::say(format!(
            "\n{} Would remove {} package{}",
            style("Dry run:").yellow(),
            orphans.len(),
            if orphans.len() == 1 { "" } else { "s" }
        ));
        return Ok(());
    }

    crate::outln!();

    // Remove orphaned packages
    let mut removed_count = 0;
    let mut failures = 0usize;
    // Names actually removed, applied to the state file in one locked update
    // once all the (slow) filesystem work is done.
    let mut removed: Vec<String> = Vec::new();
    for name in &orphans {
        let pkg = installed
            .get(name)
            .with_context(|| format!("package '{}' was in orphan list but not found", name))?;
        let version = stout_state::version_string(&pkg.version, pkg.revision);
        let install_path = paths.cellar.join(name).join(&version);

        // Unlink from prefix
        if install_path.exists() {
            // Stop service if one is running
            services::stop_package_service(name, &install_path);

            if let Err(e) = unlink_package(&install_path, &paths.prefix) {
                crate::output::warn(format!("  Failed to unlink {}: {}", name, e));
                failures += 1;
                continue;
            }

            // Remove from cellar
            if let Err(e) = std::fs::remove_dir_all(&install_path) {
                crate::output::warn(format!("  Failed to remove {}: {}", name, e));
                failures += 1;
                continue;
            }

            // Remove parent dir if empty
            let parent = paths.cellar.join(name);
            if parent
                .read_dir()
                .map(|mut d| d.next().is_none())
                .unwrap_or(false)
            {
                let _ = std::fs::remove_dir(&parent);
            }
        }

        // Remove from installed state (applied under the state lock below).
        removed.push(name.clone());
        removed_count += 1;

        crate::output::say(format!("  {} Removed {}", style("✓").green(), name));
    }

    // Apply the removals to the state file atomically. The `installed`
    // snapshot above is only used to decide what to remove; re-loading under
    // the lock keeps concurrent updates made while we were deleting kegs.
    InstalledPackages::update_async(&paths, |state| {
        for name in &removed {
            state.remove(name);
        }
    })
    .await?;

    crate::output::say(format!(
        "\n{} Removed {} unused dependency{}",
        style("Autoremove").green().bold(),
        removed_count,
        if removed_count == 1 { "" } else { "ies" }
    ));

    if failures > 0 {
        bail!(
            "Failed to remove {} of {} unused dependencies",
            failures,
            orphans.len()
        );
    }

    Ok(())
}
