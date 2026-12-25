//! Missing command - report installed formulae with missing dependencies

use anyhow::Result;
use clap::Args as ClapArgs;
use std::collections::HashSet;
use stout_state::{InstalledPackage, InstalledPackages, Paths};

#[derive(ClapArgs)]
pub struct Args {
    /// Only check these formulae
    pub formulae: Vec<String>,
}

fn find_missing(
    packages: &[(String, InstalledPackage)],
    names: &[String],
) -> Vec<(String, Vec<String>)> {
    let installed: HashSet<&str> = packages.iter().map(|(name, _)| name.as_str()).collect();
    let mut result = Vec::new();
    for (name, pkg) in packages {
        if !names.is_empty() && !names.iter().any(|n| n == name) {
            continue;
        }
        let mut missing: Vec<String> = pkg
            .dependencies
            .iter()
            .filter(|dep| !installed.contains(dep.as_str()))
            .cloned()
            .collect();
        missing.sort();
        missing.dedup();
        if !missing.is_empty() {
            result.push((name.clone(), missing));
        }
    }
    result.sort_by(|a, b| a.0.cmp(&b.0));
    result
}

pub async fn run(args: Args) -> Result<()> {
    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;
    let packages: Vec<(String, InstalledPackage)> = installed
        .packages
        .iter()
        .map(|(name, pkg)| (name.clone(), pkg.clone()))
        .collect();
    let results = find_missing(&packages, &args.formulae);
    for (name, missing) in &results {
        println!("{}: {}", name, missing.join(" "));
    }
    if !results.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::find_missing;
    use stout_state::InstalledPackages;

    #[test]
    fn reports_missing_dependencies() {
        let mut installed = InstalledPackages::default();
        installed.add_with_deps("a", "1", 0, true, vec!["b".to_string()]);
        installed.add_with_deps("b", "1", 0, false, vec!["c".to_string()]);
        let packages: Vec<_> = installed
            .packages
            .iter()
            .map(|(n, p)| (n.clone(), p.clone()))
            .collect();
        assert_eq!(
            find_missing(&packages, &[]),
            vec![("b".to_string(), vec!["c".to_string()])]
        );
        assert_eq!(
            find_missing(&packages, &["a".to_string()]),
            Vec::<(String, Vec<String>)>::new()
        );
    }
}
