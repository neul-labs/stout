//! Mirror command - create and serve offline mirrors

use anyhow::{bail, Context, Result};
use clap::{Args as ClapArgs, Subcommand};
use console::style;
use humansize::{format_size, BINARY};
use std::path::{Path, PathBuf};
use stout_index::Database;
use stout_mirror::{create_mirror, detect_platform, MirrorConfig, MirrorManifest};
#[cfg(feature = "serve")]
use stout_mirror::{serve_mirror, ServeConfig};
use stout_state::Paths;

/// Verify SHA256 checksum of a file
fn verify_file_checksum(path: &Path, expected: &str) -> Result<()> {
    let actual = stout_util::sha256_file(path)?;

    if actual == expected {
        Ok(())
    } else {
        bail!("expected {}, got {}", expected, actual)
    }
}

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: MirrorCommand,
}

#[derive(Subcommand)]
pub enum MirrorCommand {
    /// Create a new mirror with specified packages
    Create {
        /// Output directory for the mirror
        output: PathBuf,

        /// Packages to include
        #[arg(required_unless_present_any = [
            "all_installed",
            "brewfile",
            "casks",
            "linux_apps"
        ])]
        packages: Vec<String>,

        /// Include all installed packages
        #[arg(long)]
        all_installed: bool,

        /// Create from Brewfile
        #[arg(long = "from-brewfile")]
        brewfile: Option<PathBuf>,

        /// Casks to include
        #[arg(long = "cask")]
        casks: Vec<String>,

        /// Linux apps to include
        #[arg(long = "linux-app")]
        linux_apps: Vec<String>,

        /// Platforms to include (default: current platform)
        #[arg(long)]
        platforms: Vec<String>,

        /// Include all platforms (warning: large download)
        #[arg(long)]
        all_platforms: bool,

        /// Skip dependency resolution
        #[arg(long)]
        no_deps: bool,

        /// Show what would be downloaded without actually downloading
        #[arg(long)]
        dry_run: bool,
    },

    /// Serve a mirror via HTTP
    Serve {
        /// Path to the mirror directory
        path: PathBuf,

        /// Port to listen on
        #[arg(long, short, default_value = "8080")]
        port: u16,

        /// Address to bind to (defaults to loopback; opt in to wider exposure)
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,

        /// Enable access logging
        #[arg(long)]
        log_access: bool,
    },

    /// Show information about a mirror
    Info {
        /// Path to the mirror directory
        path: PathBuf,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Check for outdated packages in mirror
    Outdated {
        /// Path to the mirror directory
        path: PathBuf,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Update packages in an existing mirror
    Update {
        /// Path to the mirror directory
        path: PathBuf,

        /// Specific packages to update (default: all)
        packages: Vec<String>,

        /// Update from Brewfile
        #[arg(long = "from-brewfile")]
        brewfile: Option<PathBuf>,

        /// Show what would be updated without actually updating
        #[arg(long)]
        dry_run: bool,
    },

    /// Remove old versions from mirror
    Prune {
        /// Path to the mirror directory
        path: PathBuf,

        /// Number of versions to keep per package
        #[arg(long, default_value = "1")]
        keep: usize,

        /// Show what would be removed without removing
        #[arg(long)]
        dry_run: bool,
    },

    /// Verify mirror integrity
    Verify {
        /// Path to the mirror directory
        path: PathBuf,

        /// Specific packages to verify (default: all)
        packages: Vec<String>,
    },
}

pub async fn run(args: Args) -> Result<()> {
    match args.command {
        MirrorCommand::Create {
            output,
            packages,
            all_installed,
            brewfile,
            casks,
            linux_apps,
            platforms,
            all_platforms,
            no_deps,
            dry_run,
        } => {
            run_create(
                output,
                packages,
                all_installed,
                brewfile,
                casks,
                linux_apps,
                platforms,
                all_platforms,
                no_deps,
                dry_run,
            )
            .await
        }

        MirrorCommand::Serve {
            path,
            port,
            bind,
            log_access,
        } => run_serve(path, port, bind, log_access).await,

        MirrorCommand::Info { path, json } => run_info(path, json).await,

        MirrorCommand::Outdated { path, json } => run_outdated(path, json).await,

        MirrorCommand::Update {
            path,
            packages,
            brewfile,
            dry_run,
        } => run_update(path, packages, brewfile, dry_run).await,

        MirrorCommand::Prune {
            path,
            keep,
            dry_run,
        } => run_prune(path, keep, dry_run).await,

        MirrorCommand::Verify { path, packages } => run_verify(path, packages).await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_create(
    output: PathBuf,
    packages: Vec<String>,
    all_installed: bool,
    brewfile: Option<PathBuf>,
    casks: Vec<String>,
    linux_apps: Vec<String>,
    platforms: Vec<String>,
    all_platforms: bool,
    no_deps: bool,
    dry_run: bool,
) -> Result<()> {
    let paths = Paths::default();
    let db = Database::open(paths.index_db())?;

    // Collect packages
    let mut pkgs = packages;

    if all_installed {
        let installed = stout_state::InstalledPackages::load(&paths)?;
        for name in installed.names() {
            pkgs.push(name.clone());
        }
    }

    if pkgs.is_empty() && casks.is_empty() && linux_apps.is_empty() {
        bail!("No packages specified. Use --all-installed or provide package names.");
    }

    // Determine platforms
    let target_platforms = if all_platforms {
        // Homebrew no longer ships macOS bottles for Intel (x86_64), so only
        // Apple Silicon macOS tags plus Intel/ARM Linux tags are listed.
        vec![
            "arm64_golden_gate".to_string(),
            "arm64_tahoe".to_string(),
            "arm64_sequoia".to_string(),
            "arm64_sonoma".to_string(),
            "x86_64_linux".to_string(),
            "arm64_linux".to_string(),
        ]
    } else if platforms.is_empty() {
        vec![detect_platform()]
    } else {
        platforms
    };

    crate::outln!(
        "\n{} mirror at {}\n",
        style("Creating").cyan().bold(),
        output.display()
    );

    if dry_run {
        crate::outln!("{}", style("DRY RUN - no files will be written").yellow());
    }

    crate::outln!("  Formulas: {}", pkgs.len());
    crate::outln!("  Casks: {}", casks.len());
    crate::outln!("  Linux apps: {}", linux_apps.len());
    crate::outln!("  Platforms: {:?}", target_platforms);
    crate::outln!("  Include deps: {}", !no_deps);
    crate::outln!();

    if dry_run {
        // Show what would be included
        crate::outln!("{}", style("Would include:").bold());
        for pkg in &pkgs {
            crate::outln!("  - {}", pkg);
        }
        return Ok(());
    }

    let config = MirrorConfig {
        output,
        packages: pkgs,
        casks,
        linux_apps,
        platforms: target_platforms,
        include_deps: !no_deps,
        brewfile,
    };

    let manifest = create_mirror(config, &db).await?;

    crate::outln!();
    crate::outln!("{}", style("Mirror created successfully!").green().bold());
    crate::outln!("  {} formulas", manifest.formulas.count);
    crate::outln!("  {} total size", format_size(manifest.total_size, BINARY));

    Ok(())
}

async fn run_serve(path: PathBuf, port: u16, bind: String, log_access: bool) -> Result<()> {
    if !path.exists() {
        bail!("Mirror directory not found: {}", path.display());
    }

    let manifest_path = path.join("manifest.json");
    if !manifest_path.exists() {
        bail!(
            "Invalid mirror: missing manifest.json at {}",
            path.display()
        );
    }

    crate::outln!(
        "\n{} mirror from {}\n",
        style("Serving").cyan().bold(),
        path.display()
    );

    #[cfg(feature = "serve")]
    {
        let config = ServeConfig {
            mirror_path: path,
            port,
            bind,
            log_access,
        };
        serve_mirror(config).await?;
        Ok(())
    }

    #[cfg(not(feature = "serve"))]
    {
        let _ = (path, port, bind, log_access);
        bail!("this stout build was compiled without the `serve` feature")
    }
}

async fn run_info(path: PathBuf, json: bool) -> Result<()> {
    let manifest_path = path.join("manifest.json");
    if !manifest_path.exists() {
        bail!("Invalid mirror: missing manifest.json");
    }

    let manifest = MirrorManifest::load(&manifest_path)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&manifest)?);
    } else {
        crate::outln!("\n{} Information\n", style("Mirror").cyan().bold());
        crate::outln!("  Version: {}", manifest.version);
        crate::outln!("  Created: {}", manifest.created_at);
        crate::outln!("  stout version: {}", manifest.stout_version);
        crate::outln!();
        crate::outln!("  Formulas: {}", manifest.formulas.count);
        crate::outln!("  Casks: {}", manifest.casks.count);
        crate::outln!("  Linux apps: {}", manifest.linux_apps.count);
        crate::outln!();
        crate::outln!("  Platforms: {:?}", manifest.platforms);
        crate::outln!("  Total size: {}", format_size(manifest.total_size, BINARY));
        crate::outln!();
    }

    Ok(())
}

async fn run_outdated(path: PathBuf, json: bool) -> Result<()> {
    let manifest_path = path.join("manifest.json");
    if !manifest_path.exists() {
        bail!("Invalid mirror: missing manifest.json");
    }

    let manifest = MirrorManifest::load(&manifest_path)?;
    let paths = Paths::default();
    let db = Database::open(paths.index_db())?;

    crate::outln!(
        "\n{} for outdated packages in mirror...\n",
        style("Checking").cyan().bold()
    );

    let mut outdated = Vec::new();

    for (name, info) in &manifest.formulas.packages {
        if let Ok(Some(formula)) = db.get_formula(name) {
            if formula.version != info.version {
                outdated.push((name.clone(), info.version.clone(), formula.version.clone()));
            }
        }
    }

    if json {
        let output: Vec<_> = outdated
            .iter()
            .map(|(name, mirror_ver, latest_ver)| {
                serde_json::json!({
                    "name": name,
                    "mirror_version": mirror_ver,
                    "latest_version": latest_ver
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else if outdated.is_empty() {
        crate::outln!("{}", style("All packages are up to date!").green());
    } else {
        crate::outln!("{} packages outdated:\n", outdated.len());
        for (name, mirror_ver, latest_ver) in &outdated {
            crate::outln!(
                "  {} {} -> {}",
                style(name).white().bold(),
                style(mirror_ver).red(),
                style(latest_ver).green()
            );
        }
        crate::outln!();
        crate::outln!(
            "Run '{}' to update",
            style(format!("stout mirror update {}", path.display())).cyan()
        );
    }

    Ok(())
}

async fn run_update(
    path: PathBuf,
    packages: Vec<String>,
    _brewfile: Option<PathBuf>,
    dry_run: bool,
) -> Result<()> {
    let manifest_path = path.join("manifest.json");
    if !manifest_path.exists() {
        bail!("Invalid mirror: missing manifest.json");
    }

    let manifest = MirrorManifest::load(&manifest_path)?;

    crate::outln!(
        "\n{} mirror at {}\n",
        style("Updating").cyan().bold(),
        path.display()
    );

    if dry_run {
        crate::outln!("{}", style("DRY RUN - no files will be modified").yellow());
    }

    // Load the index to check for updates
    let paths = Paths::default();
    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;

    if !db.is_initialized()? {
        bail!("Index not initialized. Run 'stout update' first.");
    }

    // Determine which packages to update
    let packages_to_update: Vec<String> = if packages.is_empty() {
        manifest.formulas.packages.keys().cloned().collect()
    } else {
        packages.clone()
    };

    let mut changed: Vec<String> = Vec::new();
    let mut skipped = 0;

    for name in &packages_to_update {
        if let Some(current_info) = manifest.formulas.packages.get(name) {
            match db.get_formula(name)? {
                Some(latest) => {
                    if latest.version != current_info.version
                        || latest.revision != current_info.revision
                    {
                        crate::outln!(
                            "  {} {} -> {}",
                            style(name).white().bold(),
                            style(&current_info.version).red(),
                            style(&latest.version).green()
                        );
                        changed.push(name.clone());
                    } else {
                        crate::output::detail(format!("  {} is up to date", name));
                        skipped += 1;
                    }
                }
                None => {
                    crate::outln!(
                        "  {} {} (removed from upstream)",
                        style(name).white().bold(),
                        current_info.version
                    );
                    skipped += 1;
                }
            }
        } else if packages.is_empty() {
            continue;
        } else {
            bail!("Package {} not found in mirror", name);
        }
    }

    if dry_run {
        crate::outln!();
        crate::outln!(
            "{} Would update {} packages, skip {}",
            style("DRY RUN:").yellow(),
            changed.len(),
            skipped
        );
        return Ok(());
    }

    if changed.is_empty() {
        crate::outln!();
        crate::outln!(
            "{} {} packages updated, {} skipped (nothing to do)",
            style("✓").green(),
            0,
            skipped
        );
        return Ok(());
    }

    // Re-download the changed packages via stout-mirror into a staging
    // directory, then merge the new files and manifest entries into the
    // existing mirror and persist the manifest atomically.
    let platforms = if manifest.platforms.is_empty() {
        vec![detect_platform()]
    } else {
        manifest.platforms.clone()
    };

    let staging = path.join(".stout-update-staging");
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }

    let config = MirrorConfig {
        output: staging.clone(),
        packages: changed.clone(),
        casks: Vec::new(),
        linux_apps: Vec::new(),
        platforms,
        include_deps: false,
        brewfile: None,
    };

    let staged = create_mirror(config, &db).await?;

    // Collect the staged entries and merge them into a freshly loaded
    // manifest under the lock: another `stout mirror update` may have added
    // packages while this one was downloading.
    let mut new_entries: Vec<(String, stout_mirror::PackageInfo)> = Vec::new();
    for name in &changed {
        let Some(info) = staged.formulas.packages.get(name).cloned() else {
            crate::output::warn(format!("Could not stage an update for '{}'", name));
            continue;
        };

        // Copy the formula JSON and any bottles into the real mirror. The
        // relative paths are deterministic and match the staged layout.
        copy_mirror_file(&staging, &path, &info.json_path)?;
        for bottle in info.bottles.values() {
            copy_mirror_file(&staging, &path, &bottle.path)?;
        }

        new_entries.push((name.clone(), info));
    }

    // Clean up staging regardless of merge outcome.
    let _ = std::fs::remove_dir_all(&staging);

    let _lock = stout_state::StateLock::acquire(&manifest_path)?;
    let mut manifest = MirrorManifest::load(&manifest_path)?;
    let updated = new_entries.len();
    for (name, info) in new_entries {
        manifest.add_formula(&name, info);
    }
    manifest.created_at = stout_state::now_rfc3339();
    manifest.total_size = recompute_total_size(&manifest);

    let contents = serde_json::to_string_pretty(&manifest)?;
    stout_state::write_atomic(&manifest_path, contents)?;

    crate::outln!();
    crate::outln!(
        "{} {} packages updated, {} skipped",
        style("✓").green(),
        updated,
        skipped
    );

    Ok(())
}

/// Copy a file referenced by a manifest-relative path from staging into the
/// live mirror directory, writing atomically.
fn copy_mirror_file(staging: &Path, dest_root: &Path, rel_path: &str) -> Result<()> {
    let src = staging.join(rel_path);
    let bytes =
        std::fs::read(&src).with_context(|| format!("staged file missing: {}", src.display()))?;
    stout_state::write_atomic(dest_root.join(rel_path), bytes)?;
    Ok(())
}

/// Sum the sizes of all bottle and artifact files recorded in a manifest.
fn recompute_total_size(manifest: &MirrorManifest) -> u64 {
    let mut total = 0u64;
    for info in manifest.formulas.packages.values() {
        for bottle in info.bottles.values() {
            total += bottle.size;
        }
    }
    for info in manifest.casks.packages.values() {
        if let Some(artifact) = &info.artifact {
            total += artifact.size;
        }
    }
    for info in manifest.linux_apps.packages.values() {
        if let Some(appimage) = &info.appimage {
            total += appimage.size;
        }
    }
    total
}

async fn run_prune(path: PathBuf, keep: usize, dry_run: bool) -> Result<()> {
    let manifest_path = path.join("manifest.json");
    if !manifest_path.exists() {
        bail!("Invalid mirror: missing manifest.json");
    }

    // The mirror manifest records a single version per package, so there is no
    // way to retain multiple older versions. Reject other values loudly rather
    // than silently ignoring the flag.
    if keep == 0 {
        bail!("--keep must be at least 1");
    }
    if keep > 1 {
        bail!(
            "--keep {} is not supported: the mirror manifest tracks only one version per package, \
             so older versions cannot be retained. Use --keep 1 (the default) to remove all \
             unreferenced files, or 'stout mirror create' to rebuild with a specific version.",
            keep
        );
    }

    let manifest = MirrorManifest::load(&manifest_path)?;

    crate::outln!(
        "\n{} mirror at {} (keeping {} versions)\n",
        style("Pruning").cyan().bold(),
        path.display(),
        keep
    );

    if dry_run {
        crate::outln!("{}", style("DRY RUN - no files will be removed").yellow());
    }

    // Collect all files referenced in the manifest
    let mut referenced_files: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Add formula JSON files
    for info in manifest.formulas.packages.values() {
        referenced_files.insert(info.json_path.clone());
        for bottle in info.bottles.values() {
            referenced_files.insert(bottle.path.clone());
        }
    }

    // Add cask files
    for info in manifest.casks.packages.values() {
        referenced_files.insert(info.json_path.clone());
        if let Some(artifact) = &info.artifact {
            referenced_files.insert(artifact.path.clone());
        }
    }

    // Add Linux app files
    for info in manifest.linux_apps.packages.values() {
        referenced_files.insert(info.json_path.clone());
        if let Some(artifact) = &info.appimage {
            referenced_files.insert(artifact.path.clone());
        }
    }

    // Checksums may reference additional files that are still in use.
    referenced_files.extend(manifest.checksums.keys().cloned());

    // Find orphaned files (in mirror but not in manifest). Walk recursively:
    // the real layout is `formulas/data/...`, `formulas/bottles/...`, etc.
    // Only regular files inside these data directories are candidates, so the
    // index DB, manifest, signatures and checksum sidecars are never touched.
    let mut orphaned: Vec<PathBuf> = Vec::new();
    const DATA_DIRS: &[&str] = &[
        "formulas/data",
        "formulas/bottles",
        "casks/data",
        "casks/artifacts",
        "linux-apps/data",
        "linux-apps/artifacts",
    ];

    for dir in DATA_DIRS {
        let root = path.join(dir);
        if !root.exists() {
            continue;
        }
        for entry in walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let rel_path = entry
                .path()
                .strip_prefix(&path)?
                .to_string_lossy()
                .to_string();
            if !referenced_files.contains(&rel_path) {
                orphaned.push(entry.path().to_path_buf());
            }
        }
    }

    if orphaned.is_empty() {
        crate::outln!("  {} No orphaned files found", style("✓").green());
        crate::outln!();
        return Ok(());
    }

    // Calculate total size of orphaned files
    let mut total_size = 0u64;
    for p in &orphaned {
        if let Ok(m) = p.metadata() {
            total_size += m.len();
        }
    }

    crate::outln!(
        "  Found {} orphaned file{} ({})",
        orphaned.len(),
        if orphaned.len() == 1 { "" } else { "s" },
        humansize::format_size(total_size, BINARY)
    );
    crate::outln!();

    if dry_run {
        crate::outln!(
            "{} Would remove {} orphaned files:",
            style("DRY RUN:").yellow(),
            orphaned.len()
        );
        for p in &orphaned {
            crate::outln!("    {}", p.display());
        }
    } else {
        let mut removed = 0;
        let mut failed = 0;

        for p in orphaned {
            match std::fs::remove_file(&p) {
                Ok(_) => {
                    crate::output::detail(format!("  Removed {}", p.display()));
                    removed += 1;
                }
                Err(e) => {
                    crate::outln!(
                        "  {} Failed to remove {}: {}",
                        style("✗").red(),
                        p.display(),
                        e
                    );
                    failed += 1;
                }
            }
        }

        crate::outln!();
        if failed == 0 {
            crate::outln!("{} Removed {} orphaned files", style("✓").green(), removed);
        } else {
            crate::outln!(
                "{} Removed {}, {} failed",
                style("!").yellow(),
                removed,
                failed
            );
        }
    }

    Ok(())
}

async fn run_verify(path: PathBuf, packages: Vec<String>) -> Result<()> {
    let verbose = crate::output::is_verbose();
    let manifest_path = path.join("manifest.json");
    if !manifest_path.exists() {
        bail!("Invalid mirror: missing manifest.json");
    }

    let manifest = MirrorManifest::load(&manifest_path)?;

    crate::outln!(
        "\n{} mirror at {}\n",
        style("Verifying").cyan().bold(),
        path.display()
    );

    let packages_to_check: Vec<&String> = if packages.is_empty() {
        manifest.formulas.packages.keys().collect()
    } else {
        packages.iter().collect()
    };

    let mut errors = 0;
    let mut verified = 0;
    let filter = !packages.is_empty();

    // Hash the manifest itself: "verified" should reflect actually reading the
    // file, not just incrementing a counter.
    crate::outprint!("  Checking manifest.json... ");
    match stout_util::sha256_file(&manifest_path) {
        Ok(hash) => {
            crate::outln!("{} {}", style("✓").green(), style(&hash[..16]).dim());
            verified += 1;
        }
        Err(e) => {
            crate::outln!("{} {}", style("✗").red(), e);
            errors += 1;
        }
    }

    // Verify every file the manifest records a checksum for. This covers the
    // formula and cask index databases, which were previously never checked.
    if !filter {
        for (rel, expected) in &manifest.checksums {
            if verbose {
                crate::outprint!("  Checking {rel}... ");
            }
            match verify_file_checksum(&path.join(rel), expected) {
                Ok(()) => {
                    if verbose {
                        crate::outln!("{}", style("✓").green());
                    }
                    verified += 1;
                }
                Err(e) => {
                    crate::outln!("{} {rel}: {e}", style("✗").red());
                    errors += 1;
                }
            }
        }
    }

    // Reject explicitly requested packages that this mirror does not contain.
    if filter {
        for name in &packages {
            if !manifest.formulas.packages.contains_key(name)
                && !manifest.casks.packages.contains_key(name)
                && !manifest.linux_apps.packages.contains_key(name)
            {
                crate::outln!("{} {name}: not in mirror", style("✗").red());
                errors += 1;
            }
        }
    }

    // Check formula metadata JSONs and bottles.
    for name in &packages_to_check {
        if let Some(info) = manifest.formulas.packages.get(*name) {
            if verbose {
                crate::outprint!("  Checking {name} metadata... ");
            }
            if path.join(&info.json_path).exists() {
                if verbose {
                    crate::outln!("{}", style("✓").green());
                }
                verified += 1;
            } else {
                crate::outln!(
                    "{} {name}: missing {}",
                    style("✗").red(),
                    info.json_path
                );
                errors += 1;
            }

            for (platform, bottle) in &info.bottles {
                let bottle_path = path.join(&bottle.path);
                if verbose {
                    crate::outprint!("  Checking {}/{} bottle... ", name, platform);
                }

                if bottle_path.exists() {
                    // Verify checksum
                    if let Err(e) = verify_file_checksum(&bottle_path, &bottle.sha256) {
                        if verbose {
                            crate::outln!("{} {}", style("✗").red(), e);
                        }
                        errors += 1;
                    } else {
                        if verbose {
                            crate::outln!("{}", style("✓").green());
                        }
                        verified += 1;
                    }
                } else {
                    if verbose {
                        crate::outln!("{}", style("✗ missing").red());
                    }
                    errors += 1;
                }
            }
        }
    }

    // Check cask metadata JSONs and artifacts (DMG/PKG/ZIP). These were
    // previously skipped entirely, so corrupt cask downloads went unnoticed.
    let casks_to_check: Vec<&String> = if filter {
        packages.iter().collect()
    } else {
        manifest.casks.packages.keys().collect()
    };
    for token in casks_to_check {
        if let Some(info) = manifest.casks.packages.get(token) {
            if verbose {
                crate::outprint!("  Checking {token} metadata... ");
            }
            if path.join(&info.json_path).exists() {
                if verbose {
                    crate::outln!("{}", style("✓").green());
                }
                verified += 1;
            } else {
                crate::outln!(
                    "{} {token}: missing {}",
                    style("✗").red(),
                    info.json_path
                );
                errors += 1;
            }

            if let Some(artifact) = &info.artifact {
                if verbose {
                    crate::outprint!("  Checking {token} artifact... ");
                }
                match verify_file_checksum(&path.join(&artifact.path), &artifact.sha256) {
                    Ok(()) => {
                        if verbose {
                            crate::outln!("{}", style("✓").green());
                        }
                        verified += 1;
                    }
                    Err(e) => {
                        crate::outln!("{} {token}: {e}", style("✗").red());
                        errors += 1;
                    }
                }
            }
        }
    }

    // Check Linux app metadata JSONs and AppImages.
    let linux_to_check: Vec<&String> = if filter {
        packages.iter().collect()
    } else {
        manifest.linux_apps.packages.keys().collect()
    };
    for name in linux_to_check {
        if let Some(info) = manifest.linux_apps.packages.get(name) {
            if verbose {
                crate::outprint!("  Checking {name} metadata... ");
            }
            if path.join(&info.json_path).exists() {
                if verbose {
                    crate::outln!("{}", style("✓").green());
                }
                verified += 1;
            } else {
                crate::outln!(
                    "{} {name}: missing {}",
                    style("✗").red(),
                    info.json_path
                );
                errors += 1;
            }

            if let Some(appimage) = &info.appimage {
                if verbose {
                    crate::outprint!("  Checking {name} appimage... ");
                }
                match verify_file_checksum(&path.join(&appimage.path), &appimage.sha256) {
                    Ok(()) => {
                        if verbose {
                            crate::outln!("{}", style("✓").green());
                        }
                        verified += 1;
                    }
                    Err(e) => {
                        crate::outln!("{} {name}: {e}", style("✗").red());
                        errors += 1;
                    }
                }
            }
        }
    }

    crate::outln!();
    if errors == 0 {
        crate::outln!("{} {} files verified", style("✓").green(), verified);
    } else {
        crate::outln!(
            "{} {} files verified, {} errors",
            style("!").yellow(),
            verified,
            errors
        );
    }
    crate::outln!();

    if errors > 0 {
        bail!("Mirror verification failed with {} errors", errors);
    }

    Ok(())
}
