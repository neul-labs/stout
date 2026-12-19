//! Unpin command - allow packages to be upgraded again

use super::CliContext;
use anyhow::{bail, Result};
use clap::Args as ClapArgs;
use console::style;
use stout_state::InstalledPackages;

#[derive(ClapArgs)]
pub struct Args {
    /// Formulas to unpin
    pub formulas: Vec<String>,
}

pub async fn run(args: Args) -> Result<()> {
    if args.formulas.is_empty() {
        bail!("No formulas specified. Use 'stout pin' to see pinned packages.");
    }

    let CliContext { paths, .. } = CliContext::load()?;

    // Hold the state lock across the load/modify/save so a concurrent command
    // cannot overwrite the new unpins with a stale snapshot.
    InstalledPackages::update_async(&paths, |installed| {
        for name in &args.formulas {
            if !installed.is_installed(name) {
                crate::errln!("{} {} is not installed", style("Warning:").yellow(), name);
                continue;
            }

            if !installed.is_pinned(name) {
                crate::outln!("{} {} is not pinned", style("•").dim(), name);
                continue;
            }

            installed.unpin(name);
            crate::outln!("{} Unpinned {}", style("✓").green(), name);
        }
    })
    .await?;

    Ok(())
}
