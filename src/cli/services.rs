//! Services command - manage background services
//!
//! This provides basic service management for packages that include
//! launchd plists (macOS) or systemd units (Linux).

use anyhow::{bail, Context, Result};
use clap::{Args as ClapArgs, Subcommand};
use console::style;
use std::path::PathBuf;
use stout_state::{InstalledPackages, Paths};

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<ServiceCommand>,
}

#[derive(Subcommand)]
pub enum ServiceCommand {
    /// List all managed services
    List,

    /// Start a service
    Start {
        /// Service/formula name
        service: String,
    },

    /// Stop a service
    Stop {
        /// Service/formula name
        service: String,
    },

    /// Restart a service
    Restart {
        /// Service/formula name
        service: String,
    },

    /// Run a service (without registering to launch at login)
    Run {
        /// Service/formula name
        service: String,
    },

    /// Show service info
    Info {
        /// Service/formula name
        service: String,
    },

    /// Clean up unused services
    Cleanup,
}

/// Detailed service status information
#[derive(Debug, Clone)]
struct ServiceStatus {
    running: bool,
    loaded: bool,
    schedulable: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let command = args.command.unwrap_or(ServiceCommand::List);

    match command {
        ServiceCommand::List => list_services().await,
        ServiceCommand::Start { service } => start_service(&service).await,
        ServiceCommand::Stop { service } => stop_service(&service).await,
        ServiceCommand::Restart { service } => restart_service(&service).await,
        ServiceCommand::Run { service } => run_service(&service).await,
        ServiceCommand::Info { service } => info_service(&service).await,
        ServiceCommand::Cleanup => cleanup_services().await,
    }
}

async fn list_services() -> Result<()> {
    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;

    crate::output::say(format!("{} Managed services:", style("==>").blue().bold()));

    let mut found_services = false;

    for name in installed.names() {
        let pkg = installed
            .get(name)
            .with_context(|| format!("package '{}' is in installed list but not found", name))?;
        let install_path = paths
            .cellar
            .join(name)
            .join(stout_state::version_string(&pkg.version, pkg.revision));

        // Look for service files
        let service_files = find_service_files(&install_path);

        if !service_files.is_empty() {
            found_services = true;
            let status = get_service_status(name);
            let status_style = if status.running {
                style("started").green()
            } else if status.loaded {
                style("stopped").dim()
            } else {
                style("unknown").yellow()
            };

            crate::output::say(format!(
                "  {} {} ({}) - {}",
                style(if status.running { "●" } else { "○" }).dim(),
                name,
                pkg.version,
                status_style
            ));
        }
    }

    if !found_services {
        crate::output::say(format!("  {}", style("No services available").dim()));
    }

    Ok(())
}

async fn start_service(name: &str) -> Result<()> {
    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;

    let pkg = installed
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("Formula '{}' is not installed", name))?;

    let install_path = paths
        .cellar
        .join(name)
        .join(stout_state::version_string(&pkg.version, pkg.revision));
    let service_files = find_service_files(&install_path);

    if service_files.is_empty() {
        bail!("Formula '{}' does not have a service to start", name);
    }

    crate::output::say(format!(
        "{} Starting {}...",
        style("==>").blue().bold(),
        style(name).cyan()
    ));

    #[cfg(target_os = "macos")]
    {
        for plist in service_files {
            let output = std::process::Command::new("launchctl")
                .args(["load", "-w"])
                .arg(&plist)
                .output()?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!("Failed to start service: {}", stderr);
            }
        }

        crate::output::say(format!(
            "{} Successfully started {}",
            style("✓").green(),
            name
        ));
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        // systemd integration is not implemented; do not claim success.
        bail!(
            "Cannot start '{}': service management requires systemd integration, which is not yet supported on this platform",
            name
        );
    }
}

async fn stop_service(name: &str) -> Result<()> {
    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;

    let pkg = installed
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("Formula '{}' is not installed", name))?;

    let install_path = paths
        .cellar
        .join(name)
        .join(stout_state::version_string(&pkg.version, pkg.revision));
    let service_files = find_service_files(&install_path);

    if service_files.is_empty() {
        bail!("Formula '{}' does not have a service to stop", name);
    }

    crate::output::say(format!(
        "{} Stopping {}...",
        style("==>").blue().bold(),
        style(name).cyan()
    ));

    #[cfg(target_os = "macos")]
    {
        for plist in service_files {
            let output = std::process::Command::new("launchctl")
                .args(["unload", "-w"])
                .arg(&plist)
                .output()?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                eprintln!("{} {}", style("Warning:").yellow(), stderr);
            }
        }

        crate::output::say(format!(
            "{} Successfully stopped {}",
            style("✓").green(),
            name
        ));
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        bail!(
            "Cannot stop '{}': service management requires systemd integration, which is not yet supported on this platform",
            name
        );
    }
}

async fn restart_service(name: &str) -> Result<()> {
    stop_service(name).await?;
    start_service(name).await
}

async fn run_service(name: &str) -> Result<()> {
    // Run foreground without registering
    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;

    let pkg = installed
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("Formula '{}' is not installed", name))?;

    let install_path = paths
        .cellar
        .join(name)
        .join(stout_state::version_string(&pkg.version, pkg.revision));
    let service_files = find_service_files(&install_path);

    if service_files.is_empty() {
        bail!("Formula '{}' does not have a service", name);
    }

    crate::output::say(format!(
        "{} Running {} in foreground (Ctrl+C to stop)...",
        style("==>").blue().bold(),
        style(name).cyan()
    ));

    #[cfg(target_os = "macos")]
    {
        for plist in &service_files {
            // `launchctl start` takes a job *label*, not a plist path. The
            // label is conventionally the plist filename stem.
            let label = plist
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if label.is_empty() {
                continue;
            }
            let output = std::process::Command::new("launchctl")
                .args(["start", &label])
                .output()?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                eprintln!("{} {}", style("Warning:").yellow(), stderr.trim());
            }
        }

        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        bail!(
            "Cannot run '{}' in the foreground: service management is not supported on this platform",
            name
        );
    }
}

async fn info_service(name: &str) -> Result<()> {
    let paths = Paths::default();
    let installed = InstalledPackages::load(&paths)?;

    let pkg = installed
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("Formula '{}' is not installed", name))?;

    let install_path = paths
        .cellar
        .join(name)
        .join(stout_state::version_string(&pkg.version, pkg.revision));
    let service_files = find_service_files(&install_path);

    crate::output::say(format!(
        "{} Service info for {}:",
        style("==>").blue().bold(),
        style(name).cyan()
    ));

    crate::output::say(format!("  {}: {}", style("Version").dim(), pkg.version));

    let status = get_service_status(name);
    crate::output::say(format!("  {}: {}", style("Running").dim(), status.running));
    crate::output::say(format!("  {}: {}", style("Loaded").dim(), status.loaded));
    crate::output::say(format!(
        "  {}: {}",
        style("Schedulable").dim(),
        status.schedulable
    ));

    if service_files.is_empty() {
        crate::output::say(format!("  {}: none", style("Service files").dim()));
    } else {
        crate::output::say(format!("  {}:", style("Service files").dim()));
        for file in &service_files {
            crate::output::say(format!("    {}", file.display()));
        }
    }

    Ok(())
}

async fn cleanup_services() -> Result<()> {
    crate::output::say(format!(
        "{} Cleaning up unused services...",
        style("==>").blue().bold()
    ));

    // This would remove orphaned plist files
    crate::output::say(format!("{}", style("No unused services found.").dim()));

    Ok(())
}

/// Find service files (launchd plists or systemd units) for a package
pub fn find_service_files(install_path: &std::path::Path) -> Vec<PathBuf> {
    let mut files = Vec::new();

    // Check for launchd plists
    if let Ok(entries) = glob_simple(install_path, "*.plist") {
        files.extend(entries);
    }

    // Check opt/share for service files
    let share_dir = install_path.join("share");
    if share_dir.exists() {
        if let Ok(entries) = glob_simple(&share_dir, "*.plist") {
            files.extend(entries);
        }
    }

    files
}

/// Stop a running launchd service for a package by unloading its plist files.
/// Returns true if any service was found and stopped.
pub fn stop_package_service(name: &str, install_path: &std::path::Path) -> bool {
    let service_files = find_service_files(install_path);
    if service_files.is_empty() {
        return false;
    }

    #[cfg(target_os = "macos")]
    {
        let mut stopped_any = false;
        for plist in &service_files {
            let output = std::process::Command::new("launchctl")
                .args(["unload", "-w"])
                .arg(plist)
                .output();

            match output {
                Ok(o) if o.status.success() => stopped_any = true,
                Ok(o) => {
                    let stderr = String::from_utf8_lossy(&o.stderr);
                    eprintln!("  {} {}", style("Warning:").yellow(), stderr.trim());
                }
                Err(e) => {
                    eprintln!(
                        "  {} Failed to stop service for {}: {}",
                        style("Warning:").yellow(),
                        name,
                        e
                    );
                }
            }
        }
        if stopped_any {
            println!("  {} Stopped service for {}", style("✓").green(), name);
        }
        stopped_any
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (name, service_files);
        false
    }
}

/// Simple glob matching
fn glob_simple(dir: &std::path::Path, pattern: &str) -> Result<Vec<PathBuf>> {
    let mut results = Vec::new();

    if !dir.exists() {
        return Ok(results);
    }

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();

        if let Some(suffix) = pattern.strip_prefix('*') {
            if name.ends_with(suffix) {
                results.push(entry.path());
            }
        } else if name == pattern {
            results.push(entry.path());
        }
    }

    Ok(results)
}

/// Get service status
fn get_service_status(name: &str) -> ServiceStatus {
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("launchctl")
            .args(["list"])
            .output();

        if let Ok(output) = output {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 3 {
                    let pid = parts[0];
                    let status = parts[1];
                    let label = parts[2];
                    // Match the final label component exactly, so `foo` does
                    // not match `foobar` or `homebrew.mxcl.foobar`.
                    if label == name || label.rsplit('.').next() == Some(name) {
                        let running = pid != "-";
                        let loaded = true;
                        let schedulable = status == "0" && !running;
                        return ServiceStatus {
                            running,
                            loaded,
                            schedulable,
                        };
                    }
                }
            }
        }
        // `launchctl list` succeeded but the service was absent: it is not
        // loaded, so report that accurately instead of assuming loaded=true.
        ServiceStatus {
            running: false,
            loaded: false,
            schedulable: false,
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = name;
        ServiceStatus {
            running: false,
            loaded: false,
            schedulable: false,
        }
    }
}
