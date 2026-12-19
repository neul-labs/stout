//! Update command

use super::CliContext;
use anyhow::{Context, Result};
use clap::Args as ClapArgs;
use console::style;
use indicatif::{ProgressBar, ProgressStyle};
use stout_index::{Database, IndexSync};

#[derive(ClapArgs)]
pub struct Args {
    /// Force update even if index is fresh
    #[arg(short, long)]
    pub force: bool,

    /// Skip signature verification (development only)
    #[arg(long, hide = true)]
    pub insecure: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let CliContext { paths, config } = CliContext::load_for_write()?;

    // Signature verification may only be skipped through an explicit,
    // deliberately awkward escape hatch: the operator must both pass
    // `--insecure` *and* set STOUT_ALLOW_INSECURE_INDEX, and it is always
    // called out loudly.
    if args.insecure {
        if std::env::var_os("STOUT_ALLOW_INSECURE_INDEX").is_none() {
            anyhow::bail!(
                "--insecure disables signature verification. Set \
                 STOUT_ALLOW_INSECURE_INDEX=1 to confirm you understand the risk \
                 (intended for local testing only)."
            );
        }
        crate::output::report_error(
            "Running without signature verification (STOUT_ALLOW_INSECURE_INDEX) — the index is UNTRUSTED",
        );
    }

    // A bundle is a fixed snapshot: `CliContext::load_for_write` already
    // installed its index and there is no server to ask for a newer one.
    if let Some(bundle) = super::mirror_bundle::active() {
        let (formulas, casks) = bundle.counts();
        crate::outln!(
            "\n{} {} ({} formulas, {} casks)",
            style("Using offline bundle").green().bold(),
            bundle.root().display(),
            formulas,
            casks
        );
        crate::outln!(
            "  {}",
            style("A bundle is a fixed snapshot; re-create it to pick up newer packages.").dim()
        );
    } else {
        update_index(&args, &config, &paths).await?;
    }

    // Run Homebrew sync if configured
    if config.sync.sync_on_update {
        crate::outln!("\n{}...", style("Syncing with Homebrew").cyan());
        match super::sync::run_auto_sync(&paths).await {
            Ok(0) => {
                crate::outln!("  {}", style("State is in sync with Homebrew.").dim());
            }
            Ok(n) => {
                crate::outln!("  {} Synced {} changes", style("✓").green(), n);
            }
            Err(e) => {
                crate::output::warn(format!("Homebrew sync failed: {}", e));
            }
        }
    }

    crate::outln!(
        "\n{}",
        style("Run 'stout search <query>' to find packages").dim()
    );

    Ok(())
}

/// Fetch the index from the configured source and install it locally.
async fn update_index(
    args: &Args,
    config: &stout_state::Config,
    paths: &stout_state::Paths,
) -> Result<()> {
    let sync = if args.insecure {
        IndexSync::permissive(Some(&config.index.base_url), &paths.stout_dir)?
    } else {
        super::index_sync(config, paths)?
    };

    // Open database to check current version
    let existing_db = Database::open(paths.index_db());

    let needs_update = match &existing_db {
        Ok(db) => args.force || sync.check_update(db).await?.is_some(),
        Err(_) => true, // No existing database, need to download
    };

    if needs_update {
        // Show progress spinner
        let spinner = ProgressBar::new_spinner();
        spinner.set_style(
            ProgressStyle::default_spinner()
                .template("{spinner:.cyan} {msg}")
                .unwrap()
                .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"),
        );
        spinner.set_message("Fetching index...");
        spinner.enable_steady_tick(std::time::Duration::from_millis(80));

        // Download index
        let manifest = sync
            .sync_index(paths.index_db())
            .await
            .context("Failed to sync index")?;

        spinner.finish_and_clear();

        // Show result
        crate::outln!(
            "\n{} to {} ({} formulas)",
            style("Updated").green().bold(),
            style(&manifest.version).cyan(),
            manifest.formula_count()
        );

        // Show signature info
        if let Some(signed_at) = manifest.signed_at {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let age_hours = (now.saturating_sub(signed_at)) / 3600;
            if manifest.signature.is_some() {
                crate::outln!(
                    "{} {}",
                    style("✓ Signature verified").green(),
                    style(format!("(signed {}h ago)", age_hours)).dim()
                );
            }
        }

        // Save manifest locally (atomic, so a crash cannot truncate it).
        let manifest_json = serde_json::to_string_pretty(&manifest)?;
        stout_state::write_atomic(paths.manifest(), manifest_json)?;
    } else {
        let db = existing_db?;
        let version = db.version()?.unwrap_or_else(|| "unknown".to_string());
        let count = db.formula_count().unwrap_or(0);
        crate::outln!(
            "\n{} {} ({} formulas)",
            style("Up to date").green().bold(),
            style(&version).cyan(),
            count
        );
    }

    Ok(())
}
