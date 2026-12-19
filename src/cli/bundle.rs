//! Bundle command - Brewfile management

use super::CliContext;
use anyhow::{bail, Context, Result};
use clap::{Args as ClapArgs, Subcommand};
use console::style;
use std::path::{Path, PathBuf};
use stout_bundle::{BrewEntry, Brewfile, CaskEntry, TapEntry};
use stout_cask::{CaskInstallOptions, InstalledCasks};
use stout_index::Database;
use stout_state::{InstalledPackages, Paths, Tap, TapManager};

/// The built-in default tap is always present in [`TapManager`]; exclude it
/// from dumps so generated Brewfiles only contain user-added taps.
const DEFAULT_TAP: &str = "neul-labs/stout-index";

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<BundleCommand>,

    /// Path to Brewfile (default: ./Brewfile)
    #[arg(long, global = true)]
    pub file: Option<PathBuf>,

    /// Evaluate the Brewfile as Ruby (full DSL support). This executes the
    /// file as code as your user — only use it for Brewfiles you trust.
    #[arg(long, global = true)]
    pub trust: bool,
}

#[derive(Subcommand)]
pub enum BundleCommand {
    /// Install packages from Brewfile (default)
    Install(InstallArgs),

    /// Generate Brewfile from installed packages
    Dump(DumpArgs),

    /// Check if all packages in Brewfile are installed
    Check(CheckArgs),

    /// List entries in Brewfile
    List(ListArgs),

    /// Remove packages not in Brewfile
    Cleanup(CleanupArgs),
}

#[derive(ClapArgs)]
pub struct InstallArgs {
    /// Don't actually install, just show what would be done
    #[arg(long)]
    pub dry_run: bool,

    /// Force reinstall even if already installed
    #[arg(long, short)]
    pub force: bool,

    /// Skip taps
    #[arg(long)]
    pub no_tap: bool,

    /// Skip formulas
    #[arg(long)]
    pub no_brew: bool,

    /// Skip casks
    #[arg(long)]
    pub no_cask: bool,
}

#[derive(ClapArgs)]
pub struct DumpArgs {
    /// Force overwrite existing Brewfile
    #[arg(long, short)]
    pub force: bool,

    /// Include dependencies (not just requested packages)
    #[arg(long)]
    pub all: bool,

    /// Output to stdout instead of file
    #[arg(long)]
    pub stdout: bool,
}

#[derive(ClapArgs)]
pub struct CheckArgs {}

#[derive(ClapArgs)]
pub struct ListArgs {
    /// Filter by type (tap, brew, cask, mas)
    #[arg(long)]
    pub r#type: Option<String>,

    /// Show JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(ClapArgs)]
pub struct CleanupArgs {
    /// Don't actually remove, just show what would be done
    #[arg(long)]
    pub dry_run: bool,

    /// Force removal
    #[arg(long, short)]
    pub force: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let brewfile_path = args.file.unwrap_or_else(|| PathBuf::from("Brewfile"));
    let trust = args.trust;

    match args.command {
        Some(BundleCommand::Install(install_args)) => {
            run_install(&brewfile_path, install_args, trust).await
        }
        Some(BundleCommand::Dump(dump_args)) => run_dump(&brewfile_path, dump_args).await,
        Some(BundleCommand::Check(check_args)) => {
            run_check(&brewfile_path, check_args, trust).await
        }
        Some(BundleCommand::List(list_args)) => run_list(&brewfile_path, list_args, trust).await,
        Some(BundleCommand::Cleanup(cleanup_args)) => {
            run_cleanup(&brewfile_path, cleanup_args, trust).await
        }
        None => {
            // Default: install
            run_install(
                &brewfile_path,
                InstallArgs {
                    dry_run: false,
                    force: false,
                    no_tap: false,
                    no_brew: false,
                    no_cask: false,
                },
                trust,
            )
            .await
        }
    }
}

/// Parse a Brewfile, evaluating it as Ruby only when the user opted in.
fn parse_brewfile(path: &Path, trust: bool) -> Result<Brewfile> {
    if trust {
        Brewfile::parse_trusted(path).map_err(Into::into)
    } else {
        Brewfile::parse(path).map_err(Into::into)
    }
}

/// Derive a Homebrew-style raw base URL for a `user/repo` tap name.
pub(crate) fn default_tap_url(name: &str) -> String {
    match name.split_once('/') {
        Some((user, repo)) => format!(
            "https://raw.githubusercontent.com/{}/homebrew-{}/main",
            user, repo
        ),
        None => format!("https://raw.githubusercontent.com/{}/main", name),
    }
}

async fn run_install(brewfile_path: &Path, args: InstallArgs, trust: bool) -> Result<()> {
    crate::outln!("{} {}...", style("Parsing").cyan(), brewfile_path.display());

    let brewfile = parse_brewfile(brewfile_path, trust)
        .context(format!("Failed to parse {}", brewfile_path.display()))?;

    if brewfile.is_empty() {
        crate::outln!("{}", style("Brewfile is empty").yellow());
        return Ok(());
    }

    crate::outln!(
        "Found {} entries ({} taps, {} brews, {} casks)",
        brewfile.entry_count(),
        brewfile.taps.len(),
        brewfile.brews.len(),
        brewfile.casks.len()
    );

    let CliContext { paths, config } = CliContext::load_for_write()?;

    // Open database
    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;

    let installed_formulas = InstalledPackages::load(&paths)?;
    let installed_casks = InstalledCasks::load(&paths)?;

    // Track what needs to be installed
    let mut taps_to_add: Vec<&TapEntry> = Vec::new();
    let mut formulas_to_install: Vec<&BrewEntry> = Vec::new();
    let mut casks_to_install: Vec<&CaskEntry> = Vec::new();

    // Check taps
    if !args.no_tap {
        for tap in &brewfile.taps {
            // For now, just note that we'd add the tap
            taps_to_add.push(tap);
        }
    }

    // Check formulas
    if !args.no_brew {
        for brew in &brewfile.brews {
            if !installed_formulas.is_installed(&brew.name) {
                formulas_to_install.push(brew);
            }
        }
    }

    // Check casks
    if !args.no_cask {
        for cask in &brewfile.casks {
            if !installed_casks.is_installed(&cask.name) {
                casks_to_install.push(cask);
            }
        }
    }

    // Show what would be done
    if !taps_to_add.is_empty() {
        crate::outln!("\n{}:", style("Taps to add").bold());
        for tap in &taps_to_add {
            crate::outln!("  {} {}", style("+").green(), tap.name);
        }
    }

    if !formulas_to_install.is_empty() {
        crate::outln!("\n{}:", style("Formulas to install").bold());
        for brew in &formulas_to_install {
            crate::outln!("  {} {}", style("+").green(), brew.name);
        }
    }

    if !casks_to_install.is_empty() {
        crate::outln!("\n{}:", style("Casks to install").bold());
        for cask in &casks_to_install {
            crate::outln!("  {} {}", style("+").green(), cask.name);
        }
    }

    if taps_to_add.is_empty() && formulas_to_install.is_empty() && casks_to_install.is_empty() {
        crate::outln!("\n{}", style("All packages are already installed.").green());
        return Ok(());
    }

    if args.dry_run {
        crate::outln!("\n{}", style("Dry run - no changes made.").yellow());
        return Ok(());
    }

    // Add any missing taps so formula/cask installs can resolve them.
    if !taps_to_add.is_empty() {
        crate::outln!("\n{}...", style("Adding taps").cyan());

        // Apply all missing taps in one locked read-modify-write: the tap list
        // is small, so nothing slow happens while the state lock is held and a
        // concurrent `stout tap add` is preserved.
        TapManager::update_async(&paths, |tap_manager| {
            for tap in &taps_to_add {
                crate::outln!("  {} {}...", style("Adding").cyan(), tap.name);

                if tap_manager.contains(&tap.name) {
                    crate::outln!("    {} already added", style("•").dim());
                    continue;
                }

                let url = tap
                    .url
                    .clone()
                    .unwrap_or_else(|| default_tap_url(&tap.name));

                tap_manager.add(Tap {
                    name: tap.name.clone(),
                    url,
                    pinned: false,
                });
            }
        })
        .await?;
    }

    // Install formulas through the real install path so artifacts are
    // actually downloaded, verified, linked and recorded in state.
    if !formulas_to_install.is_empty() {
        crate::outln!("\n{}...", style("Installing formulas").cyan());

        let mut formula_names = Vec::new();
        let mut formula_failures = 0usize;
        for brew in &formulas_to_install {
            // Tap-qualified names (`user/tap/formula`) are resolved by the
            // installer itself, so they are not in the local index.
            let is_tap = brew.name.matches('/').count() == 2;
            if is_tap || db.get_formula(&brew.name)?.is_some() {
                formula_names.push(brew.name.clone());
            } else {
                crate::output::warn(format!("Formula '{}' not found", brew.name));
                formula_failures += 1;
            }
        }

        if !formula_names.is_empty() {
            crate::cli::install::run(crate::cli::install::Args::batch(
                formula_names,
                false,
                args.force,
            ))
            .await?;
        }
        if formula_failures > 0 {
            anyhow::bail!(
                "{} formula(s) from the Brewfile could not be found",
                formula_failures
            );
        }
    }

    // Install casks
    if !casks_to_install.is_empty() {
        crate::outln!("\n{}...", style("Installing casks").cyan());

        let tokens: Vec<String> = casks_to_install
            .iter()
            .map(|cask| cask.name.clone())
            .collect();
        let downloads = crate::cli::install::resolve_casks(&tokens, &db, &config, &paths).await;

        let options = CaskInstallOptions {
            force: args.force,
            no_verify: false,
            appdir: None,
            dry_run: false,
        };
        let concurrency = crate::cli::install::cask_concurrency(&config, None);
        let prepared = crate::cli::install::prepare_casks(
            downloads,
            &paths,
            &options,
            crate::cli::install::cask_download_concurrency(&config),
        )
        .await;

        let mut cask_failures = 0usize;
        let mut ready = Vec::new();
        for item in prepared {
            match item.prepared {
                Some(prepared) => ready.push(prepared),
                None => {
                    let e = item
                        .error
                        .unwrap_or_else(|| anyhow::anyhow!("cask preparation failed"));
                    crate::output::warn(format!("Failed to install '{}': {}", item.token, e));
                    cask_failures += 1;
                }
            }
        }

        crate::cli::install::install_casks_concurrently(ready, &paths, concurrency, |event| {
            match event {
                crate::cli::install::CaskBatchEvent::Started { token, .. } => {
                    crate::outln!("  {} {}...", style("Installing").cyan(), token);
                }
                crate::cli::install::CaskBatchEvent::Finished { token, outcome } => match outcome {
                    crate::cli::install::CaskInstallOutcome::Installed(path) => {
                        crate::outln!(
                            "  {} {} installed to {}",
                            style("✓").green(),
                            token,
                            path.display()
                        );
                    }
                    crate::cli::install::CaskInstallOutcome::TimedOut => {
                        crate::output::warn(format!(
                            "Failed to install '{}': install timed out after {}s",
                            token,
                            crate::cli::install::CASK_INSTALL_TIMEOUT_SECS
                        ));
                        cask_failures += 1;
                    }
                    crate::cli::install::CaskInstallOutcome::Failed(e) => {
                        crate::output::warn(format!("Failed to install '{}': {}", token, e));
                        cask_failures += 1;
                    }
                },
            }
        })
        .await;

        if cask_failures > 0 {
            anyhow::bail!("{} cask(s) failed to install", cask_failures);
        }
    }

    crate::outln!("\n{}", style("Bundle install complete.").green().bold());
    Ok(())
}

async fn run_dump(brewfile_path: &Path, args: DumpArgs) -> Result<()> {
    if brewfile_path.exists() && !args.force && !args.stdout {
        bail!(
            "{} already exists. Use --force to overwrite.",
            brewfile_path.display()
        );
    }

    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;
    let installed_casks = InstalledCasks::load(&paths)?;

    // Collect formulas. With `--all` include dependencies too (not just
    // explicitly requested packages); otherwise only requested ones.
    let formulas: Vec<(String, bool)> = installed
        .iter()
        .map(|(name, pkg)| (name.clone(), args.all || pkg.requested))
        .collect();

    // Collect casks
    let casks: Vec<String> = installed_casks.iter().map(|(t, _)| t.clone()).collect();

    // Collect user-added taps (excluding the always-present default tap).
    let tap_manager = TapManager::load(&paths)?;
    let taps: Vec<String> = tap_manager
        .list()
        .into_iter()
        .filter(|t| t.name != DEFAULT_TAP)
        .map(|t| t.name.clone())
        .collect();

    // Generate Brewfile
    let content = Brewfile::generate(&taps, &formulas, &casks);

    if args.stdout {
        crate::outprint!("{}", content);
    } else {
        stout_state::write_atomic(brewfile_path, &content)?;
        crate::outln!("{} {}", style("Created").green(), brewfile_path.display());
    }

    Ok(())
}

async fn run_check(brewfile_path: &Path, _args: CheckArgs, trust: bool) -> Result<()> {
    let brewfile = parse_brewfile(brewfile_path, trust)?;

    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;
    let installed_casks = InstalledCasks::load(&paths)?;

    let mut missing_formulas = Vec::new();
    let mut missing_casks = Vec::new();

    // Check formulas
    for brew in &brewfile.brews {
        if !installed.is_installed(&brew.name) {
            missing_formulas.push(&brew.name);
        }
    }

    // Check casks
    for cask in &brewfile.casks {
        if !installed_casks.is_installed(&cask.name) {
            missing_casks.push(&cask.name);
        }
    }

    if missing_formulas.is_empty() && missing_casks.is_empty() {
        crate::outln!("{} All dependencies are satisfied.", style("✓").green());
        return Ok(());
    }

    if (crate::output::is_verbose() || !missing_formulas.is_empty()) && !missing_formulas.is_empty()
    {
        crate::outln!("{}:", style("Missing formulas").yellow());
        for name in &missing_formulas {
            crate::outln!("  {} {}", style("•").dim(), name);
        }
    }

    if (crate::output::is_verbose() || !missing_casks.is_empty()) && !missing_casks.is_empty() {
        crate::outln!("{}:", style("Missing casks").yellow());
        for name in &missing_casks {
            crate::outln!("  {} {}", style("•").dim(), name);
        }
    }

    let total_missing = missing_formulas.len() + missing_casks.len();
    crate::outln!(
        "\n{} {} dependencies are missing. Run 'stout bundle install' to install.",
        style("✗").red(),
        total_missing
    );

    // Exit with error code
    std::process::exit(1);
}

async fn run_list(brewfile_path: &Path, args: ListArgs, trust: bool) -> Result<()> {
    let brewfile = parse_brewfile(brewfile_path, trust)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&brewfile)?);
        return Ok(());
    }

    let show_all = args.r#type.is_none();
    let filter_type = args.r#type.as_deref();

    if (show_all || filter_type == Some("tap")) && !brewfile.taps.is_empty() {
        crate::outln!("{}:", style("Taps").bold());
        for tap in &brewfile.taps {
            crate::outln!("  {}", tap.name);
        }
        crate::outln!();
    }

    if (show_all || filter_type == Some("brew")) && !brewfile.brews.is_empty() {
        crate::outln!("{}:", style("Formulas").bold());
        for brew in &brewfile.brews {
            crate::outln!("  {}", brew.name);
        }
        crate::outln!();
    }

    if (show_all || filter_type == Some("cask")) && !brewfile.casks.is_empty() {
        crate::outln!("{}:", style("Casks").bold());
        for cask in &brewfile.casks {
            crate::outln!("  {}", cask.name);
        }
        crate::outln!();
    }

    if (show_all || filter_type == Some("mas")) && !brewfile.mas.is_empty() {
        crate::outln!("{}:", style("Mac App Store").bold());
        for mas in &brewfile.mas {
            crate::outln!("  {} ({})", mas.name, mas.id);
        }
        crate::outln!();
    }

    Ok(())
}

async fn run_cleanup(brewfile_path: &Path, args: CleanupArgs, trust: bool) -> Result<()> {
    let brewfile = parse_brewfile(brewfile_path, trust)?;

    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;
    let installed_casks = InstalledCasks::load(&paths)?;

    // Find formulas not in Brewfile
    let brewfile_formulas: std::collections::HashSet<_> =
        brewfile.brews.iter().map(|b| b.name.as_str()).collect();

    let extra_formulas: Vec<_> = installed
        .iter()
        .filter(|(name, pkg)| pkg.requested && !brewfile_formulas.contains(name.as_str()))
        .map(|(name, _)| name.clone())
        .collect();

    // Find casks not in Brewfile
    let brewfile_casks: std::collections::HashSet<_> =
        brewfile.casks.iter().map(|c| c.name.as_str()).collect();

    let extra_casks: Vec<_> = installed_casks
        .iter()
        .filter(|(token, _)| !brewfile_casks.contains(token.as_str()))
        .map(|(token, _)| token.clone())
        .collect();

    if extra_formulas.is_empty() && extra_casks.is_empty() {
        crate::outln!("{} No extra packages to remove.", style("✓").green());
        return Ok(());
    }

    if !extra_formulas.is_empty() {
        crate::outln!("{}:", style("Extra formulas to remove").yellow());
        for name in &extra_formulas {
            crate::outln!("  {} {}", style("-").red(), name);
        }
    }

    if !extra_casks.is_empty() {
        crate::outln!("{}:", style("Extra casks to remove").yellow());
        for token in &extra_casks {
            crate::outln!("  {} {}", style("-").red(), token);
        }
    }

    if args.dry_run {
        crate::outln!("\n{}", style("Dry run - no changes made.").yellow());
        return Ok(());
    }

    // Actually remove the extras. `--force` is forwarded to uninstall, where
    // it permits removing a package that other installed packages depend on.
    if !extra_formulas.is_empty() {
        crate::cli::uninstall::run(crate::cli::uninstall::Args {
            formulas: extra_formulas,
            force: args.force,
            dry_run: false,
            cask: false,
            formula: true,
            zap: false,
        })
        .await?;
    }

    if !extra_casks.is_empty() {
        crate::cli::uninstall::run(crate::cli::uninstall::Args {
            formulas: extra_casks,
            force: args.force,
            dry_run: false,
            cask: true,
            formula: false,
            zap: false,
        })
        .await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brewfile_dump_generate_round_trips_taps_formulas_casks() {
        let taps = vec!["homebrew/cask".to_string()];
        let formulas = vec![("jq".to_string(), true), ("oniguruma".to_string(), true)];
        let casks = vec!["firefox".to_string()];

        let content = Brewfile::generate(&taps, &formulas, &casks);

        let dir = std::env::temp_dir().join(format!("stout-bundle-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Brewfile");
        std::fs::write(&path, &content).unwrap();

        let parsed = Brewfile::parse(&path).unwrap();

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);

        assert_eq!(parsed.taps.len(), 1);
        assert_eq!(parsed.taps[0].name, "homebrew/cask");
        assert_eq!(parsed.brews.len(), 2);
        assert!(parsed.brews.iter().any(|b| b.name == "jq"));
        assert!(parsed.brews.iter().any(|b| b.name == "oniguruma"));
        assert_eq!(parsed.casks.len(), 1);
        assert_eq!(parsed.casks[0].name, "firefox");
    }

    #[test]
    fn default_tap_url_uses_homebrew_prefix() {
        assert_eq!(
            default_tap_url("user/repo"),
            "https://raw.githubusercontent.com/user/homebrew-repo/main"
        );
    }
}
