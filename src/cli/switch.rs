//! Switch command - switch between installed versions of a package

use anyhow::{bail, Result};
use clap::Args as ClapArgs;
use console::style;
use stout_state::{InstalledPackages, PackageHistory, Paths};

#[derive(ClapArgs)]
pub struct Args {
    /// Formula to switch
    pub formula: String,

    /// Version to switch to
    pub version: String,

    /// Dry run - show what would be done
    #[arg(long, short = 'n')]
    pub dry_run: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;

    // Check if package is installed
    if !installed.is_installed(&args.formula) {
        bail!("{} is not installed", args.formula);
    }

    let current = installed.get(&args.formula).ok_or_else(|| {
        anyhow::anyhow!(
            "package '{}' is installed but not found in state",
            args.formula
        )
    })?;
    let current_version = stout_state::installed_version_string(&current.version, current.revision);
    let (target_version, target_revision) = stout_state::split_version_revision(&args.version);

    // Check if target version is in cellar. Tap formulae are tracked under a
    // tap-qualified state key but installed into `Cellar/<basename>`.
    let available_versions = paths.installed_versions(stout_state::cellar_dir_name(&args.formula));

    if available_versions.is_empty() {
        bail!("No versions of {} found in Cellar", args.formula);
    }

    if !available_versions.contains(&args.version) {
        println!(
            "{} Version {} is not installed",
            style("Error:").red().bold(),
            style(&args.version).yellow()
        );
        println!();
        println!("Available versions in Cellar:");
        for v in &available_versions {
            let marker = if v == &current_version {
                style("*").green().bold().to_string()
            } else {
                " ".to_string()
            };
            println!("  {} {}", marker, v);
        }
        bail!("Version {} not found", args.version);
    }

    if args.version == current_version {
        println!(
            "{} is already at version {}",
            style(&args.formula).cyan(),
            style(&args.version).green()
        );
        return Ok(());
    }

    println!(
        "{} Switching {} {} -> {}",
        style("==>").blue().bold(),
        style(&args.formula).cyan().bold(),
        style(&current_version).dim(),
        style(&args.version).green()
    );

    if args.dry_run {
        println!();
        println!("{} Dry run - no changes made", style("Note:").yellow());
        return Ok(());
    }

    let _operation_lock = super::lock_prefix(&paths).await?;

    // Switch symlinks to the target version
    switch_version(&args.formula, &args.version, &paths)?;

    // Update installed state atomically
    InstalledPackages::update(&paths, |installed| {
        let requested = installed
            .get(&args.formula)
            .map(|pkg| pkg.requested)
            .unwrap_or(true);
        installed.set_installed_version(&args.formula, &target_version, target_revision, requested);
    })?;

    // Record history atomically
    let is_upgrade = stout_state::compare_versions(&args.version, &current_version)
        == std::cmp::Ordering::Greater;
    PackageHistory::update(&paths, |history| {
        if is_upgrade {
            history.record_upgrade(
                &args.formula,
                &target_version,
                target_revision,
                &current_version,
                current.revision,
            );
        } else {
            history.record_downgrade(
                &args.formula,
                &target_version,
                target_revision,
                &current_version,
                current.revision,
            );
        }
    })?;

    println!(
        "{} Switched {} to version {}",
        style("✓").green().bold(),
        style(&args.formula).cyan(),
        style(&args.version).green()
    );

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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Scratch prefix that removes itself, so the test needs no tempdir crate.
    struct TempPrefix(PathBuf);

    impl TempPrefix {
        fn new(tag: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("stout-switch-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempPrefix {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn switch_version_links_a_tap_key_under_its_basename() {
        let tmp = TempPrefix::new("tap");
        let prefix = tmp.0.join("prefix");
        std::fs::create_dir_all(prefix.join("Cellar/wget/1.24.4/bin")).unwrap();
        std::fs::write(prefix.join("Cellar/wget/1.24.4/bin/wget"), b"#!/bin/sh\n").unwrap();
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        let paths = Paths::new(tmp.0.join("stout"), prefix.clone());

        switch_version("user/tap/wget", "1.24.4", &paths).unwrap();

        assert_eq!(
            std::fs::read_link(prefix.join("opt/wget")).unwrap(),
            std::path::Path::new("../Cellar/wget/1.24.4")
        );
        assert!(prefix.join("bin/wget").is_symlink());
        assert!(!prefix.join("opt/user").exists());
    }
}
