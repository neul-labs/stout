//! CLI command definitions and handlers

pub mod audit;
pub mod autoremove;
pub mod bottle;
pub mod bundle;
pub mod candidates;
pub mod cleanup;
pub mod completions;
pub mod config;
pub mod create;
pub mod depgraph;
pub mod deps;
pub mod doctor;
pub mod first_run;
pub mod history;
pub mod home;
pub mod import;
pub mod info;
pub mod install;
pub mod link;
#[cfg(target_os = "macos")]
pub mod linkage_cache;
pub mod list;
pub mod lock;
#[cfg(feature = "man")]
pub mod man;
pub mod mirror;
pub mod mirror_bundle;
pub mod outdated;
pub mod pin;
pub mod pipeline;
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
use stout_index::IndexSync;
use stout_state::{Config, Paths};

/// Shared per-invocation setup: resolved paths and loaded configuration.
///
/// Commands used to repeat `Paths::default()` + `Config::load()` (and often
/// `ensure_dirs()`) at the top of every handler. Build it once here.
pub struct CliContext {
    pub paths: Paths,
    pub config: Config,
}

impl CliContext {
    /// Load paths and config without creating directories.
    pub fn load() -> anyhow::Result<Self> {
        let paths = Paths::default();
        let mut config = Config::load(&paths)?;

        // `--mirror` / `STOUT_MIRROR` overrides the index base URL. The flag is
        // exported into the environment in `main`, so both spellings land here
        // and every command that already uses `CliContext` or `index_sync`
        // honours the override.
        if let Some(url) = std::env::var_os("STOUT_MIRROR") {
            config.index.base_url = url.to_string_lossy().into_owned();
        }

        // A `stout mirror create` bundle is consumed from disk, not synced over
        // HTTP. Detect it once here so every command sees the same answer.
        mirror_bundle::detect(&config.index.base_url)?;

        Ok(Self { paths, config })
    }

    /// Load paths and config, creating the stout state directories.
    pub fn load_for_write() -> anyhow::Result<Self> {
        let ctx = Self::load()?;
        ctx.paths.ensure_dirs()?;

        // Mutating commands need an index. When `--mirror` points at a bundle,
        // that bundle *is* the index source; seeding it here means `install`,
        // `upgrade` and friends work offline without a separate `stout update`.
        if let Some(bundle) = mirror_bundle::active() {
            bundle.install_index(&ctx.paths, &ctx.config.security.to_security_policy(), false)?;
        }

        Ok(ctx)
    }
}

pub use stout_util::detect_platform;

/// Build an index client for the configured server and security policy.
pub fn index_sync(config: &Config, paths: &Paths) -> anyhow::Result<IndexSync> {
    Ok(IndexSync::with_security_policy(
        Some(&config.index.base_url),
        &paths.stout_dir,
        config.security.to_security_policy(),
    )?)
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

    /// Use an alternative index source (a mirror or an offline bundle)
    ///
    /// For an index mirror the URL must serve the same layout as the upstream
    /// index (`manifest.json`, `formulas/index.db.zst`,
    /// `casks/index.db.zst`). A `stout mirror create` bundle is used from disk:
    /// `--mirror=file:///path/to/bundle`.
    #[arg(long, global = true, env = "STOUT_MIRROR")]
    pub mirror: Option<String>,

    /// Use a custom installation prefix
    #[arg(long, global = true, env = "STOUT_PREFIX")]
    pub prefix: Option<PathBuf>,
}

macro_rules! define_commands {
    ($(
        $(@[$($cfg:tt)*])?
        $(#[$meta:meta])*
        $variant:ident($module:ident) => $name:literal, $mutates:literal
    ),* $(,)?) => {
        #[derive(Subcommand)]
        pub enum Command {
            $( $(#[cfg($($cfg)*)])? $(#[$meta])* $variant($module::Args), )*
        }

        impl Command {
            /// Static lower-case name of the selected subcommand.
            pub fn name(&self) -> &'static str {
                match self { $( $(#[cfg($($cfg)*)])? Self::$variant(_) => $name, )* }
            }

            /// Whether this command can modify on-disk state (Cellar, cask
            /// apps, state files). Used to refuse running such commands as
            /// root, matching Homebrew.
            pub fn mutates_state(&self) -> bool {
                match self { $( $(#[cfg($($cfg)*)])? Self::$variant(_) => $mutates, )* }
            }

            /// Whether this command mutates the installation prefix (kegs,
            /// symlinks, app bundles) and must hold the prefix-wide mutation
            /// lock for its whole run.
            ///
            /// This is narrower than [`Self::mutates_state`]: long-running
            /// commands such as `mirror serve` and state-only edits do not
            /// take the lock. Commands that delegate to the installer
            /// (`bundle install`, `snapshot restore`, `doctor --fix`) are
            /// included so the delegated work is still serialised.
            pub fn locks_prefix(&self) -> bool {
                matches!(
                    self,
                    Self::Install(_)
                        | Self::Uninstall(_)
                        | Self::Reinstall(_)
                        | Self::Upgrade(_)
                        | Self::Autoremove(_)
                        | Self::Cleanup(_)
                        | Self::Rollback(_)
                        | Self::Switch(_)
                        | Self::Link(_)
                        | Self::Unlink(_)
                        | Self::Sync(_)
                        | Self::Import(_)
                        | Self::Doctor(_)
                        | Self::Bundle(_)
                        | Self::Snapshot(_)
                )
            }

            /// Dispatch to the selected command handler.
            pub async fn run(self) -> anyhow::Result<()> {
                match self { $( $(#[cfg($($cfg)*)])? Self::$variant(args) => $module::run(args).await, )* }
            }
        }
    };
}

define_commands! {
    /// Install packages
    Install(install) => "install", true,
    /// Uninstall packages
    Uninstall(uninstall) => "uninstall", true,
    /// Reinstall packages
    Reinstall(reinstall) => "reinstall", true,
    /// Search for packages
    Search(search) => "search", false,
    /// Show package information
    Info(info) => "info", false,
    /// List installed packages
    List(list) => "list", false,
    /// Show outdated packages
    Outdated(outdated) => "outdated", false,
    /// Update the formula index
    Update(update) => "update", true,
    /// Upgrade installed packages
    Upgrade(upgrade) => "upgrade", true,
    /// Remove unused dependencies
    Autoremove(autoremove) => "autoremove", true,
    /// Remove old downloads and cache files
    Cleanup(cleanup) => "cleanup", true,
    /// Show dependencies of a package
    Deps(deps) => "deps", false,
    /// Show packages that depend on a given package
    Uses(uses) => "uses", false,
    /// Show why a package is installed (reverse dependency chain)
    Why(why) => "why", false,
    /// Show package version history
    History(history) => "history", false,
    /// Rollback a package to a previous version
    Rollback(rollback) => "rollback", true,
    /// Switch between installed versions of a package
    Switch(switch) => "switch", true,
    /// Pin packages to prevent upgrades
    Pin(pin) => "pin", true,
    /// Unpin packages to allow upgrades
    Unpin(unpin) => "unpin", true,
    /// Link a package (create symlinks)
    Link(link) => "link", true,
    /// Unlink a package (remove symlinks)
    Unlink(unlink) => "unlink", true,
    /// Open package homepage in browser
    Home(home) => "home", false,
    /// Import existing Homebrew packages into Stout tracking
    Import(import) => "import", true,
    /// Manage taps (custom formula repositories)
    Tap(tap) => "tap", true,
    /// Manage lockfiles for reproducible environments
    Lock(lock) => "lock", true,
    /// Manage background services
    Services(services) => "services", true,
    /// Check system health
    Doctor(doctor) => "doctor", true,
    /// Show stout configuration
    Config(config) => "config", false,
    /// Generate shell completions
    Completions(completions) => "completions", false,
    /// Manage Brewfile bundles
    Bundle(bundle) => "bundle", true,
    /// Manage system snapshots
    Snapshot(snapshot) => "snapshot", true,
    /// Reconcile Stout state with the Homebrew Cellar
    Sync(sync) => "sync", true,
    /// Audit packages for known vulnerabilities
    Audit(audit) => "audit", false,
    /// Manage offline mirrors
    Mirror(mirror) => "mirror", true,
    /// Create and manage bottles (binary packages)
    Bottle(bottle) => "bottle", true,
    /// Create a new formula or cask from a URL
    Create(create) => "create", true,
    /// Test installed formulas
    Test(test) => "test", false,
    /// Manage multiple installation prefixes
    Prefix(prefix) => "prefix", true,
    @[feature = "man"]
    /// Generate man pages (hidden; used by packaging)
    #[command(hide = true)]
    Man(man) => "man", false
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn prefix_mutating_commands_take_the_operation_lock() {
        use clap::Parser;

        for args in [
            vec!["stout", "install", "jq"],
            vec!["stout", "uninstall", "jq"],
            vec!["stout", "upgrade"],
            vec!["stout", "bundle", "install"],
            vec!["stout", "snapshot", "restore", "s"],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            assert!(cli.command.locks_prefix(), "{args:?}");
        }

        // Read-only and long-running commands must not hold the prefix lock.
        for args in [
            vec!["stout", "list"],
            vec!["stout", "search", "jq"],
            vec!["stout", "audit"],
            vec!["stout", "mirror", "serve", "/tmp/m"],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            assert!(!cli.command.locks_prefix(), "{args:?}");
        }
    }

    #[test]
    fn commands_that_write_state_are_flagged() {
        use clap::Parser;

        // Each of these writes installed.toml, persistent launchd state, or
        // mirror contents, so the root guard must treat them as mutating.
        for args in [
            vec!["stout", "pin", "jq"],
            vec!["stout", "unpin", "jq"],
            vec!["stout", "services", "start", "jq"],
            vec!["stout", "mirror", "info", "/tmp/m"],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            assert!(cli.command.mutates_state(), "{args:?}");
        }
    }

    #[test]
    fn global_mirror_flag_is_accepted_before_and_after_the_subcommand() {
        use clap::Parser;

        let before = Cli::try_parse_from([
            "stout",
            "--mirror",
            "https://mirror.example.com",
            "install",
            "jq",
        ])
        .unwrap();
        assert_eq!(before.mirror.as_deref(), Some("https://mirror.example.com"));

        let after = Cli::try_parse_from([
            "stout",
            "install",
            "jq",
            "--mirror",
            "file:///srv/stout-index",
        ])
        .unwrap();
        assert_eq!(after.mirror.as_deref(), Some("file:///srv/stout-index"));
    }
}
