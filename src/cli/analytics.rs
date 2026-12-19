//! Analytics command - manage opt-in usage analytics
//!
//! stout respects user privacy. Analytics are:
//! - Completely opt-in (disabled by default)
//! - Anonymous (no personally identifiable information)
//! - Transparent (you can see what's collected)

use anyhow::Result;
use clap::{Args as ClapArgs, Subcommand};
use console::style;
use stout_state::{Config, Paths};

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<AnalyticsCommand>,
}

#[derive(Subcommand)]
pub enum AnalyticsCommand {
    /// Enable anonymous usage analytics
    On,

    /// Disable usage analytics
    Off,

    /// Show current analytics status
    Status,

    /// Show what data would be collected
    What,
}

pub async fn run(args: Args) -> Result<()> {
    match args.command {
        Some(AnalyticsCommand::On) => run_on().await,
        Some(AnalyticsCommand::Off) => run_off().await,
        Some(AnalyticsCommand::Status) | None => run_status().await,
        Some(AnalyticsCommand::What) => run_what().await,
    }
}

async fn run_on() -> Result<()> {
    let paths = Paths::default();
    let mut config = Config::load(&paths)?;

    config.analytics.enabled = true;
    config.save(&paths)?;

    crate::output::say(format!(
        "\n{} Analytics enabled\n",
        style("✓").green().bold()
    ));

    crate::output::say("Thank you for helping improve stout!");
    crate::output::say(format!(
        "Run '{}' to see what data is collected.\n",
        style("stout analytics what").cyan()
    ));

    Ok(())
}

async fn run_off() -> Result<()> {
    let paths = Paths::default();
    let mut config = Config::load(&paths)?;

    config.analytics.enabled = false;
    config.save(&paths)?;

    crate::output::say(format!(
        "\n{} Analytics disabled\n",
        style("✓").green().bold()
    ));

    Ok(())
}

async fn run_status() -> Result<()> {
    if crate::output::is_quiet() {
        return Ok(());
    }

    let paths = Paths::default();
    let config = Config::load(&paths)?;

    println!("\n{}\n", style("Analytics Status").cyan().bold());

    if config.analytics.enabled {
        println!("  Status: {}", style("Enabled").green());
        println!(
            "\n  Run '{}' to disable.",
            style("stout analytics off").cyan()
        );
    } else {
        println!("  Status: {}", style("Disabled").dim());
        println!(
            "\n  Run '{}' to enable.",
            style("stout analytics on").cyan()
        );
    }

    println!(
        "  Run '{}' to see what data is collected.\n",
        style("stout analytics what").cyan()
    );

    Ok(())
}

async fn run_what() -> Result<()> {
    if crate::output::is_quiet() {
        return Ok(());
    }

    println!(
        "\n{}\n",
        style("What stout collects (when enabled)").cyan().bold()
    );

    println!("{}:", style("Anonymous usage data").bold());
    println!("  • Commands used (install, search, update, etc.)");
    println!("  • Package names installed/searched");
    println!("  • stout version");
    println!("  • Operating system and architecture");
    println!("  • Success/failure status of operations");
    println!();

    println!("{}:", style("What we DO NOT collect").bold());
    println!("  • IP addresses (not logged)");
    println!("  • User identifiers");
    println!("  • File paths or contents");
    println!("  • Custom tap information");
    println!("  • Environment variables");
    println!("  • Any personal information");
    println!();

    println!("{}:", style("Why we collect this").bold());
    println!("  • Understand which packages are most popular");
    println!("  • Identify common errors to fix");
    println!("  • Prioritize development efforts");
    println!();

    println!("{}:", style("Data handling").bold());
    println!("  • Data is aggregated and anonymized");
    println!("  • No individual usage is tracked");
    println!(
        "  • You can disable at any time with '{}'\n",
        style("stout analytics off").cyan()
    );

    Ok(())
}

/// Record an analytics event locally (only if analytics are enabled).
///
/// No network request is made and no personally identifiable information is
/// stored: the record contains only the caller-supplied event name, the
/// package/command payload, stout's version, the OS/arch, and a timestamp.
/// Events are appended as one JSON object per line to `analytics-events.jsonl`
/// inside the stout state directory so users can inspect exactly what is kept.
pub async fn record_event(event_type: &str, data: &str) -> Result<()> {
    let paths = Paths::default();
    let config = Config::load(&paths)?;

    if !config.analytics.enabled {
        return Ok(());
    }

    let log_path = paths.stout_dir.join("analytics-events.jsonl");
    record_event_to(&log_path, event_type, data)?;

    tracing::debug!("Recorded analytics event '{}' locally", event_type);

    Ok(())
}

/// Append a single event record to `path`. Split out from [`record_event`] so
/// it can be tested without touching the user's real configuration.
fn record_event_to(
    path: &std::path::Path,
    event_type: &str,
    data: &str,
) -> Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let event = serde_json::json!({
        "event": event_type,
        "data": data,
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "timestamp": stout_state::now_rfc3339(),
    });

    let mut line = serde_json::to_string(&event)?;
    line.push('\n');

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_analytics_command_variants() {
        // Verify all command variants exist
        let _on = AnalyticsCommand::On;
        let _off = AnalyticsCommand::Off;
        let _status = AnalyticsCommand::Status;
        let _what = AnalyticsCommand::What;
    }

    #[test]
    fn record_event_to_appends_valid_json_lines() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "stout-analytics-test-{}-{}.jsonl",
            std::process::id(),
            uniq
        ));
        let _ = std::fs::remove_file(&path);

        record_event_to(&path, "install", "wget").unwrap();
        record_event_to(&path, "search", "curl").unwrap();

        let contents = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2, "each call appends exactly one record");

        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["event"], "install");
        assert_eq!(first["data"], "wget");
        assert_eq!(first["version"], env!("CARGO_PKG_VERSION"));
        assert!(first["timestamp"].is_string());
        // No PII fields should ever be present.
        assert!(first.get("user").is_none());
        assert!(first.get("hostname").is_none());
        assert!(first.get("path").is_none());

        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["event"], "search");

        std::fs::remove_file(&path).unwrap();
    }
}
