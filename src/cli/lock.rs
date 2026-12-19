//! Lock command for managing lockfiles

use super::CliContext;
use anyhow::{bail, Context, Result};
use clap::{Args as ClapArgs, Subcommand};
use console::style;
use std::path::PathBuf;
use std::sync::Arc;
use stout_fetch::{BottleSpec, DownloadCache, DownloadClient, ProgressReporter};
use stout_index::Database;
use stout_install::{
    write_receipt, BottleInfo, InstallReceipt, ParallelInstaller, RuntimeDependency,
};
use stout_state::{InstalledPackages, LockedPackage, Lockfile, PackageHistory};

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
    let CliContext { paths, config } = CliContext::load_for_write()?;
    let installed = InstalledPackages::load(&paths)?;
    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;
    let sync = super::index_sync(&config, &paths)?;
    let platform = crate::cli::detect_platform();

    let mut lockfile = Lockfile::new();

    crate::outln!("{}...", style("Generating lockfile").cyan());

    for name in installed.names() {
        let pkg = installed
            .get(name)
            .with_context(|| format!("package '{}' is in installed list but not found", name))?;

        // Record the version that is actually installed: a lockfile is a
        // snapshot of the environment, not of the current index. Bottle/source
        // metadata is only attached when the index still serves that exact
        // version, since an artifact for a different version cannot reproduce
        // this package. Bind the fetched JSON to the signed index hash so a
        // newer mirror snapshot cannot substitute the metadata we record.
        let info = db.get_formula(name)?;
        let expected_hash = info.as_ref().and_then(|i| i.json_hash.as_deref());
        let installed_version = pkg.version.clone();
        let installed_revision = pkg.revision;

        let locked = match super::mirror_bundle::fetch_formula(&sync, name, expected_hash).await {
            Ok(formula) => {
                let dependencies = formula.dependencies.runtime.clone();
                let matches_installed =
                    formula.version == installed_version && formula.revision == installed_revision;

                if !matches_installed {
                    crate::output::warn(format!(
                        "'{}' is installed at {} but the index has {}; \
                         recording the installed version without an artifact",
                        name,
                        stout_state::version_string(&installed_version, installed_revision),
                        stout_state::version_string(&formula.version, formula.revision)
                    ));
                    LockedPackage {
                        version: installed_version,
                        revision: installed_revision,
                        bottle_sha256: None,
                        bottle_url: None,
                        source_sha256: None,
                        source_url: None,
                        built_from_source: false,
                        dependencies,
                    }
                } else if let Some(bottle) = formula.bottle_for_platform(&platform) {
                    LockedPackage::from_bottle(
                        &installed_version,
                        installed_revision,
                        &bottle.url,
                        &bottle.sha256,
                        dependencies,
                    )
                } else if let Some(stable) = &formula.urls.stable {
                    LockedPackage::from_source(
                        &installed_version,
                        installed_revision,
                        &stable.url,
                        stable.sha256.as_deref().unwrap_or(""),
                        dependencies,
                    )
                } else {
                    crate::output::warn(format!(
                        "No bottle or source URL for '{}'; recording version only",
                        name
                    ));
                    LockedPackage {
                        version: installed_version,
                        revision: installed_revision,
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
                crate::output::warn(format!(
                    "Could not fetch formula data for '{}': {}",
                    name, e
                ));
                LockedPackage {
                    version: installed_version,
                    revision: installed_revision,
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
    // Write through the locked update primitive: building the lockfile above
    // does network work and must not hold the lock, but the replacement itself
    // is a read-modify-write of the target file, so it goes through the same
    // serialised path as an incremental update would.
    let lockfile = Lockfile::update_async(&output_path, |state| *state = lockfile).await?;

    crate::outln!(
        "\n{} Generated lockfile with {} packages",
        style("✓").green(),
        lockfile.packages.len()
    );
    crate::outln!("  {}: {}", style("Output").dim(), output_path.display());

    Ok(())
}

async fn install_from_lockfile(file: Option<PathBuf>) -> Result<()> {
    let lockfile_path = file.unwrap_or_else(|| PathBuf::from("stout.lock"));

    let lockfile = Lockfile::load(&lockfile_path)
        .context(format!("Failed to load lockfile from {:?}", lockfile_path))?;

    crate::outln!(
        "{}...",
        style(format!(
            "Installing from lockfile ({})",
            lockfile_path.display()
        ))
        .cyan()
    );

    if !lockfile.matches_platform() {
        crate::outln!(
            "\n{} Lockfile was created for {}, current platform is {}-{}",
            style("warning:").yellow(),
            lockfile.platform,
            std::env::consts::OS,
            std::env::consts::ARCH
        );
    }

    crate::outln!("\n{} packages to install:\n", lockfile.packages.len());

    for (name, pkg) in &lockfile.packages {
        let source = if pkg.built_from_source {
            "(source)"
        } else {
            "(bottle)"
        };
        crate::outln!(
            "  {} {} {} {}",
            style("•").dim(),
            name,
            style(&pkg.version).dim(),
            style(source).dim()
        );
    }

    let CliContext { paths, config } = CliContext::load_for_write()?;
    paths.ensure_dirs()?;
    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;
    let installed = InstalledPackages::load(&paths)?;
    let platform = crate::cli::detect_platform();

    // Packages whose locked version is still the current index version can use
    // the normal install path (which resolves dependencies and receipts).
    let mut to_install: Vec<String> = Vec::new();
    // Packages whose locked version is no longer in the index are installed
    // straight from the bottle URL/checksum recorded in the lockfile.
    let mut locked_specs: Vec<BottleSpec> = Vec::new();
    let mut locked_meta: Vec<(String, LockedPackage)> = Vec::new();
    let mut skipped = 0usize;

    for (name, pkg) in &lockfile.packages {
        let locked = stout_state::version_string(&pkg.version, pkg.revision);
        if installed
            .get(name)
            .map(|p| stout_state::version_string(&p.version, p.revision))
            .as_deref()
            == Some(locked.as_str())
        {
            crate::outln!(
                "  {} {} {} {}",
                style("✓").green(),
                name,
                style(&locked).dim(),
                style("(already installed)").dim()
            );
            skipped += 1;
            continue;
        }

        let index_matches = db
            .get_formula(name)?
            .map(|info| stout_state::version_string(&info.version, info.revision) == locked)
            .unwrap_or(false);
        if index_matches {
            to_install.push(name.clone());
            continue;
        }

        match (&pkg.bottle_url, &pkg.bottle_sha256) {
            (Some(url), Some(sha)) if !sha.is_empty() => {
                locked_specs.push(BottleSpec {
                    name: name.clone(),
                    version: pkg.version.clone(),
                    revision: pkg.revision,
                    platform: platform.clone(),
                    url: url.clone(),
                    sha256: sha.clone(),
                });
                locked_meta.push((name.clone(), pkg.clone()));
            }
            _ => bail!(
                "Locked version {} of '{}' is not available in the current index and the \
                 lockfile records no bottle URL/checksum, so it cannot be reproduced. \
                 Install the package explicitly or regenerate the lockfile.",
                locked,
                name
            ),
        }
    }

    // Reinstall the exact bottles recorded in the lockfile.
    if !locked_specs.is_empty() {
        crate::outln!(
            "\n{} {} exact-version bottles...",
            style("Downloading").cyan(),
            locked_specs.len()
        );
        let cache = DownloadCache::new(&paths.stout_dir);
        let client = DownloadClient::new(cache, config.install.parallel_downloads as usize)?;
        let progress = Arc::new(ProgressReporter::new());
        let downloaded = client
            .download_bottles(locked_specs, progress)
            .await
            .context("Failed to download locked bottles")?;

        let bottles: Vec<BottleInfo> = locked_meta
            .iter()
            .zip(downloaded)
            .map(|((name, pkg), bottle_path)| BottleInfo {
                name: name.clone(),
                version: pkg.version.clone(),
                bottle_path,
            })
            .collect();

        let results = ParallelInstaller::new()
            .install_bottles(bottles, &paths.cellar, &paths.prefix)
            .await
            .context("Failed to install locked bottles")?;

        for (result, (name, pkg)) in results.iter().zip(locked_meta.iter()) {
            let runtime_deps: Vec<RuntimeDependency> = pkg
                .dependencies
                .iter()
                .filter_map(|dep| {
                    installed.get(dep).map(|p| RuntimeDependency {
                        full_name: dep.clone(),
                        version: p.version.clone(),
                        revision: Some(p.revision),
                    })
                })
                .collect();
            write_receipt(
                &result.install_path,
                &InstallReceipt::new_bottle("homebrew/core", true, runtime_deps),
            )?;
            InstalledPackages::update_async(&paths, |state| {
                state.add_with_deps(
                    name,
                    &pkg.version,
                    pkg.revision,
                    true,
                    pkg.dependencies.clone(),
                );
            })
            .await?;
            PackageHistory::update_async(&paths, |history| {
                history.record_install(name, &pkg.version, pkg.revision);
            })
            .await?;
            crate::outln!(
                "  {} {} {}",
                style("✓").green(),
                name,
                style(&pkg.version).dim()
            );
        }
    }

    if to_install.is_empty() && locked_meta.is_empty() {
        if skipped == 0 {
            crate::outln!("\n{}", style("Lockfile contains no packages.").yellow());
        } else {
            crate::outln!(
                "\n{} All locked packages are already installed.",
                style("✓").green()
            );
        }
        return Ok(());
    }

    if !to_install.is_empty() {
        crate::outln!("\n{}...", style("Installing locked packages").cyan());
        crate::cli::install::run(crate::cli::install::Args::batch(to_install, false, false))
            .await?;
    }

    Ok(())
}

async fn show_lockfile(file: Option<PathBuf>) -> Result<()> {
    let lockfile_path = file.unwrap_or_else(|| PathBuf::from("stout.lock"));

    let lockfile = Lockfile::load(&lockfile_path)
        .context(format!("Failed to load lockfile from {:?}", lockfile_path))?;

    crate::outln!("\n{}", style("Lockfile contents").cyan());
    crate::outln!("  {}: {}", style("Version").dim(), lockfile.version);
    crate::outln!("  {}: {}", style("Platform").dim(), lockfile.platform);
    crate::outln!("  {}: {}", style("Created").dim(), lockfile.created_at);
    crate::outln!("  {}: {}", style("Packages").dim(), lockfile.packages.len());

    if !lockfile.packages.is_empty() {
        crate::outln!("\n{}:\n", style("Packages").cyan());

        for (name, pkg) in &lockfile.packages {
            let source = if pkg.built_from_source {
                "source"
            } else {
                "bottle"
            };
            crate::outln!(
                "  {} {} ({}, rev {})",
                style(name).green(),
                style(&pkg.version).dim(),
                source,
                pkg.revision
            );

            if !pkg.dependencies.is_empty() {
                crate::outln!(
                    "    {}: {}",
                    style("deps").dim(),
                    pkg.dependencies.join(", ")
                );
            }
        }
    }

    crate::outln!();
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
