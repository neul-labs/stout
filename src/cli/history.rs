//! History command - show package version history

use super::CliContext;
use anyhow::Result;
use clap::Args as ClapArgs;
use console::style;
use serde::Serialize;
use stout_state::{HistoryAction, PackageHistory};

#[derive(ClapArgs)]
pub struct Args {
    /// Formula to show history for (omit for all packages)
    pub formula: Option<String>,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,

    /// Show only the last N entries
    #[arg(long, short = 'n')]
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
struct HistoryOutput {
    packages: Vec<PackageHistoryOutput>,
}

#[derive(Debug, Serialize)]
struct PackageHistoryOutput {
    name: String,
    entries: Vec<EntryOutput>,
}

#[derive(Debug, Serialize)]
struct EntryOutput {
    version: String,
    revision: u32,
    action: String,
    timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    from_version: Option<String>,
}

pub async fn run(args: Args) -> Result<()> {
    // Pure informational output: nothing to print under `--quiet`.
    if !args.json && crate::output::is_quiet() {
        return Ok(());
    }

    let CliContext { paths, .. } = CliContext::load()?;
    let history = PackageHistory::load(&paths)?;

    if let Some(formula) = &args.formula {
        // Show history for specific formula
        let entries = history.get(formula);

        if entries.as_ref().is_none_or(|e| e.is_empty()) {
            if args.json {
                crate::outln!("{{\"packages\": []}}");
            } else {
                crate::outln!("No history found for {}", style(formula).cyan());
            }
            return Ok(());
        }

        let entries = entries.expect("checked that entries is Some above");
        let entries: Vec<_> = if let Some(limit) = args.limit {
            entries.iter().rev().take(limit).collect()
        } else {
            entries.iter().rev().collect()
        };

        if args.json {
            let output = HistoryOutput {
                packages: vec![PackageHistoryOutput {
                    name: formula.clone(),
                    entries: entries
                        .iter()
                        .map(|e| EntryOutput {
                            version: e.version.clone(),
                            revision: e.revision,
                            action: e.action.as_str().to_string(),
                            timestamp: e.timestamp.clone(),
                            from_version: e.from_version.clone(),
                        })
                        .collect(),
                }],
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            crate::outln!(
                "{} History for {}",
                style("==>").blue().bold(),
                style(formula).cyan().bold()
            );
            crate::outln!();

            for entry in entries {
                print_entry(formula, entry);
            }
        }
    } else {
        // Show history for all packages
        if history.packages.is_empty() {
            if args.json {
                crate::outln!("{{\"packages\": []}}");
            } else {
                crate::outln!("No package history found");
            }
            return Ok(());
        }

        if args.json {
            let mut packages = Vec::new();
            for (name, entries) in &history.packages {
                let entries: Vec<_> = if let Some(limit) = args.limit {
                    entries.iter().rev().take(limit).collect()
                } else {
                    entries.iter().rev().collect()
                };

                packages.push(PackageHistoryOutput {
                    name: name.clone(),
                    entries: entries
                        .iter()
                        .map(|e| EntryOutput {
                            version: e.version.clone(),
                            revision: e.revision,
                            action: e.action.as_str().to_string(),
                            timestamp: e.timestamp.clone(),
                            from_version: e.from_version.clone(),
                        })
                        .collect(),
                });
            }
            packages.sort_by(|a, b| a.name.cmp(&b.name));

            let output = HistoryOutput { packages };
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            crate::outln!(
                "{} Package History ({} packages)",
                style("==>").blue().bold(),
                history.packages.len()
            );
            crate::outln!();

            let mut names: Vec<_> = history.packages.keys().collect();
            names.sort();

            for name in names {
                let entries = history.packages.get(name).ok_or_else(|| {
                    anyhow::anyhow!("package '{}' in history but not found", name)
                })?;
                let entries: Vec<_> = if let Some(limit) = args.limit {
                    entries.iter().rev().take(limit).collect()
                } else {
                    entries.iter().rev().collect()
                };

                crate::outln!("{}", style(name).cyan().bold());
                for entry in entries {
                    print_entry(name, entry);
                }
                crate::outln!();
            }
        }
    }

    Ok(())
}

fn print_entry(_name: &str, entry: &stout_state::HistoryEntry) {
    let action_style = match entry.action {
        HistoryAction::Install => style("install").green(),
        HistoryAction::Upgrade => style("upgrade").blue(),
        HistoryAction::Downgrade => style("downgrade").yellow(),
        HistoryAction::Reinstall => style("reinstall").cyan(),
        HistoryAction::Uninstall => style("uninstall").red(),
        HistoryAction::Unknown => style("unknown").dim(),
    };

    let version_str = if entry.revision > 0 {
        format!("{}_{}", entry.version, entry.revision)
    } else {
        entry.version.clone()
    };

    let from_str = if let Some(from) = &entry.from_version {
        let from_rev = entry.from_revision.unwrap_or(0);
        if from_rev > 0 {
            format!(" (from {}_{})", from, from_rev)
        } else {
            format!(" (from {})", from)
        }
    } else {
        String::new()
    };

    crate::outln!(
        "  {} {} {} {}",
        style(&entry.timestamp).dim(),
        action_style,
        style(&version_str).white().bold(),
        style(&from_str).dim()
    );
}
