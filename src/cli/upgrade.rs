//! Upgrade command

use anyhow::{Context, Result};
use clap::Args as ClapArgs;
use console::style;
use std::sync::Arc;
use std::time::Instant;
use stout_cask::InstalledCasks;
use stout_fetch::{BottleSpec, DownloadCache, DownloadClient, ProgressReporter};
use stout_index::{Database, Formula};
use stout_install::{link_package, remove_package, scan_cellar_package, unlink_package};
use stout_state::{split_version_revision, version_string, InstalledPackages};
use tracing::warn;

use super::candidates;
use super::CliContext;

#[derive(ClapArgs)]
pub struct Args {
    /// Specific formulas to upgrade (all if none specified)
    pub formulas: Vec<String>,

    /// Show what would be done without doing it
    #[arg(long, short = 'n')]
    pub dry_run: bool,

    /// Check HEAD packages for updates (does not upgrade, use reinstall)
    #[arg(long = "fetch-HEAD")]
    pub fetch_head: bool,

    /// Only upgrade casks
    #[arg(long)]
    pub cask: bool,

    /// Only upgrade formulas
    #[arg(long, conflicts_with = "cask")]
    pub formula: bool,
}

struct UpgradeCandidate {
    name: String,
    old_version: String,
    new_version: String,
    explicitly_requested: bool,
}

/// Reconcile tracked state with the Cellar/Caskroom before upgrading so
/// orphaned entries do not accumulate. Dry runs must not write state.
fn reconcile_state(paths: &stout_state::Paths, dry_run: bool) -> Result<()> {
    if dry_run {
        crate::outln!(
            "\n{}...",
            style("Skipping state reconcile (dry run)").cyan()
        );
        return Ok(());
    }

    crate::outln!("\n{}...", style("Reconciling state").cyan());
    // Load once: both drift detection and apply operate on the same snapshot,
    // and a second load would rescan the Cellar for nothing.
    let mut installed = InstalledPackages::load(paths)?;
    let sync_changes = crate::cli::sync::detect_drift(&installed, paths)?;
    if sync_changes.is_empty() {
        crate::outln!("  {} State is in sync", style("✓").green());
        return Ok(());
    }

    // `apply_changes` writes the reconciled state itself, under the state lock.
    if let Ok(count) = crate::cli::sync::apply_changes(&mut installed, &sync_changes, paths, false)
    {
        if count > 0 {
            crate::outln!(
                "  {} Cleaned up {} orphaned state entries",
                style("✓").cyan(),
                count
            );
        }
    }
    Ok(())
}

/// Auto-update the index when the manifest advertises a newer snapshot.
/// Dry runs skip this entirely: they must not perform network writes.
async fn update_index_if_outdated(
    sync: &stout_index::IndexSync,
    db: &Database,
    paths: &stout_state::Paths,
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        return Ok(());
    }

    // A mirror bundle is a fixed snapshot: its index was installed when the
    // context loaded, and there is no server to ask for a newer one.
    if crate::cli::mirror_bundle::active().is_some() {
        return Ok(());
    }

    if let Ok(Some(manifest)) = sync.check_update(db).await {
        let current_version = db
            .version()
            .ok()
            .flatten()
            .unwrap_or_else(|| "unknown".to_string());
        crate::outln!(
            "{} Index is outdated ({} → {}). Updating...",
            style("!").yellow(),
            current_version,
            manifest.version
        );
        sync.sync_index(paths.index_db()).await?;
        crate::outln!("  {} Index updated", style("✓").green());
    }
    Ok(())
}

/// Print the packages that will be upgraded. The caller decides whether an
/// empty plan means "everything is current".
fn print_upgrade_plan(
    upgradable: &[UpgradeCandidate],
    cask_upgrades: &[(String, String, String)],
    head_updates: &[candidates::HeadUpdate],
    pinned_skipped: &[String],
) {
    if !pinned_skipped.is_empty() {
        crate::outln!(
            "\n{} {} pinned {} skipped (use 'stout unpin' to allow upgrades)",
            style("!").yellow(),
            pinned_skipped.len(),
            if pinned_skipped.len() == 1 {
                "package"
            } else {
                "packages"
            }
        );
    }

    // Show upgradable formulas
    if !upgradable.is_empty() {
        crate::outln!(
            "\n{} {} can be upgraded:\n",
            upgradable.len(),
            if upgradable.len() == 1 {
                "formula"
            } else {
                "formulas"
            }
        );

        let max_name = upgradable.iter().map(|u| u.name.len()).max().unwrap_or(0);
        let max_old = upgradable
            .iter()
            .map(|u| u.old_version.len())
            .max()
            .unwrap_or(0);

        crate::outln!(
            "  {:<name_w$}  {:<old_w$}     {}",
            style("Package").dim(),
            style("Current").dim(),
            style("Latest").dim(),
            name_w = max_name,
            old_w = max_old,
        );
        crate::outln!(
            "  {:<name_w$}",
            style("─".repeat(max_name + max_old + 15)).dim(),
            name_w = 0,
        );

        for candidate in upgradable {
            crate::outln!(
                "  {:<name_w$}  {:<old_w$}  →  {}",
                style(&candidate.name).green(),
                candidate.old_version,
                style(&candidate.new_version).cyan(),
                name_w = max_name,
                old_w = max_old,
            );
        }
    }

    // Show cask upgrades if any
    if !cask_upgrades.is_empty() {
        crate::outln!(
            "\n{} {} can be upgraded:\n",
            cask_upgrades.len(),
            if cask_upgrades.len() == 1 {
                "cask"
            } else {
                "casks"
            }
        );

        let max_token = cask_upgrades
            .iter()
            .map(|(t, _, _)| t.len())
            .max()
            .unwrap_or(0);
        let max_old = cask_upgrades
            .iter()
            .map(|(_, o, _)| o.len())
            .max()
            .unwrap_or(0);

        crate::outln!(
            "  {:<token_w$}  {:<old_w$}     {}",
            style("Cask").dim(),
            style("Current").dim(),
            style("Latest").dim(),
            token_w = max_token,
            old_w = max_old,
        );
        crate::outln!(
            "  {:<token_w$}",
            style("─".repeat(max_token + max_old + 15)).dim(),
            token_w = 0,
        );

        for (token, old, new) in cask_upgrades {
            crate::outln!(
                "  {:<token_w$}  {:<old_w$}  →  {}",
                style(token).magenta(),
                old,
                style(new).cyan(),
                token_w = max_token,
                old_w = max_old,
            );
        }
    }

    // Show HEAD updates if any
    if !head_updates.is_empty() {
        crate::outln!("\n{} HEAD packages have updates:", head_updates.len());

        for update in head_updates {
            crate::outln!(
                "  {} {} {} → {}",
                style("~").yellow(),
                style(&update.name).green(),
                style(&update.installed_sha).dim(),
                style(&update.latest_sha).cyan()
            );
        }

        crate::outln!(
            "\n  {}",
            style("Use 'stout reinstall <package>' to update HEAD packages").dim()
        );
    }
}

/// Drop candidates whose target version is already present in the Cellar (for
/// example because `brew` upgraded them first) and record that state update.
fn take_already_upgraded(
    installed: &mut InstalledPackages,
    upgradable: Vec<UpgradeCandidate>,
    paths: &stout_state::Paths,
) -> Result<(Vec<UpgradeCandidate>, Vec<String>)> {
    let mut remaining = Vec::new();
    let mut already_upgraded: Vec<UpgradeCandidate> = Vec::new();

    for candidate in upgradable {
        if let Ok(Some(cellar_pkg)) = scan_cellar_package(&paths.cellar, &candidate.name) {
            if cellar_pkg.version == candidate.new_version {
                // Already at target version in Cellar - just update state.
                crate::outln!(
                    "  {} {} {} → {} {}",
                    style("✓").green(),
                    candidate.name,
                    style(&candidate.old_version).dim(),
                    style(&candidate.new_version).cyan(),
                    style("(already upgraded externally)").dim()
                );
                already_upgraded.push(candidate);
                continue;
            }
        }
        remaining.push(candidate);
    }

    let already_upgraded_names: Vec<String> = already_upgraded
        .iter()
        .map(|candidate| candidate.name.clone())
        .collect();

    if !already_upgraded.is_empty() {
        // One locked read-modify-write for every externally upgraded package.
        // Provenance (installed_by / installed_at / dependencies) is taken from
        // the entry loaded under the lock, so stout did not perform this
        // upgrade and does not claim to have done so.
        *installed = InstalledPackages::update(paths, |state| {
            for candidate in &already_upgraded {
                // Store the *bare* version with the revision kept separately.
                let (bare, revision) = split_version_revision(&candidate.new_version);
                state.set_installed_version(
                    &candidate.name,
                    &bare,
                    revision,
                    candidate.explicitly_requested,
                );
            }
        })?;
    }

    Ok((remaining, already_upgraded_names))
}

pub async fn run(args: Args) -> Result<()> {
    let start = Instant::now();
    let CliContext { paths, config } = CliContext::load_for_write()?;

    // Sync state with Cellar/Caskroom before upgrading
    // This removes orphaned entries that would otherwise accumulate.
    reconcile_state(&paths, args.dry_run)?;

    // Auto-update index if needed (unless --no-update flag is set)
    let sync = super::index_sync(&config, &paths)?;

    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;
    update_index_if_outdated(&sync, &db, &paths, args.dry_run).await?;

    // Reopen database after potential update
    let db = Database::open(paths.index_db()).context("Failed to open index after update")?;

    let mut installed = InstalledPackages::load(&paths)?;

    crate::outln!("\n{}...", style("Checking for updates").cyan());

    let mut upgradable: Vec<UpgradeCandidate> = Vec::new();
    let mut pinned_skipped: Vec<String> = Vec::new();
    let mut head_updates: Vec<candidates::HeadUpdate> = Vec::new();

    // Find upgradable formulas (skip if --cask)
    if !args.cask {
        for update in candidates::formula_updates(&db, &installed, &args.formulas)? {
            // Pinned formulas are skipped unless requested by name.
            if update.pinned && args.formulas.is_empty() {
                pinned_skipped.push(update.name);
                continue;
            }
            upgradable.push(UpgradeCandidate {
                name: update.name,
                old_version: update.installed_version,
                new_version: update.current_version,
                explicitly_requested: update.requested,
            });
        }

        // Check HEAD packages for updates if --fetch-HEAD is specified
        if args.fetch_head {
            let sync = super::index_sync(&config, &paths)?;
            head_updates = candidates::head_updates(&sync, &installed).await;
        }
    } // end if !args.cask

    // Check for cask upgrades (skip if --formula)
    let mut cask_upgrades: Vec<(String, String, String)> = Vec::new(); // (token, old, new)
    if !args.formula {
        if let Ok(installed_casks) = InstalledCasks::load(&paths) {
            // Honour explicit names (`stout upgrade --cask firefox`) instead of
            // upgrading every installed cask. Auto-updating casks are included:
            // `upgrade` acts on them, unlike `outdated` without `--greedy`.
            for update in candidates::cask_updates(&db, &installed_casks, &args.formulas, true)? {
                cask_upgrades.push((
                    update.token,
                    update.installed_version,
                    update.current_version,
                ));
            }
        }
    } // end if !args.formula

    print_upgrade_plan(&upgradable, &cask_upgrades, &head_updates, &pinned_skipped);

    if upgradable.is_empty() && head_updates.is_empty() && cask_upgrades.is_empty() {
        crate::outln!("\n{}", style("All packages are up to date.").green());
        return Ok(());
    }

    if args.dry_run {
        crate::outln!("\n{}", style("Dry run - no changes made.").yellow());
        return Ok(());
    }

    // Targeted Cellar pre-check: detect packages already upgraded externally (e.g. by brew)
    // `take_already_upgraded` persists its own state changes under the lock.
    let (upgradable, already_upgraded) = take_already_upgraded(&mut installed, upgradable, &paths)?;

    if upgradable.is_empty() && !already_upgraded.is_empty() && cask_upgrades.is_empty() {
        crate::outln!(
            "\n{} {} packages (all already upgraded externally)",
            style("Updated state for").green().bold(),
            already_upgraded.len()
        );
        return Ok(());
    }

    // Detect platform
    let platform = super::detect_platform();

    // Fetch formula data and prepare bottle specs
    crate::outln!("\n{}...", style("Fetching package data").cyan());
    let sync = super::index_sync(&config, &paths)?;

    let mut formulas_to_upgrade: Vec<(UpgradeCandidate, Formula)> = Vec::new();
    let mut bottle_specs: Vec<BottleSpec> = Vec::new();
    let mut failed_fetches: Vec<(String, String)> = Vec::new(); // (name, reason)

    let mut index_refreshed = false;

    // Prefetch each formula's JSON concurrently; these fetches are independent.
    let fetch_names: Vec<String> = upgradable
        .iter()
        .map(|candidate| candidate.name.clone())
        .collect();
    let mut prefetched: std::collections::HashMap<String, std::result::Result<Formula, String>> =
        super::pipeline::fetch_indexed_formulas(&db, &sync, &fetch_names, 8)
            .await?
            .into_iter()
            .collect();

    for candidate in upgradable {
        match prefetched.remove(&candidate.name) {
            Some(Ok(formula)) => {
                // Verify formula version matches expected version from index.
                // Compare effective versions (with _N revision suffix) so that
                // rebuilds of the same base version are handled correctly.
                let formula_effective = version_string(&formula.version, formula.revision);
                if formula_effective != candidate.new_version {
                    // Try auto-updating the index once
                    if !index_refreshed {
                        crate::outln!(
                            "\n{} Version mismatch for {} (index: {}, formula: {}). Updating index...",
                            style("!").yellow(),
                            candidate.name,
                            candidate.new_version,
                            formula.version
                        );
                        match crate::cli::mirror_bundle::refresh_index(&config, &paths).await {
                            Ok(()) => {
                                crate::outln!("  {} Index updated", style("✓").green());
                                index_refreshed = true;
                            }
                            Err(e) => {
                                failed_fetches.push((
                                    candidate.name.clone(),
                                    format!(
                                        "formula version mismatch and auto-update failed: {}",
                                        e
                                    ),
                                ));
                                continue;
                            }
                        }
                    }

                    // Re-fetch with fresh data. Re-open the database because
                    // `sync_index` replaces the file, then bind the JSON to
                    // the hash recorded in the freshly signed index.
                    let fresh_db = Database::open(paths.index_db())
                        .context("Failed to re-open index after update")?;
                    match super::pipeline::fetch_indexed_formula(&fresh_db, &sync, &candidate.name)
                        .await
                    {
                        Ok(fresh)
                            if version_string(&fresh.version, fresh.revision)
                                == candidate.new_version
                                || fresh.version != formula.version =>
                        {
                            // Accept the fresh formula — proceed below
                            // (version may have changed, use fresh effective version)
                            let fresh_version = version_string(&fresh.version, fresh.revision);
                            match super::pipeline::bottle_spec(
                                &fresh,
                                &candidate.name,
                                &fresh_version,
                                &platform,
                            ) {
                                Some(spec) => {
                                    bottle_specs.push(spec);
                                    let mut updated = candidate;
                                    updated.new_version = fresh_version;
                                    formulas_to_upgrade.push((updated, fresh));
                                }
                                None => {
                                    failed_fetches.push((
                                        candidate.name.clone(),
                                        format!("no bottle for {}", platform),
                                    ));
                                }
                            }
                            continue;
                        }
                        _ => {
                            failed_fetches.push((
                                candidate.name.clone(),
                                format!(
                                    "formula version mismatch: index says {} but formula JSON has {}",
                                    candidate.new_version, formula.version
                                ),
                            ));
                            continue;
                        }
                    }
                }

                match super::pipeline::bottle_spec(
                    &formula,
                    &candidate.name,
                    &candidate.new_version,
                    &platform,
                ) {
                    Some(spec) => {
                        bottle_specs.push(spec);
                        formulas_to_upgrade.push((candidate, formula));
                    }
                    None => {
                        failed_fetches.push((
                            candidate.name.clone(),
                            format!("no bottle for {}", platform),
                        ));
                    }
                }
            }
            Some(Err(e)) => {
                failed_fetches.push((candidate.name.clone(), e));
            }
            None => {
                failed_fetches.push((
                    candidate.name.clone(),
                    "formula JSON was not fetched".to_string(),
                ));
            }
        }
    }

    // Report formulas that couldn't be fetched
    if !failed_fetches.is_empty() {
        crate::outln!(
            "\n{} {} {} could not be upgraded:",
            style("!").yellow(),
            failed_fetches.len(),
            if failed_fetches.len() == 1 {
                "package"
            } else {
                "packages"
            }
        );
        for (name, reason) in &failed_fetches {
            crate::outln!(
                "  {} {} - {}",
                style("✗").red(),
                style(name).yellow(),
                style(reason).dim()
            );
        }
    }

    // Download and upgrade formulas (if any)
    let mut had_upgrade_errors = false;
    let mut formulas_upgraded = 0usize;
    let mut affected_packages: Vec<String> = Vec::new();

    if !bottle_specs.is_empty() {
        // Download all bottles in parallel
        crate::outln!(
            "\n{} {} packages...",
            style("Downloading").cyan(),
            bottle_specs.len()
        );

        let cache = DownloadCache::new(&paths.stout_dir);
        let client = DownloadClient::new(cache, config.install.parallel_downloads as usize)?;
        let progress = Arc::new(ProgressReporter::new());

        let bottle_paths = client
            .download_bottles(bottle_specs, Arc::clone(&progress))
            .await
            .context("Failed to download bottles")?;

        // Upgrade all packages. Extraction (the expensive, CPU/IO-bound phase)
        // runs in parallel via `ParallelInstaller`; the unlink/link
        // reconciliation stays sequential so one package's failure cannot abort
        // the rest of the upgrade.
        crate::outln!("\n{}...", style("Upgrading").cyan());

        let bottle_infos: Vec<stout_install::BottleInfo> = formulas_to_upgrade
            .iter()
            .zip(bottle_paths.iter())
            .map(|((candidate, _), bottle_path)| stout_install::BottleInfo {
                name: candidate.name.clone(),
                version: candidate.new_version.clone(),
                bottle_path: bottle_path.clone(),
            })
            .collect();
        let extractions = stout_install::ParallelInstaller::new()
            .extract_bottles_individually(bottle_infos, &paths.cellar, &paths.prefix)
            .await;

        // Successful upgrades are persisted in one state update after the
        // loop: updating per package would rescan the Cellar and fsync the
        // state file for every package.
        let mut state_updates: Vec<(String, String, bool, Option<String>)> = Vec::new();

        for ((candidate, formula), extraction) in formulas_to_upgrade.iter().zip(extractions) {
            // Extraction and placeholder relocation already happened in
            // parallel. A failure rolled the keg back; report and continue.
            let pending = match extraction {
                Ok(pending) => pending,
                Err(e) => {
                    crate::outln!(
                        "  {} {} - {}",
                        style("✗").red(),
                        style(&candidate.name).yellow(),
                        style(format!("extraction failed: {}", e)).dim()
                    );
                    had_upgrade_errors = true;
                    affected_packages.push(candidate.name.clone());
                    continue;
                }
            };
            let install_path = pending.path().to_path_buf();

            // Now that extraction succeeded, unlink the OLD version. The old
            // keg itself is removed only after the new links are in place.
            let old_install_path = paths.package_path(&candidate.name, &candidate.old_version)?;
            if old_install_path.exists() {
                if let Err(e) = unlink_package(&old_install_path, &paths.prefix) {
                    crate::outln!(
                        "  {} {} - {}",
                        style("✗").red(),
                        style(&candidate.name).yellow(),
                        style(format!("unlink old version failed: {}", e)).dim()
                    );
                    had_upgrade_errors = true;
                    affected_packages.push(candidate.name.clone());
                    // Dropping `pending` removes the newly extracted keg.
                    continue;
                }
            }

            // Link new version — use overwrite since we own this package
            match link_package(&install_path, &paths.prefix, true) {
                Ok(result) => {
                    if !result.overwritten.is_empty() {
                        crate::outln!(
                            "  {} {} - {} conflicting symlink(s) overwritten",
                            style("⚠").yellow(),
                            style(&candidate.name).yellow(),
                            result.overwritten.len()
                        );
                    }
                }
                Err(e) => {
                    crate::outln!(
                        "  {} {} - {}",
                        style("✗").red(),
                        style(&candidate.name).yellow(),
                        style(format!("link failed: {}", e)).dim()
                    );
                    had_upgrade_errors = true;
                    affected_packages.push(candidate.name.clone());
                    // Restore the old links so the package is not left broken,
                    // then drop `pending` to remove the new keg.
                    if old_install_path.exists() {
                        if let Err(restore) = link_package(&old_install_path, &paths.prefix, true) {
                            warn!(
                                "Failed to restore links for old version {} of {}: {}",
                                candidate.old_version, candidate.name, restore
                            );
                        }
                    }
                    continue;
                }
            }

            // The new version is linked: keep the extraction (discarding any
            // backup of a replaced keg) before touching the old keg.
            pending.commit();

            // Only now is the new version linked: remove the old keg. Doing
            // this earlier would leave the package entirely broken if linking
            // failed.
            if old_install_path.exists() {
                if let Err(e) =
                    remove_package(&paths.cellar, &candidate.name, &candidate.old_version)
                {
                    // Non-fatal - old files remain but new version is linked
                    warn!(
                        "Failed to remove old version {} of {}: {}",
                        candidate.old_version, candidate.name, e
                    );
                }
            }

            // Write receipt
            let runtime_deps = super::pipeline::runtime_dependencies(&db, formula);
            if let Err(e) = super::pipeline::write_install_receipt(
                &install_path,
                formula,
                candidate.explicitly_requested,
                false,
                runtime_deps,
            ) {
                warn!("Failed to write receipt for {}: {}", candidate.name, e);
            }

            // Defer the state write to one batched update after the loop.
            state_updates.push((
                candidate.name.clone(),
                candidate.new_version.clone(),
                candidate.explicitly_requested,
                formula
                    .bottle_for_platform(&platform)
                    .map(|bottle| bottle.sha256.clone()),
            ));

            crate::outln!(
                "  {} {} {} → {}",
                style("✓").green(),
                candidate.name,
                style(&candidate.old_version).dim(),
                style(&candidate.new_version).cyan()
            );
            formulas_upgraded += 1;
        }

        // Store the *bare* version with the revision kept separately, and
        // preserve dependencies / provenance from the previous install
        // (mirrors the external-upgrade branch above).
        InstalledPackages::update_async(&paths, |state| {
            for (name, new_version, explicitly_requested, bottle_sha256) in &state_updates {
                let (bare, revision) = split_version_revision(new_version);
                state.set_installed_version(name, &bare, revision, *explicitly_requested);
                if let Some(sha) = bottle_sha256 {
                    if let Some(pkg) = state.packages.get_mut(name) {
                        pkg.bottle_sha256 = Some(sha.clone());
                    }
                }
            }
        })
        .await?;
    } // end if !bottle_specs.is_empty()

    // Upgrade casks if any
    let mut casks_upgraded = 0usize;
    if !cask_upgrades.is_empty() {
        crate::outln!("\n{}...", style("Upgrading casks").cyan());

        let tokens: Vec<String> = cask_upgrades.iter().map(|(t, _, _)| t.clone()).collect();
        let version_map: std::collections::HashMap<String, (String, String)> = cask_upgrades
            .iter()
            .map(|(t, old, new)| (t.clone(), (old.clone(), new.clone())))
            .collect();

        // Phase 1: resolve cask metadata. The transfer happens in phase 2, so
        // only resolve the casks up front and skip a redundant download.
        let downloads = crate::cli::install::resolve_casks(&tokens, &db, &config, &paths).await;

        // Report resolution errors. Their tokens are reported here and skipped
        // below: `prepare_casks` passes the same error through, so reporting it
        // again would double-count the failure (and the affected package).
        let mut resolution_failures = std::collections::HashSet::new();
        for dl in &downloads {
            if let Some(e) = &dl.error {
                crate::outln!(
                    "  {} {} - {}",
                    style("✗").red(),
                    style(&dl.token).yellow(),
                    style(e).dim()
                );
                had_upgrade_errors = true;
                affected_packages.push(dl.token.clone());
                resolution_failures.insert(dl.token.clone());
            }
        }

        // Phase 2: download/verify every artifact, then install the casks
        // concurrently. `install_prepared_cask` writes the state file under a
        // lock and records the full artifact list so that uninstall/zap
        // continue to work after an upgrade.
        let install_options = stout_cask::CaskInstallOptions {
            force: true,
            dry_run: false,
            ..Default::default()
        };
        let concurrency = crate::cli::install::cask_concurrency(&config, None);
        let prepared = crate::cli::install::prepare_casks(
            downloads,
            &paths,
            &install_options,
            crate::cli::install::cask_download_concurrency(&config),
        )
        .await;

        let mut ready = Vec::new();
        for item in prepared {
            if resolution_failures.contains(&item.token) {
                continue;
            }
            match item.prepared {
                Some(prepared) => ready.push(prepared),
                None => {
                    let e = item
                        .error
                        .unwrap_or_else(|| anyhow::anyhow!("cask preparation failed"));
                    crate::outln!(
                        "  {} {} - {}",
                        style("✗").red(),
                        style(&item.token).yellow(),
                        style(e).dim()
                    );
                    had_upgrade_errors = true;
                    affected_packages.push(item.token);
                }
            }
        }

        crate::cli::install::install_casks_concurrently(ready, &paths, concurrency, |event| {
            match event {
                crate::cli::install::CaskBatchEvent::Started {
                    token,
                    artifact_type,
                } => {
                    crate::outln!(
                        "  {} {} {}",
                        style("→").cyan(),
                        style(token).yellow(),
                        style(format!("({})", artifact_type.extension())).dim(),
                    );
                }
                crate::cli::install::CaskBatchEvent::Finished { token, outcome } => match outcome {
                    crate::cli::install::CaskInstallOutcome::TimedOut => {
                        crate::outln!(
                            "  {} {} - {}",
                            style("✗").red(),
                            style(token).yellow(),
                            style(format!(
                                "install timed out after {}s",
                                crate::cli::install::CASK_INSTALL_TIMEOUT_SECS
                            ))
                            .dim()
                        );
                        had_upgrade_errors = true;
                        affected_packages.push(token.to_string());
                    }
                    crate::cli::install::CaskInstallOutcome::Installed(_install_path) => {
                        casks_upgraded += 1;
                        let (old_version, new_version) = version_map
                            .get(token)
                            .cloned()
                            .unwrap_or_else(|| ("unknown".to_string(), "unknown".to_string()));

                        crate::outln!(
                            "  {} {} {} → {}",
                            style("✓").green(),
                            token,
                            style(&old_version).dim(),
                            style(&new_version).cyan()
                        );
                    }
                    crate::cli::install::CaskInstallOutcome::Failed(e) => {
                        crate::outln!(
                            "  {} {} - {}",
                            style("✗").red(),
                            style(token).yellow(),
                            style(format!("install failed: {}", e)).dim()
                        );
                        had_upgrade_errors = true;
                        affected_packages.push(token.to_string());
                    }
                },
            }
        })
        .await;
    }

    let elapsed = start.elapsed();
    let total = formulas_upgraded + casks_upgraded + already_upgraded.len();
    crate::outln!(
        "\n{} {} {} in {:.1}s",
        style("Upgraded").green().bold(),
        total,
        if total == 1 { "package" } else { "packages" },
        elapsed.as_secs_f64()
    );

    // Fix issues in affected packages (placeholders, code signatures)
    if had_upgrade_errors && !affected_packages.is_empty() {
        crate::outln!(
            "\n{}...",
            style("Fixing issues in affected packages").cyan()
        );

        match crate::cli::doctor::fix_upgrade_issues(affected_packages, &paths, true).await {
            Ok(results) => {
                if results.placeholders_fixed > 0 {
                    crate::outln!(
                        "  {} Fixed {} placeholder files",
                        style("✓").green(),
                        results.placeholders_fixed
                    );
                }
                if results.signatures_fixed > 0 {
                    crate::outln!(
                        "  {} Re-signed {} files",
                        style("✓").green(),
                        results.signatures_fixed
                    );
                }
                if !results.packages_reinstalled.is_empty() {
                    crate::outln!(
                        "  {} Reinstalled {} packages with corrupted signatures",
                        style("✓").green(),
                        results.packages_reinstalled.len()
                    );
                }
                for failure in &results.scan_failures {
                    crate::outln!("  {} {}", style("⚠").yellow(), failure);
                }
            }
            Err(e) => {
                crate::outln!("  {} Could not auto-fix issues: {}", style("⚠").yellow(), e);
            }
        }

        crate::outln!(
            "{}",
            style("  For additional checks (dependencies), run 'stout doctor --fix'").dim()
        );
    }

    if had_upgrade_errors {
        anyhow::bail!("one or more packages failed to upgrade");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;
    use stout_audit::compare_versions;

    #[test]
    fn version_string_is_idempotent_for_bare_and_suffixed_inputs() {
        // Bare version + revision composes the Cellar name.
        assert_eq!(version_string("1.2.3", 1), "1.2.3_1");
        // Composing again must not append a second suffix (the old bug produced
        // `1.2.3_1_1`, which permanently broke future upgrades).
        assert_eq!(version_string(&version_string("1.2.3", 1), 1), "1.2.3_1");
        // A value that already carries the suffix normalises instead of doubling.
        assert_eq!(version_string("1.2.3_1", 1), "1.2.3_1");
        // No revision -> bare version, unchanged.
        assert_eq!(version_string("1.2.3", 0), "1.2.3");
        // HEAD-style versions are untouched.
        assert_eq!(version_string("HEAD-abc1234", 0), "HEAD-abc1234");
    }

    #[test]
    fn split_version_revision_round_trips() {
        assert_eq!(split_version_revision("1.2.3"), ("1.2.3".to_string(), 0));
        assert_eq!(split_version_revision("1.2.3_7"), ("1.2.3".to_string(), 7));
        // A double-suffixed (legacy-corrupt) value keeps the outermost revision
        // and the inner suffix is healed on the next `version_string` call.
        let (bare, rev) = split_version_revision("1.2.3_1_1");
        assert_eq!(rev, 1);
        assert_eq!(version_string(&bare, rev), "1.2.3_1");
    }

    /// Simulates an install/upgrade round-trip for a revised formula: state
    /// stores the bare version + revision, and the effective version used for
    /// comparison still equals the Cellar directory name afterwards, so a
    /// second upgrade is detected correctly instead of being stuck.
    #[test]
    fn revised_formula_upgrade_can_upgrade_again() {
        // Install `1.2.3` revision 1 -> Cellar dir `1.2.3_1`, state stores the
        // bare version with the revision held separately.
        let mut installed = InstalledPackages::default();
        installed.add("foo", "1.2.3", 1, true);

        let pkg = installed.get("foo").expect("stored");
        assert_eq!(pkg.version, "1.2.3");
        assert_eq!(pkg.revision, 1);
        assert_eq!(version_string(&pkg.version, pkg.revision), "1.2.3_1");

        // Index offers `1.2.3` revision 2 (a rebuild) -> strictly newer.
        let index_ver = version_string("1.2.3", 2);
        assert_eq!(
            compare_versions(&version_string(&pkg.version, pkg.revision), &index_ver),
            Ordering::Less
        );

        // After the upgrade we store the same bare version with the new revision
        // and the Cellar directory is still derivable (no `_1_2` corruption).
        installed.add("foo", "1.2.3", 2, true);
        let pkg = installed.get("foo").expect("stored");
        assert_eq!(pkg.version, "1.2.3");
        assert_eq!(version_string(&pkg.version, pkg.revision), "1.2.3_2");
    }
}
