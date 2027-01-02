//! List command

use anyhow::Result;
use clap::Args as ClapArgs;
use console::style;
use std::path::{Path, PathBuf};
use stout_state::{InstalledPackage, InstalledPackages, Paths};

#[derive(ClapArgs)]
pub struct Args {
    /// Formulas to look at: list the files of their kegs, or with --versions their
    /// versions. Exits 1 when one of them is not installed.
    pub formulas: Vec<String>,

    /// Show versions only
    #[arg(short, long)]
    pub versions: bool,

    /// Show full paths
    #[arg(short, long)]
    pub paths: bool,

    /// Filter by source: stout, brew, unknown
    #[arg(long)]
    pub source: Option<String>,

    /// Show only explicitly installed (not dependencies)
    #[arg(long)]
    pub requested: bool,

    /// Show only packages installed as dependencies
    #[arg(long)]
    pub deps: bool,

    /// Show only pinned packages
    #[arg(long)]
    pub pinned: bool,

    /// Show only casks
    #[arg(long)]
    pub cask: bool,

    /// Show only formulas
    #[arg(long, conflicts_with = "cask")]
    pub formula: bool,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let paths = Paths::default();

    if !args.formulas.is_empty() {
        if !list_named(&args, &paths)? {
            std::process::exit(1);
        }
        return Ok(());
    }

    let show_formulas = !args.cask;
    let show_casks = !args.formula;

    if show_formulas {
        list_formulas(&args, &paths)?;
    }

    if show_casks {
        list_casks(&args, &paths)?;
    }

    Ok(())
}

/// Every file and symlink below a keg, sorted, without following symlinked folders. The
/// bookkeeping at the keg root (`INSTALL_RECEIPT.json` and `.brew`) is not listed, as in
/// `brew list`.
fn keg_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(folder) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if folder == dir
                && matches!(
                    entry.file_name().to_str(),
                    Some("INSTALL_RECEIPT.json" | ".brew")
                )
            {
                continue;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(path),
                Ok(_) => files.push(path),
                Err(_) => {}
            }
        }
    }
    files.sort();
    files
}

/// `stout list <formula>...`: the files of each keg, or `name version` with `--versions`, as
/// `brew list` does. Returns false when a named formula is not installed.
fn list_named(args: &Args, paths: &Paths) -> Result<bool> {
    let installed = InstalledPackages::load(paths)?;
    let mut all_found = true;
    for name in &args.formulas {
        let Some(pkg) = installed.get(name) else {
            eprintln!("Error: No such keg: {}", name);
            all_found = false;
            continue;
        };
        if args.versions {
            println!("{} {}", name, pkg.version);
        } else {
            for file in keg_files(&paths.package_path(name, &pkg.version)) {
                println!("{}", file.display());
            }
        }
    }
    Ok(all_found)
}

fn list_formulas(args: &Args, paths: &Paths) -> Result<()> {
    let installed = InstalledPackages::load(paths)?;

    if installed.count() == 0 {
        if args.cask {
            return Ok(()); // Skip silently when only showing casks
        }
        println!("\n{}", style("No packages installed.").dim());
        return Ok(());
    }

    // Collect, filter, and sort
    let mut packages: Vec<(&String, &InstalledPackage)> = installed
        .packages
        .iter()
        .filter(|(_, pkg)| {
            if let Some(ref source) = args.source {
                if pkg.installed_by != *source {
                    return false;
                }
            }
            if args.requested && !pkg.requested {
                return false;
            }
            if args.deps && pkg.requested {
                return false;
            }
            if args.pinned && !pkg.pinned {
                return false;
            }
            true
        })
        .collect();

    packages.sort_by(|a, b| a.0.cmp(b.0));

    if packages.is_empty() {
        if !args.cask {
            println!("\n{}", style("No packages match the filter.").dim());
        }
        return Ok(());
    }

    println!(
        "\n{} ({}):\n",
        style("Installed formulas").cyan(),
        packages.len()
    );

    // Find max lengths for alignment
    let max_name = packages.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
    let max_ver = packages
        .iter()
        .map(|(_, p)| p.version.len())
        .max()
        .unwrap_or(0);
    let max_source = packages
        .iter()
        .map(|(_, p)| p.installed_by.len())
        .max()
        .unwrap_or(0)
        .max(6); // "Source" header

    // Print header
    if !args.versions && !args.paths {
        println!(
            "  {:<name_w$}  {:<ver_w$}  {:<src_w$}  {}",
            style("Name").dim(),
            style("Version").dim(),
            style("Source").dim(),
            style("Installed").dim(),
            name_w = max_name,
            ver_w = max_ver,
            src_w = max_source,
        );
        println!(
            "  {}",
            style("─".repeat(max_name + max_ver + max_source + 30)).dim(),
        );
    }

    for (name, pkg) in &packages {
        if args.paths {
            // The keg directory uses the installed (`_N`) version name and,
            // for tap formulas, a basename directory, not the state key.
            let keg_version = stout_state::installed_version_string(&pkg.version, pkg.revision);
            let path = paths.package_path_for_state_key(name, &keg_version)?;
            println!(
                "  {:<width$}  {}",
                style(name).green(),
                path.display(),
                width = max_name
            );
        } else if args.versions {
            println!("  {} {}", style(name).green(), style(&pkg.version).dim());
        } else {
            let req_marker = if pkg.requested { "" } else { " (dep)" };
            println!(
                "  {:<name_w$}  {:<ver_w$}  {:<src_w$}  {}{}",
                style(name).green(),
                style(&pkg.version).dim(),
                style(&pkg.installed_by).dim(),
                style(&pkg.installed_at).dim(),
                style(req_marker).dim(),
                name_w = max_name,
                ver_w = max_ver,
                src_w = max_source,
            );
        }
    }

    // Summary with source counts
    if !args.versions && !args.paths {
        let stout_count = packages
            .iter()
            .filter(|(_, p)| p.installed_by == "stout")
            .count();
        let brew_count = packages
            .iter()
            .filter(|(_, p)| p.installed_by == "brew")
            .count();
        let unknown_count = packages.len() - stout_count - brew_count;

        let mut parts = Vec::new();
        if stout_count > 0 {
            parts.push(format!("{} stout", stout_count));
        }
        if brew_count > 0 {
            parts.push(format!("{} brew", brew_count));
        }
        if unknown_count > 0 {
            parts.push(format!("{} unknown", unknown_count));
        }

        println!(
            "\n{}: {} packages ({})",
            style("Total").dim(),
            packages.len(),
            parts.join(", ")
        );
    }

    println!();
    Ok(())
}

fn list_casks(args: &Args, paths: &Paths) -> Result<()> {
    let cask_state_path = paths.stout_dir.join("casks.json");
    let installed_casks = stout_cask::InstalledCasks::load(&cask_state_path)?;

    if installed_casks.count() == 0 {
        if args.formula {
            return Ok(()); // Skip silently when only showing formulas
        }
        println!("\n{}", style("No casks installed.").dim());
        return Ok(());
    }

    let mut casks: Vec<_> = installed_casks.iter().collect();
    casks.sort_by(|a, b| a.0.cmp(b.0));

    if args.json {
        let cask_list: Vec<serde_json::Value> = casks
            .iter()
            .map(|(token, cask)| {
                serde_json::json!({
                    "token": token,
                    "version": cask.version,
                    "installed_at": cask.installed_at,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&cask_list)?);
        return Ok(());
    }

    println!(
        "\n{} ({}):\n",
        style("Installed casks").magenta(),
        casks.len()
    );

    let max_name = casks.iter().map(|(n, _)| n.len()).max().unwrap_or(0);

    for (token, cask) in &casks {
        if args.versions {
            println!(
                "  {} {}",
                style(token).magenta(),
                style(&cask.version).dim()
            );
        } else {
            println!(
                "  {:<name_w$}  {}  {}",
                style(token).magenta(),
                style(&cask.version).dim(),
                style(&cask.installed_at).dim(),
                name_w = max_name,
            );
        }
    }

    println!("\n{}: {} casks", style("Total").dim(), casks.len());

    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::keg_files;
    use std::fs;

    #[test]
    fn keg_files_lists_user_files_and_symlinks_sorted() {
        let root = std::env::temp_dir().join(format!("stout-list-keg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("share/man/man1")).unwrap();
        fs::write(root.join("bin/jq"), "").unwrap();
        fs::write(root.join("share/man/man1/jq.1"), "").unwrap();
        fs::write(root.join("INSTALL_RECEIPT.json"), "{}").unwrap();
        fs::create_dir_all(root.join(".brew")).unwrap();
        fs::write(root.join(".brew/jq.rb"), "").unwrap();
        // only the root's bookkeeping is hidden, not a file of the same name further down
        fs::write(root.join("share/INSTALL_RECEIPT.json"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("jq", root.join("bin/jaq")).unwrap();

        let files: Vec<String> = keg_files(&root)
            .iter()
            .map(|p| p.strip_prefix(&root).unwrap().display().to_string())
            .collect();
        let mut expected = vec![
            "bin/jq",
            "share/INSTALL_RECEIPT.json",
            "share/man/man1/jq.1",
        ];
        if cfg!(unix) {
            expected.insert(0, "bin/jaq");
        }
        assert_eq!(files, expected);
        assert!(keg_files(&root.join("missing")).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }
}
