//! Tap command for managing custom formula repositories

use super::CliContext;
use anyhow::{bail, Result};
use clap::{Args as ClapArgs, Subcommand};
use console::style;
use stout_state::{Paths, Tap, TapManager};

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<TapCommand>,

    /// Tap to add (shorthand for `tap add <TAP>`)
    #[arg(value_name = "TAP")]
    pub name: Option<String>,
}

#[derive(Subcommand)]
pub enum TapCommand {
    /// Add a new tap
    Add {
        /// Tap name (e.g., user/repo or full URL)
        name: String,

        /// Custom URL for the tap's index
        #[arg(long)]
        url: Option<String>,
    },

    /// Remove a tap
    Remove {
        /// Tap name to remove
        name: String,
    },

    /// List all taps
    List,
}

pub async fn run(args: Args) -> Result<()> {
    let CliContext { paths, .. } = CliContext::load()?;

    match args.command {
        Some(TapCommand::Add { name, url }) => add_tap(&paths, &name, url.as_deref()).await,
        Some(TapCommand::Remove { name }) => remove_tap(&paths, &name),
        Some(TapCommand::List) | None => match args.name {
            // `stout tap <user/repo>` is shorthand for `stout tap add <user/repo>`.
            Some(name) => add_tap(&paths, &name, None).await,
            None => list_taps(&TapManager::load(&paths)?),
        },
    }
}

async fn add_tap(paths: &Paths, name: &str, custom_url: Option<&str>) -> Result<()> {
    let (tap_name, url) = if let Some(url) = custom_url {
        (name.to_string(), url.to_string())
    } else if name.contains('/') && !name.contains("://") {
        // Format: user/repo -> GitHub URL with homebrew- prefix
        // Homebrew tap naming convention: user/repo -> user/homebrew-repo
        let parts: Vec<&str> = name.splitn(2, '/').collect();
        let url = format!(
            "https://raw.githubusercontent.com/{}/homebrew-{}/main",
            parts[0], parts[1]
        );
        (name.to_string(), url)
    } else if name.starts_with("http://") || name.starts_with("https://") {
        // Full URL provided
        let tap_name = name
            .trim_end_matches('/')
            .rsplit('/')
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("/");
        (tap_name, name.to_string())
    } else {
        bail!("Invalid tap format. Use 'user/repo' or provide a URL with --url");
    };

    // Read-only check against the current file so an existing tap is reported
    // without doing any (slow) network work.
    if TapManager::load(paths)?.contains(&tap_name) {
        crate::outln!("{} Tap '{}' is already added", style("•").dim(), tap_name);
        return Ok(());
    }

    // Verify the tap exists by checking the GitHub repository
    crate::outln!("{}...", style(format!("Adding tap {}", tap_name)).cyan());

    stout_util::install_crypto_provider();
    let client = stout_util::client_builder()?
        .user_agent(concat!("stout/", env!("CARGO_PKG_VERSION")))
        .build()?;

    // For user/repo taps, verify the GitHub repo exists
    // The verification URL is the GitHub repo page, not a manifest.json
    let verify_url = if custom_url.is_some() {
        // For custom URLs, try the URL directly
        url.trim_end_matches('/').to_string()
    } else if name.contains('/') && !name.contains("://") {
        let parts: Vec<&str> = name.splitn(2, '/').collect();
        format!("https://github.com/{}/homebrew-{}", parts[0], parts[1])
    } else {
        url.trim_end_matches('/').to_string()
    };

    let response = client.head(&verify_url).send().await;
    match response {
        Ok(resp) if resp.status().is_success() => {
            // Repo exists, add the tap
            let tap = Tap {
                name: tap_name.clone(),
                url: url.clone(),
                pinned: false,
            };

            // Apply under the state lock. `false` means a concurrent run added
            // the same tap while the repository was being verified.
            let (_, added) = TapManager::update_with_async(paths, |manager| {
                if manager.contains(&tap_name) {
                    return Ok(false);
                }
                manager.add(tap.clone());
                Ok(true)
            })
            .await?;
            if !added {
                crate::outln!("{} Tap '{}' is already added", style("•").dim(), tap_name);
                return Ok(());
            }

            crate::outln!("\n{} Added tap '{}'", style("✓").green(), tap_name);
            crate::outln!("  {}: {}", style("URL").dim(), url);
            crate::outln!(
                "\n{}",
                style("Run 'stout update' to sync the new tap").dim()
            );
        }
        Ok(resp) => {
            bail!(
                "Tap '{}' not found at {} (HTTP {})",
                tap_name,
                verify_url,
                resp.status()
            );
        }
        Err(e) => {
            bail!("Failed to verify tap '{}': {}", tap_name, e);
        }
    }

    Ok(())
}

fn remove_tap(paths: &Paths, name: &str) -> Result<()> {
    if TapManager::load(paths)?.get(name).is_none() {
        bail!("Tap '{}' is not installed", name);
    }

    // Don't allow removing the core tap
    if name == "homebrew/core" || name == "neul-labs/stout-index" {
        bail!("Cannot remove the core tap");
    }

    // Re-load under the lock so a tap added concurrently is not dropped.
    let (_, removed) = TapManager::update_with(paths, |manager| {
        let existed = manager.contains(name);
        manager.remove(name);
        Ok(existed)
    })?;
    if !removed {
        bail!("Tap '{}' is not installed", name);
    }

    crate::outln!("{} Removed tap '{}'", style("✓").green(), name);

    Ok(())
}

fn list_taps(manager: &TapManager) -> Result<()> {
    let taps = manager.list();

    if taps.is_empty() {
        crate::outln!("\n{}", style("No taps configured.").dim());
        crate::outln!("{}", style("Run 'stout tap add <name>' to add a tap").dim());
        return Ok(());
    }

    crate::outln!("\n{}:\n", style("Installed taps").cyan());

    for tap in taps {
        let pinned = if tap.pinned {
            format!(" {}", style("(pinned)").yellow())
        } else {
            String::new()
        };

        crate::outln!("  {} {}{}", style("•").green(), tap.name, pinned);
        crate::outln!("    {}", style(&tap.url).dim());
    }

    crate::outln!();
    Ok(())
}
