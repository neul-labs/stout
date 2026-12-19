//! Snapshot command - Save and restore system state

use anyhow::{bail, Result};
use clap::{Args as ClapArgs, Subcommand};
use console::style;
use std::io::{self, Read};
use stout_bundle::{Snapshot, SnapshotManager};
use stout_cask::InstalledCasks;
use stout_state::{InstalledPackages, Paths, Tap, TapManager};

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: SnapshotCommand,
}

#[derive(Subcommand)]
pub enum SnapshotCommand {
    /// Create a new snapshot
    Create(CreateArgs),

    /// List all snapshots
    List(ListArgs),

    /// Show snapshot details
    Show(ShowArgs),

    /// Restore a snapshot
    Restore(RestoreArgs),

    /// Delete a snapshot
    Delete(DeleteArgs),

    /// Export a snapshot to stdout
    Export(ExportArgs),

    /// Import a snapshot from stdin
    Import(ImportArgs),
}

#[derive(ClapArgs)]
pub struct CreateArgs {
    /// Name for the snapshot
    pub name: String,

    /// Optional description
    #[arg(long, short)]
    pub description: Option<String>,

    /// Overwrite if snapshot exists
    #[arg(long, short)]
    pub force: bool,
}

#[derive(ClapArgs)]
pub struct ListArgs {
    /// Show JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(ClapArgs)]
pub struct ShowArgs {
    /// Snapshot name
    pub name: String,

    /// Show JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(ClapArgs)]
pub struct RestoreArgs {
    /// Snapshot name
    pub name: String,

    /// Don't actually restore, just show what would be done
    #[arg(long)]
    pub dry_run: bool,

    /// Force install even if already installed
    #[arg(long, short)]
    pub force: bool,
}

#[derive(ClapArgs)]
pub struct DeleteArgs {
    /// Snapshot name
    pub name: String,

    /// Don't ask for confirmation
    #[arg(long, short)]
    pub force: bool,
}

#[derive(ClapArgs)]
pub struct ExportArgs {
    /// Snapshot name
    pub name: String,

    /// File to write to (default: stdout)
    pub file: Option<std::path::PathBuf>,
}

#[derive(ClapArgs)]
pub struct ImportArgs {
    /// File to read from (default: stdin)
    pub file: Option<std::path::PathBuf>,

    /// Optional name override (default: use name from snapshot)
    #[arg(long)]
    pub name: Option<String>,

    /// Overwrite if exists
    #[arg(long, short)]
    pub force: bool,
}

pub async fn run(args: Args) -> Result<()> {
    match args.command {
        SnapshotCommand::Create(args) => run_create(args).await,
        SnapshotCommand::List(args) => run_list(args).await,
        SnapshotCommand::Show(args) => run_show(args).await,
        SnapshotCommand::Restore(args) => run_restore(args).await,
        SnapshotCommand::Delete(args) => run_delete(args).await,
        SnapshotCommand::Export(args) => run_export(args).await,
        SnapshotCommand::Import(args) => run_import(args).await,
    }
}

async fn run_create(args: CreateArgs) -> Result<()> {
    let paths = Paths::default();
    let manager = SnapshotManager::new(&paths.stout_dir);

    // Check if exists
    if manager.exists(&args.name) && !args.force {
        bail!(
            "Snapshot '{}' already exists. Use --force to overwrite.",
            args.name
        );
    }

    // Create snapshot
    let mut snapshot = Snapshot::new(&args.name, args.description.as_deref());

    // Add installed formulas
    let installed = InstalledPackages::load(&paths)?;
    for (name, pkg) in installed.iter() {
        snapshot.add_formula(name, &pkg.version, pkg.revision, pkg.requested);
    }

    // Add installed casks
    let installed_casks = InstalledCasks::load(&paths)?;
    for (token, cask) in installed_casks.iter() {
        snapshot.add_cask(token, &cask.version);
    }

    // Add pinned packages
    for (name, pkg) in installed.iter() {
        if pkg.pinned {
            snapshot.pinned.push(name.clone());
        }
    }

    // Add taps with their URLs and pin state, not just names.
    for tap in TapManager::load(&paths)?.list() {
        snapshot.add_tap(&tap.name, Some(&tap.url), tap.pinned);
    }

    // Save snapshot
    let path = manager.save(&snapshot)?;

    crate::outln!(
        "{} Created snapshot '{}' with {} formulas and {} casks",
        style("✓").green(),
        args.name,
        snapshot.formula_count(),
        snapshot.cask_count()
    );
    crate::outln!("  Saved to: {}", path.display());

    Ok(())
}

async fn run_list(args: ListArgs) -> Result<()> {
    let paths = Paths::default();
    let manager = SnapshotManager::new(&paths.stout_dir);

    let snapshots = manager.list()?;

    if args.json {
        // Keep --json output parseable even when there is nothing to list.
        println!("{}", serde_json::to_string_pretty(&snapshots)?);
        return Ok(());
    }

    if snapshots.is_empty() {
        crate::outln!("No snapshots found.");
        crate::outln!(
            "{}",
            style("Use 'stout snapshot create <name>' to create one.").dim()
        );
        return Ok(());
    }

    crate::outln!("{} snapshot(s):\n", snapshots.len());

    for snap in snapshots {
        crate::outprint!("{} ", style(&snap.name).green().bold());
        crate::outprint!(
            "({} formulas, {} casks)",
            snap.formula_count,
            snap.cask_count
        );
        crate::outln!(" {}", style(&snap.created_at).dim());

        if let Some(desc) = &snap.description {
            crate::outln!("  {}", style(desc).dim());
        }
    }

    Ok(())
}

async fn run_show(args: ShowArgs) -> Result<()> {
    let paths = Paths::default();
    let manager = SnapshotManager::new(&paths.stout_dir);

    let snapshot = manager.load(&args.name)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
        return Ok(());
    }

    crate::outln!("{}: {}", style("Name").bold(), snapshot.name);
    crate::outln!("{}: {}", style("Created").bold(), snapshot.created_at);
    crate::outln!(
        "{}: {}",
        style("stout version").bold(),
        snapshot.stout_version
    );

    if let Some(desc) = &snapshot.description {
        crate::outln!("{}: {}", style("Description").bold(), desc);
    }

    crate::outln!();

    // Formulas
    if !snapshot.formulas.is_empty() {
        crate::outln!(
            "{} ({}):",
            style("Formulas").bold(),
            snapshot.formulas.len()
        );
        for f in &snapshot.formulas {
            let marker = if f.requested { "●" } else { "○" };
            crate::outln!(
                "  {} {} {}",
                style(marker).dim(),
                f.name,
                style(&f.version).dim()
            );
        }
        crate::outln!();
    }

    // Casks
    if !snapshot.casks.is_empty() {
        crate::outln!("{} ({}):", style("Casks").bold(), snapshot.casks.len());
        for c in &snapshot.casks {
            crate::outln!(
                "  {} {} {}",
                style("●").dim(),
                c.token,
                style(&c.version).dim()
            );
        }
        crate::outln!();
    }

    // Pinned
    if !snapshot.pinned.is_empty() {
        crate::outln!("{} ({}):", style("Pinned").bold(), snapshot.pinned.len());
        for name in &snapshot.pinned {
            crate::outln!("  {} {}", style("📌").dim(), name);
        }
    }

    // Taps
    if !snapshot.taps.is_empty() {
        crate::outln!("{} ({}):", style("Taps").bold(), snapshot.taps.len());
        for tap in &snapshot.taps {
            crate::outln!(
                "  {} {}{}",
                style("●").dim(),
                tap.name,
                tap.url
                    .as_deref()
                    .map(|url| format!(" ({url})"))
                    .unwrap_or_default()
            );
        }
        crate::outln!();
    }

    // App Store apps
    if !snapshot.mas.is_empty() {
        crate::outln!(
            "{} ({}):",
            style("Mac App Store").bold(),
            snapshot.mas.len()
        );
        for app in &snapshot.mas {
            crate::outln!("  {} {} ({})", style("●").dim(), app.name, app.id);
        }
        crate::outln!();
    }

    // Whalebrew tools
    if !snapshot.whalebrew.is_empty() {
        crate::outln!(
            "{} ({}):",
            style("Whalebrew").bold(),
            snapshot.whalebrew.len()
        );
        for tool in &snapshot.whalebrew {
            crate::outln!("  {} {}", style("●").dim(), tool.name);
        }
        crate::outln!();
    }

    // Editor extensions
    if !snapshot.vscode.is_empty() {
        crate::outln!("{} ({}):", style("VS Code").bold(), snapshot.vscode.len());
        for extension in &snapshot.vscode {
            crate::outln!("  {} {}", style("●").dim(), extension.name);
        }
    }

    Ok(())
}

async fn run_restore(args: RestoreArgs) -> Result<()> {
    let paths = Paths::default();
    let manager = SnapshotManager::new(&paths.stout_dir);

    let snapshot = manager.load(&args.name)?;

    crate::outln!("{} '{}'...", style("Restoring snapshot").cyan(), args.name);

    let installed = InstalledPackages::load(&paths)?;
    let installed_casks = InstalledCasks::load(&paths)?;

    // With --force, reinstall everything in the snapshot. Otherwise only the
    // packages that are missing.
    let mut formulas_to_restore: Vec<String> = Vec::new();
    for f in &snapshot.formulas {
        if args.force || !installed.is_installed(&f.name) {
            formulas_to_restore.push(f.name.clone());
        }
    }

    let mut casks_to_restore: Vec<String> = Vec::new();
    for c in &snapshot.casks {
        if args.force || !installed_casks.is_installed(&c.token) {
            casks_to_restore.push(c.token.clone());
        }
    }

    // Restore tap definitions before packages so tap-qualified names resolve.
    let tap_manager = TapManager::load(&paths)?;
    let mut taps_to_add: Vec<&stout_bundle::TapSnapshot> = Vec::new();
    for tap in &snapshot.taps {
        if tap_manager.get(&tap.name).is_none() {
            taps_to_add.push(tap);
        }
    }

    report_unrestorable(&snapshot);

    if formulas_to_restore.is_empty() && casks_to_restore.is_empty() && taps_to_add.is_empty() {
        crate::outln!(
            "{} All packages in snapshot are already installed.",
            style("✓").green()
        );
        return Ok(());
    }

    if !taps_to_add.is_empty() {
        crate::outln!("\n{}:", style("Taps to add").bold());
        for tap in &taps_to_add {
            crate::outln!("  {} {}", style("+").green(), tap.name);
        }
    }

    // Show what would be installed
    if !formulas_to_restore.is_empty() {
        crate::outln!("\n{}:", style("Formulas to install").bold());
        for name in &formulas_to_restore {
            crate::outln!("  {} {}", style("+").green(), name);
        }
    }

    if !casks_to_restore.is_empty() {
        crate::outln!("\n{}:", style("Casks to install").bold());
        for token in &casks_to_restore {
            crate::outln!("  {} {}", style("+").green(), token);
        }
    }

    if args.dry_run {
        crate::outln!("\n{}", style("Dry run - no changes made.").yellow());
        return Ok(());
    }

    if !taps_to_add.is_empty() {
        crate::outln!("\n{}...", style("Adding taps").cyan());
        TapManager::update_async(&paths, |manager| {
            for tap in &taps_to_add {
                if manager.contains(&tap.name) {
                    continue;
                }
                let url = tap
                    .url
                    .clone()
                    .unwrap_or_else(|| super::bundle::default_tap_url(&tap.name));
                manager.add(Tap {
                    name: tap.name.clone(),
                    url,
                    pinned: tap.pinned,
                });
            }
        })
        .await?;
    }

    // Actually restore by routing through the real install path.
    let restored_formulas = formulas_to_restore.len();
    let restored_casks = casks_to_restore.len();

    if !formulas_to_restore.is_empty() {
        crate::outln!("\n{}...", style("Installing formulas").cyan());
        crate::cli::install::run(crate::cli::install::Args::batch(
            formulas_to_restore,
            false,
            args.force,
        ))
        .await?;
    }

    if !casks_to_restore.is_empty() {
        crate::outln!("\n{}...", style("Installing casks").cyan());
        crate::cli::install::run(crate::cli::install::Args::batch(
            casks_to_restore,
            true,
            args.force,
        ))
        .await?;
    }

    crate::outln!(
        "\n{} Restored snapshot '{}' ({} formulas, {} casks)",
        style("✓").green().bold(),
        args.name,
        restored_formulas,
        restored_casks
    );

    Ok(())
}

/// Tell the user about snapshot entries stout cannot recreate, instead of
/// silently dropping them. Only mas/vscode/whalebrew are affected.
fn report_unrestorable(snapshot: &Snapshot) {
    let mut missing = Vec::new();
    if !snapshot.mas.is_empty() {
        missing.push(format!("{} App Store apps", snapshot.mas.len()));
    }
    if !snapshot.whalebrew.is_empty() {
        missing.push(format!("{} Whalebrew tools", snapshot.whalebrew.len()));
    }
    if !snapshot.vscode.is_empty() {
        missing.push(format!("{} VS Code extensions", snapshot.vscode.len()));
    }
    if !missing.is_empty() {
        crate::outln!(
            "\n{} Snapshot also records {}; stout does not install these.",
            style("!").yellow(),
            missing.join(", ")
        );
    }
}

async fn run_delete(args: DeleteArgs) -> Result<()> {
    let paths = Paths::default();
    let manager = SnapshotManager::new(&paths.stout_dir);

    if !manager.exists(&args.name) {
        bail!("Snapshot '{}' not found.", args.name);
    }

    if !args.force {
        match crate::output::confirm(&format!("Delete snapshot '{}'?", args.name), false)? {
            Some(true) => {}
            Some(false) => {
                crate::outln!("Cancelled.");
                return Ok(());
            }
            None => bail!(
                "Refusing to delete snapshot '{}' without confirmation. \
                 Use --force in a non-interactive terminal.",
                args.name
            ),
        }
    }

    manager.delete(&args.name)?;
    crate::outln!("{} Deleted snapshot '{}'", style("✓").green(), args.name);

    Ok(())
}

async fn run_export(args: ExportArgs) -> Result<()> {
    let paths = Paths::default();
    let manager = SnapshotManager::new(&paths.stout_dir);

    let json = manager.export(&args.name)?;

    if let Some(file) = args.file {
        stout_state::write_atomic(&file, json.as_bytes())?;
        crate::outln!(
            "{} Exported snapshot '{}' to {}",
            style("✓").green(),
            args.name,
            file.display()
        );
    } else {
        // Machine-readable data must be emitted even with `--quiet`.
        println!("{}", json);
    }

    Ok(())
}

async fn run_import(args: ImportArgs) -> Result<()> {
    let paths = Paths::default();
    let manager = SnapshotManager::new(&paths.stout_dir);

    // Read from the requested file, or stdin for pipeline use.
    let json = match &args.file {
        Some(file) => std::fs::read_to_string(file)
            .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", file.display()))?,
        None => {
            let mut json = String::new();
            io::stdin().read_to_string(&mut json)?;
            json
        }
    };

    // Parse to validate
    let mut snapshot: Snapshot = serde_json::from_str(&json)?;

    // Override name if provided
    if let Some(name) = args.name {
        snapshot.name = name;
    }

    // Check if exists
    if manager.exists(&snapshot.name) && !args.force {
        bail!(
            "Snapshot '{}' already exists. Use --force to overwrite.",
            snapshot.name
        );
    }

    manager.save(&snapshot)?;
    crate::outln!(
        "{} Imported snapshot '{}'",
        style("✓").green(),
        snapshot.name
    );

    Ok(())
}
