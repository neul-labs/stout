//! Install command

use super::CliContext;
use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

// 5-minute timeout per cask install (covers large app bundles like Handbrake/Raycast)
pub(crate) const CASK_INSTALL_TIMEOUT_SECS: u64 = 300;

/// Result of installing a single resolved cask.
pub(crate) enum CaskInstallOutcome {
    Installed(std::path::PathBuf),
    TimedOut,
    Failed(stout_cask::Error),
}

/// Install one resolved cask with the standard timeout.
///
/// Both `install` and `upgrade` resolve casks the same way and then run them
/// sequentially (terminal access for sudo, DMG mounting, ...), so the timeout
/// and error classification live here rather than in each command.
pub(crate) async fn install_one_cask(
    cask: &stout_index::Cask,
    paths: &Paths,
    options: &stout_cask::CaskInstallOptions,
) -> CaskInstallOutcome {
    match tokio::time::timeout(
        std::time::Duration::from_secs(CASK_INSTALL_TIMEOUT_SECS),
        stout_cask::install_cask(cask, paths, options),
    )
    .await
    {
        Err(_elapsed) => CaskInstallOutcome::TimedOut,
        Ok(Ok(path)) => CaskInstallOutcome::Installed(path),
        Ok(Err(e)) => CaskInstallOutcome::Failed(e),
    }
}
use stout_fetch::{BottleSpec, DownloadCache, DownloadClient, ProgressReporter};
use stout_index::{Database, Formula, FormulaInfo, IndexSync};
use stout_install::{link_package, scan_cellar_package, BottleInfo, ParallelInstaller};
use stout_resolve::{DependencyGraph, InstallPlan, InstallStep};
use stout_state::{version_string, Config, InstalledPackages, Paths, TapManager};

use crate::cli::util::format_bytes;

#[derive(ClapArgs, Default)]
pub struct Args {
    /// Packages to install (formulas or casks)
    #[arg(value_name = "PACKAGES")]
    pub formulas: Vec<String>,

    /// Don't install dependencies
    #[arg(long)]
    pub ignore_dependencies: bool,

    /// Show what would be done without doing it
    #[arg(long, short = 'n')]
    pub dry_run: bool,

    /// Build from source instead of using bottles
    #[arg(long, short = 's')]
    pub build_from_source: bool,

    /// Install from HEAD (latest git commit, implies --build-from-source)
    #[arg(long = "HEAD", short = 'H')]
    pub head: bool,

    /// Keep downloaded bottles after installation (don't cleanup)
    #[arg(long)]
    pub keep_bottles: bool,

    /// Number of parallel jobs for source builds
    #[arg(long, short = 'j')]
    pub jobs: Option<usize>,

    /// C compiler to use for source builds
    #[arg(long)]
    pub cc: Option<String>,

    /// C++ compiler to use for source builds
    #[arg(long)]
    pub cxx: Option<String>,

    /// Force download even if package already exists in Cellar
    #[arg(long, short = 'f')]
    pub force: bool,

    /// Treat all packages as casks
    #[arg(long)]
    pub cask: bool,

    /// Treat all packages as formulas
    #[arg(long, conflicts_with = "cask")]
    pub formula: bool,

    /// Skip checksum verification for casks and bottles (unsafe)
    #[arg(long)]
    pub no_verify: bool,

    /// Custom application directory for casks
    #[arg(long)]
    pub appdir: Option<String>,
}

impl Args {
    /// Build non-interactive install args for internal callers.
    pub(crate) fn batch(formulas: Vec<String>, cask: bool, force: bool) -> Self {
        Self {
            formulas,
            cask,
            formula: !cask,
            force,
            ..Self::default()
        }
    }
}

pub async fn run(args: Args) -> Result<()> {
    let start = Instant::now();

    if args.formulas.is_empty() {
        bail!("No packages specified");
    }

    let CliContext { paths, config } = CliContext::load_for_write()?;

    // Open database
    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;

    if !db.is_initialized()? {
        crate::errln!(
            "{} Index not initialized. Run 'stout update' first.",
            style("error:").red().bold()
        );
        bail!("Index not initialized. Run 'stout update' first.");
    }

    // Categorize packages as formulas or casks
    let mut formulas: Vec<String> = Vec::new();
    let mut casks: Vec<String> = Vec::new();

    for name in &args.formulas {
        if args.cask {
            // Explicitly marked as cask
            if name.matches('/').count() == 2 {
                // Tap cask (format: user/tap/cask) - not in the database,
                // fetched directly from the tap by resolve_casks.
                casks.push(name.clone());
            } else if db.get_cask(name)?.is_none() {
                let suggestions = db.find_similar_casks(name, 3)?;
                crate::errln!(
                    "\n{} cask '{}' not found",
                    style("error:").red().bold(),
                    name
                );
                if !suggestions.is_empty() {
                    crate::errln!("\n{}:", style("Did you mean?").yellow());
                    for s in suggestions {
                        crate::errln!("  {} {}", style("•").dim(), s);
                    }
                }
                return Err(anyhow::Error::new(stout_cask::Error::CaskNotFound(
                    name.clone(),
                )));
            }
            casks.push(name.clone());
        } else if args.formula {
            // Explicitly marked as formula
            // Check if this is a tap formula first
            let is_tap_formula = name.matches('/').count() == 2;

            if is_tap_formula {
                // Tap formulas aren't in the database
                formulas.push(name.clone());
            } else if db.get_formula(name)?.is_none() {
                let suggestions = db.find_similar(name, 3)?;
                crate::errln!(
                    "\n{} formula '{}' not found",
                    style("error:").red().bold(),
                    name
                );
                if !suggestions.is_empty() {
                    crate::errln!("\n{}:", style("Did you mean?").yellow());
                    for s in suggestions {
                        crate::errln!("  {} {}", style("•").dim(), s);
                    }
                }
                return Err(anyhow::Error::new(stout_index::Error::FormulaNotFound(
                    name.clone(),
                )));
            } else {
                formulas.push(name.clone());
            }
        } else {
            // Check if this is a tap formula (format: user/tap/formula)
            let is_tap_formula = name.matches('/').count() == 2;

            if is_tap_formula {
                // Tap formulas aren't in the database, so treat as formula without validation
                formulas.push(name.clone());
            } else {
                let is_formula = db.get_formula(name)?.is_some();
                let is_cask = db.get_cask(name)?.is_some();

                match (is_formula, is_cask) {
                    (true, true) => {
                        // Name conflict - ask user
                        crate::errln!(
                            "\n{} '{}' exists as both a formula and a cask.",
                            style("!").yellow(),
                            name
                        );
                        crate::errln!(
                            "  {} Use '--cask' to install the cask, or specify explicitly:",
                            style("Tip:").dim()
                        );
                        crate::errln!(
                            "    {} stout install {}       # formula (default)",
                            style("$").dim(),
                            name
                        );
                        crate::errln!(
                            "    {} stout install --cask {} # cask",
                            style("$").dim(),
                            name
                        );
                        bail!(
                            "'{}' exists as both a formula and a cask; use --cask or --formula",
                            name
                        );
                    }
                    (true, false) => formulas.push(name.clone()),
                    (false, true) => casks.push(name.clone()),
                    (false, false) => {
                        // Don't fail immediately - try to find in taps during install phase
                        // For now, just mark as a regular formula to check later
                        formulas.push(name.clone());
                    }
                }
            }
        }
    }

    // Install formulas
    let mut total: usize = 0;
    if !formulas.is_empty() {
        total += install_formulas(&args, &formulas, &db, &config, &paths).await?;
    }

    // Install casks
    if !casks.is_empty() {
        total += install_casks(&args, &casks, &db, &config, &paths).await?;
    }

    let elapsed = start.elapsed();
    if total > 0 {
        crate::outln!(
            "\n{} {} {} in {:.1}s",
            style("Installed").green().bold(),
            total,
            if total == 1 { "package" } else { "packages" },
            elapsed.as_secs_f64()
        );
    }

    Ok(())
}

/// Recursively copy a directory tree, preserving permissions.
fn copy_dir_all(src: &std::path::Path, dst: &std::path::Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_all(&src_path, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path)?;
            if let Ok(meta) = src_path.metadata() {
                let _ = std::fs::set_permissions(&dst_path, meta.permissions());
            }
        }
    }
    Ok(())
}

/// Safely extract a tap's `.tar.gz` source artifact.
///
/// Rejects absolute/`..` member names, device/FIFO entries and symlinks that
/// escape the destination (the previous `tar -xzf` invocation did none of
/// these).
fn extract_tap_archive(archive: &std::path::Path, dest: &std::path::Path) -> Result<()> {
    use flate2::read::GzDecoder;
    use std::path::Component;

    const MAX_TAP_ARCHIVE_ENTRIES: usize = 100_000;

    let file = std::fs::File::open(archive)?;
    let mut entries = tar::Archive::new(GzDecoder::new(file));
    entries.set_overwrite(true);

    for (index, entry) in entries.entries()?.enumerate() {
        if index >= MAX_TAP_ARCHIVE_ENTRIES {
            bail!(
                "archive exceeds the maximum of {} entries",
                MAX_TAP_ARCHIVE_ENTRIES
            );
        }
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();
        for component in path.components() {
            match component {
                Component::Normal(_) | Component::CurDir => {}
                _ => bail!("archive member has an unsafe path: {}", path.display()),
            }
        }
        let ty = entry.header().entry_type();
        if !(ty.is_file() || ty.is_dir() || ty.is_symlink() || ty.is_hard_link()) {
            bail!("archive contains an unsupported entry type: {:?}", ty);
        }
        if ty.is_hard_link() {
            // A hardlink target must also be relative and stay in the tree.
            let link = entry.link_name()?.unwrap_or_default().into_owned();
            if link.is_absolute()
                || link
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
            {
                bail!("archive hardlink target is unsafe: {}", link.display());
            }
        }
        if !entry.unpack_in(dest)? {
            bail!(
                "refused to extract unsafe archive entry: {}",
                path.display()
            );
        }
    }

    stout_install::verify_extracted_tree(dest)?;
    Ok(())
}

/// Install tap formula contents into the cellar.
///
/// Copies the full archive tree into `libexec/{formula_name}/` and creates
/// relative symlinks in `bin/` for each executable at the root of libexec.
/// This matches what Homebrew does for formulas that use `libexec.install Dir["*"]`
/// followed by `bin.install_symlink`, and ensures that `$FindBin::Bin`-relative
/// paths (e.g. Perl's `use lib "$FindBin::Bin/lib"`) resolve correctly.
fn install_tap_formula_contents(
    content_root: &std::path::Path,
    install_path: &std::path::Path,
    formula_name: &str,
) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let libexec_dir = install_path.join("libexec").join(formula_name);
    copy_dir_all(content_root, &libexec_dir)?;

    let bin_dir = install_path.join("bin");
    std::fs::create_dir_all(&bin_dir)?;

    // Symlink root-level executables from bin/ → ../libexec/{formula_name}/{file}
    for entry in std::fs::read_dir(&libexec_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            if let Ok(meta) = path.metadata() {
                if meta.permissions().mode() & 0o111 != 0 {
                    let file_name = entry.file_name();
                    let rel = std::path::PathBuf::from(format!(
                        "../libexec/{}/{}",
                        formula_name,
                        file_name.to_string_lossy()
                    ));
                    let link = bin_dir.join(&file_name);
                    if link.exists() || link.symlink_metadata().is_ok() {
                        std::fs::remove_file(&link)?;
                    }
                    std::os::unix::fs::symlink(&rel, &link)?;
                }
            }
        }
    }

    Ok(())
}

async fn install_tap_formulas(
    args: &Args,
    formulas: &[String],
    config: &Config,
    paths: &Paths,
    installed: &mut InstalledPackages,
) -> Result<usize> {
    let sync = super::index_sync(config, paths)?;

    let platform = super::detect_platform();

    crate::outln!(
        "\n{} {} tap {}...",
        style("Installing").cyan(),
        formulas.len(),
        if formulas.len() == 1 {
            "formula"
        } else {
            "formulas"
        }
    );

    if args.dry_run {
        for name in formulas {
            crate::outln!("  {} {} [dry-run]", style("✓").green(), name);
        }
        return Ok(0);
    }

    for name in formulas {
        crate::outln!("  {} {}", style("Installing").yellow(), name);

        let formula = sync
            .fetch_formula(name)
            .await
            .context(format!("Failed to fetch tap formula {}", name))?;

        // For tap formulas, extract just the formula name (last component) for cellar paths
        // This keeps the cellar structure consistent with Homebrew (package name only, not full tap path)
        let formula_name = name.split('/').next_back().unwrap_or(name.as_str());
        // The CLI argument supplies this component; it is joined into Cellar
        // and cache paths, so reject traversal/unsafe names before any use.
        if !stout_install::is_safe_component(formula_name) {
            bail!(
                "Refusing to install formula with unsafe name '{}'",
                formula_name
            );
        }

        // For tap formulas, treat pre-built binaries (from stable URL) as if they were bottles
        // Extract and link them directly instead of building from source
        if let Some(stable_url) = &formula.urls.stable {
            // Refuse to install an unsigned/unchecksummed tap artifact: an
            // empty hash silently disables verification in stout-fetch.
            let sha256 = stable_url.sha256.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "Refusing to install {}: its tap does not publish a SHA256 checksum",
                    name
                )
            })?;

            // Use a safe name for the cache (slashes replaced with dashes)
            let safe_formula_name = formula_name.replace('/', "-");

            let cache = DownloadCache::new(&paths.stout_dir);
            let client = DownloadClient::new(cache, 1)?;

            let bottle_spec = BottleSpec {
                name: safe_formula_name.clone(),
                version: formula.version.clone(),
                platform: platform.clone(),
                url: stable_url.url.clone(),
                sha256,
            };

            let bottle_paths = client
                .download_bottles(vec![bottle_spec], Arc::new(ProgressReporter::new()))
                .await
                .context(format!("Failed to download {}", name))?;

            if let Some(bottle_path) = bottle_paths.first() {
                // For tap formulas, the archive may not be in Homebrew bottle format
                // Extract as a simple tar archive
                let extract_dir = paths.stout_dir.join("tap-extract").join(&safe_formula_name);
                // Always start from a clean directory: stale contents would
                // otherwise influence `content_root` detection.
                if extract_dir.exists() {
                    std::fs::remove_dir_all(&extract_dir)?;
                }
                std::fs::create_dir_all(&extract_dir)?;

                extract_tap_archive(bottle_path, &extract_dir)?;

                // Create install directory (use formula_name without tap path)
                let install_path = paths
                    .cellar
                    .join(formula_name)
                    .join(version_string(&formula.version, formula.revision));
                std::fs::create_dir_all(&install_path)?;

                // Handle archives that extract to a single top-level directory
                let content_root = {
                    let entries: Vec<_> = std::fs::read_dir(&extract_dir)?
                        .filter_map(|e| e.ok())
                        .collect();
                    if entries.len() == 1 && entries[0].path().is_dir() {
                        entries[0].path()
                    } else {
                        extract_dir.clone()
                    }
                };

                install_tap_formula_contents(&content_root, &install_path, formula_name)?;

                // Link the installation to the prefix
                let _link_result = link_package(&install_path, &paths.prefix, false)?;

                super::pipeline::write_install_receipt(
                    &install_path,
                    &formula,
                    true,
                    false,
                    Vec::new(),
                )?;

                // Persist per formula so a later failure cannot leave earlier
                // tap installs in the Cellar but untracked. The short locked
                // update re-reads the file, so entries recorded by a concurrent
                // run survive; the caller's snapshot is refreshed from it.
                *installed = InstalledPackages::update_async(paths, |state| {
                    state.add_with_deps(
                        formula_name,
                        &formula.version,
                        formula.revision,
                        true,
                        formula.runtime_deps().to_vec(),
                    );
                })
                .await?;

                crate::outln!("  {} {}", style("✓").green(), name,);

                // Cleanup extract directory
                let _ = std::fs::remove_dir_all(&extract_dir);

                // Cleanup bottle
                if !args.keep_bottles && bottle_path.exists() {
                    let _ = std::fs::remove_file(bottle_path);
                }
            }
        } else {
            bail!("No installation method available for {}", name);
        }
    }

    Ok(formulas.len())
}

/// Register packages already present in the Cellar at the target version and
/// return their names so the download/install loop can skip them.
///
/// `--force` bypasses the check so explicitly requested packages are
/// re-extracted and re-linked.
fn register_cellar_installs(
    plan: &InstallPlan,
    installed: &mut InstalledPackages,
    paths: &Paths,
    force: bool,
) -> Result<HashSet<String>> {
    let mut registered = HashSet::new();
    if force {
        return Ok(registered);
    }

    // Decide what to register from the snapshot first; the Cellar scans and
    // output happen outside the state lock.
    let mut to_register: Vec<(String, String, u32, bool)> = Vec::new();
    for step in plan.new_packages() {
        let Some(cellar_pkg) = scan_cellar_package(&paths.cellar, &step.name)? else {
            continue;
        };
        // Cellar directory names carry the revision suffix (`1.2.3_1`),
        // so compare against the fully-qualified version string.
        if cellar_pkg.version != version_string(&step.version, step.revision) {
            continue;
        }

        to_register.push((
            step.name.clone(),
            step.version.clone(),
            step.revision,
            !step.is_dependency,
        ));
        registered.insert(step.name.clone());
        crate::outln!(
            "  {} {} {} {}",
            style("✓").green(),
            step.name,
            step.version,
            style("(already installed, registered in stout)").dim()
        );
    }

    if !to_register.is_empty() {
        // One locked read-modify-write for the whole batch. Existing
        // `installed_by` is preserved because stout did not perform the install.
        *installed = InstalledPackages::update(paths, |state| {
            for (name, version, revision, requested) in &to_register {
                match state.get(name) {
                    Some(existing) => {
                        let existing = existing.clone();
                        state.add_imported(
                            name,
                            version,
                            *revision,
                            *requested,
                            &existing.installed_by,
                            &existing.installed_at,
                            existing.dependencies.clone(),
                        );
                    }
                    // Not tracked yet - mark as "brew" since stout didn't
                    // install it.
                    None => state.add_imported(
                        name,
                        version,
                        *revision,
                        *requested,
                        "brew",
                        &stout_install::cellar::timestamp_to_iso(0),
                        Vec::new(),
                    ),
                }
            }
        })?;
    }

    Ok(registered)
}

async fn install_formulas(
    args: &Args,
    formulas: &[String],
    db: &Database,
    config: &Config,
    paths: &Paths,
) -> Result<usize> {
    // Separate tap formulas (format: user/tap/formula) from regular formulas
    let mut regular_formulas = Vec::new();
    let mut tap_formulas = Vec::new();

    for formula in formulas {
        if formula.matches('/').count() == 2 {
            tap_formulas.push(formula.clone());
        } else {
            regular_formulas.push(formula.clone());
        }
    }

    // Load installed packages
    let mut installed = InstalledPackages::load(paths)?;
    let mut installed_count: usize = 0;

    // If there are no regular formulas, install the requested tap formulas and
    // we're done. When regular formulas are also present, the tap install runs
    // once below, after tap discovery, so a formula is never installed twice.
    if regular_formulas.is_empty() {
        if !tap_formulas.is_empty() {
            installed_count +=
                install_tap_formulas(args, &tap_formulas, config, paths, &mut installed).await?;
        }
        return Ok(installed_count);
    }

    // Check if any regular formulas are missing from the database - they might be in taps
    let tap_manager = TapManager::load(paths)?;

    // Formulas found via CDN fallback that aren't in the local DB.
    // Keyed by bare formula name; used as a fallback in the from_graph get_info closure
    // so the plan is built correctly even when the DB doesn't have the entry.
    let mut cdn_formula_info: HashMap<String, Formula> = HashMap::new();

    let mut final_formulas = Vec::new();
    // Hoisted out of the per-formula loop: creating a sync client per missing
    // formula (and per tap) re-reads/initialises state unnecessarily.
    let lookup_sync = super::index_sync(config, paths)?;
    for formula_name in regular_formulas {
        if db.get_formula(&formula_name)?.is_none() {
            // Formula not in database, might be in a tap
            let mut found_in_tap = false;

            // Try each tap to find the formula
            for tap in tap_manager.list() {
                // Parse the tap name (e.g., "SyntheticAutonomicMind/homebrew-SAM" -> "user", "repo")
                let tap_parts: Vec<&str> = tap.name.split('/').collect();
                if tap_parts.len() == 2 {
                    let tap_user = tap_parts[0];
                    let tap_repo = if tap_parts[1].starts_with("homebrew-") {
                        &tap_parts[1][9..] // Remove "homebrew-" prefix
                    } else {
                        tap_parts[1]
                    };

                    let full_name = format!("{}/{}/{}", tap_user, tap_repo, formula_name);
                    // Use the shared sync — fetch_tap_formula fetches from GitHub
                    // directly so the base URL doesn't matter for 3-part names.
                    if lookup_sync.fetch_formula(&full_name).await.is_ok() {
                        tap_formulas.push(full_name);
                        found_in_tap = true;
                        break;
                    }
                }
            }

            if !found_in_tap {
                // Last resort: try the CDN index and then the Homebrew API.
                match lookup_sync.fetch_formula(&formula_name).await {
                    Ok(formula) => {
                        let platform = super::detect_platform();
                        if formula.bottle_for_platform(&platform).is_some() {
                            // Has a bottle — use the regular bottle install path.
                            // Store the formula so from_graph's get_info closure can find it.
                            cdn_formula_info.insert(formula_name.clone(), formula);
                            final_formulas.push(formula_name);
                        } else {
                            // No bottle — treat as a tap formula (downloads stable URL directly).
                            tap_formulas.push(formula_name);
                        }
                    }
                    Err(_) => {
                        crate::errln!(
                            "\n{} formula '{}' not found in index or any configured tap",
                            style("error:").red().bold(),
                            formula_name
                        );
                        return Err(anyhow::Error::new(stout_index::Error::FormulaNotFound(
                            formula_name.clone(),
                        )));
                    }
                }
            }
        } else {
            final_formulas.push(formula_name);
        }
    }

    let formula_refs: Vec<&str> = final_formulas.iter().map(|s| s.as_str()).collect();

    // Install tap formulas (both originally-3-part and CDN-discovered-no-bottle)
    if !tap_formulas.is_empty() {
        installed_count +=
            install_tap_formulas(args, &tap_formulas, config, paths, &mut installed).await?;
    }

    // If there are no more regular formulas after separation, we're done
    if formula_refs.is_empty() {
        return Ok(installed_count);
    }

    // Build dependency graph
    crate::outln!("\n{}...", style("Resolving dependencies").cyan());

    let graph = if args.ignore_dependencies {
        // Only the explicitly requested formulas: never traverse dependencies.
        let mut graph = DependencyGraph::new();
        for name in &formula_refs {
            graph.add_node(name);
        }
        graph
    } else {
        DependencyGraph::build_from_db(db, &formula_refs, false)?
    };

    // Create install plan
    let mut plan = InstallPlan::from_graph(
        &graph,
        &formula_refs,
        |name| {
            db.get_formula(name).ok().flatten().or_else(|| {
                cdn_formula_info.get(name).map(|f| FormulaInfo {
                    name: f.name.clone(),
                    version: f.version.clone(),
                    revision: f.revision,
                    desc: f.desc.clone(),
                    homepage: f.homepage.clone(),
                    license: f.license.clone(),
                    tap: f.tap.clone(),
                    deprecated: f.flags.deprecated,
                    disabled: f.flags.disabled,
                    has_bottle: !f.bottles.is_empty(),
                    json_hash: None,
                })
            })
        },
        |name| installed.is_installed(name),
    )?;

    // `--force` re-extracts and re-links explicitly requested packages even
    // when they are already recorded as installed.
    if args.force {
        let forced: Vec<String> = plan
            .already_installed
            .iter()
            .filter(|name| plan.requested.contains(*name))
            .cloned()
            .collect();
        for name in forced {
            let info = db.get_formula(&name).ok().flatten().or_else(|| {
                cdn_formula_info.get(&name).map(|f| FormulaInfo {
                    name: f.name.clone(),
                    version: f.version.clone(),
                    revision: f.revision,
                    desc: f.desc.clone(),
                    homepage: f.homepage.clone(),
                    license: f.license.clone(),
                    tap: f.tap.clone(),
                    deprecated: f.flags.deprecated,
                    disabled: f.flags.disabled,
                    has_bottle: !f.bottles.is_empty(),
                    json_hash: None,
                })
            });
            if let Some(info) = info {
                plan.already_installed.remove(&name);
                plan.steps.push(InstallStep {
                    name,
                    version: info.version,
                    revision: info.revision,
                    is_dependency: false,
                });
            }
        }
    }

    // Verify "already installed" packages actually exist in the Cellar.
    // If the Cellar was externally modified (e.g. brew uninstall or manual rm),
    // the state file is stale — remove from state and re-add to the install plan.
    let mut stale_packages: Vec<String> = Vec::new();
    for name in &plan.already_installed {
        if let Some(pkg) = installed.get(name) {
            let install_path = paths
                .cellar
                .join(name)
                .join(version_string(&pkg.version, pkg.revision));
            if !install_path.exists() {
                stale_packages.push(name.clone());
            }
        }
    }

    // Packages actually queued for reinstall. Only these may be dropped from
    // state below: removing an entry we could not queue would untrack a
    // package that is never reinstalled.
    let mut reinstall_stale = Vec::new();
    for name in &stale_packages {
        plan.already_installed.remove(name);
        // Propagate index read errors rather than treating them as "not found".
        match db.get_formula(name)? {
            Some(info) => {
                let is_dep = !plan.requested.contains(name);
                if is_dep {
                    plan.dependencies.insert(name.clone());
                }
                plan.steps.push(InstallStep {
                    name: name.clone(),
                    version: info.version.clone(),
                    revision: info.revision,
                    is_dependency: is_dep,
                });
                installed.remove(name);
                reinstall_stale.push(name.clone());
                crate::outln!(
                    "  {} {} {}",
                    style("→").yellow(),
                    name,
                    style("(stale state, will reinstall)").dim()
                );
            }
            None => {
                crate::output::warn(format!(
                    "{} is marked installed but is missing from both the Cellar and the index; \
                     leaving its state entry unchanged",
                    name
                ));
            }
        }
    }

    // Show plan
    for step in plan.new_packages() {
        if step.is_dependency {
            crate::outln!(
                "  {} {} {} {}",
                style("+").green(),
                step.name,
                style(&step.version).dim(),
                style("(dependency)").dim()
            );
        } else {
            crate::outln!(
                "  {} {} {}",
                style("✓").green(),
                step.name,
                style(&step.version).dim()
            );
        }
    }

    if !plan.already_installed.is_empty() {
        for name in &plan.already_installed {
            crate::outln!(
                "  {} {} {}",
                style("•").dim(),
                name,
                style("(already installed)").dim()
            );
        }
    }

    if plan.is_empty() {
        return Ok(installed_count);
    }

    if args.dry_run {
        crate::outln!("\n{}", style("Dry run - no changes made.").yellow());
        return Ok(installed_count);
    }

    // Drop the stale entries recorded above from the state file in one locked
    // update (they are re-added as they are reinstalled). Kept out of the dry
    // run path, which must not touch state.
    if !reinstall_stale.is_empty() {
        installed = InstalledPackages::update_async(paths, |state| {
            for name in &reinstall_stale {
                state.remove(name);
            }
        })
        .await?;
    }

    // Targeted Cellar pre-check: detect packages already in Cellar at target version
    let cellar_registered = register_cellar_installs(&plan, &mut installed, paths, args.force)?;

    // Detect platform
    let platform = super::detect_platform();

    // Fetch full formula data and categorize by installation method
    crate::outln!("\n{}...", style("Fetching formula data").cyan());
    let sync = super::index_sync(config, paths)?;

    // Fetch formula JSON concurrently: each fetch is an independent cache
    // validation + HTTP round trip, and a large dependency set would otherwise
    // serialize dozens of them before any bottle download starts.
    let fetch_names: Vec<String> = plan
        .new_packages()
        .filter(|step| !cellar_registered.contains(&step.name))
        .map(|step| step.name.clone())
        .collect();
    let mut prefetched: HashMap<String, std::result::Result<Formula, String>> =
        super::pipeline::fetch_indexed_formulas(db, &sync, &fetch_names, 8)
            .await?
            .into_iter()
            .collect();

    let mut bottle_installs: Vec<(InstallStep, Formula)> = Vec::new();
    let mut source_installs: Vec<(InstallStep, Formula)> = Vec::new();
    let mut head_installs: Vec<(InstallStep, Formula)> = Vec::new();
    let mut bottle_specs: Vec<BottleSpec> = Vec::new();

    // HEAD implies build-from-source
    let build_from_source = args.build_from_source || args.head;

    for step in plan.new_packages() {
        // Skip packages already registered from Cellar pre-check
        if cellar_registered.contains(&step.name) {
            continue;
        }

        // The JSON was fetched concurrently above and is bound to the hash
        // recorded in the signed index database.
        let formula = match prefetched.remove(&step.name) {
            Some(Ok(formula)) => formula,
            Some(Err(e)) => bail!("Failed to fetch formula {}: {}", step.name, e),
            None => bail!("Formula {} was not fetched (internal error)", step.name),
        };

        // Verify formula version matches expected version from index
        // Verify formula version matches expected version from index.
        // This catches stale formula JSON that doesn't match the index.
        // Skip version check for HEAD builds since HEAD doesn't have a version.
        if !args.head
            && version_string(&formula.version, formula.revision)
                != version_string(&step.version, step.revision)
        {
            // Auto-update the index and retry
            crate::outln!(
                "\n{} Version mismatch for {} (index: {}, formula: {}). Updating index...",
                style("!").yellow(),
                step.name,
                step.version,
                formula.version
            );

            let update_sync = super::index_sync(config, paths)?;
            update_sync
                .sync_index(paths.index_db())
                .await
                .context("Auto-update failed. Try running 'stout update' manually.")?;

            // Re-open the database with the fresh index
            let fresh_db =
                Database::open(paths.index_db()).context("Failed to re-open index after update")?;

            // Re-fetch the formula — the cached JSON may also be stale. Use
            // the hash from the freshly re-opened signed index so a hostile
            // mirror cannot substitute `bottle.url`/`bottle.sha256`.
            let fresh_formula =
                super::pipeline::fetch_indexed_formula(&fresh_db, &sync, &step.name)
                    .await
                    .context(format!("Failed to re-fetch formula {}", step.name))?;

            if version_string(&fresh_formula.version, fresh_formula.revision)
                != fresh_db
                    .get_formula(&step.name)?
                    .map(|i| version_string(&i.version, i.revision))
                    .unwrap_or_default()
            {
                bail!(
                    "Formula version mismatch persists for {} after update. \
                     Index: {}, formula JSON: {}. This may be a transient issue — try again shortly.",
                    step.name,
                    step.version,
                    fresh_formula.version
                );
            }

            crate::outln!(
                "  {} Index updated. Continuing with {} {}",
                style("✓").green(),
                step.name,
                fresh_formula.version
            );

            // Use the fresh formula for the rest of the flow —
            // update step version and replace formula.
            // Note: step is cloned, so we rebuild it.
            let fresh_step = InstallStep {
                name: step.name.clone(),
                version: fresh_formula.version.clone(),
                revision: fresh_formula.revision,
                is_dependency: step.is_dependency,
            };

            if args.head && !fresh_step.is_dependency {
                if fresh_formula.urls.head.is_none() {
                    bail!(
                        "No HEAD URL available for {}. Use -s for stable source builds.",
                        fresh_step.name
                    );
                }
                head_installs.push((fresh_step, fresh_formula));
                continue;
            }

            let use_source =
                build_from_source || fresh_formula.bottle_for_platform(&platform).is_none();

            if use_source {
                if fresh_formula.urls.stable.is_none() {
                    bail!("No source URL available for {}", fresh_step.name);
                }
                source_installs.push((fresh_step, fresh_formula));
            } else {
                bottle_specs.push(
                    super::pipeline::bottle_spec(
                        &fresh_formula,
                        &fresh_step.name,
                        &fresh_step.version,
                        &platform,
                    )
                    .expect("bottle_for_platform returned Some after check"),
                );
                bottle_installs.push((fresh_step, fresh_formula));
            }
            continue;
        }

        // HEAD builds: only for explicitly requested packages (not dependencies)
        if args.head && !step.is_dependency {
            if formula.urls.head.is_none() {
                bail!(
                    "No HEAD URL available for {}. Use -s for stable source builds.",
                    step.name
                );
            }
            head_installs.push((step.clone(), formula));
            continue;
        }

        let use_source = build_from_source || formula.bottle_for_platform(&platform).is_none();

        if use_source {
            if formula.urls.stable.is_none() {
                if !args.build_from_source {
                    bail!(
                        "No bottle for {} on {} and no source URL available",
                        step.name,
                        platform
                    );
                } else {
                    bail!("No source URL available for {}", step.name);
                }
            }
            source_installs.push((step.clone(), formula));
        } else {
            bottle_specs.push(
                super::pipeline::bottle_spec(&formula, &step.name, &step.version, &platform)
                    .expect("bottle_for_platform returned Some after check"),
            );
            bottle_installs.push((step.clone(), formula));
        }
    }

    // Download bottles in parallel
    let mut bottle_paths = Vec::new();
    if !bottle_specs.is_empty() {
        crate::outln!(
            "\n{} {} packages...",
            style("Downloading").cyan(),
            bottle_specs.len()
        );

        let cache = DownloadCache::new(&paths.stout_dir);
        let client = DownloadClient::new(cache, config.install.parallel_downloads as usize)?
            .allow_unverified(args.no_verify);
        let progress = Arc::new(ProgressReporter::new());

        bottle_paths = client
            .download_bottles(bottle_specs, Arc::clone(&progress))
            .await
            .context("Failed to download bottles")?;
    }

    // Install bottles (in parallel)
    if !bottle_installs.is_empty() {
        crate::outln!(
            "\n{} (parallel)...",
            style("Extracting and linking bottles").cyan()
        );

        let bottle_infos: Vec<BottleInfo> = bottle_installs
            .iter()
            .zip(bottle_paths.iter())
            .map(|((step, _), bottle_path)| BottleInfo {
                name: step.name.clone(),
                bottle_path: bottle_path.clone(),
            })
            .collect();

        let installer = ParallelInstaller::new();
        let install_results = installer
            .install_bottles(bottle_infos, &paths.cellar, &paths.prefix)
            .await
            .context("Parallel installation failed")?;

        // Record every installed bottle in one state update. Doing this per
        // package would rescan the Cellar and fsync the state file N times.
        // State is written before receipts so a receipt failure leaves the keg
        // tracked rather than installed but invisible.
        InstalledPackages::update_async(paths, |state| {
            for (step, formula) in &bottle_installs {
                state.add_with_deps(
                    &step.name,
                    &step.version,
                    formula.revision,
                    !step.is_dependency,
                    formula.runtime_deps().to_vec(),
                );
                if let Some(sha) = formula
                    .bottle_for_platform(&platform)
                    .map(|bottle| bottle.sha256.clone())
                {
                    if let Some(pkg) = state.packages.get_mut(&step.name) {
                        pkg.bottle_sha256 = Some(sha);
                    }
                }
            }
        })
        .await?;

        for ((step, formula), result) in bottle_installs.iter().zip(install_results.iter()) {
            let runtime_deps = super::pipeline::runtime_dependencies(db, formula);
            super::pipeline::write_install_receipt(
                &result.install_path,
                formula,
                !step.is_dependency,
                false,
                runtime_deps,
            )?;
            if result.overwritten_files.is_empty() {
                crate::outln!(
                    "  {} {} {} ({} files linked)",
                    style("✓").green(),
                    step.name,
                    step.version,
                    result.linked_files.len()
                );
            } else {
                crate::outln!(
                    "  {} {} {} ({} files linked, {} overwritten)",
                    style("✓").green(),
                    step.name,
                    step.version,
                    result.linked_files.len(),
                    result.overwritten_files.len()
                );
            }
        }
    }

    let build_options = super::pipeline::BuildOptions {
        jobs: args.jobs,
        cc: args.cc.clone(),
        cxx: args.cxx.clone(),
    };

    // Build from source
    if !source_installs.is_empty() {
        crate::outln!("\n{}...", style("Building from source").cyan());

        let mut source_results: Vec<(&InstallStep, &Formula, std::path::PathBuf)> = Vec::new();
        for (step, formula) in &source_installs {
            crate::outln!(
                "  {} {} {} (from source)",
                style("Building").yellow(),
                step.name,
                step.version
            );

            let result = super::pipeline::build_from_source(
                &step.name,
                formula,
                &step.version,
                step.revision,
                paths,
                &build_options,
            )
            .await?;

            let _link_result = link_package(&result.install_path, &paths.prefix, false)?;
            source_results.push((step, formula, result.install_path));
        }

        // One state update for the whole source phase; per-package updates
        // would rescan the Cellar and fsync the state file each time.
        InstalledPackages::update_async(paths, |state| {
            for (step, formula, _) in &source_results {
                state.add_with_deps(
                    &step.name,
                    &step.version,
                    formula.revision,
                    !step.is_dependency,
                    formula.runtime_deps().to_vec(),
                );
            }
        })
        .await?;

        for (step, formula, install_path) in &source_results {
            let runtime_deps = super::pipeline::runtime_dependencies(db, formula);
            super::pipeline::write_install_receipt(
                install_path,
                formula,
                !step.is_dependency,
                true,
                runtime_deps,
            )?;
            crate::outln!("  {} {} {}", style("✓").green(), step.name, step.version);
        }
    }

    // Build from HEAD
    if !head_installs.is_empty() {
        crate::outln!("\n{}...", style("Building from HEAD").cyan());

        let mut head_results: Vec<(&InstallStep, &Formula, std::path::PathBuf, String, String)> =
            Vec::new();
        for (step, formula) in &head_installs {
            crate::outln!("  {} {} (from HEAD)", style("Building").yellow(), step.name);

            let result =
                super::pipeline::build_from_head(&step.name, formula, paths, &build_options)
                    .await?;

            let _link_result = link_package(&result.install_path, &paths.prefix, false)?;
            head_results.push((
                step,
                formula,
                result.install_path,
                result.short_sha,
                result.commit_sha,
            ));
        }

        // One state update for the whole HEAD phase.
        InstalledPackages::update_async(paths, |state| {
            for (step, formula, _, short_sha, commit_sha) in &head_results {
                state.add_head(
                    &step.name,
                    short_sha,
                    commit_sha,
                    !step.is_dependency,
                    formula.runtime_deps().to_vec(),
                );
            }
        })
        .await?;

        for (step, formula, install_path, short_sha, _) in &head_results {
            let runtime_deps = super::pipeline::runtime_dependencies(db, formula);
            super::pipeline::write_install_receipt(
                install_path,
                formula,
                !step.is_dependency,
                true,
                runtime_deps,
            )?;
            crate::outln!("  {} {} {}", style("✓").green(), step.name, short_sha);
        }
    }

    // Cleanup downloaded bottles unless --keep-bottles is specified
    if !args.keep_bottles && !bottle_paths.is_empty() {
        let mut cleaned = 0u64;
        for path in &bottle_paths {
            // One stat call: `metadata` also tells us whether the file exists.
            if let Ok(meta) = std::fs::metadata(path) {
                cleaned += meta.len();
                let _ = std::fs::remove_file(path);
            }
        }
        if cleaned > 0 {
            crate::outln!(
                "  {} Cleaned up {} of downloaded bottles",
                style("✓").dim(),
                format_bytes(cleaned)
            );
        }
    }

    // Check patchelf on Linux and warn if not found
    #[cfg(target_os = "linux")]
    {
        let patchelf_available = std::process::Command::new("patchelf")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

        if !patchelf_available && !bottle_installs.is_empty() {
            crate::outln!();
            crate::outln!(
                "  {} {}",
                style("⚠").yellow().bold(),
                style("patchelf not found - binaries may not run correctly")
                    .yellow()
                    .bold()
            );
            crate::outln!(
                "    {}",
                style("Install patchelf to fix ELF binaries: sudo apt install patchelf").dim()
            );
            crate::outln!(
                "    {}",
                style("Then reinstall packages: stout reinstall <package>").dim()
            );
        }
    }

    installed_count += bottle_installs.len() + source_installs.len() + head_installs.len();
    Ok(installed_count)
}

async fn install_casks(
    args: &Args,
    casks: &[String],
    db: &Database,
    config: &Config,
    paths: &Paths,
) -> Result<usize> {
    crate::outln!(
        "\n{} {} {}...",
        style("Installing").cyan(),
        casks.len(),
        if casks.len() == 1 { "cask" } else { "casks" }
    );

    // Phase 1: resolve cask metadata. The actual transfer happens inside
    // `install_cask`, which downloads the artifact and records every path it
    // created (app bundle, binaries, ... plus zap targets), so only resolve the
    // casks up front and skip a redundant transfer here.
    let downloads = resolve_casks(casks, db, config, paths).await;

    if args.dry_run {
        let mut first_error: Option<(String, anyhow::Error)> = None;
        let mut error_count = 0usize;
        for dl in downloads {
            match dl.error {
                Some(e) => {
                    crate::outln!(
                        "  {} {} - {}",
                        style("✗").red(),
                        style(&dl.token).yellow(),
                        style(&e).dim()
                    );
                    error_count += 1;
                    if first_error.is_none() {
                        first_error = Some((dl.token, e));
                    }
                }
                None => {
                    crate::outln!("  {} {} [dry-run]", style("✓").green(), dl.token);
                }
            }
        }
        if let Some((token, err)) = first_error {
            return Err(err.context(format!(
                "Failed to resolve {} cask(s) (starting with {})",
                error_count, token
            )));
        }
        return Ok(0);
    }

    // Phase 2: Install all casks sequentially (terminal access for sudo, etc.).
    // `install_cask` owns the cask state file: it serialises writers with a
    // `StateLock`, writes atomically, and records the full artifact list so that
    // uninstall and `--zap` can later remove everything that was installed.
    let mut installed_count: usize = 0;
    let mut errors: Vec<(String, anyhow::Error)> = Vec::new();

    for dl in downloads {
        let CaskDownload {
            token,
            cask,
            artifact_type,
            error,
            ..
        } = dl;

        if let Some(e) = error {
            crate::outln!(
                "  {} {} - {}",
                style("✗").red(),
                style(&token).yellow(),
                style(&e).dim()
            );
            errors.push((token, e));
            continue;
        }

        let cask = match cask {
            Some(c) => c,
            None => continue,
        };

        crate::outln!(
            "  {} {} {}",
            style("→").cyan(),
            style(&token).yellow(),
            style(format!("({})", artifact_type.extension())).dim(),
        );
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();

        let install_options = stout_cask::CaskInstallOptions {
            force: args.force,
            no_verify: args.no_verify,
            appdir: args.appdir.as_deref().map(std::path::PathBuf::from),
            dry_run: false,
        };

        match install_one_cask(&cask, paths, &install_options).await {
            CaskInstallOutcome::TimedOut => {
                crate::outln!(
                    "  {} {} - {}",
                    style("✗").red(),
                    style(&token).yellow(),
                    style(format!(
                        "install timed out after {}s",
                        CASK_INSTALL_TIMEOUT_SECS
                    ))
                    .dim()
                );
                errors.push((
                    token,
                    anyhow::anyhow!("install timed out after {}s", CASK_INSTALL_TIMEOUT_SECS),
                ));
            }
            CaskInstallOutcome::Installed(_install_path) => {
                installed_count += 1;
                crate::outln!("  {} {}", style("✓").green(), token);
            }
            CaskInstallOutcome::Failed(e) => {
                crate::outln!(
                    "  {} {} - {}",
                    style("✗").red(),
                    style(&token).yellow(),
                    style(&e).dim()
                );
                errors.push((token, anyhow::Error::new(e).context("install failed")));
            }
        }
    }

    if !errors.is_empty() {
        let count = errors.len();
        let (token, err) = errors.into_iter().next().expect("errors is non-empty");
        return Err(err.context(format!(
            "Failed to install {} cask(s) (starting with {})",
            count, token
        )));
    }

    Ok(installed_count)
}

/// Result of downloading a single cask artifact.
pub(crate) struct CaskDownload {
    pub token: String,
    pub cask: Option<stout_index::Cask>,
    pub artifact_type: stout_cask::ArtifactType,
    pub error: Option<anyhow::Error>,
}

impl CaskDownload {
    /// Build a resolution-failure entry for a token.
    fn failure(token: String, error: anyhow::Error) -> Self {
        Self {
            token,
            cask: None,
            artifact_type: stout_cask::ArtifactType::Dmg,
            error: Some(error),
        }
    }
}

/// Resolve cask metadata needed to install each token, in original order.
///
/// Only metadata is fetched here; the artifact transfer and installation are
/// performed by `install_cask`, which also records every installed artifact so
/// that uninstall/`--zap` can find them.
pub(crate) async fn resolve_casks(
    tokens: &[String],
    db: &Database,
    config: &Config,
    paths: &Paths,
) -> Vec<CaskDownload> {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    use std::sync::Arc;
    use stout_cask;

    let index_base_url = config.index.base_url.clone();
    let security_policy = config.security.to_security_policy();
    let stout_dir = paths.stout_dir.clone();

    // One client/pool/signature verifier for the whole batch instead of one per
    // cask, and bounded concurrency so a large Brewfile cannot open an
    // unbounded number of HTTP requests.
    let sync =
        match IndexSync::with_security_policy(Some(&index_base_url), &stout_dir, security_policy) {
            Ok(sync) => Arc::new(sync),
            Err(e) => {
                let message = format!("failed to create sync: {}", e);
                return tokens
                    .iter()
                    .map(|token| {
                        CaskDownload::failure(token.clone(), anyhow::anyhow!("{}", message))
                    })
                    .collect();
            }
        };
    let semaphore = Arc::new(tokio::sync::Semaphore::new(
        config.install.parallel_downloads.max(1) as usize,
    ));

    let mut futures: FuturesUnordered<_> = tokens
        .iter()
        .enumerate()
        .map(|(idx, token)| {
            let token = token.to_string();
            let sync = Arc::clone(&sync);
            let semaphore = Arc::clone(&semaphore);

            async move {
                let _permit = match semaphore.acquire().await {
                    Ok(permit) => permit,
                    Err(e) => {
                        return (
                            idx,
                            CaskDownload::failure(
                                token,
                                anyhow::anyhow!("cask resolution cancelled: {}", e),
                            ),
                        )
                    }
                };

                // One lookup per token: it provides both the signed hash and
                // the existence check. Do not swallow read errors: `None`
                // would disable the signed-json_hash binding.
                let is_tap_cask = token.matches('/').count() == 2;
                let (expected_hash, exists) = match db.get_cask(&token) {
                    Ok(info) => (
                        Ok(info.as_ref().and_then(|info| info.json_hash.clone())),
                        info.is_some(),
                    ),
                    Err(e) => (Err(e), false),
                };
                let expected_hash = match expected_hash {
                    Ok(hash) => hash,
                    Err(e) => {
                        return (
                            idx,
                            CaskDownload::failure(
                                token,
                                anyhow::Error::new(e).context("database error"),
                            ),
                        )
                    }
                };
                if !is_tap_cask && !exists {
                    return (
                        idx,
                        CaskDownload::failure(
                            token.clone(),
                            stout_index::Error::CaskNotFound(token).into(),
                        ),
                    );
                }

                let cask = match sync
                    .fetch_cask_cached(&token, expected_hash.as_deref())
                    .await
                {
                    Ok(c) => c,
                    Err(e) => {
                        return (
                            idx,
                            CaskDownload::failure(
                                token,
                                anyhow::Error::new(e).context("failed to fetch cask"),
                            ),
                        )
                    }
                };

                let url = match cask.download_url() {
                    Some(u) => u.to_string(),
                    None => {
                        return (
                            idx,
                            CaskDownload::failure(token, anyhow::anyhow!("no download URL")),
                        )
                    }
                };

                let artifact_type = stout_cask::detect_artifact_type_from_cask(&cask, &url);

                (
                    idx,
                    CaskDownload {
                        token,
                        cask: Some(cask),
                        artifact_type,
                        error: None,
                    },
                )
            }
        })
        .collect();

    // Collect results preserving original order
    let mut results: Vec<CaskDownload> = (0..tokens.len())
        .map(|i| {
            CaskDownload::failure(
                tokens[i].clone(),
                anyhow::anyhow!("resolution not completed"),
            )
        })
        .collect();

    while let Some((idx, dl)) = futures.next().await {
        results[idx] = dl;
    }

    results
}
