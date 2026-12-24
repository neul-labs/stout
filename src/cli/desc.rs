//! Desc command - show or search package descriptions

use anyhow::{bail, Result};
use clap::Args as ClapArgs;
use stout_index::{Database, FormulaInfo};
use stout_state::Paths;

#[derive(ClapArgs)]
pub struct Args {
    /// Package names to describe
    pub names: Vec<String>,

    /// Search names and descriptions
    #[arg(long, conflicts_with = "names")]
    pub search: Option<String>,
}

fn describe(db: &Database, names: &[String], search: Option<&str>) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    if let Some(query) = search {
        for formula in db.search(query, 20)? {
            if let Some(desc) = formula.desc {
                lines.push(format!("{}: {}", formula.name, desc));
            }
        }
        for cask in db.search_casks(query, 20)? {
            if let Some(desc) = cask.desc {
                lines.push(format!("{}: {}", cask.token, desc));
            }
        }
        return Ok(lines);
    }
    for name in names {
        if let Some(formula) = db.get_formula(name)? {
            if let Some(desc) = formula.desc {
                lines.push(format!("{}: {}", formula.name, desc));
            }
        } else if let Some(cask) = db.get_cask(name)? {
            if let Some(desc) = cask.desc {
                lines.push(format!("{}: {}", cask.token, desc));
            }
        } else {
            bail!("Formula or cask '{}' not found", name);
        }
    }
    Ok(lines)
}

pub async fn run(args: Args) -> Result<()> {
    let paths = Paths::default();
    let db = Database::open(paths.index_db())?;
    if !db.is_initialized()? {
        bail!("Index not initialized. Run 'stout update' first.");
    }
    if args.names.is_empty() && args.search.is_none() {
        bail!("Specify package names or --search");
    }
    for line in describe(&db, &args.names, args.search.as_deref())? {
        println!("{}", line);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::describe;
    use stout_index::{CaskInfo, Database, FormulaInfo};

    #[test]
    fn describes_formulae_and_casks() {
        let mut db = Database::open_memory().unwrap();
        let tx = db.transaction().unwrap();
        tx.upsert_formula(&FormulaInfo {
            name: "jq".into(),
            version: "1".into(),
            revision: 0,
            desc: Some("JSON processor".into()),
            homepage: None,
            license: None,
            tap: "core".into(),
            deprecated: false,
            disabled: false,
            has_bottle: false,
            json_hash: None,
        })
        .unwrap();
        tx.upsert_cask(&CaskInfo {
            token: "iterm2".into(),
            name: None,
            version: "1".into(),
            desc: Some("Terminal".into()),
            homepage: None,
            tap: "core".into(),
            deprecated: false,
            disabled: false,
            artifact_type: None,
            json_hash: None,
        })
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            describe(&db, &["jq".into(), "iterm2".into()], None).unwrap(),
            vec!["jq: JSON processor", "iterm2: Terminal"]
        );
        assert!(describe(&db, &["missing".into()], None).is_err());
    }
}
