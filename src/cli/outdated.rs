//! Outdated command - list packages with available updates

use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;
use stout_index::Database;
use stout_state::InstalledPackages;

use super::candidates::{self, CaskUpdate, FormulaUpdate, HeadUpdate};
use super::CliContext;

#[derive(ClapArgs)]
pub struct Args {
    /// Only check specific formulas
    pub formulas: Vec<String>,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,

    /// Only list outdated formulas (not casks)
    #[arg(long, conflicts_with = "cask")]
    pub formula: bool,

    /// Only list outdated casks
    #[arg(long, conflicts_with = "formula")]
    pub cask: bool,

    /// Also include auto-updating casks (auto_updates / version :latest)
    #[arg(long)]
    pub greedy: bool,

    /// Check HEAD packages for updates
    #[arg(long = "fetch-HEAD")]
    pub fetch_head: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let verbose = crate::output::is_verbose();
    let CliContext { paths, config } = CliContext::load()?;
    let installed = InstalledPackages::load(&paths)?;

    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;

    if !db.is_initialized()? {
        crate::errln!(
            "{} Index not initialized. Run 'stout update' first.",
            style("error:").red().bold()
        );
        bail!("Index not initialized. Run 'stout update' first.");
    }

    let mut outdated: Vec<FormulaUpdate> = Vec::new();
    let mut head_updates: Vec<HeadUpdate> = Vec::new();

    // Check for outdated formulas (skip if --cask is set)
    if !args.cask {
        outdated = candidates::formula_updates(&db, &installed, &args.formulas)?;
    }

    // Homebrew lists pinned formulae here (annotated as `[pinned]`) and only
    // `brew upgrade` skips them; `--greedy` controls cask auto-updates instead,
    // so do not filter pinned packages out of the report.

    // Check for outdated casks. Homebrew skips `version :latest` and
    // self-updating (auto_updates) casks from ordinary outdated checks unless
    // `--greedy` is given.
    let mut outdated_casks: Vec<CaskUpdate> = Vec::new();
    if !args.formula {
        if let Ok(installed_casks) = stout_cask::InstalledCasks::load(&paths) {
            outdated_casks =
                candidates::cask_updates(&db, &installed_casks, &args.formulas, args.greedy)?;
        }
    }

    // Check HEAD packages for updates if --fetch-HEAD is specified
    if args.fetch_head && !args.cask {
        let sync = super::index_sync(&config, &paths)?;
        head_updates = candidates::head_updates(&sync, &installed).await;
    }

    if args.json {
        // JSON output
        let output = serde_json::json!({
            "formulas": outdated,
            "casks": outdated_casks,
            "head_updates": head_updates,
        });
        let json = serde_json::to_string_pretty(&output)?;
        // Machine-readable data must be emitted even with `--quiet`.
        println!("{}", json);
    } else if outdated.is_empty() && outdated_casks.is_empty() && head_updates.is_empty() {
        // No outdated packages
        if args.formulas.is_empty() {
            crate::outln!("{}", style("All packages are up to date.").green());
        } else {
            crate::outln!("{}", style("Specified packages are up to date.").green());
        }
    } else {
        // Human-readable output for outdated packages
        if !outdated.is_empty() {
            for pkg in &outdated {
                if verbose {
                    crate::outln!(
                        "{} {} -> {}{}",
                        style(&pkg.name).cyan(),
                        style(&pkg.installed_version).yellow(),
                        style(&pkg.current_version).green(),
                        if pkg.pinned {
                            style(" [pinned]").dim().to_string()
                        } else {
                            String::new()
                        }
                    );
                } else {
                    crate::outprint!("{}", pkg.name);
                    if pkg.pinned {
                        crate::outprint!(" {}", style("[pinned]").dim());
                    }
                    crate::outln!();
                }
            }

            crate::outln!(
                "\n{} {} outdated formula{}",
                style("==>").blue().bold(),
                outdated.len(),
                if outdated.len() == 1 { "" } else { "s" }
            );
        }

        // Human-readable output for outdated casks
        if !outdated_casks.is_empty() {
            if !outdated.is_empty() {
                crate::outln!();
            }

            for cask in &outdated_casks {
                if verbose {
                    crate::outln!(
                        "{} {} -> {}",
                        style(&cask.token).magenta(),
                        style(&cask.installed_version).yellow(),
                        style(&cask.current_version).green(),
                    );
                } else {
                    crate::outln!("{} (cask)", cask.token);
                }
            }

            crate::outln!(
                "\n{} {} outdated cask{}",
                style("==>").blue().bold(),
                outdated_casks.len(),
                if outdated_casks.len() == 1 { "" } else { "s" }
            );
        }

        // Human-readable output for HEAD updates
        if !head_updates.is_empty() {
            if !outdated.is_empty() || !outdated_casks.is_empty() {
                crate::outln!();
            }

            for update in &head_updates {
                crate::outln!(
                    "{} {} (HEAD) {} → {}",
                    style("~").yellow(),
                    style(&update.name).cyan(),
                    style(&update.installed_sha).dim(),
                    style(&update.latest_sha).green()
                );
            }

            crate::outln!(
                "\n{} {} HEAD package{} have updates",
                style("==>").blue().bold(),
                head_updates.len(),
                if head_updates.len() == 1 { "" } else { "s" }
            );

            crate::outln!(
                "\n  {}",
                style("Use 'stout reinstall <package>' to update HEAD packages").dim()
            );
        }
    }

    Ok(())
}
