//! CLI command definitions and handlers

pub mod analytics;
pub mod audit;
pub mod autoremove;
pub mod bottle;
pub mod bundle;
pub mod cask;
pub mod cleanup;
pub mod completions;
pub mod config;
pub mod create;
pub mod deps;
pub mod doctor;
pub mod first_run;
pub mod history;
pub mod home;
pub mod import;
pub mod info;
pub mod install;
pub mod link;
pub mod list;
pub mod lock;
pub mod mirror;
pub mod outdated;
pub mod pin;
pub mod prefix;
pub mod reinstall;
pub mod rollback;
pub mod search;
pub mod services;
pub mod snapshot;
pub mod switch;
pub mod sync;
pub mod tap;
pub mod test;
pub mod uninstall;
pub mod unlink;
pub mod unpin;
pub mod update;
pub mod upgrade;
pub mod uses;
pub mod util;
pub mod why;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// Detect the current platform string for bottle selection.
pub fn detect_platform() -> String {
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };

    if cfg!(target_os = "macos") {
        let codename = detect_macos_codename().unwrap_or(DEFAULT_MACOS_CODENAME);
        format!("{}_{}", arch, codename)
    } else {
        format!("{}_linux", arch)
    }
}

/// Fallback codename used when the macOS version cannot be determined.
///
/// Homebrew only publishes bottles for the most recent macOS releases, so
/// falling back to an old codename (e.g. `sonoma`) makes every formula look
/// like it has no bottle. Default to the newest known stable release instead.
const DEFAULT_MACOS_CODENAME: &str = "tahoe";

/// Map a macOS major version to its Homebrew bottle codename.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_codename_for_major(major: u32) -> Option<&'static str> {
    Some(match major {
        27 => "golden_gate",
        26 => "tahoe",
        15 => "sequoia",
        14 => "sonoma",
        13 => "ventura",
        12 => "monterey",
        11 => "big_sur",
        _ => return None,
    })
}

/// Detect the macOS version codename from the kernel version.
#[cfg(target_os = "macos")]
fn detect_macos_codename() -> Option<&'static str> {
    let output = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()?;

    let version = String::from_utf8_lossy(&output.stdout);
    let major: u32 = version.trim().split('.').next()?.parse().ok()?;

    macos_codename_for_major(major)
}

#[cfg(not(target_os = "macos"))]
fn detect_macos_codename() -> Option<&'static str> {
    None
}

#[derive(Parser)]
#[command(
    name = "stout",
    about = "A fast, Rust-based Homebrew-compatible package manager",
    version,
    author
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// Enable verbose output
    ///
    /// Long-only: `-v` is already claimed by several subcommands (e.g.
    /// `list --versions`), and a global short flag would clash with them.
    #[arg(long, global = true)]
    pub verbose: bool,

    /// Suppress output
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// Use a custom installation prefix
    #[arg(long, global = true, env = "STOUT_PREFIX")]
    pub prefix: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Install packages
    Install(install::Args),

    /// Uninstall packages
    Uninstall(uninstall::Args),

    /// Reinstall packages
    Reinstall(reinstall::Args),

    /// Search for packages
    Search(search::Args),

    /// Show package information
    Info(info::Args),

    /// List installed packages
    List(list::Args),

    /// Show outdated packages
    Outdated(outdated::Args),

    /// Update the formula index
    Update(update::Args),

    /// Upgrade installed packages
    Upgrade(upgrade::Args),

    /// Remove unused dependencies
    Autoremove(autoremove::Args),

    /// Remove old downloads and cache files
    Cleanup(cleanup::Args),

    /// Show dependencies of a package
    Deps(deps::Args),

    /// Show packages that depend on a given package
    Uses(uses::Args),

    /// Show why a package is installed (reverse dependency chain)
    Why(why::Args),

    /// Show package version history
    History(history::Args),

    /// Rollback a package to a previous version
    Rollback(rollback::Args),

    /// Switch between installed versions of a package
    Switch(switch::Args),

    /// Pin packages to prevent upgrades
    Pin(pin::Args),

    /// Unpin packages to allow upgrades
    Unpin(unpin::Args),

    /// Link a package (create symlinks)
    Link(link::Args),

    /// Unlink a package (remove symlinks)
    Unlink(unlink::Args),

    /// Open package homepage in browser
    Home(home::Args),

    /// Import existing Homebrew packages into Stout tracking
    Import(import::Args),

    /// Manage taps (custom formula repositories)
    Tap(tap::Args),

    /// Manage lockfiles for reproducible environments
    Lock(lock::Args),

    /// Manage background services
    Services(services::Args),

    /// Check system health
    Doctor(doctor::Args),

    /// Show stout configuration
    Config(config::Args),

    /// Generate shell completions
    Completions(completions::Args),

    /// Manage casks (applications)
    Cask(cask::Args),

    /// Manage Brewfile bundles
    Bundle(bundle::Args),

    /// Manage system snapshots
    Snapshot(snapshot::Args),

    /// Reconcile Stout state with the Homebrew Cellar
    Sync(sync::Args),

    /// Audit packages for known vulnerabilities
    Audit(audit::Args),

    /// Manage offline mirrors
    Mirror(mirror::Args),

    /// Create and manage bottles (binary packages)
    Bottle(bottle::Args),

    /// Create a new formula or cask from a URL
    Create(create::Args),

    /// Test installed formulas
    Test(test::Args),

    /// Manage anonymous usage analytics
    Analytics(analytics::Args),

    /// Manage multiple installation prefixes
    Prefix(prefix::Args),
}

impl Command {
    /// Static lower-case name of the selected subcommand.
    ///
    /// Used for local analytics/logging without pulling in reflection.
    pub fn name(&self) -> &'static str {
        match self {
            Command::Install(_) => "install",
            Command::Uninstall(_) => "uninstall",
            Command::Reinstall(_) => "reinstall",
            Command::Search(_) => "search",
            Command::Info(_) => "info",
            Command::List(_) => "list",
            Command::Outdated(_) => "outdated",
            Command::Update(_) => "update",
            Command::Upgrade(_) => "upgrade",
            Command::Autoremove(_) => "autoremove",
            Command::Cleanup(_) => "cleanup",
            Command::Deps(_) => "deps",
            Command::Uses(_) => "uses",
            Command::Why(_) => "why",
            Command::History(_) => "history",
            Command::Rollback(_) => "rollback",
            Command::Switch(_) => "switch",
            Command::Pin(_) => "pin",
            Command::Unpin(_) => "unpin",
            Command::Link(_) => "link",
            Command::Unlink(_) => "unlink",
            Command::Home(_) => "home",
            Command::Import(_) => "import",
            Command::Tap(_) => "tap",
            Command::Lock(_) => "lock",
            Command::Services(_) => "services",
            Command::Doctor(_) => "doctor",
            Command::Config(_) => "config",
            Command::Completions(_) => "completions",
            Command::Cask(_) => "cask",
            Command::Bundle(_) => "bundle",
            Command::Snapshot(_) => "snapshot",
            Command::Sync(_) => "sync",
            Command::Audit(_) => "audit",
            Command::Mirror(_) => "mirror",
            Command::Bottle(_) => "bottle",
            Command::Create(_) => "create",
            Command::Test(_) => "test",
            Command::Analytics(_) => "analytics",
            Command::Prefix(_) => "prefix",
        }
    }

    /// Whether this command can modify on-disk state (Cellar, cask apps, state
    /// files). Used to refuse running such commands as root, matching Homebrew.
    pub fn mutates_state(&self) -> bool {
        matches!(
            self,
            Command::Install(_)
                | Command::Uninstall(_)
                | Command::Reinstall(_)
                | Command::Upgrade(_)
                | Command::Update(_)
                | Command::Autoremove(_)
                | Command::Cleanup(_)
                | Command::Rollback(_)
                | Command::Switch(_)
                | Command::Link(_)
                | Command::Unlink(_)
                | Command::Import(_)
                | Command::Sync(_)
                | Command::Doctor(_)
                | Command::Cask(_)
                | Command::Bundle(_)
                | Command::Snapshot(_)
                | Command::Tap(_)
                | Command::Prefix(_)
                | Command::Bottle(_)
                | Command::Create(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_known_macos_majors() {
        assert_eq!(macos_codename_for_major(11), Some("big_sur"));
        assert_eq!(macos_codename_for_major(12), Some("monterey"));
        assert_eq!(macos_codename_for_major(13), Some("ventura"));
        assert_eq!(macos_codename_for_major(14), Some("sonoma"));
        assert_eq!(macos_codename_for_major(15), Some("sequoia"));
        assert_eq!(macos_codename_for_major(26), Some("tahoe"));
        assert_eq!(macos_codename_for_major(27), Some("golden_gate"));
    }

    #[test]
    fn unknown_macos_majors_return_none() {
        assert_eq!(macos_codename_for_major(10), None);
        assert_eq!(macos_codename_for_major(999), None);
    }

    #[test]
    fn mutating_commands_are_flagged() {
        use clap::Parser;

        let install = Cli::try_parse_from(["stout", "install", "jq"]).unwrap();
        assert!(install.command.mutates_state());
        let uninstall = Cli::try_parse_from(["stout", "uninstall", "jq"]).unwrap();
        assert!(uninstall.command.mutates_state());

        let list = Cli::try_parse_from(["stout", "list"]).unwrap();
        assert!(!list.command.mutates_state());
        let search = Cli::try_parse_from(["stout", "search", "jq"]).unwrap();
        assert!(!search.command.mutates_state());
    }
}
