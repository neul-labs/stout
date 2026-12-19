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
    /// Formula or cask to open homepage for
    pub formula: Option<String>,
}

pub async fn run(args: Args) -> Result<()> {
    let paths = Paths::default();
    let config = Config::load(&paths)?;

    // If no formula specified, open stout/homebrew homepage
    let url = if let Some(ref name) = args.formula {
        let db = Database::open(paths.index_db())
            .context("Failed to open index. Run 'stout update' first.")?;

        if !db.is_initialized()? {
            bail!("Index not initialized. Run 'stout update' first.");
        }

        // Try to get formula info
        let sync = IndexSync::with_security_policy(
            Some(&config.index.base_url),
            &paths.stout_dir,
            config.security.to_security_policy(),
        )?;

        // Try as formula first
        if let Ok(formula) = sync.fetch_formula_cached(name, None).await {
            if let Some(homepage) = formula.homepage {
                homepage
            } else {
                bail!("Formula '{}' has no homepage", name);
            }
        } else if let Ok(cask) = sync.fetch_cask_cached(name, None).await {
            // Try as cask
            if let Some(homepage) = cask.homepage {
                homepage
            } else {
                bail!("Cask '{}' has no homepage", name);
            }
        } else {
            bail!("Formula or cask '{}' not found", name);
        }
    } else {
        // Default to Homebrew homepage
        "https://brew.sh".to_string()
    };

    println!(
        "{} Opening {}",
        style("==>").blue().bold(),
        style(&url).cyan().underlined()
    );

    open_url(&url)?;

    Ok(())
}

/// Open a URL in the default browser
fn open_url(url: &str) -> Result<()> {
    // Formula homepages are untrusted input. Only hand http(s) URLs to the
    // browser, and never to a shell.
    if !url.starts_with("http://") && !url.starts_with("https://") {
        bail!("Refusing to open non-HTTP URL: {}", url);
    }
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
        // Do not use `cmd /C start`: cmd re-parses `&`/`|` in the URL and
        // could execute arbitrary commands. rundll32 takes the URL as a single
        // argument without a shell.
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
            .context("Failed to open URL")?;
    }

    Ok(())
}
