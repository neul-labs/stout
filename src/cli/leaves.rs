//! Leaves command - installed formulae that nothing else depends on

use anyhow::Result;
use clap::Args as ClapArgs;
use std::collections::HashSet;
use stout_state::{InstalledPackage, InstalledPackages, Paths};

#[derive(ClapArgs)]
pub struct Args {
    /// Only show packages installed on request
    #[arg(short = 'r', long, conflicts_with = "installed_as_dependency")]
    pub installed_on_request: bool,

    /// Only show packages installed as dependencies
    #[arg(short = 'p', long)]
    pub installed_as_dependency: bool,
}

fn compute_leaves(
    packages: &[(String, InstalledPackage)],
    installed_on_request: bool,
    installed_as_dependency: bool,
) -> Vec<String> {
    let depended: HashSet<&str> = packages
        .iter()
        .flat_map(|(_, pkg)| pkg.dependencies.iter().map(String::as_str))
        .collect();
    let mut leaves: Vec<String> = packages
        .iter()
        .filter(|(name, pkg)| {
            !depended.contains(name.as_str())
                && (!installed_on_request || pkg.requested)
                && (!installed_as_dependency || !pkg.requested)
        })
        .map(|(name, _)| name.clone())
        .collect();
    leaves.sort();
    leaves
}

pub async fn run(args: Args) -> Result<()> {
    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;
    let packages: Vec<(String, InstalledPackage)> = installed
        .packages
        .iter()
        .map(|(name, pkg)| (name.clone(), pkg.clone()))
        .collect();
    for name in compute_leaves(
        &packages,
        args.installed_on_request,
        args.installed_as_dependency,
    ) {
        println!("{}", name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::compute_leaves;
    use stout_state::InstalledPackages;

    #[test]
    fn computes_leaves_with_filters() {
        let mut installed = InstalledPackages::default();
        installed.add_with_deps("a", "1", 0, true, vec![]);
        installed.add_with_deps("b", "1", 0, false, vec!["a".to_string()]);
        let packages: Vec<_> = installed
            .packages
            .iter()
            .map(|(n, p)| (n.clone(), p.clone()))
            .collect();
        assert_eq!(compute_leaves(&packages, false, false), vec!["b"]);
        assert!(compute_leaves(&packages, true, false).is_empty());
        assert_eq!(compute_leaves(&packages, false, true), vec!["b"]);
    }
}
