//! Unlink command - remove symlinks for a package without uninstalling

use anyhow::{bail, Result};
use clap::Args as ClapArgs;
use console::style;
use stout_install::unlink_package;
use stout_state::{InstalledPackages, Paths};

#[derive(ClapArgs)]
pub struct Args {
    /// Formula to unlink
    pub formula: String,

    /// Only show what would be unlinked without actually unlinking
    #[arg(long, short = 'n')]
    pub dry_run: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;

    let pkg = installed
        .get(&args.formula)
        .ok_or_else(|| anyhow::anyhow!("Formula '{}' is not installed", args.formula))?;

    // Kegs are named `<version>_<revision>` and tap-qualified state keys live
    // under a basename Cellar directory.
    let keg_version = stout_state::installed_version_string(&pkg.version, pkg.revision);
    let install_path = paths.package_path_for_state_key(&args.formula, &keg_version)?;

    if !install_path.exists() {
        bail!("Cellar path does not exist: {}", install_path.display());
    }

    println!(
        "{} Unlinking {} {}",
        style("==>").blue().bold(),
        style(&args.formula).cyan(),
        style(&keg_version).dim()
    );

    if args.dry_run {
        println!("{}", style("Dry run - no changes made").yellow());
        return Ok(());
    }

    let _operation_lock = super::lock_prefix(&paths).await?;
    let unlinked = unlink_package(&install_path, &paths.prefix)?;

    if unlinked.is_empty() {
        println!("{}", style("No files were unlinked.").dim());
    } else {
        println!("{} Unlinked {} files", style("✓").green(), unlinked.len());
    }

    Ok(())
}
