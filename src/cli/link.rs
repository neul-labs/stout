//! Link command - create symlinks for a package

use super::CliContext;
use anyhow::{bail, Result};
use clap::Args as ClapArgs;
use console::style;
use stout_install::link_package;
use stout_state::InstalledPackages;

#[derive(ClapArgs)]
pub struct Args {
    /// Formula to link
    pub formula: String,

    /// Overwrite existing files and symlinks (also `--force`)
    #[arg(long, short = 'f', alias = "force")]
    pub overwrite: bool,

    /// Only show what would be linked without actually linking
    #[arg(long, short = 'n')]
    pub dry_run: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let CliContext { paths, .. } = CliContext::load()?;
    let installed = InstalledPackages::load(&paths)?;

    let pkg = installed
        .get(&args.formula)
        .ok_or_else(|| anyhow::anyhow!("Formula '{}' is not installed", args.formula))?;

    let version = stout_state::version_string(&pkg.version, pkg.revision);
    let install_path = paths.cellar.join(&args.formula).join(&version);

    if !install_path.exists() {
        bail!("Cellar path does not exist: {}", install_path.display());
    }

    crate::outln!(
        "{} Linking {} {}",
        style("==>").blue().bold(),
        style(&args.formula).cyan(),
        style(&version).dim()
    );

    if args.dry_run {
        crate::outln!("{}", style("Dry run - no changes made").yellow());
        // Would need to implement dry-run in link_package
        return Ok(());
    }

    let result = link_package(&install_path, &paths.prefix, args.overwrite)?;

    if result.linked.is_empty() {
        crate::outln!("{}", style("No files to link.").dim());
    } else {
        crate::outln!(
            "{} Linked {} files",
            style("✓").green(),
            result.linked.len()
        );
    }

    if !result.overwritten.is_empty() {
        crate::outln!(
            "{} Overwrote {} conflicting files",
            style("⚠").yellow(),
            result.overwritten.len()
        );
    }

    Ok(())
}
