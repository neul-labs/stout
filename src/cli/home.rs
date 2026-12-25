//! Home command - open the homepage of a package in the browser

use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;
use stout_index::{Database, IndexSync};
use stout_state::{Config, Paths};
#[cfg(target_os = "linux")]
use tracing::warn;

#[derive(ClapArgs)]
pub struct Args {
    /// Formulae or casks to open homepages for
    pub names: Vec<String>,

    /// Only look up formulae
    #[arg(long, conflicts_with = "cask")]
    pub formula: bool,

    /// Only look up casks
    #[arg(long)]
    pub cask: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let paths = Paths::default();
    let config = Config::load(&paths)?;

    if args.names.is_empty() {
        let url = "https://brew.sh".to_string();
        println!(
            "{} Opening {}",
            style("==>").blue().bold(),
            style(&url).cyan().underlined()
        );
        open_url(&url)?;
        return Ok(());
    }

    let db = Database::open(paths.index_db())
        .context("Failed to open index. Run 'stout update' first.")?;
    if !db.is_initialized()? {
        bail!("Index not initialized. Run 'stout update' first.");
    }

    for name in &args.names {
        let url = match db_homepage(&db, name, args.formula, args.cask)? {
            Some(url) => url,
            None => fetch_homepage(&config, &paths, name, args.formula, args.cask).await?,
        };
        println!(
            "{} Opening {}",
            style("==>").blue().bold(),
            style(&url).cyan().underlined()
        );
        open_url(&url)?;
    }

    Ok(())
}

fn db_homepage(
    db: &Database,
    name: &str,
    formula_only: bool,
    cask_only: bool,
) -> Result<Option<String>> {
    if !cask_only {
        if let Some(formula) = db.get_formula(name)? {
            return Ok(formula.homepage);
        }
    }
    if !formula_only {
        if let Some(cask) = db.get_cask(name)? {
            return Ok(cask.homepage);
        }
    }
    Ok(None)
}

async fn fetch_homepage(
    config: &Config,
    paths: &Paths,
    name: &str,
    formula_only: bool,
    cask_only: bool,
) -> Result<String> {
    let sync = IndexSync::with_security_policy(
        Some(&config.index.base_url),
        &paths.stout_dir,
        config.security.to_security_policy(),
    )?;
    if !cask_only {
        if let Ok(formula) = sync.fetch_formula_cached(name, None).await {
            if let Some(homepage) = formula.homepage {
                return Ok(homepage);
            }
            bail!("Formula '{}' has no homepage", name);
        }
    }
    if !formula_only {
        if let Ok(cask) = sync.fetch_cask_cached(name, None).await {
            if let Some(homepage) = cask.homepage {
                return Ok(homepage);
            }
            bail!("Cask '{}' has no homepage", name);
        }
    }
    bail!("Formula or cask '{}' not found", name);
}

#[cfg(test)]
mod tests {
    use super::db_homepage;
    use stout_index::{CaskInfo, Database, FormulaInfo};

    #[test]
    fn resolves_homepage_from_local_index() {
        let mut db = Database::open_memory().unwrap();
        let tx = db.transaction().unwrap();
        tx.upsert_formula(&FormulaInfo {
            name: "jq".into(),
            version: "1".into(),
            revision: 0,
            desc: None,
            homepage: Some("https://jqlang.github.io/jq".into()),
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
            desc: None,
            homepage: Some("https://iterm2.com".into()),
            tap: "core".into(),
            deprecated: false,
            disabled: false,
            artifact_type: None,
            json_hash: None,
        })
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            db_homepage(&db, "jq", false, false).unwrap().as_deref(),
            Some("https://jqlang.github.io/jq")
        );
        assert_eq!(
            db_homepage(&db, "iterm2", false, false).unwrap().as_deref(),
            Some("https://iterm2.com")
        );
        assert!(db_homepage(&db, "jq", false, true).unwrap().is_none());
    }
}

/// Open a URL in the default browser
fn open_url(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .context("Failed to open URL")?;
    }

    #[cfg(target_os = "linux")]
    {
        // Try xdg-open first, then common browsers
        if let Err(e) = std::process::Command::new("xdg-open").arg(url).spawn() {
            warn!("Failed to open URL with xdg-open: {}", e);
            // Fallback to common browsers
            for browser in &["firefox", "chromium", "google-chrome", "brave"] {
                if std::process::Command::new(browser).arg(url).spawn().is_ok() {
                    return Ok(());
                }
            }
            bail!("Could not find a browser to open URL. Install xdg-utils or a web browser.");
        }
    }

    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", url])
            .spawn()
            .context("Failed to open URL")?;
    }

    Ok(())
}
