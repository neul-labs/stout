//! Pin command - prevent packages from being upgraded

use super::CliContext;
use anyhow::Result;
use clap::Args as ClapArgs;
use console::style;
use stout_state::InstalledPackages;

#[derive(ClapArgs)]
pub struct Args {
    /// Formulas to pin
    pub formulas: Vec<String>,
}

pub async fn run(args: Args) -> Result<()> {
    if args.formulas.is_empty() {
        // List pinned packages
        let CliContext { paths, .. } = CliContext::load()?;
        let installed = InstalledPackages::load(&paths)?;

        let pinned: Vec<_> = installed.pinned().collect();

        if pinned.is_empty() {
            crate::outln!("{}", style("No pinned packages.").dim());
        } else {
            crate::outln!("{} Pinned packages:", style("==>").blue().bold());
            for (name, pkg) in pinned {
                crate::outln!(
                    "  {} {} {}",
                    style("•").dim(),
                    name,
                    style(&pkg.version).dim()
                );
            }
        }
        return Ok(());
    }

    let CliContext { paths, .. } = CliContext::load()?;

    // Hold the state lock across the load/modify/save so a concurrent command
    // cannot overwrite the new pins with a stale snapshot.
    InstalledPackages::update_async(&paths, |installed| {
        for name in &args.formulas {
            if !installed.is_installed(name) {
                crate::errln!("{} {} is not installed", style("Warning:").yellow(), name);
                continue;
            }

            if installed.is_pinned(name) {
                crate::outln!("{} {} is already pinned", style("•").dim(), name);
                continue;
            }

            installed.pin(name);
            crate::outln!("{} Pinned {}", style("✓").green(), name);
        }
    })
    .await?;

    Ok(())
}
