//! Deps command - show dependencies of a package

use anyhow::{bail, Context, Result};
use clap::{Args as ClapArgs, ValueEnum};
use console::style;
use serde::Serialize;
use std::collections::HashSet;
use stout_index::{Database, IndexSync};
use stout_state::{Config, InstalledPackages, Paths};

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum OutputFormat {
    #[default]
    List,
    Tree,
    Graph,
    Json,
}

#[derive(ClapArgs)]
pub struct Args {
    /// Formulae to show dependencies for
    pub formula: Vec<String>,

    /// Show dependencies as a tree
    #[arg(long)]
    pub tree: bool,

    /// Output as DOT graph format
    #[arg(long)]
    pub graph: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,

    /// Output format (list, tree, graph, json)
    #[arg(long, short = 'f', value_enum)]
    pub format: Option<OutputFormat>,

    /// Show all dependencies (including build and test)
    #[arg(long, short = 'a')]
    pub all: bool,

    /// Only show installed dependencies
    #[arg(long)]
    pub installed: bool,

    /// Include build dependencies
    #[arg(long)]
    pub include_build: bool,

    /// Include test dependencies
    #[arg(long)]
    pub include_test: bool,

    /// Include optional dependencies
    #[arg(long)]
    pub include_optional: bool,

    /// Show the dependency count
    #[arg(long, short = 'n')]
    pub count: bool,

    /// Show the union of dependencies for multiple formulae
    #[arg(long)]
    pub union: bool,
}

/// JSON output structure for dependencies
#[derive(Debug, Serialize)]
pub struct DepsJson {
    pub formula: String,
    pub dependencies: Vec<DepInfo>,
    pub graph: Option<DepsGraph>,
}

#[derive(Debug, Serialize)]
pub struct DepInfo {
    pub name: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct DepsGraph {
    pub nodes: Vec<String>,
    pub edges: Vec<(String, String)>,
}

pub async fn run(args: Args) -> Result<()> {
    let paths = Paths::default();
    let config = Config::load(&paths)?;

    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;

    if !db.is_initialized()? {
        bail!("Index not initialized. Run 'stout update' first.");
    }

    // Fetch full formula data
    let sync = IndexSync::with_security_policy(
        Some(&config.index.base_url),
        &paths.stout_dir,
        config.security.to_security_policy(),
    )?;
    if args.formula.is_empty() {
        bail!("At least one formula is required");
    }

    let installed = InstalledPackages::load(&paths)?;
    let mut per_formula: Vec<Vec<String>> = Vec::new();

    for name in &args.formula {
        let formula = sync
            .fetch_formula_cached(name, None)
            .await
            .context(format!("Formula '{}' not found", name))?;
        per_formula.push(collect_deps(&formula, &args));
    }

    let mut deps = combine_deps(&per_formula, args.union);

    // Filter to installed only if requested
    if args.installed {
        deps.retain(|d| installed.is_installed(d));
    }

    if args.count {
        println!("{}", deps.len());
        return Ok(());
    }

    // Determine output format (flags take precedence over --format)
    let format = if args.graph {
        OutputFormat::Graph
    } else if args.json {
        OutputFormat::Json
    } else if args.tree {
        OutputFormat::Tree
    } else {
        args.format.unwrap_or(OutputFormat::List)
    };

    if args.formula.len() > 1 && matches!(format, OutputFormat::Tree | OutputFormat::Graph) {
        bail!("Tree and graph output support only one formula");
    }

    if deps.is_empty() && !matches!(format, OutputFormat::Json) {
        println!(
            "{} has no dependencies{}",
            style(args.formula.join(", ")).cyan(),
            if args.installed { " installed" } else { "" }
        );
        return Ok(());
    }

    match format {
        OutputFormat::Tree => {
            println!("{}", style(&args.formula[0]).cyan().bold());
            print_dep_tree(&sync, &installed, &deps, 1, &mut HashSet::new()).await?;
        }
        OutputFormat::Graph => {
            print_dot_graph(&args.formula[0], &sync, &deps, &installed).await?;
        }
        OutputFormat::Json => {
            print_json(&args.formula.join(", "), &sync, &deps, &installed).await?;
        }
        OutputFormat::List => {
            for dep in &deps {
                let status = if installed.is_installed(dep) {
                    style("✓").green()
                } else {
                    style("○").dim()
                };
                println!("{} {}", status, dep);
            }
        }
    }

    Ok(())
}


fn collect_deps(formula: &stout_index::Formula, args: &Args) -> Vec<String> {
    let mut deps: Vec<String> = Vec::new();
    deps.extend(formula.runtime_deps().iter().cloned());
    if args.all || args.include_build {
        deps.extend(formula.build_deps().iter().cloned());
    }
    if args.all || args.include_test {
        deps.extend(formula.test_deps().iter().cloned());
    }
    if args.all || args.include_optional {
        deps.extend(formula.optional_deps().iter().cloned());
    }
    let mut seen = HashSet::new();
    deps.retain(|d| seen.insert(d.clone()));
    deps
}

fn combine_deps(lists: &[Vec<String>], union: bool) -> Vec<String> {
    if lists.len() == 1 {
        return lists[0].clone();
    }
    if union {
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for list in lists {
            for dep in list {
                if seen.insert(dep.clone()) {
                    result.push(dep.clone());
                }
            }
        }
        return result;
    }
    lists[0]
        .iter()
        .filter(|dep| lists[1..].iter().all(|list| list.contains(dep)))
        .cloned()
        .collect()
}

/// Print dependencies in DOT graph format
async fn print_dot_graph(
    root: &str,
    sync: &IndexSync,
    deps: &[String],
    installed: &InstalledPackages,
) -> Result<()> {
    let mut nodes = HashSet::new();
    let mut edges = Vec::new();
    let mut visited = HashSet::new();

    nodes.insert(root.to_string());

    // Build graph recursively
    build_graph(root, deps, sync, &mut nodes, &mut edges, &mut visited).await?;

    // Output DOT format
    println!("digraph dependencies {{");
    println!("  rankdir=LR;");
    println!("  node [shape=box];");
    println!();

    // Style nodes based on installed status
    for node in &nodes {
        let color = if installed.is_installed(node) {
            "green"
        } else {
            "gray"
        };
        let style = if node == root { "bold" } else { "solid" };
        println!("  \"{}\" [color={}, style={}];", node, color, style);
    }
    println!();

    // Output edges
    for (from, to) in &edges {
        println!("  \"{}\" -> \"{}\";", from, to);
    }

    println!("}}");
    Ok(())
}

async fn build_graph(
    node: &str,
    deps: &[String],
    sync: &IndexSync,
    nodes: &mut HashSet<String>,
    edges: &mut Vec<(String, String)>,
    visited: &mut HashSet<String>,
) -> Result<()> {
    if visited.contains(node) {
        return Ok(());
    }
    visited.insert(node.to_string());

    for dep in deps {
        nodes.insert(dep.clone());
        edges.push((node.to_string(), dep.clone()));

        // Recursively add subdependencies
        if let Ok(formula) = sync.fetch_formula_cached(dep, None).await {
            let subdeps: Vec<String> = formula.runtime_deps().to_vec();
            if !subdeps.is_empty() {
                Box::pin(build_graph(dep, &subdeps, sync, nodes, edges, visited)).await?;
            }
        }
    }
    Ok(())
}

/// Print dependencies as JSON
async fn print_json(
    root: &str,
    sync: &IndexSync,
    deps: &[String],
    installed: &InstalledPackages,
) -> Result<()> {
    let mut dep_infos = Vec::new();
    let mut nodes = HashSet::new();
    let mut edges = Vec::new();
    let mut visited = HashSet::new();

    nodes.insert(root.to_string());

    // Build info for each dependency
    for dep in deps {
        let is_installed = installed.is_installed(dep);
        let version = installed.get(dep).map(|p| p.version.clone());

        let subdeps = if let Ok(formula) = sync.fetch_formula_cached(dep, None).await {
            formula.runtime_deps().to_vec()
        } else {
            Vec::new()
        };

        dep_infos.push(DepInfo {
            name: dep.clone(),
            installed: is_installed,
            version,
            dependencies: subdeps,
        });
    }

    // Build graph for JSON output
    build_graph(root, deps, sync, &mut nodes, &mut edges, &mut visited).await?;

    let output = DepsJson {
        formula: root.to_string(),
        dependencies: dep_infos,
        graph: Some(DepsGraph {
            nodes: nodes.into_iter().collect(),
            edges,
        }),
    };

    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

async fn print_dep_tree(
    sync: &IndexSync,
    installed: &InstalledPackages,
    deps: &[String],
    depth: usize,
    visited: &mut HashSet<String>,
) -> Result<()> {
    for (i, dep) in deps.iter().enumerate() {
        let is_last = i == deps.len() - 1;
        let prefix = if is_last { "└── " } else { "├── " };
        let indent = "│   ".repeat(depth.saturating_sub(1));

        let status = if installed.is_installed(dep) {
            style("✓").green()
        } else {
            style("○").dim()
        };

        println!("{}{}{} {}", indent, prefix, status, dep);

        // Recursively show dependencies (avoid cycles)
        if !visited.contains(dep) {
            visited.insert(dep.clone());

            if let Ok(formula) = sync.fetch_formula_cached(dep, None).await {
                let subdeps: Vec<String> = formula.runtime_deps().to_vec();
                if !subdeps.is_empty() {
                    let child_indent = if is_last { "    " } else { "│   " };
                    let new_indent = format!("{}{}", indent, child_indent);
                    print_dep_tree_with_indent(sync, installed, &subdeps, &new_indent, visited)
                        .await?;
                }
            }
        }
    }
    Ok(())
}

async fn print_dep_tree_with_indent(
    sync: &IndexSync,
    installed: &InstalledPackages,
    deps: &[String],
    base_indent: &str,
    visited: &mut HashSet<String>,
) -> Result<()> {
    for (i, dep) in deps.iter().enumerate() {
        let is_last = i == deps.len() - 1;
        let prefix = if is_last { "└── " } else { "├── " };

        let status = if installed.is_installed(dep) {
            style("✓").green()
        } else {
            style("○").dim()
        };

        println!("{}{}{} {}", base_indent, prefix, status, dep);

        if !visited.contains(dep) {
            visited.insert(dep.clone());

            if let Ok(formula) = sync.fetch_formula_cached(dep, None).await {
                let subdeps: Vec<String> = formula.runtime_deps().to_vec();
                if !subdeps.is_empty() {
                    let child_indent = if is_last { "    " } else { "│   " };
                    let new_indent = format!("{}{}", base_indent, child_indent);
                    Box::pin(print_dep_tree_with_indent(
                        sync,
                        installed,
                        &subdeps,
                        &new_indent,
                        visited,
                    ))
                    .await?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::combine_deps;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn combines_dep_lists_with_intersection_and_union() {
        let lists = vec![list(&["a", "b", "c"]), list(&["b", "c", "d"])];
        assert_eq!(combine_deps(&lists, false), list(&["b", "c"]));
        assert_eq!(combine_deps(&lists, true), list(&["a", "b", "c", "d"]));
    }
}
