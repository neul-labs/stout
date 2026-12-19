//! Why command - show why a package is installed (reverse dependency chain)

use super::depgraph::{path_to, reverse_dep_bfs};
use super::CliContext;
use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;
use serde::Serialize;
use std::collections::HashMap;
use stout_index::{Database, DependencyType};
use stout_state::InstalledPackages;

#[derive(ClapArgs)]
pub struct Args {
    /// Formula to find the installation reason for
    pub formula: String,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,

    /// Show all dependency paths (not just shortest)
    #[arg(long, short = 'a')]
    pub all: bool,
}

/// JSON output structure
#[derive(Debug, Serialize)]
pub struct WhyJson {
    pub formula: String,
    pub installed: bool,
    pub requested: bool,
    pub paths: Vec<Vec<String>>,
}

pub async fn run(args: Args) -> Result<()> {
    let CliContext { paths, .. } = CliContext::load()?;

    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;

    if !db.is_initialized()? {
        bail!("Index not initialized. Run 'stout update' first.");
    }

    let installed = InstalledPackages::load(&paths)?;

    // Check if package is installed
    if !installed.is_installed(&args.formula) {
        if args.json {
            let output = WhyJson {
                formula: args.formula.clone(),
                installed: false,
                requested: false,
                paths: vec![],
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            crate::outln!("{} is not installed", style(&args.formula).cyan());
        }
        return Ok(());
    }

    // Check if it was explicitly requested
    let pkg = installed.get(&args.formula).with_context(|| {
        format!(
            "package '{}' is installed but not found in state",
            args.formula
        )
    })?;
    if pkg.requested {
        if args.json {
            let output = WhyJson {
                formula: args.formula.clone(),
                installed: true,
                requested: true,
                paths: vec![vec![args.formula.clone()]],
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            crate::outln!(
                "{} was explicitly installed (requested)",
                style(&args.formula).cyan().bold()
            );
        }
        return Ok(());
    }

    // Find dependency paths from requested packages to this formula
    let dep_paths = find_dependency_paths(&args.formula, &installed, Some(&db), args.all)?;

    if args.json {
        let output = WhyJson {
            formula: args.formula.clone(),
            installed: true,
            requested: false,
            paths: dep_paths.clone(),
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else if dep_paths.is_empty() {
        crate::outln!(
            "{} is installed but no dependency path found (orphan)",
            style(&args.formula).cyan()
        );
        crate::outln!(
            "  {} Consider running 'stout autoremove' to clean up",
            style("Hint:").yellow()
        );
    } else {
        crate::outln!(
            "{} is installed because:",
            style(&args.formula).cyan().bold()
        );
        crate::outln!();

        for (i, path) in dep_paths.iter().enumerate() {
            if i > 0 {
                crate::outln!();
            }
            print_dependency_path(path);
        }
    }

    Ok(())
}

/// Find paths from requested packages to the target formula
fn find_dependency_paths(
    target: &str,
    installed: &InstalledPackages,
    db: Option<&Database>,
    find_all: bool,
) -> Result<Vec<Vec<String>>> {
    // Build reverse dependency map: package -> packages that depend on it
    let mut reverse_deps: HashMap<String, Vec<String>> = HashMap::new();
    for (name, pkg) in installed.packages.iter() {
        for dep in &pkg.dependencies {
            reverse_deps
                .entry(dep.clone())
                .or_default()
                .push(name.clone());
        }
    }

    // Supplement with database-sourced reverse dependencies
    if let Some(database) = db {
        for name in installed.names() {
            if let Ok(dependents) =
                database.get_dependents(name, DependencyType::default_dependent_types())
            {
                for dep in dependents {
                    if installed.is_installed(&dep.formula) {
                        reverse_deps
                            .entry(name.to_string())
                            .or_default()
                            .push(dep.formula);
                    }
                }
            }
        }

        // Deduplicate reverse deps entries
        for dependents in reverse_deps.values_mut() {
            dependents.sort();
            dependents.dedup();
        }
    }

    // BFS from target over reverse dependencies. The shared traversal keeps a
    // global visited set even for `--all`: revisiting converging nodes would
    // enumerate exponentially many duplicate paths on a DAG, while the set of
    // requested root causes is reached either way.
    let discovered = reverse_dep_bfs(
        target,
        |current| {
            Ok(reverse_deps
                .get(current)
                .map(|dependents| {
                    dependents
                        .iter()
                        .map(|dependent| (dependent.clone(), ()))
                        .collect()
                })
                .unwrap_or_default())
        },
        |dependent| {
            find_all
                || !installed
                    .get(dependent)
                    .is_some_and(|pkg| pkg.requested)
        },
    )?;

    // Parent links form the BFS tree; a requested package's first discovery is
    // its shortest path from the target.
    let mut parents = HashMap::new();
    for node in &discovered {
        parents.insert(node.name.clone(), node.parent.clone());
    }

    let mut paths = Vec::new();
    for node in &discovered {
        let requested = installed
            .get(&node.name)
            .is_some_and(|pkg| pkg.requested);
        if requested {
            if let Some(path) = path_to(target, &node.name, &parents) {
                paths.push(path);
            }
        }
    }

    // Sort by length (shortest first) and deduplicate.
    paths.sort_by_key(|p| p.len());
    paths.dedup();
    Ok(paths)
}

/// Print a dependency path with nice formatting
fn print_dependency_path(path: &[String]) {
    for (i, pkg) in path.iter().enumerate() {
        let indent = "  ".repeat(i);
        let prefix = if i == 0 {
            style("●").green().to_string()
        } else {
            style("└─▶").dim().to_string()
        };

        let pkg_style = if i == 0 {
            style(pkg).green().bold()
        } else if i == path.len() - 1 {
            style(pkg).cyan().bold()
        } else {
            style(pkg).white()
        };

        let suffix = if i == 0 {
            style(" (requested)").dim().to_string()
        } else if i == path.len() - 1 {
            String::new()
        } else {
            style(" depends on").dim().to_string()
        };

        crate::outln!("{}{} {}{}", indent, prefix, pkg_style, suffix);
    }
}
