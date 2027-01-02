//! Rollback command - revert a package to its previous version

use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;

use stout_state::{Config, InstalledPackages, PackageHistory, Paths};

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
    let paths = Paths::default();
    let _config = Config::load(&paths)?;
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
    let current_version = stout_state::installed_version_string(&current.version, current.revision);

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
        stout_state::installed_version_string(&prev.version, prev.revision)
    };
    let (target_bare, target_revision) = stout_state::split_version_revision(&target_version);

    if target_version == current_version {
        println!(
            "{} is already at version {}",
            style(&args.formula).cyan(),
            style(&target_version).green()
        );
        return Ok(());
    }

    println!(
        "{} Rolling back {} {} -> {}",
        style("==>").blue().bold(),
        style(&args.formula).cyan().bold(),
        style(&current_version).red(),
        style(&target_version).green()
    );

    if args.dry_run {
        println!();
        println!("{} Dry run - no changes made", style("Note:").yellow());
        return Ok(());
    }

    let _operation_lock = super::lock_prefix(&paths).await?;

    // Check if target version is available in cellar (already downloaded)
    let target_path = paths.package_path_for_state_key(&args.formula, &target_version)?;
    if target_path.exists() {
        println!(
            "  {} Found {} in Cellar, switching...",
            style("•").dim(),
            style(&target_version).green()
        );

        // Switch symlinks to the target version
        switch_version(&args.formula, &target_version, &paths)?;

        // Update installed state atomically
        InstalledPackages::update(&paths, |installed| {
            let requested = installed
                .get(&args.formula)
                .map(|pkg| pkg.requested)
                .unwrap_or(true);
            installed.set_installed_version(
                &args.formula,
                &target_bare,
                target_revision,
                requested,
            );
        })?;

        // Record history atomically
        PackageHistory::update(&paths, |history| {
            history.record_downgrade(
                &args.formula,
                &target_bare,
                target_revision,
                &current_version,
                current.revision,
            );
        })?;

        println!(
            "{} Rolled back {} to {}",
            style("✓").green().bold(),
            style(&args.formula).cyan(),
            style(&target_version).green()
        );
    } else {
        // Need to download the target version
        println!(
            "  {} Version {} not in Cellar, downloading...",
            style("•").dim(),
            style(&target_version).yellow()
        );

        // For now, we inform the user they need to install the specific version
        // A full implementation would integrate with stout-install to download
        // the specific version bottle.
        println!();
        println!(
            "{} To rollback to {}, run:",
            style("Hint:").yellow(),
            style(&target_version).green()
        );
        println!(
            "  stout uninstall {} && stout install {}@{}",
            args.formula, args.formula, target_version
        );
        println!();
        println!(
            "{} Note: Version pinning (package@version) requires the version to be available in the index.",
            style("Note:").dim()
        );

        bail!(
            "Rollback requires downloading version {}. See hint above.",
            target_version
        );
    }

    Ok(())
}

/// Switch symlinks to a different version
fn switch_version(name: &str, version: &str, paths: &Paths) -> Result<()> {
    // Tap-qualified state keys live under a basename Cellar directory.
    let pkg_path = paths.package_path_for_state_key(name, version)?;
    if !pkg_path.exists() {
        bail!("Package path does not exist: {}", pkg_path.display());
    }

    // Get the bin, lib, share, etc. directories
    let subdirs = ["bin", "lib", "share", "include", "etc", "man"];

    for subdir in &subdirs {
        let src_dir = pkg_path.join(subdir);
        if !src_dir.exists() {
            continue;
        }

        let dest_dir = paths.prefix.join(subdir);

        // Remove existing symlinks for this package
        if dest_dir.exists() {
            if let Ok(entries) = std::fs::read_dir(&dest_dir) {
                for entry in entries.filter_map(|e| e.ok()) {
                    let path = entry.path();
                    if path.is_symlink() {
                        if let Ok(target) = std::fs::read_link(&path) {
                            // Check if symlink points to any version of this package
                            let target_str = target.to_string_lossy();
                            if target_str.contains(&format!("/{}/", name)) {
                                let _ = std::fs::remove_file(&path);
                            }
                        }
                    }
                }
            }
        }

        // Create new symlinks
        if let Ok(entries) = std::fs::read_dir(&src_dir) {
            for entry in entries.filter_map(|e| e.ok()) {
                let src_path = entry.path();
                let file_name = entry.file_name();
                let dest_path = dest_dir.join(&file_name);

                // Create parent dir if needed
                if let Some(parent) = dest_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }

                // Create symlink
                #[cfg(unix)]
                {
                    let _ = std::os::unix::fs::symlink(&src_path, &dest_path);
                }
            }
        }
    }

    // Keep the stable opt link pointing at the switched version; state
    // reconciliation picks the linked version from it. The link lives in
    // `opt/<basename>` with a Cellar target, so a tap-qualified state key must
    // not be used verbatim: its parent directories do not exist.
    #[cfg(unix)]
    {
        let cellar_name = stout_state::cellar_dir_name(name);
        let opt_dir = paths.prefix.join("opt");
        std::fs::create_dir_all(&opt_dir)?;
        let opt_link = opt_dir.join(cellar_name);
        let target = std::path::Path::new("..")
            .join("Cellar")
            .join(cellar_name)
            .join(version);
        if opt_link.symlink_metadata().is_ok() {
            std::fs::remove_file(&opt_link)?;
        }
        std::os::unix::fs::symlink(&target, &opt_link)?;
    }

    Ok(())
}
