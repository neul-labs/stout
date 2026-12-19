//! Prefix command - manage multiple package prefixes
//!
//! Allows creating isolated package installations in different directories,
//! useful for project-specific dependencies or testing.

use anyhow::{bail, Context, Result};
use clap::{Args as ClapArgs, Subcommand};
use console::style;
use std::path::{Path, PathBuf};
use stout_state::Paths;

/// Expand a leading `~` to the user's home directory and canonicalize other
/// paths when possible. Unlike `Path::strip_prefix("~")` alone, a bare `~`
/// expands to the home directory rather than to `home.join("")`.
fn expand_path(path: PathBuf) -> Result<PathBuf> {
    let home = dirs::home_dir();
    if path == Path::new("~") {
        return home.context("Could not determine home directory");
    }
    if let Ok(rest) = path.strip_prefix("~") {
        return Ok(home
            .context("Could not determine home directory")?
            .join(rest));
    }
    Ok(path.canonicalize().unwrap_or(path))
}

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<PrefixCommand>,
}

#[derive(Subcommand)]
pub enum PrefixCommand {
    /// Create a new prefix
    Create {
        /// Path for the new prefix
        path: PathBuf,

        /// Force creation even if directory exists
        #[arg(long, short)]
        force: bool,
    },

    /// List all known prefixes
    List,

    /// Remove a prefix
    Remove {
        /// Path to remove
        path: PathBuf,

        /// Also remove all installed packages
        #[arg(long)]
        packages: bool,

        /// Force removal without confirmation
        #[arg(long, short)]
        force: bool,
    },

    /// Show info about a prefix
    Info {
        /// Path to the prefix (default: current)
        path: Option<PathBuf>,
    },

    /// Set the default prefix
    Default {
        /// Path to set as default
        path: PathBuf,
    },
}

pub async fn run(args: Args) -> Result<()> {
    match args.command {
        Some(PrefixCommand::Create { path, force }) => run_create(path, force).await,
        Some(PrefixCommand::List) => run_list().await,
        Some(PrefixCommand::Remove {
            path,
            packages,
            force,
        }) => run_remove(path, packages, force).await,
        Some(PrefixCommand::Info { path }) => run_info(path).await,
        Some(PrefixCommand::Default { path }) => run_default(path).await,
        None => run_info(None).await,
    }
}

async fn run_create(path: PathBuf, force: bool) -> Result<()> {
    crate::outln!(
        "\n{} prefix at {}...\n",
        style("Creating").cyan().bold(),
        path.display()
    );

    // Expand path
    let path = expand_path(path)?;

    // Check if path exists
    if path.exists() && !force {
        if path.join("Cellar").exists() {
            bail!(
                "Prefix already exists at {}. Use --force to reinitialize.",
                path.display()
            );
        } else if path.read_dir()?.next().is_some() {
            bail!(
                "Directory not empty: {}. Use --force to create prefix anyway.",
                path.display()
            );
        }
    }

    // Create directory structure
    let cellar = path.join("Cellar");
    let bin = path.join("bin");
    let lib = path.join("lib");
    let include = path.join("include");
    let share = path.join("share");
    let etc = path.join("etc");
    let var = path.join("var");

    std::fs::create_dir_all(&cellar)?;
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(&lib)?;
    std::fs::create_dir_all(&include)?;
    std::fs::create_dir_all(&share)?;
    std::fs::create_dir_all(&etc)?;
    std::fs::create_dir_all(&var)?;

    // Create a prefix marker file
    let marker_path = path.join(".stout-prefix");
    std::fs::write(
        &marker_path,
        format!(
            "# stout prefix created at {}\n# Use: stout --prefix={} install <pkg>\n",
            stout_state::now_rfc3339(),
            path.display()
        ),
    )?;

    // Register prefix
    register_prefix(&path)?;

    crate::outln!("{}", style("Prefix created successfully!").green().bold());
    crate::outln!();
    crate::outln!("{}:", style("Structure").bold());
    crate::outln!("  Cellar:  {}", cellar.display());
    crate::outln!("  bin:     {}", bin.display());
    crate::outln!("  lib:     {}", lib.display());
    crate::outln!("  include: {}", include.display());
    crate::outln!("  share:   {}", share.display());
    crate::outln!();
    crate::outln!("{}:", style("Usage").bold());
    crate::outln!("  stout --prefix={} install <package>", path.display());
    crate::outln!("  stout --prefix={} list", path.display());
    crate::outln!();
    crate::outln!("{}:", style("Add to PATH").bold());
    crate::outln!("  export PATH=\"{}:$PATH\"", bin.display());

    Ok(())
}

async fn run_list() -> Result<()> {
    let prefixes = list_prefixes()?;
    let default_prefix = default_prefix()?;

    crate::outln!("\n{}\n", style("Known Prefixes").cyan().bold());

    if prefixes.is_empty() {
        crate::outln!("  {}", style("No custom prefixes registered.").dim());
    } else {
        for prefix in &prefixes {
            let is_default = prefix == &default_prefix;
            let exists = prefix.exists();

            if is_default {
                crate::outprint!("  {} ", style("*").green().bold());
            } else {
                crate::outprint!("    ");
            }

            if exists {
                crate::outln!("{}", prefix.display());
            } else {
                crate::outln!("{} {}", prefix.display(), style("(not found)").red());
            }
        }
    }

    crate::outln!();
    crate::outln!("Default prefix: {}", default_prefix.display());
    crate::outln!();

    Ok(())
}

async fn run_remove(path: PathBuf, remove_packages: bool, force: bool) -> Result<()> {
    let path = expand_path(path)?;

    if !path.exists() {
        // Just unregister
        unregister_prefix(&path)?;
        crate::outln!("Prefix unregistered: {}", path.display());
        return Ok(());
    }

    if !force {
        let cellar = path.join("Cellar");
        if cellar.exists() {
            let pkg_count = std::fs::read_dir(&cellar)?.count();
            if pkg_count > 0 {
                bail!(
                    "Prefix has {} installed packages. Use --force to remove anyway, or --packages to remove packages too.",
                    pkg_count
                );
            }
        }
    }

    if remove_packages {
        // Destructive: only ever delete a directory that stout itself created.
        // The marker is written by `prefix create`; without it a typo (or `~`)
        // must never turn into a recursive delete of a user directory.
        if !path.join(".stout-prefix").exists() {
            bail!(
                "Refusing to delete {}: not a stout prefix (missing .stout-prefix marker). \
                 Use --force (without --packages) to only unregister it.",
                path.display()
            );
        }
        if let Some(home) = dirs::home_dir() {
            if path == home || path == Path::new("/") {
                bail!("Refusing to delete {}", path.display());
            }
        }
        crate::outln!(
            "\n{} prefix and packages at {}...\n",
            style("Removing").red().bold(),
            path.display()
        );
        std::fs::remove_dir_all(&path)?;
        unregister_prefix(&path)?;
        crate::outln!("{}", style("Prefix removed.").green());
    } else {
        // Only the registration was removed; the directory is left intact.
        unregister_prefix(&path)?;
        crate::outln!(
            "{}",
            style("Prefix unregistered (directory left in place; pass --packages to delete it).")
                .yellow()
        );
    }

    Ok(())
}

async fn run_info(path: Option<PathBuf>) -> Result<()> {
    let path = match path {
        Some(p) => expand_path(p)?,
        None => default_prefix()?,
    };

    crate::outln!("\n{} {}\n", style("Prefix:").cyan().bold(), path.display());

    if !path.exists() {
        crate::outln!("  Status: {}", style("Not found").red());
        return Ok(());
    }

    let cellar = path.join("Cellar");
    let pkg_count = if cellar.exists() {
        std::fs::read_dir(&cellar)?.count()
    } else {
        0
    };

    crate::outln!("  Status: {}", style("Active").green());
    crate::outln!("  Installed packages: {}", pkg_count);

    // Calculate disk usage
    let mut total_size: u64 = 0;
    if cellar.exists() {
        for entry in walkdir::WalkDir::new(&cellar)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if let Ok(metadata) = entry.metadata() {
                if metadata.is_file() {
                    total_size += metadata.len();
                }
            }
        }
    }

    if total_size > 0 {
        crate::outln!(
            "  Disk usage: {}",
            humansize::format_size(total_size, humansize::BINARY)
        );
    }

    crate::outln!();
    crate::outln!("{}:", style("Directories").bold());
    crate::outln!("  Cellar:  {}", cellar.display());
    crate::outln!("  bin:     {}", path.join("bin").display());
    crate::outln!("  lib:     {}", path.join("lib").display());

    Ok(())
}

async fn run_default(path: PathBuf) -> Result<()> {
    let path = expand_path(path)?;

    if !path.exists() {
        bail!("Prefix does not exist: {}", path.display());
    }

    set_default_prefix(&path)?;

    crate::outln!(
        "{} Default prefix set to: {}",
        style("✓").green().bold(),
        path.display()
    );

    Ok(())
}

// Helper functions for prefix management

fn prefixes_file() -> Result<PathBuf> {
    let paths = Paths::default();
    Ok(paths.stout_dir.join("prefixes.txt"))
}

/// Read-modify-write the prefix registry under its lock and atomically.
///
/// Concurrent `stout prefix create/delete` runs must not lose registrations,
/// and a crash mid-write must not truncate prefixes.txt.
fn update_prefix_registry(mutate: impl FnOnce(&mut Vec<PathBuf>)) -> Result<()> {
    let file_path = prefixes_file()?;
    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _lock = stout_state::StateLock::acquire(&file_path)?;
    let mut prefixes = list_prefixes()?;
    mutate(&mut prefixes);

    let content: String = prefixes
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join("\n");

    stout_state::write_atomic(&file_path, content.as_bytes())?;
    Ok(())
}

fn register_prefix(path: &std::path::Path) -> Result<()> {
    update_prefix_registry(|prefixes| {
        if !prefixes.contains(&path.to_path_buf()) {
            prefixes.push(path.to_path_buf());
        }
    })
}

fn unregister_prefix(path: &std::path::Path) -> Result<()> {
    update_prefix_registry(|prefixes| prefixes.retain(|p| p != path))
}

fn list_prefixes() -> Result<Vec<PathBuf>> {
    let file_path = prefixes_file()?;

    if !file_path.exists() {
        return Ok(vec![]);
    }

    let content = std::fs::read_to_string(&file_path)?;
    let prefixes: Vec<PathBuf> = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(PathBuf::from)
        .collect();

    Ok(prefixes)
}

fn default_prefix() -> Result<PathBuf> {
    // Check for environment variable first
    if let Ok(prefix) = std::env::var("STOUT_PREFIX") {
        return Ok(PathBuf::from(prefix));
    }

    // Then check the persisted marker, falling back to the detected prefix.
    let paths = Paths::default();
    read_default_prefix(&paths.stout_dir, paths.prefix.clone())
}

/// Read the `<stout_dir>/default_prefix` marker.
///
/// An empty marker (a truncated write) must not become a prefix of `""`.
fn read_default_prefix(stout_dir: &std::path::Path, fallback: PathBuf) -> Result<PathBuf> {
    let default_file = stout_dir.join("default_prefix");
    if !default_file.exists() {
        return Ok(fallback);
    }

    let content = std::fs::read_to_string(&default_file)?;
    let content = content.trim();
    if content.is_empty() {
        anyhow::bail!(
            "{} is empty; run 'stout prefix default <path>' to reset it",
            default_file.display()
        );
    }
    Ok(PathBuf::from(content))
}

fn set_default_prefix(path: &std::path::Path) -> Result<()> {
    write_default_prefix(&Paths::default().stout_dir, path)
}

/// Persist the default-prefix marker atomically under the state lock,
/// creating the state directory on first use.
fn write_default_prefix(stout_dir: &std::path::Path, path: &std::path::Path) -> Result<()> {
    let default_file = stout_dir.join("default_prefix");
    std::fs::create_dir_all(stout_dir)?;
    let _lock = stout_state::StateLock::acquire(&default_file)?;
    stout_state::write_atomic(&default_file, path.display().to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_write_default_prefix_creates_missing_state_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let stout_dir = tmp.path().join(".stout");

        write_default_prefix(&stout_dir, std::path::Path::new("/opt/example")).unwrap();

        let written = std::fs::read_to_string(stout_dir.join("default_prefix")).unwrap();
        assert_eq!(written, "/opt/example");
        assert_eq!(
            read_default_prefix(&stout_dir, PathBuf::from("/fallback")).unwrap(),
            PathBuf::from("/opt/example")
        );
    }

    #[test]
    fn test_read_default_prefix_rejects_empty_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let stout_dir = tmp.path();
        std::fs::write(stout_dir.join("default_prefix"), "").unwrap();

        let err = read_default_prefix(stout_dir, PathBuf::from("/fallback")).unwrap_err();
        assert!(err.to_string().contains("is empty"), "{err}");
    }

    #[test]
    fn test_read_default_prefix_falls_back_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            read_default_prefix(tmp.path(), PathBuf::from("/fallback")).unwrap(),
            PathBuf::from("/fallback")
        );
    }

    #[test]
    fn test_prefix_timestamp_is_sortable_rfc3339() {
        let timestamp = stout_state::now_rfc3339();
        // RFC 3339 UTC form: YYYY-MM-DDTHH:MM:SSZ
        assert!(timestamp.ends_with('Z'), "got {timestamp}");
        assert!(timestamp.contains('T'), "got {timestamp}");
        assert_eq!(timestamp.len(), 20, "got {timestamp}");
        // Lexicographic order matches chronological order.
        let earlier = "2020-01-01T00:00:00Z";
        let later = "2030-01-01T00:00:00Z";
        assert!(earlier < timestamp.as_str() && timestamp.as_str() < later);
    }

    #[test]
    fn test_expand_tilde_path() {
        let path = PathBuf::from("~/test/path");
        // Just verify it doesn't panic
        if path.starts_with("~") {
            if let Some(home) = dirs::home_dir() {
                let stripped = path
                    .strip_prefix("~")
                    .expect("path starts with ~ so strip_prefix should succeed");
                let expanded = home.join(stripped);
                assert!(!expanded.starts_with("~"));
            }
        }
    }
}
