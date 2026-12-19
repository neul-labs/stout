//! Switch command - switch between installed versions of a package

use super::CliContext;
use anyhow::{bail, Result};
use clap::Args as ClapArgs;
use console::style;
use stout_state::{InstalledPackages, PackageHistory, Paths};

#[derive(ClapArgs)]
pub struct Args {
    /// Formula to switch
    pub formula: String,

    /// Version to switch to
    pub version: String,

    /// Dry run - show what would be done
    #[arg(long, short = 'n')]
    pub dry_run: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let CliContext { paths, .. } = CliContext::load()?;
    let installed = InstalledPackages::load(&paths)?;

    // Check if package is installed
    if !installed.is_installed(&args.formula) {
        bail!("{} is not installed", args.formula);
    }

    let current = installed.get(&args.formula).ok_or_else(|| {
        anyhow::anyhow!(
            "package '{}' is installed but not found in state",
            args.formula
        )
    })?;
    // Include the revision so `switch` targets/compares the actual Cellar
    // directory (e.g. 1.2.3_1), not just the bare version.
    let current_bare = current.version.clone();
    let current_revision = current.revision;
    let current_version = stout_state::version_string(&current_bare, current_revision);

    // Check if target version is in cellar
    let available_versions = paths.installed_versions(&args.formula);

    if available_versions.is_empty() {
        bail!("No versions of {} found in Cellar", args.formula);
    }

    if !available_versions.contains(&args.version) {
        crate::output::report_error(format!(
            "Version {} is not installed",
            style(&args.version).yellow()
        ));
        crate::output::newline();
        crate::output::say("Available versions in Cellar:");
        for v in &available_versions {
            let marker = if v == &current_version {
                style("*").green().bold().to_string()
            } else {
                " ".to_string()
            };
            crate::output::say(format!("  {} {}", marker, v));
        }
        bail!("Version {} not found", args.version);
    }

    if args.version == current_version {
        crate::output::say(format!(
            "{} is already at version {}",
            style(&args.formula).cyan(),
            style(&args.version).green()
        ));
        return Ok(());
    }

    crate::output::say(format!(
        "{} Switching {} {} -> {}",
        style("==>").blue().bold(),
        style(&args.formula).cyan().bold(),
        style(&current_version).dim(),
        style(&args.version).green()
    ));

    if args.dry_run {
        crate::output::newline();
        crate::output::say(format!(
            "{} Dry run - no changes made",
            style("Note:").yellow()
        ));
        return Ok(());
    }

    // Switch symlinks to the target version
    switch_version(&args.formula, &args.version, &paths)?;

    // Update installed state. Re-read under the state lock so a concurrent
    // install/uninstall is preserved; `requested` and the dependency list are
    // taken from the freshly loaded entry.
    let (target_bare, target_rev) = stout_state::split_version_revision(&args.version);
    InstalledPackages::update_with(&paths, |state| {
        let requested = state
            .get(&args.formula)
            .ok_or_else(|| {
                stout_state::Error::State(format!(
                    "package '{}' is installed but not found in state",
                    args.formula
                ))
            })?
            .requested;
        state.set_installed_version(&args.formula, &target_bare, target_rev, requested);
        Ok(())
    })?;

    // Record history
    PackageHistory::update(&paths, |history| {
        // Determine if this is upgrade or downgrade
        if stout_audit::compare_versions(&args.version, &current_version)
            == std::cmp::Ordering::Greater
        {
            history.record_upgrade(
                &args.formula,
                &target_bare,
                target_rev,
                &current_bare,
                current_revision,
            );
        } else {
            history.record_downgrade(
                &args.formula,
                &target_bare,
                target_rev,
                &current_bare,
                current_revision,
            );
        }
    })?;

    crate::output::say(format!(
        "{} Switched {} to version {}",
        style("✓").green().bold(),
        style(&args.formula).cyan(),
        style(&args.version).green()
    ));

    Ok(())
}

/// Switch the prefix symlinks for `name` to point at `version`.
///
/// Shared by `switch` and `rollback`. Delegates to the canonical
/// [`stout_install::link_package`] implementation, which already replaces
/// stale same-package links (e.g. from the previously active version) and
/// tolerates cross-package conflicts when `overwrite` is set.
pub(crate) fn switch_version(name: &str, version: &str, paths: &Paths) -> Result<()> {
    let pkg_path = paths.package_path(name, version)?;
    if !pkg_path.exists() {
        bail!("Package path does not exist: {}", pkg_path.display());
    }

    stout_install::link_package(&pkg_path, &paths.prefix, true)
        .map_err(|e| anyhow::anyhow!("Failed to switch {} to {}: {}", name, version, e))?;

    Ok(())
}
