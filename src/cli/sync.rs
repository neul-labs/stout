//! Sync command — reconcile Stout's state with Homebrew (Cellar + Caskroom)

use anyhow::Result;
use clap::Args as ClapArgs;
use console::style;
use stout_cask::InstalledCasks;
use stout_install::cask_scan::scan_caskroom;
use stout_install::cellar::{scan_cellar, scan_cellar_package, CellarPackage};
use stout_state::{now_rfc3339, split_version_revision, version_string, InstalledPackages, Paths};

use super::CliContext;
use crate::cli::import::import_cellar_package;

#[derive(ClapArgs)]
pub struct Args {
    /// Show what would change without modifying state
    #[arg(short = 'n', long)]
    pub dry_run: bool,

    /// Apply all changes without prompting
    #[arg(short, long)]
    pub yes: bool,
}

/// A detected drift between state and Homebrew
#[derive(Debug)]
pub enum DriftChange {
    /// Formula in Cellar but not in state
    FormulaAdded { name: String, version: String },
    /// Formula in state but not in Cellar
    FormulaRemoved { name: String, version: String },
    /// Formula version in Cellar differs from state
    FormulaVersionChanged {
        name: String,
        old_version: String,
        new_version: String,
    },
    /// Cask installed but not in state
    CaskAdded {
        token: String,
        version: Option<String>,
    },
    /// Cask in state but not installed
    CaskRemoved { token: String },
    /// Cask version changed (upgraded externally)
    CaskVersionChanged {
        token: String,
        old_version: String,
        new_version: Option<String>,
    },
}

pub async fn run(args: Args) -> Result<()> {
    let CliContext { paths, .. } = CliContext::load()?;

    // A dry run must not create directories or import existing Homebrew
    // installs; both write state. Only the read-only drift scan runs below.
    if !args.dry_run {
        paths.ensure_dirs()?;
    }

    let mut installed = InstalledPackages::load(&paths)?;

    if !args.dry_run {
        super::first_run::check_first_run_import(&mut installed, &paths)?;
    }

    println!("\n{}...", style("Scanning Homebrew").cyan());
    let changes = detect_drift(&installed, &paths)?;

    if changes.is_empty() {
        println!("\n{}", style("State is in sync with Homebrew.").green());
        return Ok(());
    }

    print_changes(&changes);

    if args.dry_run {
        println!("\n{}", style("Dry run - no changes made.").yellow());
        return Ok(());
    }

    // Prompt unless --yes
    if !args.yes {
        if !crate::output::is_interactive() {
            println!(
                "\n{}",
                style("Non-interactive terminal. Use --yes to apply changes.").yellow()
            );
            return Ok(());
        }
        eprint!("\n{} ", style("Apply changes? [Y/n]").bold());
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        let input = input.trim().to_lowercase();
        if input == "n" || input == "no" {
            println!("{}", style("Cancelled.").dim());
            return Ok(());
        }
    }

    // `apply_changes` persists both state files under their own locks.
    let applied = apply_changes(&mut installed, &changes, &paths, false)?;

    println!("\n{} {} changes", style("Synced").green().bold(), applied);

    Ok(())
}

/// Detect drift between installed state and Homebrew.
pub fn detect_drift(installed: &InstalledPackages, paths: &Paths) -> Result<Vec<DriftChange>> {
    let mut changes = Vec::new();

    // Scan Cellar (formulas)
    let cellar_packages = scan_cellar(&paths.cellar)?;

    // Check for formulas in Cellar but not in state (added externally)
    for pkg in &cellar_packages {
        match installed.get(&pkg.name) {
            None => {
                changes.push(DriftChange::FormulaAdded {
                    name: pkg.name.clone(),
                    version: pkg.version.clone(),
                });
            }
            Some(state_pkg) => {
                // Compare the composed Cellar name (bare version + `_N`
                // revision) so a revisioned formula tracked by its bare version
                // is not reported as drift.
                if version_string(&state_pkg.version, state_pkg.revision) != pkg.version {
                    changes.push(DriftChange::FormulaVersionChanged {
                        name: pkg.name.clone(),
                        old_version: state_pkg.version.clone(),
                        new_version: pkg.version.clone(),
                    });
                }
            }
        }
    }

    // Check for formulas in state but not in Cellar (removed externally)
    let cellar_names: std::collections::HashSet<&str> =
        cellar_packages.iter().map(|p| p.name.as_str()).collect();

    for (name, pkg) in installed.iter() {
        if !cellar_names.contains(name.as_str()) {
            changes.push(DriftChange::FormulaRemoved {
                name: name.clone(),
                version: pkg.version.clone(),
            });
        }
    }

    // Scan Casks
    let brew_casks = scan_caskroom(&paths.prefix).unwrap_or_default();
    let cask_state = InstalledCasks::load(paths)?;

    // Check for casks installed but not in state, or version changed
    for cask in &brew_casks {
        match cask_state.get(&cask.token) {
            None => {
                changes.push(DriftChange::CaskAdded {
                    token: cask.token.clone(),
                    version: cask.version.clone(),
                });
            }
            Some(installed) => {
                // Check if version changed (upgraded externally)
                if installed.version != "unknown" {
                    if let Some(ref new_version) = cask.version {
                        if &installed.version != new_version {
                            changes.push(DriftChange::CaskVersionChanged {
                                token: cask.token.clone(),
                                old_version: installed.version.clone(),
                                new_version: cask.version.clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    // Check for casks in state but not installed
    let installed_cask_tokens: std::collections::HashSet<&str> =
        brew_casks.iter().map(|c| c.token.as_str()).collect();
    for token in cask_state.tokens() {
        if !installed_cask_tokens.contains(token.as_str()) {
            changes.push(DriftChange::CaskRemoved {
                token: token.clone(),
            });
        }
    }

    Ok(changes)
}

fn print_changes(changes: &[DriftChange]) {
    println!("\n{}:\n", style("Changes detected").cyan());

    for change in changes {
        match change {
            DriftChange::FormulaAdded { name, version } => {
                println!(
                    "  {} {} {}  {}",
                    style("+").green(),
                    name,
                    style(version).dim(),
                    style("(not tracked)").dim()
                );
            }
            DriftChange::FormulaRemoved { name, version } => {
                println!(
                    "  {} {} {}  {}",
                    style("-").red(),
                    name,
                    style(version).dim(),
                    style("(tracked, not installed)").dim()
                );
            }
            DriftChange::FormulaVersionChanged {
                name,
                old_version,
                new_version,
            } => {
                println!(
                    "  {} {} {} → {}  {}",
                    style("~").yellow(),
                    name,
                    style(old_version).dim(),
                    style(new_version).cyan(),
                    style("(version updated externally)").dim()
                );
            }
            DriftChange::CaskAdded { token, .. } => {
                println!(
                    "  {} {}  {}",
                    style("+").green(),
                    token,
                    style("(not tracked)").dim()
                );
            }
            DriftChange::CaskRemoved { token } => {
                println!(
                    "  {} {}  {}",
                    style("-").red(),
                    token,
                    style("(tracked, not installed)").dim()
                );
            }
            DriftChange::CaskVersionChanged {
                token,
                old_version,
                new_version,
            } => {
                println!(
                    "  {} {} {} → {}  {}",
                    style("~").yellow(),
                    token,
                    style(old_version).dim(),
                    style(new_version.as_deref().unwrap_or("unknown")).cyan(),
                    style("(cask upgraded externally)").dim()
                );
            }
        }
    }
}

/// Apply drift changes to installed state. Returns count of changes applied.
///
/// When `quiet` is true, no output is printed (caller controls formatting).
///
/// The state files are mutated through the locking `update` primitives, so a
/// concurrent `stout` run cannot lose these changes (and vice versa). The two
/// state files are updated one after the other — never with one lock held while
/// taking the other.
pub fn apply_changes(
    installed: &mut InstalledPackages,
    changes: &[DriftChange],
    paths: &Paths,
    quiet: bool,
) -> Result<usize> {
    // Read the Cellar entries needed for `FormulaAdded` up front: that is
    // filesystem work and must not happen inside the state lock.
    let mut cellar_added: std::collections::HashMap<String, CellarPackage> =
        std::collections::HashMap::new();
    for change in changes {
        if let DriftChange::FormulaAdded { name, .. } = change {
            if let Some(pkg) = scan_cellar_package(&paths.cellar, name)? {
                cellar_added.insert(name.clone(), pkg);
            }
        }
    }

    let has_cask_changes = changes.iter().any(|change| {
        matches!(
            change,
            DriftChange::CaskAdded { .. }
                | DriftChange::CaskRemoved { .. }
                | DriftChange::CaskVersionChanged { .. }
        )
    });

    // Formula changes: re-load under the lock so entries recorded by another
    // process are preserved, and keep the caller's snapshot in sync with the
    // state that was actually written.
    let (state, applied) = InstalledPackages::update_with(paths, |state| {
        let mut applied = 0usize;

        for change in changes {
            match change {
                DriftChange::FormulaAdded { name, version } => {
                    if let Some(pkg) = cellar_added.get(name) {
                        import_cellar_package(state, pkg);
                        if !quiet {
                            println!(
                                "  {} Added {} {}",
                                style("✓").green(),
                                name,
                                style(version).dim()
                            );
                        }
                        applied += 1;
                    }
                }
                DriftChange::FormulaRemoved { name, .. } => {
                    state.remove(name);
                    if !quiet {
                        println!("  {} Removed {} from tracking", style("✓").green(), name);
                    }
                    applied += 1;
                }
                DriftChange::FormulaVersionChanged {
                    name, new_version, ..
                } => {
                    if let Some(pkg) = state.get(name).cloned() {
                        if pkg.pinned {
                            if !quiet {
                                println!(
                                    "  {} Skipped {} (pinned at {})",
                                    style("!").yellow(),
                                    name,
                                    style(&pkg.version).dim()
                                );
                            }
                            continue;
                        }
                        let now = now_rfc3339();
                        // `new_version` is a Cellar directory name, which may
                        // carry a Homebrew revision suffix (`_N`). Store the
                        // bare version with the revision kept separately,
                        // otherwise drift would be re-detected forever.
                        let (bare, revision) = split_version_revision(new_version);
                        state.add_imported(
                            name,
                            &bare,
                            revision,
                            pkg.requested,
                            "brew",
                            &now,
                            pkg.dependencies.clone(),
                        );
                        if !quiet {
                            println!(
                                "  {} Updated {} to {}",
                                style("✓").green(),
                                name,
                                style(new_version).cyan()
                            );
                        }
                        applied += 1;
                    }
                }
                // Cask changes are applied in the second (separate) update.
                DriftChange::CaskAdded { .. }
                | DriftChange::CaskRemoved { .. }
                | DriftChange::CaskVersionChanged { .. } => {}
            }
        }

        Ok(applied)
    })?;
    *installed = state;

    if has_cask_changes {
        InstalledCasks::update(paths, |cask_state| {
            for change in changes {
                match change {
                    DriftChange::CaskAdded { token, version } => {
                        cask_state.add(
                            token,
                            stout_cask::InstalledCask {
                                version: version.clone().unwrap_or_else(|| "unknown".to_string()),
                                installed_at: now_rfc3339(),
                                artifact_path: std::path::PathBuf::from(""),
                                auto_updates: false,
                                artifacts: Vec::new(),
                            },
                        );
                        if !quiet {
                            println!("  {} Added cask {}", style("✓").green(), token);
                        }
                    }
                    DriftChange::CaskRemoved { token } => {
                        cask_state.remove(token);
                        if !quiet {
                            println!(
                                "  {} Removed cask {} from tracking",
                                style("✓").green(),
                                token
                            );
                        }
                    }
                    DriftChange::CaskVersionChanged {
                        token, new_version, ..
                    } => {
                        // Update the version in state
                        if let Some(cask) = cask_state.get_mut(token) {
                            cask.version =
                                new_version.clone().unwrap_or_else(|| "unknown".to_string());
                            if !quiet {
                                println!(
                                    "  {} Updated cask {} to {}",
                                    style("✓").green(),
                                    token,
                                    style(new_version.as_deref().unwrap_or("unknown")).cyan()
                                );
                            }
                        }
                    }
                    DriftChange::FormulaAdded { .. }
                    | DriftChange::FormulaRemoved { .. }
                    | DriftChange::FormulaVersionChanged { .. } => {}
                }
            }
        })?;
    }

    Ok(applied)
}

/// Run sync in auto-apply mode (for use within stout update).
/// Prints informational output but doesn't prompt.
pub async fn run_auto_sync(paths: &Paths) -> Result<usize> {
    let mut installed = InstalledPackages::load(paths)?;
    let changes = detect_drift(&installed, paths)?;

    if changes.is_empty() {
        return Ok(0);
    }

    // `apply_changes` persists both state files under their own locks.
    let applied = apply_changes(&mut installed, &changes, paths, false)?;

    Ok(applied)
}

/// Detect and apply drift silently, returning a description of each change applied.
///
/// Unlike `run_auto_sync`, this does not print any output — the caller
/// controls formatting. Returns a vec of human-readable change descriptions.
pub async fn fix_drift(paths: &Paths) -> Result<Vec<String>> {
    let mut installed = InstalledPackages::load(paths)?;
    let changes = detect_drift(&installed, paths)?;

    if changes.is_empty() {
        return Ok(Vec::new());
    }

    let descriptions: Vec<String> = changes.iter().map(describe_change).collect();

    apply_changes(&mut installed, &changes, paths, true)?;

    Ok(descriptions)
}

/// Describe a drift change as a human-readable string.
fn describe_change(change: &DriftChange) -> String {
    match change {
        DriftChange::FormulaAdded { name, version } => {
            format!("added {} {}", name, version)
        }
        DriftChange::FormulaRemoved { name, .. } => {
            format!("removed {} from tracking", name)
        }
        DriftChange::FormulaVersionChanged {
            name, new_version, ..
        } => {
            format!("updated {} to {}", name, new_version)
        }
        DriftChange::CaskAdded { token, .. } => {
            format!("added cask {}", token)
        }
        DriftChange::CaskRemoved { token } => {
            format!("removed cask {}", token)
        }
        DriftChange::CaskVersionChanged {
            token, new_version, ..
        } => {
            format!(
                "updated cask {} to {}",
                token,
                new_version.as_deref().unwrap_or("unknown")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempPaths {
        dir: std::path::PathBuf,
        paths: Paths,
    }

    impl Drop for TempPaths {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn temp_paths(tag: &str) -> TempPaths {
        let dir = std::env::temp_dir().join(format!("stout-sync-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prefix = dir.join("prefix");
        let stout = dir.join("stout");
        std::fs::create_dir_all(prefix.join("Cellar")).unwrap();
        std::fs::create_dir_all(&stout).unwrap();
        TempPaths {
            dir,
            paths: Paths::new(stout, prefix),
        }
    }

    /// A tap formula installed via `stout install user/tap/foo` lives in the
    /// Cellar as just `foo`; state must be keyed by that bare name so `sync`
    /// does not report spurious add/remove drift.
    #[test]
    fn tap_formula_tracked_by_bare_name_has_no_drift() {
        let tp = temp_paths("bare-name");
        let paths = &tp.paths;
        std::fs::create_dir_all(paths.cellar.join("foo").join("1.0")).unwrap();

        let mut installed = InstalledPackages::default();
        installed.add("foo", "1.0", 0, true);

        let changes = detect_drift(&installed, paths).unwrap();
        assert!(changes.is_empty(), "unexpected drift: {:?}", changes);
    }

    /// Regression guard: the previous full-path key produced false drift.
    #[test]
    fn tap_formula_tracked_by_full_path_reports_drift() {
        let tp = temp_paths("full-path");
        let paths = &tp.paths;
        std::fs::create_dir_all(paths.cellar.join("foo").join("1.0")).unwrap();

        let mut installed = InstalledPackages::default();
        installed.add("user/tap/foo", "1.0", 0, true);

        let changes = detect_drift(&installed, paths).unwrap();
        assert!(!changes.is_empty());
    }

    /// `apply_changes` persists the reconciled state itself (under the state
    /// lock), so callers no longer need a separate `save` that could clobber a
    /// concurrent update.
    #[test]
    fn apply_changes_persists_drift_to_disk() {
        let tp = temp_paths("apply-changes");
        let paths = &tp.paths;
        std::fs::create_dir_all(paths.cellar.join("keep").join("1.0")).unwrap();

        let mut installed = InstalledPackages::default();
        installed.add("keep", "1.0", 0, true);
        installed.add("gone", "1.0", 0, true);
        installed.save(paths).unwrap();

        let changes = vec![DriftChange::FormulaRemoved {
            name: "gone".to_string(),
            version: "1.0".to_string(),
        }];
        let applied = apply_changes(&mut installed, &changes, paths, true).unwrap();
        assert_eq!(applied, 1);
        assert!(!installed.is_installed("gone"));

        let on_disk = std::fs::read_to_string(paths.installed_file()).unwrap();
        assert!(
            !on_disk.contains("gone"),
            "removal must be persisted: {on_disk}"
        );
        assert!(
            on_disk.contains("keep"),
            "other entries must survive: {on_disk}"
        );
    }

    /// A revisioned formula tracked with a bare version + revision must not be
    /// flagged as version drift against its suffixed Cellar directory.
    #[test]
    fn revisioned_formula_has_no_drift() {
        let tp = temp_paths("revision");
        let paths = &tp.paths;
        std::fs::create_dir_all(paths.cellar.join("foo").join("1.2.3_1")).unwrap();

        let mut installed = InstalledPackages::default();
        installed.add("foo", "1.2.3", 1, true);

        let changes = detect_drift(&installed, paths).unwrap();
        assert!(changes.is_empty(), "unexpected drift: {:?}", changes);
    }
}
