//! Reinstall command - uninstall and reinstall a package

use super::CliContext;
use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;
use std::sync::Arc;
use stout_fetch::{DownloadCache, DownloadClient, ProgressReporter};
use stout_index::Database;
use stout_install::{extract_bottle_pending_checked, link_package, relocate_bottle, unlink_package};
use stout_state::{version_string, InstalledPackages};

/// The state mutation owed for one package, applied in a single locked update
/// after the (slow) download/build/link work has completed.
enum StateUpdate {
    /// HEAD install: record the new commit SHA.
    Head { short_sha: String, full_sha: String },
    /// Stable install: record the new version and bottle hash.
    Stable { bottle_sha256: Option<String> },
}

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
    let sync = super::index_sync(&config, &paths)?;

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

        crate::outln!(
            "\n{} Reinstalling {} {}",
            style("==>").blue().bold(),
            style(name).cyan(),
            style(&old_pkg.version).dim()
        );

        // Fetch formula, authenticating its JSON against the signed index hash.
        let formula = super::pipeline::fetch_indexed_formula(&db, &sync, name).await?;

        // Warn if formula version differs from installed version
        if formula.version != old_pkg.version && !old_pkg.is_head_install() {
            crate::outln!(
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

        // Which mutation to apply once the filesystem work below is done.
        let mut state_update = StateUpdate::Stable {
            bottle_sha256: formula
                .bottle_for_platform(&platform)
                .map(|bottle| bottle.sha256.clone()),
        };

        let install_path = if reinstall_as_head {
            // Build from HEAD
            crate::outln!("  {} Building from HEAD...", style("•").dim());

            let result =
                super::pipeline::build_from_head(name, &formula, &paths, &build_options).await?;

            // Check if SHA changed
            if let Some(ref old_sha) = old_pkg.head_sha {
                if old_sha == &result.commit_sha {
                    crate::outln!(
                        "  {} Already at latest HEAD ({})",
                        style("•").dim(),
                        result.short_sha
                    );
                } else {
                    crate::outln!(
                        "  {} Updated {} → {}",
                        style("•").dim(),
                        old_pkg.short_sha().unwrap_or("?"),
                        result.short_sha
                    );
                }
            }

            // Remember the new HEAD SHA; the state is written once, under the
            // lock, after all filesystem work for this package is done.
            state_update = StateUpdate::Head {
                short_sha: result.short_sha.clone(),
                full_sha: result.commit_sha.clone(),
            };

            result.install_path
        } else if args.build_from_source || formula.bottle_for_platform(&platform).is_none() {
            // Build from source
            crate::outln!("  {} Building from source...", style("•").dim());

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
                crate::outln!(
                    "  {} Bottle unchanged, skipping download and extraction",
                    style("•").dim()
                );
                old_install_path.clone()
            } else {
                crate::outln!("  {} Downloading bottle...", style("•").dim());

                let cache = DownloadCache::new(&paths.stout_dir);
                let client = DownloadClient::new(cache, 1)?;
                let progress = Arc::new(ProgressReporter::new());

                let bottle_spec =
                    super::pipeline::bottle_spec(&formula, name, &formula.version, &platform)
                        .expect("bottle_for_platform returned Some after check");

                let bottle_paths = client
                    .download_bottles(vec![bottle_spec], progress)
                    .await
                    .context("Failed to download bottle")?;

                let bottle_path = bottle_paths
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("No bottle was downloaded for {}", name))?;

                crate::outln!("  {} Extracting...", style("•").dim());
                let pending = extract_bottle_pending_checked(
                    bottle_path,
                    &paths.cellar,
                    &formula.name,
                    &formula.version,
                )?;

                // Relocate Homebrew placeholders to actual paths. This is
                // fatal (as in the install path): dropping `pending` removes
                // the new keg and restores any version it replaced, so a
                // broken install is never reported as a successful reinstall.
                relocate_bottle(pending.path(), &paths.prefix)
                    .with_context(|| format!("Failed to relocate {} after extraction", name))?;
                let install_path = pending.path().to_path_buf();
                pending.commit();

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
            crate::outln!("  {} Unlinking old version...", style("•").dim());
            let _ = unlink_package(&old_install_path, &paths.prefix);
        }

        // Link new version — use overwrite since we own this package
        crate::outln!("  {} Linking...", style("•").dim());
        let result = match link_package(&install_path, &paths.prefix, true) {
            Ok(result) => result,
            Err(e) => {
                // A version bump extracted into a new keg; remove it so a link
                // failure does not orphan a keg in the Cellar. When the path is
                // the same version the (re)extracted keg is the only copy left
                // (commit() already dropped the backup), so keep it.
                if install_path != old_install_path {
                    if let Err(remove_err) = std::fs::remove_dir_all(&install_path) {
                        if remove_err.kind() != std::io::ErrorKind::NotFound {
                            crate::errln!(
                                "  {} Failed to remove new keg {}: {}",
                                style("!").yellow(),
                                install_path.display(),
                                remove_err
                            );
                        }
                    }
                }
                // Restore the previous keg's links so a link failure does not
                // leave the package completely unlinked.
                if old_install_path.exists() {
                    match link_package(&old_install_path, &paths.prefix, true) {
                        Ok(_) => crate::errln!(
                            "  {} Restored links for the previous version",
                            style("!").yellow()
                        ),
                        Err(restore_err) => crate::errln!(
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
            crate::outln!(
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

        // Update installed state under the lock, storing the *bare* version with
        // the revision kept separately so future upgrades/cleanups compose the
        // Cellar name correctly instead of doubling the `_N` suffix.
        //
        // The build/download work above happened outside the lock; this short
        // read-modify-write re-reads the file so a concurrent run's entries are
        // preserved. Persisting per package means an error on a later package
        // cannot discard the state of packages already reinstalled.
        installed = InstalledPackages::update_async(&paths, |state| match &state_update {
            StateUpdate::Head {
                short_sha,
                full_sha,
            } => {
                state.add_head(
                    name,
                    short_sha,
                    full_sha,
                    old_pkg.requested,
                    formula.runtime_deps().to_vec(),
                );
            }
            StateUpdate::Stable { bottle_sha256 } => {
                // Preserve requested status, install provenance and dependency
                // list recorded by the original install.
                state.set_installed_version(
                    name,
                    &formula.version,
                    formula.revision,
                    old_pkg.requested,
                );
                // Store bottle SHA256 for future reinstall optimization
                if let Some(sha) = bottle_sha256 {
                    if let Some(pkg) = state.packages.get_mut(name) {
                        pkg.bottle_sha256 = Some(sha.clone());
                    }
                }
            }
        })
        .await?;

        // Remove old version from cellar if different. Compare against the
        // composed Cellar name (bare version + revision), not the raw stored
        // version, so a plain revision bump is not mistaken for a rename.
        let old_version_string = version_string(&old_pkg.version, old_pkg.revision);
        if old_version_string != installed_version && old_install_path.exists() {
            let _ = std::fs::remove_dir_all(&old_install_path);
        }

        // Print success message
        if reinstall_as_head {
            crate::outln!("{} Reinstalled {} (HEAD)", style("✓").green(), name,);
        } else {
            crate::outln!(
                "{} Reinstalled {} {}",
                style("✓").green(),
                name,
                installed_version
            );
        }
    }

    Ok(())
}
