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

/// A resolved cask whose artifact has been downloaded and verified.
pub(crate) struct CaskInstallItem {
    pub token: String,
    pub prepared: Option<stout_cask::PreparedCaskInstall>,
    pub error: Option<anyhow::Error>,
}

/// Progress reported while a batch of casks is installed.
pub(crate) enum CaskBatchEvent<'a> {
    /// An install actually started. Casks can start in a different order than
    /// they were requested once earlier ones finish.
    Started {
        token: &'a str,
        artifact_type: stout_cask::ArtifactType,
    },
    /// An install finished.
    Finished {
        token: &'a str,
        outcome: &'a CaskInstallOutcome,
    },
}

/// Shared printer for cask batch events plus the counters callers need.
///
/// Install and upgrade both consume [`CaskBatchEvent`]s. Keeping the output
/// (and the timeout/failure messages) here prevents the two commands from
/// drifting apart while each still applies its own bookkeeping.
pub(crate) struct CaskBatchReporter<'a> {
    /// `(old, new)` versions for upgrade-style success output.
    versions: Option<&'a HashMap<String, (String, String)>>,
    /// Number of casks installed successfully.
    pub installed: usize,
    /// Failed casks with the error that will be reported.
    pub errors: Vec<(String, anyhow::Error)>,
}

impl<'a> CaskBatchReporter<'a> {
    pub fn new(versions: Option<&'a HashMap<String, (String, String)>>) -> Self {
        Self {
            versions,
            installed: 0,
            errors: Vec::new(),
        }
    }

    pub fn handle(&mut self, event: CaskBatchEvent<'_>) {
        match event {
            CaskBatchEvent::Started {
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
            CaskBatchEvent::Finished { token, outcome } => match outcome {
                CaskInstallOutcome::Installed(_) => {
                    self.installed += 1;
                    match self.versions.and_then(|versions| versions.get(token)) {
                        Some((old_version, new_version)) => crate::outln!(
                            "  {} {} {} → {}",
                            style("✓").green(),
                            token,
                            style(old_version).dim(),
                            style(new_version).cyan()
                        ),
                        None => crate::outln!("  {} {}", style("✓").green(), token),
                    }
                }
                CaskInstallOutcome::TimedOut => {
                    let err =
                        anyhow::anyhow!("install timed out after {}s", CASK_INSTALL_TIMEOUT_SECS);
                    crate::outln!(
                        "  {} {} - {}",
                        style("✗").red(),
                        style(token).yellow(),
                        style(&err).dim()
                    );
                    self.errors.push((token.to_string(), err));
                }
                CaskInstallOutcome::Failed(e) => {
                    let err = anyhow::anyhow!("install failed: {e}");
                    crate::outln!(
                        "  {} {} - {}",
                        style("✗").red(),
                        style(token).yellow(),
                        style(&err).dim()
                    );
                    self.errors.push((token.to_string(), err));
                }
            },
        }
    }
}

/// Rolls back kegs built during a source/HEAD install if a later step fails.
///
/// Each recorded keg is unlinked and removed from the Cellar on drop unless
/// [`KegRollback::commit`] is called once state has been persisted. Without
/// this, a failed multi-package build leaves earlier packages extracted and
/// linked but absent from `InstalledPackages`.
struct KegRollback {
    kegs: Vec<(std::path::PathBuf, std::path::PathBuf)>,
    armed: bool,
}

impl KegRollback {
    fn new() -> Self {
        Self {
            kegs: Vec::new(),
            armed: true,
        }
    }

    /// Track a keg as soon as it exists, so a subsequent link failure also
    /// removes it.
    fn record(&mut self, install_path: std::path::PathBuf, prefix: &std::path::Path) {
        self.kegs.push((install_path, prefix.to_path_buf()));
    }

    /// Keep the recorded kegs. Consumes the guard so it cannot roll back after
    /// state has been written.
    fn commit(mut self) {
        self.armed = false;
    }
}

impl Drop for KegRollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for (install_path, prefix) in self.kegs.drain(..).rev() {
            if let Err(e) = stout_install::unlink_package(&install_path, &prefix) {
                tracing::warn!(
                    "Failed to unlink {} during rollback: {}",
                    install_path.display(),
                    e
                );
            }
            if let Err(e) = std::fs::remove_dir_all(&install_path) {
                tracing::warn!(
                    "Failed to remove {} during rollback: {}",
                    install_path.display(),
                    e
                );
            }
        }
    }
}

/// Install one prepared cask under the standard timeout.
async fn install_prepared_timed(
    prepared: stout_cask::PreparedCaskInstall,
    paths: &Paths,
) -> CaskInstallOutcome {
    match tokio::time::timeout(
        std::time::Duration::from_secs(CASK_INSTALL_TIMEOUT_SECS),
        stout_cask::install_prepared_cask(prepared, paths),
    )
    .await
    {
        Err(_elapsed) => CaskInstallOutcome::TimedOut,
        Ok(Ok(path)) => CaskInstallOutcome::Installed(path),
        Ok(Err(e)) => CaskInstallOutcome::Failed(e),
    }
}

/// Concurrency used for cask artifact installs.
pub(crate) fn cask_concurrency(config: &Config, jobs: Option<usize>) -> usize {
    jobs.filter(|jobs| *jobs > 0)
        .unwrap_or_else(|| config.install.parallel_installs.max(1) as usize)
        .max(1)
}

/// Concurrency used for cask artifact transfers, which follow the same knob as
/// bottle downloads.
pub(crate) fn cask_download_concurrency(config: &Config) -> usize {
    config.install.parallel_downloads.max(1) as usize
}
use stout_fetch::{BottleSpec, DownloadCache, DownloadClient, ProgressReporter};
use stout_index::{CaskSha256, Database, DependencyType, Formula, FormulaInfo, IndexSync};
use stout_install::{link_package, scan_cellar_package, ParallelInstaller};
use stout_resolve::{DependencyGraph, InstallPlan, InstallStep};
use stout_state::{version_string, Config, InstalledPackages, Paths, TapManager};

use humansize::{format_size, BINARY};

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

    /// Number of parallel jobs for source builds and cask downloads/installs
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
                revision: formula.revision,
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
                    None,
                    None,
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
                    state.set_version_scheme(formula_name, formula.version_scheme);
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
        let mut graph = DependencyGraph::build_from_db(db, &formula_refs, false)?;
        add_cdn_dependencies(&mut graph, db, &cdn_formula_info)?;
        graph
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
                    version_scheme: f.version_scheme,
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
                    version_scheme: f.version_scheme,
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

            // Refresh, reopen, and re-fetch — the cached JSON may also be
            // stale. Use the hash from the freshly signed index so a hostile
            // mirror cannot substitute `bottle.url`/`bottle.sha256`.
            let (fresh_db, fresh_formula) =
                super::pipeline::refresh_and_refetch_formula(&step.name, config, paths, &sync)
                    .await?;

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

    // Download and extract bottles in one pipeline: extraction starts as
    // soon as each transfer completes instead of waiting for every download.
    let mut bottle_paths = Vec::new();
    let mut extracted: Vec<anyhow::Result<super::pipeline::ExtractedBottle>> = Vec::new();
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
        let installer = ParallelInstaller::new();

        extracted = super::pipeline::download_and_extract_bottles(
            &client,
            bottle_specs,
            &installer,
            &paths.cellar,
            &paths.prefix,
            progress,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await;

        for result in &extracted {
            if let Ok(bottle) = result {
                bottle_paths.push(bottle.bottle_path.clone());
            }
        }
    }

    // Install bottles (in parallel)
    if !bottle_installs.is_empty() {
        crate::outln!(
            "\n{} (parallel)...",
            style("Extracting and linking bottles").cyan()
        );

        let installer = ParallelInstaller::new();

        // Extraction already happened while downloads were in flight. Install
        // is all-or-nothing: on any failure drop every pending extraction
        // (rolling its keg back) and report the first error in input order.
        let mut pendings = Vec::with_capacity(extracted.len());
        let mut first_error: Option<anyhow::Error> = None;
        for result in extracted {
            match result {
                Ok(bottle) => pendings.push(bottle),
                Err(e) => {
                    if first_error.is_none() {
                        first_error = Some(e);
                    } else {
                        tracing::debug!("Additional bottle failure: {}", e);
                    }
                }
            }
        }
        if let Some(error) = first_error {
            drop(pendings);
            return Err(error).context("Parallel installation failed");
        }

        let link_infos: Vec<stout_install::LinkInfo> = pendings
            .iter()
            .zip(bottle_installs.iter())
            .map(|(bottle, (step, _))| stout_install::LinkInfo {
                name: step.name.clone(),
                install_path: bottle.pending.path().to_path_buf(),
            })
            .collect();

        let linked = match installer.link_packages(link_infos, &paths.prefix).await {
            Ok(linked) => linked,
            Err(e) => {
                // `link_packages` already unlinked whatever it linked; dropping
                // the pending extractions rolls the kegs back.
                drop(pendings);
                return Err(e).context("Parallel installation failed");
            }
        };

        let mut install_results = Vec::with_capacity(pendings.len());
        let mut receipt_manifests = Vec::with_capacity(pendings.len());
        for ((bottle, (step, _)), (_, link_result)) in
            pendings.into_iter().zip(bottle_installs.iter()).zip(linked)
        {
            let install_path = bottle.pending.path().to_path_buf();
            let relocation = bottle.pending.relocation().clone();
            receipt_manifests.push(bottle.manifest);
            bottle.pending.commit();
            install_results.push(stout_install::PackageInstallResult {
                name: step.name.clone(),
                install_path,
                linked_files: link_result.linked,
                overwritten_files: link_result.overwritten,
                relocation,
            });
        }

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
                state.set_version_scheme(&step.name, formula.version_scheme);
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

        for (index, ((step, formula), result)) in bottle_installs
            .iter()
            .zip(install_results.iter())
            .enumerate()
        {
            super::pipeline::record_install(
                db,
                &result.install_path,
                formula,
                !step.is_dependency,
                false,
                Some(&result.relocation),
                receipt_manifests
                    .get(index)
                    .and_then(|manifest| manifest.as_ref()),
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
        let mut rollback = KegRollback::new();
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

            // Track the keg before linking so a link failure removes it too.
            rollback.record(result.install_path.clone(), &paths.prefix);
            let _link_result = link_package(&result.install_path, &paths.prefix, false)?;
            source_results.push((step, formula, result.install_path));
        }

        // Write receipts before persisting state: a failure here rolls the
        // whole phase back instead of leaving untracked kegs behind.
        for (step, formula, install_path) in &source_results {
            super::pipeline::record_install(
                db,
                install_path,
                formula,
                !step.is_dependency,
                true,
                None,
                None,
            )?;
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
                state.set_version_scheme(&step.name, formula.version_scheme);
            }
        })
        .await?;

        // State is durable; keep the kegs.
        rollback.commit();

        for (step, _, _) in &source_results {
            crate::outln!("  {} {} {}", style("✓").green(), step.name, step.version);
        }
    }

    // Build from HEAD
    if !head_installs.is_empty() {
        crate::outln!("\n{}...", style("Building from HEAD").cyan());

        let mut head_results: Vec<(&InstallStep, &Formula, std::path::PathBuf, String, String)> =
            Vec::new();
        let mut rollback = KegRollback::new();
        for (step, formula) in &head_installs {
            crate::outln!("  {} {} (from HEAD)", style("Building").yellow(), step.name);

            let result =
                super::pipeline::build_from_head(&step.name, formula, paths, &build_options)
                    .await?;

            // Track the keg before linking so a link failure removes it too.
            rollback.record(result.install_path.clone(), &paths.prefix);
            let _link_result = link_package(&result.install_path, &paths.prefix, false)?;
            head_results.push((
                step,
                formula,
                result.install_path,
                result.short_sha,
                result.commit_sha,
            ));
        }

        // Write receipts before persisting state so a failure rolls back.
        for (step, formula, install_path, _, _) in &head_results {
            super::pipeline::record_install(
                db,
                install_path,
                formula,
                !step.is_dependency,
                true,
                None,
                None,
            )?;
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

        // State is durable; keep the kegs.
        rollback.commit();

        for (step, _, _, short_sha, _) in &head_results {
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
                format_size(cleaned, BINARY)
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

    // Phase 1: resolve cask metadata. The actual transfer happens in phase 2,
    // so only resolve the casks up front and skip a redundant transfer here.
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

    let install_options = stout_cask::CaskInstallOptions {
        force: args.force,
        no_verify: args.no_verify,
        appdir: args.appdir.as_deref().map(std::path::PathBuf::from),
        dry_run: false,
    };
    let concurrency = cask_concurrency(config, args.jobs);

    // Phase 2: download and verify every artifact concurrently.
    let to_download = downloads.iter().filter(|dl| dl.error.is_none()).count();
    if to_download > 0 {
        crate::outln!(
            "\n{} {} cask artifact{}...",
            style("Downloading").cyan(),
            to_download,
            if to_download == 1 { "" } else { "s" }
        );
    }
    let prepared = prepare_casks(
        downloads,
        paths,
        &install_options,
        cask_download_concurrency(config),
    )
    .await;

    let mut errors: Vec<(String, anyhow::Error)> = Vec::new();
    let mut ready = Vec::new();
    for item in prepared {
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
                    style(&e).dim()
                );
                errors.push((item.token, e));
            }
        }
    }

    // Phase 3: install the artifacts concurrently. `install_prepared_cask`
    // owns the cask state file: it serialises writers with a `StateLock`,
    // writes atomically, and records the full artifact list so that uninstall
    // and `--zap` can later remove everything that was installed.
    let mut reporter = CaskBatchReporter::new(None);
    install_casks_concurrently(ready, paths, concurrency, |event| reporter.handle(event)).await;
    let installed_count = reporter.installed;
    errors.extend(reporter.errors);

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
    pub error: Option<anyhow::Error>,
}

impl CaskDownload {
    /// Build a resolution-failure entry for a token.
    fn failure(token: String, error: anyhow::Error) -> Self {
        Self {
            token,
            cask: None,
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

                let mut cask =
                    match super::mirror_bundle::fetch_cask(&sync, &token, expected_hash.as_deref())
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

                // An offline bundle ships the artifact itself. Point the
                // installer at the bundled file and its checksum; the arch
                // specific upstream URLs must not win over it.
                if let Some((url, sha256)) = super::mirror_bundle::cask_artifact(&token) {
                    cask.url = Some(url);
                    cask.url_specs.clear();
                    cask.sha256 = CaskSha256::Hash(sha256);
                }

                if cask.download_url().is_none() {
                    return (
                        idx,
                        CaskDownload::failure(token, anyhow::anyhow!("no download URL")),
                    );
                }

                (
                    idx,
                    CaskDownload {
                        token,
                        cask: Some(cask),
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

/// Download and verify the artifact for every resolved cask, preserving the
/// original order of `downloads`.
///
/// Transfers run concurrently (bounded by `concurrency`); nothing is installed
/// here. Failures are returned per cask so one bad cask does not abort the
/// batch.
pub(crate) async fn prepare_casks(
    downloads: Vec<CaskDownload>,
    paths: &Paths,
    options: &stout_cask::CaskInstallOptions,
    concurrency: usize,
) -> Vec<CaskInstallItem> {
    use futures_util::stream::{FuturesUnordered, StreamExt};

    let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency.max(1)));
    // One reporter for the whole batch: concurrent transfers drawn by separate
    // reporter groups would fight over the terminal.
    let progress = stout_fetch::ProgressReporter::new();
    let mut results: Vec<Option<CaskInstallItem>> = (0..downloads.len()).map(|_| None).collect();

    let mut futures: FuturesUnordered<_> = downloads
        .into_iter()
        .enumerate()
        .map(|(idx, dl)| {
            let semaphore = Arc::clone(&semaphore);
            let options = options.clone();
            let progress = &progress;

            async move {
                let CaskDownload {
                    token, cask, error, ..
                } = dl;

                if let Some(error) = error {
                    return (
                        idx,
                        CaskInstallItem {
                            token,
                            prepared: None,
                            error: Some(error),
                        },
                    );
                }

                let Some(cask) = cask else {
                    return (
                        idx,
                        CaskInstallItem {
                            token,
                            prepared: None,
                            error: Some(anyhow::anyhow!("cask metadata missing")),
                        },
                    );
                };

                let _permit = match semaphore.acquire().await {
                    Ok(permit) => permit,
                    Err(e) => {
                        return (
                            idx,
                            CaskInstallItem {
                                token,
                                prepared: None,
                                error: Some(anyhow::anyhow!("cask download cancelled: {}", e)),
                            },
                        )
                    }
                };

                match stout_cask::prepare_cask_install_with_progress(
                    &cask,
                    paths,
                    &options,
                    Some(progress),
                )
                .await
                {
                    Ok(prepared) => (
                        idx,
                        CaskInstallItem {
                            token,
                            prepared: Some(prepared),
                            error: None,
                        },
                    ),
                    Err(e) => (
                        idx,
                        CaskInstallItem {
                            token,
                            prepared: None,
                            error: Some(anyhow::Error::new(e)),
                        },
                    ),
                }
            }
        })
        .collect();

    while let Some((idx, item)) = futures.next().await {
        results[idx] = Some(item);
    }

    results
        .into_iter()
        .map(|item| item.expect("every cask preparation records a result"))
        .collect()
}

/// Flush the "starting" line before an install that may prompt on the
/// terminal (PKG sudo prompt, DMG license agreement).
fn flush_progress() {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}

/// Install prepared casks concurrently, returning results in input order.
///
/// Two safeguards keep concurrent installs from corrupting each other:
/// - installs whose expected destination paths overlap never run at the same
///   time (two casks providing the same `.app` or binary);
/// - installs that need the terminal (PKG sudo prompts, SLA-licensed DMGs) run
///   one at a time, after the concurrent batch, because two prompts cannot
///   share a terminal.
pub(crate) async fn install_casks_concurrently<F>(
    items: Vec<stout_cask::PreparedCaskInstall>,
    paths: &Paths,
    concurrency: usize,
    mut on_event: F,
) -> Vec<(String, CaskInstallOutcome)>
where
    F: for<'a> FnMut(CaskBatchEvent<'a>),
{
    use futures_util::stream::{FuturesUnordered, StreamExt};

    let concurrency = concurrency.max(1);
    let tokens: Vec<String> = items.iter().map(|item| item.token().to_string()).collect();
    let artifact_types: Vec<stout_cask::ArtifactType> =
        items.iter().map(|item| item.artifact_type).collect();
    let destinations: Vec<HashSet<std::path::PathBuf>> = items
        .iter()
        .map(|item| item.destinations().iter().cloned().collect())
        .collect();
    let requires_terminal: Vec<bool> = items.iter().map(|item| item.requires_terminal()).collect();

    let mut slots: Vec<Option<stout_cask::PreparedCaskInstall>> =
        items.into_iter().map(Some).collect();
    let mut outcomes: Vec<Option<CaskInstallOutcome>> = (0..slots.len()).map(|_| None).collect();

    let mut queued: std::collections::VecDeque<usize> = (0..slots.len())
        .filter(|&idx| !requires_terminal[idx])
        .collect();
    let serial: Vec<usize> = (0..slots.len())
        .filter(|&idx| requires_terminal[idx])
        .collect();

    let mut running = FuturesUnordered::new();
    let mut active: Vec<usize> = Vec::new();

    while !queued.is_empty() || !running.is_empty() {
        // Start as many queued installs as the limit and destination
        // conflicts allow.
        let mut i = 0;
        while running.len() < concurrency && i < queued.len() {
            let idx = queued[i];
            let conflict = active
                .iter()
                .any(|&other| !destinations[other].is_disjoint(&destinations[idx]));
            if conflict {
                i += 1;
                continue;
            }
            queued.remove(i);
            active.push(idx);
            on_event(CaskBatchEvent::Started {
                token: &tokens[idx],
                artifact_type: artifact_types[idx],
            });
            flush_progress();
            let item = slots[idx].take().expect("queued install is still pending");
            running.push(async move { (idx, install_prepared_timed(item, paths).await) });
        }

        match running.next().await {
            Some((idx, outcome)) => {
                active.retain(|&other| other != idx);
                on_event(CaskBatchEvent::Finished {
                    token: &tokens[idx],
                    outcome: &outcome,
                });
                outcomes[idx] = Some(outcome);
            }
            // The start loop above always makes progress while the queue is
            // non-empty, so an empty `running` means everything is done.
            None => break,
        }
    }

    for idx in serial {
        on_event(CaskBatchEvent::Started {
            token: &tokens[idx],
            artifact_type: artifact_types[idx],
        });
        flush_progress();
        let item = slots[idx].take().expect("serial install is still pending");
        let outcome = install_prepared_timed(item, paths).await;
        on_event(CaskBatchEvent::Finished {
            token: &tokens[idx],
            outcome: &outcome,
        });
        outcomes[idx] = Some(outcome);
    }

    tokens
        .into_iter()
        .zip(outcomes)
        .map(|(token, outcome)| (token, outcome.expect("every install records an outcome")))
        .collect()
}

/// Add dependency edges for formulas that came from the CDN/API fallback.
///
/// `DependencyGraph::build_from_db` reads the `dependencies` table, which has no
/// rows for a formula that is absent from the local DB, so CDN-fetched roots
/// arrived with no edges and installed without their runtime dependencies.
/// Add their declared runtime/recommended deps and expand any of those that do
/// exist in the DB, mirroring `build_from_db`'s traversal.
fn add_cdn_dependencies(
    graph: &mut DependencyGraph,
    db: &Database,
    cdn: &HashMap<String, Formula>,
) -> Result<()> {
    let mut expanded: HashSet<String> = graph.nodes().cloned().collect();
    let mut queue: Vec<String> = Vec::new();

    for (name, formula) in cdn {
        for dep in formula
            .dependencies
            .runtime
            .iter()
            .chain(&formula.dependencies.recommended)
        {
            graph.add_edge(name, dep);
            queue.push(dep.clone());
        }
    }

    while let Some(dep) = queue.pop() {
        // `expanded` was snapshotted before the CDN edges above, so a freshly
        // added dependency is expanded here even though `add_edge` also made it
        // a graph node.
        if !expanded.insert(dep.clone()) {
            continue;
        }
        for edge in db.get_dependencies(&dep)? {
            if matches!(
                edge.dep_type,
                DependencyType::Runtime | DependencyType::Recommended
            ) {
                graph.add_edge(&dep, &edge.name);
                queue.push(edge.name);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod cask_tests {
    use super::*;
    use stout_index::{Cask, CaskArtifact, CaskDependsOn, CaskSha256};

    fn cask(token: &str, app: &str) -> Cask {
        Cask {
            token: token.to_string(),
            name: vec![app.to_string()],
            version: "1.0".to_string(),
            desc: None,
            homepage: None,
            tap: String::new(),
            url: Some(format!("https://example.invalid/{app}.dmg")),
            sha256: CaskSha256::default(),
            artifacts: vec![CaskArtifact {
                artifact_type: "app".to_string(),
                source: Some(format!("{app}.app")),
                stanza: None,
            }],
            depends_on: CaskDependsOn::default(),
            caveats: None,
            auto_updates: false,
            deprecated: false,
            disabled: false,
            container: None,
            url_specs: HashMap::new(),
        }
    }

    /// A prepared item whose install is a no-op (dry run) but whose
    /// destinations and terminal requirement are what the scheduler sees.
    fn prepared(
        token: &str,
        app: &str,
        destinations: Vec<std::path::PathBuf>,
        requires_terminal: bool,
    ) -> stout_cask::PreparedCaskInstall {
        stout_cask::PreparedCaskInstall {
            cask: cask(token, app),
            options: stout_cask::CaskInstallOptions {
                dry_run: true,
                ..Default::default()
            },
            artifact_path: std::path::PathBuf::from("/Applications"),
            artifact_type: stout_cask::ArtifactType::Dmg,
            destinations,
            requires_terminal,
        }
    }

    fn record(events: &mut Vec<String>) -> impl for<'a> FnMut(CaskBatchEvent<'a>) + '_ {
        move |event| match event {
            CaskBatchEvent::Started { token, .. } => events.push(format!("start:{token}")),
            CaskBatchEvent::Finished { token, .. } => events.push(format!("finish:{token}")),
        }
    }

    fn paths(tmp: &tempfile::TempDir) -> Paths {
        Paths::new(tmp.path().join("stout"), tmp.path().join("prefix"))
    }

    #[tokio::test]
    async fn casks_install_concurrently_and_keep_input_order() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths(&tmp);
        let items = vec![
            prepared(
                "a",
                "A",
                vec![std::path::PathBuf::from("/Applications/A.app")],
                false,
            ),
            prepared(
                "b",
                "B",
                vec![std::path::PathBuf::from("/Applications/B.app")],
                false,
            ),
            prepared(
                "c",
                "C",
                vec![std::path::PathBuf::from("/Applications/C.app")],
                false,
            ),
        ];

        let mut events = Vec::new();
        let outcomes = install_casks_concurrently(items, &paths, 3, record(&mut events)).await;

        // Results stay in input order regardless of completion order.
        let tokens: Vec<&str> = outcomes.iter().map(|(token, _)| token.as_str()).collect();
        assert_eq!(tokens, vec!["a", "b", "c"]);
        assert!(outcomes
            .iter()
            .all(|(_, outcome)| matches!(outcome, CaskInstallOutcome::Installed(_))));

        // Every cask started before any of them finished.
        assert!(events[0].starts_with("start:"));
        assert!(events[1].starts_with("start:"));
        assert!(events[2].starts_with("start:"));
    }

    #[tokio::test]
    async fn conflicting_destinations_never_install_concurrently() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths(&tmp);
        let shared = vec![std::path::PathBuf::from("/Applications/Same.app")];
        let items = vec![
            prepared("a", "Same", shared.clone(), false),
            prepared("b", "Same", shared, false),
        ];

        let mut events = Vec::new();
        let outcomes = install_casks_concurrently(items, &paths, 2, record(&mut events)).await;

        assert_eq!(events, vec!["start:a", "finish:a", "start:b", "finish:b"]);
        assert_eq!(outcomes.len(), 2);
    }

    #[tokio::test]
    async fn terminal_installs_run_alone_after_the_batch() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths(&tmp);
        let items = vec![
            prepared(
                "a",
                "A",
                vec![std::path::PathBuf::from("/Applications/A.app")],
                false,
            ),
            prepared(
                "b",
                "B",
                vec![std::path::PathBuf::from("/Applications/B.app")],
                true,
            ),
            prepared(
                "c",
                "C",
                vec![std::path::PathBuf::from("/Applications/C.app")],
                false,
            ),
        ];

        let mut events = Vec::new();
        let outcomes = install_casks_concurrently(items, &paths, 3, record(&mut events)).await;

        assert_eq!(outcomes.len(), 3);
        // The terminal install starts last, after the concurrent batch is done.
        assert_eq!(events.last().map(String::as_str), Some("finish:b"));
        let started: Vec<&String> = events
            .iter()
            .filter(|event| event.starts_with("start:"))
            .collect();
        assert_eq!(started.last().map(|event| event.as_str()), Some("start:b"));
        let first_b_start = events.iter().position(|event| event == "start:b").unwrap();
        assert!(events[..first_b_start]
            .iter()
            .all(|event| event != "start:b"));
        assert_eq!(
            events[..first_b_start]
                .iter()
                .filter(|event| event.starts_with("finish:"))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn prepare_casks_preserves_order_and_reports_resolution_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths(&tmp);
        let options = stout_cask::CaskInstallOptions {
            dry_run: true,
            ..Default::default()
        };
        let downloads = vec![
            CaskDownload {
                token: "ok".to_string(),
                cask: Some(cask("ok", "Ok")),
                error: None,
            },
            CaskDownload::failure("broken".to_string(), anyhow::anyhow!("resolution failed")),
        ];

        let prepared = prepare_casks(downloads, &paths, &options, 2).await;

        assert_eq!(prepared.len(), 2);
        assert_eq!(prepared[0].token, "ok");
        assert!(prepared[0].prepared.is_some());
        assert_eq!(prepared[1].token, "broken");
        assert!(prepared[1].prepared.is_none());
        assert!(prepared[1]
            .error
            .as_ref()
            .is_some_and(|error| error.to_string().contains("resolution failed")));
    }
}
