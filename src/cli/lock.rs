//! Lock command for managing lockfiles

use anyhow::{bail, Context, Result};
use clap::{Args as ClapArgs, Subcommand};
use console::style;
use std::path::PathBuf;
use stout_index::{Database, IndexSync};
use stout_state::{Config, InstalledPackages, LockedPackage, Lockfile, Paths};

/// Build CLI args to route an install through the real install path.
fn install_args(packages: Vec<String>) -> crate::cli::install::Args {
    crate::cli::install::Args {
        formulas: packages,
        ignore_dependencies: false,
        dry_run: false,
        build_from_source: false,
        head: false,
        keep_bottles: false,
        jobs: None,
        cc: None,
        cxx: None,
        force: false,
        cask: false,
        formula: true,
        no_verify: false,
        appdir: None,
    }
}

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<LockCommand>,
}

#[derive(Subcommand)]
pub enum LockCommand {
    /// Generate a lockfile from currently installed packages
    Generate {
        /// Output file path (default: stout.lock)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Install packages from a lockfile
    Install {
        /// Lockfile path (default: stout.lock)
        #[arg(short, long)]
        file: Option<PathBuf>,
    },

    /// Show lockfile contents
    Show {
        /// Lockfile path (default: stout.lock)
        #[arg(short, long)]
        file: Option<PathBuf>,
    },
}

pub async fn run(args: Args) -> Result<()> {
    match args.command {
        Some(LockCommand::Generate { output }) => generate_lockfile(output).await,
        Some(LockCommand::Install { file }) => install_from_lockfile(file).await,
        Some(LockCommand::Show { file }) => show_lockfile(file).await,
        None => show_lockfile(None).await,
    }
}

async fn generate_lockfile(output: Option<PathBuf>) -> Result<()> {
    let paths = Paths::default();
    paths.ensure_dirs()?;
    let installed = InstalledPackages::load(&paths)?;

    let config = Config::load(&paths)?;
    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;
    let sync = IndexSync::with_security_policy(
        Some(&config.index.base_url),
        &paths.stout_dir,
        config.security.to_security_policy(),
    )?;
    let platform = crate::cli::detect_platform();

    let mut lockfile = Lockfile::new();

    println!("{}...", style("Generating lockfile").cyan());

    for name in installed.names() {
        let pkg = installed
            .get(name)
            .with_context(|| format!("package '{}' is in installed list but not found", name))?;

        // Prefer the index metadata (version/revision) so the recorded bottle
        // URL and checksum line up with the recorded version. Bind the fetched
        // JSON to the signed index hash: without it, the bottle metadata could
        // come from a newer mirror snapshot than the version we record.
        let info = db.get_formula(name)?;
        let expected_hash = info.as_ref().and_then(|i| i.json_hash.as_deref());
        let fallback_version = info
            .as_ref()
            .map(|i| i.version.clone())
            .unwrap_or_else(|| pkg.version.clone());
        let fallback_revision = info.as_ref().map(|i| i.revision).unwrap_or(pkg.revision);

        let locked = match sync.fetch_formula_cached(name, expected_hash).await {
            Ok(formula) => {
                // When the formula is in the signed index, its JSON is
                // authenticated and its version is authoritative. Otherwise
                // (Homebrew-API fallback) keep the locally recorded version.
                let (version, revision) = if expected_hash.is_some() {
                    (formula.version.clone(), formula.revision)
                } else {
                    (fallback_version, fallback_revision)
                };
                let dependencies = formula.dependencies.runtime.clone();

                if let Some(bottle) = formula.bottle_for_platform(&platform) {
                    LockedPackage::from_bottle(
                        &version,
                        revision,
                        &bottle.url,
                        &bottle.sha256,
                        dependencies,
                    )
                } else if let Some(stable) = &formula.urls.stable {
                    LockedPackage::from_source(
                        &version,
                        revision,
                        &stable.url,
                        stable.sha256.as_deref().unwrap_or(""),
                        dependencies,
                    )
                } else {
                    eprintln!(
                        "  {} No bottle or source URL for '{}'; recording version only",
                        style("!").yellow(),
                        name
                    );
                    LockedPackage {
                        version,
                        revision,
                        bottle_sha256: None,
                        bottle_url: None,
                        source_sha256: None,
                        source_url: None,
                        built_from_source: false,
                        dependencies,
                    }
                }
            }
            Err(e) => {
                eprintln!(
                    "  {} Could not fetch formula data for '{}': {}",
                    style("!").yellow(),
                    name,
                    e
                );
                LockedPackage {
                    version: fallback_version,
                    revision: fallback_revision,
                    bottle_sha256: None,
                    bottle_url: None,
                    source_sha256: None,
                    source_url: None,
                    built_from_source: false,
                    dependencies: Vec::new(),
                }
            }
        };

        lockfile.add_package(name, locked);
    }

    let output_path = output.unwrap_or_else(|| PathBuf::from("stout.lock"));
    lockfile.save(&output_path)?;

    println!(
        "\n{} Generated lockfile with {} packages",
        style("✓").green(),
        lockfile.packages.len()
    );
    println!("  {}: {}", style("Output").dim(), output_path.display());

    Ok(())
}

async fn install_from_lockfile(file: Option<PathBuf>) -> Result<()> {
    let lockfile_path = file.unwrap_or_else(|| PathBuf::from("stout.lock"));

    let lockfile = Lockfile::load(&lockfile_path)
        .context(format!("Failed to load lockfile from {:?}", lockfile_path))?;

    println!(
        "{}...",
        style(format!(
            "Installing from lockfile ({})",
            lockfile_path.display()
        ))
        .cyan()
    );

    if !lockfile.matches_platform() {
        println!(
            "\n{} Lockfile was created for {}, current platform is {}-{}",
            style("warning:").yellow(),
            lockfile.platform,
            std::env::consts::OS,
            std::env::consts::ARCH
        );
    }

    println!("\n{} packages to install:\n", lockfile.packages.len());

    for (name, pkg) in &lockfile.packages {
        let source = if pkg.built_from_source {
            "(source)"
        } else {
            "(bottle)"
        };
        println!(
            "  {} {} {} {}",
            style("•").dim(),
            name,
            style(&pkg.version).dim(),
            style(source).dim()
        );
    }

    // Exact-version installation is not supported by the install path, which
    // always resolves the latest index version. Only proceed when the locked
    // version matches what is actually available; otherwise fail loudly rather
    // than silently installing a different version.
    let paths = Paths::default();
    paths.ensure_dirs()?;
    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;

    let mut to_install: Vec<String> = Vec::new();
    for (name, pkg) in &lockfile.packages {
        let locked = stout_state::version_string(&pkg.version, pkg.revision);
        match db.get_formula(name)? {
            Some(info) if stout_state::version_string(&info.version, info.revision) == locked => {
                to_install.push(name.clone());
            }
            Some(info) => {
                let available = stout_state::version_string(&info.version, info.revision);
                bail!(
                    "Locked version {} of '{}' is not available in the index (current: {}). \
                     Exact-version installation is not supported; run 'stout update' and \
                     regenerate the lockfile, or install with the version you need.",
                    locked,
                    name,
                    available
                );
            }
            None => {
                bail!(
                    "Locked formula '{}' was not found in the index. \
                     Run 'stout update' and regenerate the lockfile.",
                    name
                );
            }
        }
    }

    if to_install.is_empty() {
        println!("\n{}", style("Lockfile contains no packages.").yellow());
        return Ok(());
    }

    println!("\n{}...", style("Installing locked packages").cyan());
    crate::cli::install::run(install_args(to_install)).await?;

    Ok(())
}

async fn show_lockfile(file: Option<PathBuf>) -> Result<()> {
    let lockfile_path = file.unwrap_or_else(|| PathBuf::from("stout.lock"));

    let lockfile = Lockfile::load(&lockfile_path)
        .context(format!("Failed to load lockfile from {:?}", lockfile_path))?;

    println!("\n{}", style("Lockfile contents").cyan());
    println!("  {}: {}", style("Version").dim(), lockfile.version);
    println!("  {}: {}", style("Platform").dim(), lockfile.platform);
    println!("  {}: {}", style("Created").dim(), lockfile.created_at);
    println!("  {}: {}", style("Packages").dim(), lockfile.packages.len());

    if !lockfile.packages.is_empty() {
        println!("\n{}:\n", style("Packages").cyan());

        for (name, pkg) in &lockfile.packages {
            let source = if pkg.built_from_source {
                "source"
            } else {
                "bottle"
            };
            println!(
                "  {} {} ({}, rev {})",
                style(name).green(),
                style(&pkg.version).dim(),
                source,
                pkg.revision
            );

            if !pkg.dependencies.is_empty() {
                println!(
                    "    {}: {}",
                    style("deps").dim(),
                    pkg.dependencies.join(", ")
                );
            }
        }
    }

    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockfile_round_trips_bottle_url_sha_and_deps() {
        let dir = std::env::temp_dir().join(format!("stout-lock-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stout.lock");

        let mut lockfile = Lockfile::new();
        lockfile.add_package(
            "jq",
            LockedPackage::from_bottle(
                "1.7.1",
                0,
                "https://example.com/jq-1.7.1.bottle.tar.gz",
                "deadbeef",
                vec!["oniguruma".to_string()],
            ),
        );
        lockfile.save(&path).unwrap();

        let loaded = Lockfile::load(&path).unwrap();
        let pkg = loaded.get_package("jq").expect("jq should be locked");
        assert_eq!(pkg.version, "1.7.1");
        assert_eq!(
            pkg.bottle_url.as_deref(),
            Some("https://example.com/jq-1.7.1.bottle.tar.gz")
        );
        assert_eq!(pkg.bottle_sha256.as_deref(), Some("deadbeef"));
        assert_eq!(pkg.dependencies, vec!["oniguruma".to_string()]);
        assert!(!pkg.built_from_source);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("lock.lock"));
        let _ = std::fs::remove_dir(&dir);
    }
}
