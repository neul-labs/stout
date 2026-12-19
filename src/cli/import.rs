//! Import command — import existing Homebrew packages into Stout's state

use super::CliContext;
use anyhow::Result;
use clap::Args as ClapArgs;
use console::style;
use stout_cask::InstalledCasks;
use stout_install::cask_scan::scan_caskroom;
use stout_install::cellar::{scan_cellar, scan_cellar_package, timestamp_to_iso, CellarPackage};
use stout_install::relocate_bottle;
use stout_state::{now_rfc3339, InstalledPackages, Paths};

#[derive(ClapArgs)]
pub struct Args {
    /// Specific packages to import (default: all)
    pub packages: Vec<String>,

    /// Show what would be imported without modifying state
    #[arg(short = 'n', long)]
    pub dry_run: bool,

    /// Re-import packages already tracked by Stout
    #[arg(long)]
    pub overwrite: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let CliContext { paths, .. } = CliContext::load()?;
    paths.ensure_dirs()?;

    let installed = InstalledPackages::load(&paths)?;

    crate::output::say(format!("\n{}...", style("Scanning Homebrew").cyan()));

    let cellar_packages = if args.packages.is_empty() {
        scan_cellar(&paths.cellar)?
    } else {
        let mut pkgs = Vec::new();
        for name in &args.packages {
            match scan_cellar_package(&paths.cellar, name)? {
                Some(pkg) => pkgs.push(pkg),
                None => {
                    crate::output::warn(format!(
                        "  {} {} not found in Cellar",
                        style("✗").red(),
                        name
                    ));
                }
            }
        }
        pkgs
    };

    if cellar_packages.is_empty() {
        // No Cellar packages at all is fine for a full import, but naming
        // specific packages that do not exist should fail (exit non-zero).
        if !args.packages.is_empty() {
            anyhow::bail!(
                "None of the specified packages were found in the Cellar: {}",
                args.packages.join(", ")
            );
        }
        crate::output::say(format!("\n{}", style("No packages found in Cellar.").dim()));
        return Ok(());
    }

    crate::output::say(format!(
        "\n{} {} packages:\n",
        style("Importing").cyan(),
        cellar_packages.len()
    ));

    let mut imported = 0u32;
    let mut skipped = 0u32;
    // Packages to record once the loop is done: the relocation work below is
    // filesystem-bound and must not hold the state lock, so state is written in
    // one short locked update at the end.
    let mut to_import: Vec<&CellarPackage> = Vec::new();

    for pkg in &cellar_packages {
        // Check if already tracked
        if installed.is_installed(&pkg.name) && !args.overwrite {
            if crate::output::is_verbose() {
                crate::output::detail(format!(
                    "  {} {} {} {}",
                    style("⊘").dim(),
                    pkg.name,
                    style(&pkg.version).dim(),
                    style("(already tracked)").dim()
                ));
            }
            skipped += 1;
            continue;
        }

        if args.dry_run {
            crate::output::say(format!(
                "  {} {} {}",
                style("✓").green(),
                pkg.name,
                style(&pkg.version).dim()
            ));
            imported += 1;
            continue;
        }

        to_import.push(pkg);

        // Relocate Homebrew placeholders (@@HOMEBREW_PREFIX@@, etc.)
        match relocate_bottle(&pkg.path, &paths.prefix) {
            Ok(count) if count > 0 && crate::output::is_verbose() => {
                crate::output::detail(format!(
                    "  {} {} {} {}",
                    style("✓").green(),
                    pkg.name,
                    style(&pkg.version).dim(),
                    style(format!("(relocated {} files)", count)).dim()
                ));
            }
            Ok(_) => {
                crate::output::say(format!(
                    "  {} {} {}",
                    style("✓").green(),
                    pkg.name,
                    style(&pkg.version).dim()
                ));
            }
            Err(e) => {
                crate::output::warn(format!(
                    "  {} {} {} {}",
                    style("✓").green(),
                    pkg.name,
                    style(&pkg.version).dim(),
                    style(format!("(relocation warning: {})", e)).yellow()
                ));
            }
        }

        imported += 1;
    }

    if !args.dry_run && !to_import.is_empty() {
        // Re-load under the lock so concurrent imports/installs are not lost.
        InstalledPackages::update(&paths, |state| {
            for pkg in &to_import {
                import_cellar_package(state, pkg);
            }
        })?;
    }

    crate::output::say(format!(
        "\n{} {} packages ({} already tracked)",
        if args.dry_run {
            style("Would import").yellow()
        } else {
            style("Imported").green().bold()
        },
        imported,
        skipped,
    ));

    // Import casks (only when importing all, not specific packages)
    if args.packages.is_empty() {
        import_brew_casks(&paths, args.dry_run, args.overwrite)?;
    }

    Ok(())
}

/// Import installed Homebrew casks into Stout's cask state.
fn import_brew_casks(paths: &Paths, dry_run: bool, overwrite: bool) -> Result<()> {
    let verbose = crate::output::is_verbose();
    let brew_casks = scan_caskroom(&paths.prefix).unwrap_or_default();
    if brew_casks.is_empty() {
        return Ok(());
    }

    crate::output::say(format!("\n{}...", style("Scanning Homebrew casks").cyan()));

    // The import itself is pure state manipulation, so it can run inside the
    // locked update. Dry runs apply it to a throwaway snapshot instead.
    let apply =
        |cask_state: &mut InstalledCasks| -> std::result::Result<(u32, u32), stout_cask::Error> {
            let mut cask_imported = 0u32;
            let mut cask_skipped = 0u32;

            for cask in &brew_casks {
                if cask_state.is_installed(&cask.token) && !overwrite {
                    if verbose {
                        crate::output::detail(format!(
                            "  {} {} {}",
                            style("⊘").dim(),
                            cask.token,
                            style("(already tracked)").dim()
                        ));
                    }
                    cask_skipped += 1;
                    continue;
                }

                cask_state.add(
                    &cask.token,
                    stout_cask::InstalledCask {
                        version: cask
                            .version
                            .clone()
                            .unwrap_or_else(|| "unknown".to_string()),
                        installed_at: now_rfc3339(),
                        artifact_path: std::path::PathBuf::from(""),
                        auto_updates: false,
                        artifacts: Vec::new(),
                    },
                );
                cask_imported += 1;

                crate::output::say(format!("  {} {}", style("✓").green(), cask.token));
            }

            Ok((cask_imported, cask_skipped))
        };

    let (cask_imported, cask_skipped) = if dry_run {
        let mut snapshot = InstalledCasks::load(paths)?;
        apply(&mut snapshot)?
    } else {
        InstalledCasks::update_with(paths, apply)?.1
    };

    crate::output::say(format!(
        "\n{} {} casks ({} already tracked)",
        if dry_run {
            style("Would import").yellow()
        } else {
            style("Imported").green().bold()
        },
        cask_imported,
        cask_skipped,
    ));

    Ok(())
}

/// Import a single CellarPackage into InstalledPackages state.
pub fn import_cellar_package(installed: &mut InstalledPackages, pkg: &CellarPackage) {
    let (requested, installed_by, installed_at, dependencies) = match &pkg.receipt {
        Some(receipt) => {
            let deps: Vec<String> = receipt
                .runtime_dependencies
                .iter()
                .map(|d| d.full_name.clone())
                .collect();

            let at = receipt
                .install_time
                .map(timestamp_to_iso)
                .unwrap_or_else(now_rfc3339);

            (receipt.installed_on_request, "brew", at, deps)
        }
        None => {
            // No receipt — conservative defaults
            (true, "unknown", now_rfc3339(), Vec::new())
        }
    };

    // The Cellar scan yields the directory name, which may carry a Homebrew
    // revision suffix (`1.2.3_1`); split it so state keeps the bare version and
    // revision separate, matching the canonical representation.
    let (bare, revision) = stout_state::split_version_revision(&pkg.version);
    installed.add_imported(
        &pkg.name,
        &bare,
        revision,
        requested,
        installed_by,
        &installed_at,
        dependencies,
    );
}
