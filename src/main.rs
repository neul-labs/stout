//! stout - A fast, Rust-based Homebrew-compatible package manager

mod cli;
mod output;

use anyhow::Result;
use clap::Parser;
use cli::{Cli, Command};
use tracing_subscriber::EnvFilter;

/// Documented exit code for a policy violation (see docs/commands.md).
const EXIT_POLICY: i32 = 6;

/// Marker error so `exit_code` can distinguish policy violations from generic
/// failures and map them to exit code 6.
#[derive(Debug)]
struct PolicyViolation(String);

impl std::fmt::Display for PolicyViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PolicyViolation {}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        // Preserve anyhow's multi-line "Error: ... Caused by:" formatting.
        eprintln!("Error: {err:?}");
        std::process::exit(exit_code(&err));
    }
}

/// Map a (possibly context-wrapped) error to the exit code documented in
/// docs/commands.md: 3 = package not found, 4 = dependency resolution failure,
/// 5 = signature/checksum failure, 6 = policy violation. Everything else is a
/// generic failure (1).
fn fetch_exit_code(e: &stout_fetch::Error) -> i32 {
    match e {
        stout_fetch::Error::ChecksumMismatch { .. } => 5,
        _ => 1,
    }
}

fn index_exit_code(e: &stout_index::Error) -> i32 {
    match e {
        stout_index::Error::FormulaNotFound(_) | stout_index::Error::CaskNotFound(_) => 3,
        stout_index::Error::ChecksumMismatch(_)
        | stout_index::Error::SignatureInvalid(_)
        | stout_index::Error::SignatureExpired(..) => 5,
        _ => 1,
    }
}

fn exit_code(err: &anyhow::Error) -> i32 {
    for cause in err.chain() {
        if cause.downcast_ref::<PolicyViolation>().is_some() {
            return EXIT_POLICY;
        }
        if let Some(e) = cause.downcast_ref::<stout_index::Error>() {
            return index_exit_code(e);
        }
        if let Some(e) = cause.downcast_ref::<stout_resolve::Error>() {
            return match e {
                // Resolution wraps index errors; delegate so a missing formula
                // or bad signature keeps its documented exit code.
                stout_resolve::Error::Index(inner) => index_exit_code(inner),
                stout_resolve::Error::UnresolvedDependency(..)
                | stout_resolve::Error::CycleDetected(_)
                | stout_resolve::Error::Conflict(..) => 4,
            };
        }
        if let Some(e) = cause.downcast_ref::<stout_fetch::Error>() {
            return fetch_exit_code(e);
        }
        if let Some(e) = cause.downcast_ref::<stout_mirror::Error>() {
            return match e {
                stout_mirror::Error::PackageNotFound(_) => 3,
                stout_mirror::Error::ChecksumMismatch(..) => 5,
                stout_mirror::Error::UnsafePath(_) => EXIT_POLICY,
                stout_mirror::Error::Index(inner) => index_exit_code(inner),
                _ => 1,
            };
        }
        if let Some(e) = cause.downcast_ref::<stout_install::Error>() {
            return match e {
                stout_install::Error::PackageNotFound(_) => 3,
                stout_install::Error::ChecksumMismatch { .. } => 5,
                stout_install::Error::InvalidName(_) => EXIT_POLICY,
                _ => 1,
            };
        }
        if let Some(e) = cause.downcast_ref::<stout_cask::Error>() {
            return match e {
                stout_cask::Error::CaskNotFound(_) => 3,
                stout_cask::Error::ChecksumMismatch { .. } => 5,
                stout_cask::Error::Fetch(inner) => fetch_exit_code(inner),
                _ => 1,
            };
        }
    }

    1
}

async fn run() -> Result<()> {
    // Initialize logging
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("stout=info".parse().unwrap()))
        .without_time()
        .init();

    let cli = Cli::parse();

    // Wire the global --quiet/--verbose flags into the shared output layer so
    // every command honours them (`stout --quiet install ...`).
    output::init(cli.quiet, cli.verbose);

    // Refuse to run state-mutating commands as root (as Homebrew does), since
    // they create root-owned files in ~/.stout/, the Cellar, and /Applications.
    // Use the effective uid rather than SUDO_USER: `su -`, `doas`, and a root
    // login shell leave SUDO_USER unset, and any user can set it to spoof us.
    // SAFETY: geteuid is always safe to call; it takes no arguments and cannot
    // fail.
    #[cfg(unix)]
    let is_root = unsafe { libc::geteuid() } == 0;
    #[cfg(not(unix))]
    let is_root = false;
    if is_root {
        if cli.command.mutates_state() && std::env::var_os("STOUT_ALLOW_ROOT").is_none() {
            return Err(anyhow::Error::new(PolicyViolation(format!(
                "refusing to run '{}' as root: it would create root-owned files in \
                 ~/.stout/, the Cellar, and cask app directories. Run it as your \
                 normal user. Set STOUT_ALLOW_ROOT=1 to override.",
                cli.command.name()
            ))));
        }
        if !cli.quiet {
            eprintln!(
                "warning: running stout as root creates root-owned files in ~/.stout/,\n  \
                 Cellar formulas, and cask apps in /Applications.\n  \
                 Prefer running stout as your normal user to avoid permission errors."
            );
        }
    }

    // Set STOUT_PREFIX environment variable if custom prefix is specified
    if let Some(ref prefix) = cli.prefix {
        std::env::set_var("STOUT_PREFIX", prefix);
    }

    // Record an anonymous local analytics event (no-op unless the user has
    // opted in via `stout analytics on`). Only the command name is recorded;
    // errors are never allowed to break the command being run.
    let _ = cli::analytics::record_event("command", cli.command.name()).await;

    match cli.command {
        Command::Install(args) => cli::install::run(args).await,
        Command::Uninstall(args) => cli::uninstall::run(args).await,
        Command::Reinstall(args) => cli::reinstall::run(args).await,
        Command::Search(args) => cli::search::run(args).await,
        Command::Info(args) => cli::info::run(args).await,
        Command::List(args) => cli::list::run(args).await,
        Command::Outdated(args) => cli::outdated::run(args).await,
        Command::Update(args) => cli::update::run(args).await,
        Command::Upgrade(args) => cli::upgrade::run(args).await,
        Command::Autoremove(args) => cli::autoremove::run(args).await,
        Command::Cleanup(args) => cli::cleanup::run(args).await,
        Command::Deps(args) => cli::deps::run(args).await,
        Command::Uses(args) => cli::uses::run(args).await,
        Command::Why(args) => cli::why::run(args).await,
        Command::History(args) => cli::history::run(args).await,
        Command::Rollback(args) => cli::rollback::run(args).await,
        Command::Switch(args) => cli::switch::run(args).await,
        Command::Pin(args) => cli::pin::run(args).await,
        Command::Unpin(args) => cli::unpin::run(args).await,
        Command::Link(args) => cli::link::run(args).await,
        Command::Unlink(args) => cli::unlink::run(args).await,
        Command::Home(args) => cli::home::run(args).await,
        Command::Import(args) => cli::import::run(args).await,
        Command::Tap(args) => cli::tap::run(args).await,
        Command::Lock(args) => cli::lock::run(args).await,
        Command::Services(args) => cli::services::run(args).await,
        Command::Doctor(args) => cli::doctor::run(args).await,
        Command::Config(args) => cli::config::run(args).await,
        Command::Completions(args) => cli::completions::run(args).await,
        Command::Cask(args) => cli::cask::run(args).await,
        Command::Bundle(args) => cli::bundle::run(args).await,
        Command::Snapshot(args) => cli::snapshot::run(args).await,
        Command::Sync(args) => cli::sync::run(args).await,
        Command::Audit(args) => cli::audit::run(args).await,
        Command::Mirror(args) => cli::mirror::run(args).await,
        Command::Bottle(args) => cli::bottle::run(args).await,
        Command::Create(args) => cli::create::run(args).await,
        Command::Test(args) => cli::test::run(args).await,
        Command::Analytics(args) => cli::analytics::run(args).await,
        Command::Prefix(args) => cli::prefix::run(args).await,
    }
}

#[cfg(test)]
mod tests {
    use super::exit_code;

    #[test]
    fn maps_package_not_found_to_three() {
        let err = anyhow::Error::new(stout_index::Error::FormulaNotFound("ghost".into()));
        assert_eq!(exit_code(&err), 3);
        let err = anyhow::Error::new(stout_install::Error::PackageNotFound("ghost".into()));
        assert_eq!(exit_code(&err), 3);
    }

    #[test]
    fn maps_dependency_failure_to_four() {
        let err = anyhow::Error::new(stout_resolve::Error::UnresolvedDependency(
            "a".into(),
            "b".into(),
        ));
        assert_eq!(exit_code(&err), 4);
    }

    #[test]
    fn maps_verification_failure_to_five() {
        let err = anyhow::Error::new(stout_index::Error::SignatureInvalid("bad".into()));
        assert_eq!(exit_code(&err), 5);
        let err = anyhow::Error::new(stout_fetch::Error::ChecksumMismatch {
            path: "x".into(),
            expected: "a".into(),
            actual: "b".into(),
        });
        assert_eq!(exit_code(&err), 5);
    }

    #[test]
    fn maps_policy_violation_to_six() {
        let err = anyhow::Error::new(super::PolicyViolation("nope".into()));
        assert_eq!(exit_code(&err), 6);
    }

    #[test]
    fn maps_context_wrapped_error() {
        let err = anyhow::Error::new(stout_index::Error::CaskNotFound("ghost".into()))
            .context("while resolving cask");
        assert_eq!(exit_code(&err), 3);
    }

    #[test]
    fn maps_wrapped_index_errors() {
        let err = anyhow::Error::new(stout_resolve::Error::Index(
            stout_index::Error::FormulaNotFound("ghost".into()),
        ));
        assert_eq!(exit_code(&err), 3);

        let err = anyhow::Error::new(stout_mirror::Error::Index(
            stout_index::Error::SignatureExpired(10, 5),
        ));
        assert_eq!(exit_code(&err), 5);
    }

    #[test]
    fn defaults_to_generic_failure() {
        assert_eq!(exit_code(&anyhow::anyhow!("boom")), 1);
    }
}
