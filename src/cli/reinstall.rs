//! Reinstall command - uninstall and reinstall a package

use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;
use std::sync::Arc;
use stout_fetch::{DownloadCache, DownloadClient, ProgressReporter};
use stout_index::{Database, IndexSync};
use stout_install::{extract_bottle, link_package, relocate_bottle, unlink_package};
use stout_state::{version_string, InstalledPackages};
use super::CliContext;

#[derive(ClapArgs)]
pub struct Args {
    /// Formulas to reinstall
    pub formulas: Vec<String>,

    /// Build from source instead of using bottles
    #[arg(long, short = 's')]
    pub build_from_source: bool,

    /// Reinstall from HEAD (latest git commit)
    #[arg(long = "HEAD", short = 'H')]
    pub head: bool,

    /// Keep downloaded bottles after installation
    #[arg(long)]
    pub keep_bottles: bool,
}

pub async fn run(args: Args) -> Result<()> {
    if args.formulas.is_empty() {
        bail!("No formulas specified");
    }

    let CliContext { paths, config } = CliContext::load_for_write()?;

    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;

    if !db.is_initialized()? {
        bail!("Index not initialized. Run 'stout update' first.");
    }

    let mut installed = InstalledPackages::load(&paths)?;
    let sync = IndexSync::with_security_policy(
        Some(&config.index.base_url),
        &paths.stout_dir,
        config.security.to_security_policy(),
    )?;

    let platform = super::detect_platform();
    let build_options = super::pipeline::BuildOptions::default();

    for name in &args.formulas {
        // Check if installed
        let old_pkg = installed.get(name).cloned().ok_or_else(|| {
            stout_install::Error::PackageNotFound(format!(
                "{} is not installed, use 'stout install' instead",
                name
            ))
        })?;

        println!(
            "\n{} Reinstalling {} {}",
            style("==>").blue().bold(),
            style(name).cyan(),
            style(&old_pkg.version).dim()
        );

        // Fetch formula, authenticating its JSON against the signed index hash.
        let expected_hash = db
            .get_formula(name)
            .ok()
            .flatten()
            .and_then(|info| info.json_hash);
        let formula = sync
            .fetch_formula_cached(name, expected_hash.as_deref())
            .await
            .context(format!("Failed to fetch formula {}", name))?;

        // Warn if formula version differs from installed version
        if formula.version != old_pkg.version && !old_pkg.is_head_install() {
            println!(
                "  {} Formula version {} differs from installed {} - will reinstall to newer version",
                style("!").yellow(),
                formula.version,
                old_pkg.version
            );
        }

        // Determine reinstall type
        let reinstall_as_head = args.head || (old_pkg.is_head_install() && !args.build_from_source);

        let old_install_path = paths
            .cellar
            .join(name)
            .join(version_string(&old_pkg.version, old_pkg.revision));

        let install_path = if reinstall_as_head {
            // Build from HEAD
            println!("  {} Building from HEAD...", style("•").dim());

            let result = super::pipeline::build_from_head(
                name,
                &formula,
                &paths,
                &build_options,
            )
            .await?;

            // Check if SHA changed
            if let Some(ref old_sha) = old_pkg.head_sha {
                if old_sha == &result.commit_sha {
                    println!(
                        "  {} Already at latest HEAD ({})",
                        style("•").dim(),
                        result.short_sha
                    );
                } else {
                    println!(
                        "  {} Updated {} → {}",
                        style("•").dim(),
                        old_pkg.short_sha().unwrap_or("?"),
                        result.short_sha
                    );
                }
            }

            // Update state with new HEAD SHA
            installed.add_head(
                name,
                &result.short_sha,
                &result.commit_sha,
                old_pkg.requested,
                formula.runtime_deps().to_vec(),
            );

            result.install_path
        } else if args.build_from_source || formula.bottle_for_platform(&platform).is_none() {
            // Build from source
            println!("  {} Building from source...", style("•").dim());

            let result = super::pipeline::build_from_source(
                name,
                &formula,
                &formula.version,
                formula.revision,
                &paths,
                &build_options,
            )
            .await?;

            result.install_path
        } else {
            // Bottle reinstall
            let bottle = formula
                .bottle_for_platform(&platform)
                .expect("bottle_for_platform returned None after None check");

            // If the installed bottle SHA256 matches the current formula's bottle
            // and the Cellar directory still exists, skip re-extraction and just
            // re-link. This avoids a redundant download/extract/relocate cycle
            // when reinstalling the same bottle (e.g. to fix broken symlinks).
            let can_skip_extraction =
                old_pkg.bottle_sha256.as_ref() == Some(&bottle.sha256) && old_install_path.exists();

            if can_skip_extraction {
                println!(
                    "  {} Bottle unchanged, skipping download and extraction",
                    style("•").dim()
                );
                old_install_path.clone()
            } else {
                println!("  {} Downloading bottle...", style("•").dim());

                let cache = DownloadCache::new(&paths.stout_dir);
                let client = DownloadClient::new(cache, 1)?;
                let progress = Arc::new(ProgressReporter::new());

                let bottle_spec = super::pipeline::bottle_spec(
                    &formula,
                    name,
                    &formula.version,
                    &platform,
                )
                .expect("bottle_for_platform returned Some after check");

                let bottle_paths = client
                    .download_bottles(vec![bottle_spec], progress)
                    .await
                    .context("Failed to download bottle")?;

                let bottle_path = bottle_paths
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("No bottle was downloaded for {}", name))?;

                println!("  {} Extracting...", style("•").dim());
                let install_path = extract_bottle(bottle_path, &paths.cellar)?;

                // Relocate Homebrew placeholders to actual paths
                if let Err(e) = relocate_bottle(&install_path, &paths.prefix) {
                    eprintln!(
                        "  {} Warning: relocation failed: {}",
                        style("!").yellow(),
                        e
                    );
                }

                // Cleanup bottle if not keeping
                if !args.keep_bottles {
                    let _ = std::fs::remove_file(bottle_path);
                }

                install_path
            }
        };

        // Get the actual installed version from the install path
        // (includes revision suffix like 25.8.1_1)
        let installed_version = install_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&formula.version)
            .to_string();

        // Only after the new keg exists do we remove the old links. A failed
        // fetch/build above therefore leaves the package fully usable.
        if old_install_path.exists() {
            println!("  {} Unlinking old version...", style("•").dim());
            let _ = unlink_package(&old_install_path, &paths.prefix);
        }

        // Link new version — use overwrite since we own this package
        println!("  {} Linking...", style("•").dim());
        let result = match link_package(&install_path, &paths.prefix, true) {
            Ok(result) => result,
            Err(e) => {
                // Restore the previous keg's links so a link failure does not
                // leave the package completely unlinked.
                if old_install_path.exists() {
                    match link_package(&old_install_path, &paths.prefix, true) {
                        Ok(_) => eprintln!(
                            "  {} Restored links for the previous version",
                            style("!").yellow()
                        ),
                        Err(restore_err) => eprintln!(
                            "  {} Failed to restore previous links: {}",
                            style("!").yellow(),
                            restore_err
                        ),
                    }
                }
                return Err(e.into());
            }
        };
        if !result.overwritten.is_empty() {
            println!(
                "  {} {} conflicting symlink(s) overwritten",
                style("⚠").yellow(),
                result.overwritten.len()
            );
        }

        // Write receipt
        let runtime_deps = super::pipeline::runtime_dependencies(&db, &formula);

        let from_source = reinstall_as_head
            || args.build_from_source
            || formula.bottle_for_platform(&platform).is_none();
        super::pipeline::write_install_receipt(
            &install_path,
            &formula,
            old_pkg.requested,
            from_source,
            runtime_deps,
        )?;

        // Update installed state, storing the *bare* version with the revision
        // kept separately so future upgrades/cleanups compose the Cellar name
        // correctly instead of doubling the `_N` suffix.
        if reinstall_as_head {
            // HEAD install - state already updated in the HEAD build branch
        } else {
            // Stable install - preserve requested status, install provenance
            // and dependency list recorded by the original install.
            installed.add_imported(
                name,
                &formula.version,
                formula.revision,
                old_pkg.requested,
                &old_pkg.installed_by,
                &old_pkg.installed_at,
                old_pkg.dependencies.clone(),
            );
            // Store bottle SHA256 for future reinstall optimization
            if let Some(bottle) = formula.bottle_for_platform(&platform) {
                if let Some(pkg) = installed.packages.get_mut(name) {
                    pkg.bottle_sha256 = Some(bottle.sha256.clone());
                }
            }
        }

        // Remove old version from cellar if different. Compare against the
        // composed Cellar name (bare version + revision), not the raw stored
        // version, so a plain revision bump is not mistaken for a rename.
        let old_version_string = version_string(&old_pkg.version, old_pkg.revision);
        if old_version_string != installed_version && old_install_path.exists() {
            let _ = std::fs::remove_dir_all(&old_install_path);
        }

        // Print success message
        if reinstall_as_head {
            println!("{} Reinstalled {} (HEAD)", style("✓").green(), name,);
        } else {
            println!(
                "{} Reinstalled {} {}",
                style("✓").green(),
                name,
                installed_version
            );
        }

        // Persist after each package so an error on a later package cannot
        // discard the state of packages already reinstalled.
        installed.save(&paths)?;
    }

    Ok(())
}
