//! Test command - test installed formulas
//!
//! Runs basic smoke tests on installed packages by verifying binaries
//! can execute with --version or --help flags.

use super::CliContext;
use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use console::style;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use stout_state::InstalledPackages;

#[derive(ClapArgs)]
pub struct Args {
    /// Formulas to test
    pub formulas: Vec<String>,

    /// Test all installed packages
    #[arg(long)]
    pub all: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let start = Instant::now();
    let verbose = crate::output::is_verbose();

    let CliContext { paths, .. } = CliContext::load()?;
    let installed = InstalledPackages::load(&paths)?;

    // Get list of packages to test
    let packages: Vec<String> = if args.all {
        installed.names().cloned().collect()
    } else if args.formulas.is_empty() {
        bail!("No formulas specified. Use --all to test all installed packages.");
    } else {
        args.formulas.clone()
    };

    if packages.is_empty() {
        crate::outln!("{}", style("No packages to test.").dim());
        return Ok(());
    }

    crate::outln!(
        "\n{} {} packages...\n",
        style("Testing").cyan().bold(),
        packages.len()
    );

    let mut success_count = 0;
    let mut failure_count = 0;
    let mut skipped_count = 0;

    for name in &packages {
        // Check if formula is installed
        if !installed.is_installed(name) {
            crate::outln!(
                "  {} {} {}",
                style("○").dim(),
                name,
                style("(not installed)").dim()
            );
            skipped_count += 1;
            continue;
        }

        let pkg_info = installed
            .get(name)
            .with_context(|| format!("package '{}' is installed but not found in state", name))?;
        let install_path = paths.cellar.join(name).join(stout_state::version_string(
            &pkg_info.version,
            pkg_info.revision,
        ));

        if !install_path.exists() {
            crate::outln!(
                "  {} {} {}",
                style("○").dim(),
                name,
                style("(installation not found)").dim()
            );
            skipped_count += 1;
            continue;
        }

        // Find binaries to test
        let bin_dir = install_path.join("bin");
        if !bin_dir.exists() {
            if verbose {
                crate::outln!(
                    "  {} {} {}",
                    style("○").dim(),
                    name,
                    style("(no binaries)").dim()
                );
            }
            skipped_count += 1;
            continue;
        }

        let mut tested = false;
        let mut all_passed = true;

        // Test each binary
        if let Ok(entries) = std::fs::read_dir(&bin_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }

                let binary_name = path.file_name().unwrap().to_string_lossy().to_string();

                // Skip common non-executable files
                if binary_name.ends_with(".sh")
                    || binary_name.ends_with(".py")
                    || binary_name.ends_with(".rb")
                {
                    continue;
                }

                // Try running with --version
                let result = test_binary(&paths.prefix.join("bin").join(&binary_name), verbose);

                if let Err(e) = result {
                    tested = true;
                    all_passed = false;
                    if verbose {
                        crate::outln!("    {} {} - {}", style("✗").red(), binary_name, e);
                    }
                } else {
                    tested = true;
                    if verbose {
                        crate::outln!("    {} {}", style("✓").green(), binary_name);
                    }
                }
            }
        }

        if !tested {
            skipped_count += 1;
            if verbose {
                crate::outln!(
                    "  {} {} {}",
                    style("○").dim(),
                    name,
                    style("(no testable binaries)").dim()
                );
            }
        } else if all_passed {
            success_count += 1;
            crate::outln!(
                "  {} {} {}",
                style("✓").green(),
                name,
                style(&pkg_info.version).dim()
            );
        } else {
            failure_count += 1;
            crate::outln!(
                "  {} {} {}",
                style("✗").red(),
                name,
                style(&pkg_info.version).dim()
            );
        }
    }

    let elapsed = start.elapsed();

    crate::outln!();
    if failure_count == 0 {
        crate::outln!(
            "{} {} passed, {} skipped in {:.1}s",
            style("✓").green().bold(),
            success_count,
            skipped_count,
            elapsed.as_secs_f64()
        );
    } else {
        crate::outln!(
            "{} {} passed, {} failed, {} skipped in {:.1}s",
            style("!").yellow().bold(),
            success_count,
            failure_count,
            skipped_count,
            elapsed.as_secs_f64()
        );
    }

    if failure_count > 0 {
        std::process::exit(1);
    }

    Ok(())
}

/// Maximum time a single smoke-test invocation may run before it is killed.
///
/// Some binaries wait for input or launch a long-running process; without a
/// bound `stout test` could hang indefinitely.
const TEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Run `binary <arg>` with stdin closed and a hard timeout.
///
/// Returns the exit status, or an error string on spawn failure/timeout.
fn run_with_timeout(path: &std::path::Path, arg: &str) -> Result<std::process::ExitStatus, String> {
    let mut child = Command::new(path)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to execute: {e}"))?;

    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(e) => return Err(format!("failed to wait for process: {e}")),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("timed out after {}s", TEST_TIMEOUT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn test_binary(path: &std::path::Path, _verbose: bool) -> Result<(), String> {
    // Check if the binary exists
    if !path.exists() {
        return Err("binary not found".to_string());
    }

    // Try --version first. Only a successful exit counts: a non-zero status
    // means the binary rejected the flag (or crashed), not that it works.
    let version = run_with_timeout(path, "--version")?;
    if version.success() {
        return Ok(());
    }

    // Try --help as a fallback. Some programs exit with 1 for --help.
    let help = run_with_timeout(path, "--help")?;
    if help.success() || help.code() == Some(1) {
        return Ok(());
    }

    Err(format!(
        "--version and --help both failed (exit {})",
        help.code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string())
    ))
}
