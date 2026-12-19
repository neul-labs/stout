//! Rollback command - revert a package to its previous version

use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;

use super::CliContext;
use stout_state::{InstalledPackages, PackageHistory};

#[derive(ClapArgs)]
pub struct Args {
    /// Formula to rollback
    pub formula: String,

    /// Rollback to a specific version (default: previous version)
    #[arg(long, short = 'v')]
    pub version: Option<String>,

    /// Dry run - show what would be done
    #[arg(long, short = 'n')]
    pub dry_run: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let CliContext { paths, .. } = CliContext::load()?;
    let installed = InstalledPackages::load(&paths)?;
    let history = PackageHistory::load(&paths)?;

    // Check if package is installed
    if !installed.is_installed(&args.formula) {
        bail!("{} is not installed", args.formula);
    }

    let current = installed.get(&args.formula).with_context(|| {
        format!(
            "package '{}' is installed but not found in state",
            args.formula
        )
    })?;
    let current_bare = current.version.clone();
    let current_revision = current.revision;
    // Use the composed Cellar name (bare version + `_N`) everywhere so a
    // revisioned keg is found and compared correctly.
    let current_version = stout_state::version_string(&current_bare, current_revision);

    // Determine target version
    let target_version = if let Some(v) = &args.version {
        v.clone()
    } else {
        // Get previous version from history
        let prev = history.get_previous(&args.formula).ok_or_else(|| {
            anyhow::anyhow!(
                "No previous version found for {}. Use --version to specify a version.",
                args.formula
            )
        })?;
        stout_state::version_string(&prev.version, prev.revision)
    };

    if target_version == current_version {
        crate::output::say(format!(
            "{} is already at version {}",
            style(&args.formula).cyan(),
            style(&target_version).green()
        ));
        return Ok(());
    }

    crate::output::say(format!(
        "{} Rolling back {} {} -> {}",
        style("==>").blue().bold(),
        style(&args.formula).cyan().bold(),
        style(current_version).red(),
        style(&target_version).green()
    ));

    if args.dry_run {
        crate::output::newline();
        crate::output::say(format!(
            "{} Dry run - no changes made",
            style("Note:").yellow()
        ));
        return Ok(());
    }

    // Check if target version is available in cellar (already downloaded)
    let target_path = paths.package_path(&args.formula, &target_version)?;
    if target_path.exists() {
        crate::output::say(format!(
            "  {} Found {} in Cellar, switching...",
            style("•").dim(),
            style(&target_version).green()
        ));

        // Switch symlinks to the target version (shared with `switch`)
        super::switch::switch_version(&args.formula, &target_version, &paths)?;

        // Update installed state. Re-read under the state lock so a concurrent
        // install/uninstall is preserved.
        let (target_bare, target_rev) = stout_state::split_version_revision(&target_version);
        InstalledPackages::update_with_async(&paths, |state| {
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
        })
        .await?;

        // Record history
        PackageHistory::update_async(&paths, |history| {
            history.record_downgrade(
                &args.formula,
                &target_bare,
                target_rev,
                &current_bare,
                current_revision,
            );
        })
        .await?;

        crate::output::say(format!(
            "{} Rolled back {} to {}",
            style("✓").green().bold(),
            style(&args.formula).cyan(),
            style(&target_version).green()
        ));
    } else {
        // Need to download the target version
        crate::output::say(format!(
            "  {} Version {} not in Cellar, downloading...",
            style("•").dim(),
            style(&target_version).yellow()
        ));

        // For now, we inform the user they need to install the specific version
        // A full implementation would integrate with stout-install to download
        // the specific version bottle.
        crate::output::newline();
        crate::output::say(format!(
            "{} To rollback to {}, run:",
            style("Hint:").yellow(),
            style(&target_version).green()
        ));
        crate::output::say(format!(
            "  stout uninstall {} && stout install {}@{}",
            args.formula, args.formula, target_version
        ));
        crate::output::newline();
        crate::output::say(format!(
            "{} Note: Version pinning (package@version) requires the version to be available in the index.",
            style("Note:").dim()
        ));

        bail!(
            "Rollback requires downloading version {}. See hint above.",
            target_version
        );
    }

    Ok(())
}
