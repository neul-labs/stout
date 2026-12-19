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
    /// Exit status recorded by launchd for the last run, when it is not running.
    last_exit_status: Option<i32>,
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
            ensure_service_paths(&plist);

            let output = std::process::Command::new("launchctl")
                .args(["load", "-w"])
                .arg(&plist)
                .output()?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!("Failed to start service: {}", stderr);
            }
        }

        // `launchctl load` reports success once the job is registered, even if
        // launchd then fails to spawn it. Wait for the outcome and report it.
        let status = wait_for_service(name).await;

        if status.running || status.schedulable {
            crate::output::say(format!(
                "{} Successfully started {}",
                style("✓").green(),
                name
            ));
            Ok(())
        } else {
            let detail = match status.last_exit_status {
                Some(code) => format!(" (last exit status {}{})", code, exit_status_note(code)),
                None => String::new(),
            };
            bail!(
                "{} was loaded but is not running{}. Check the service log and its plist, \
                 then run `stout services restart {}`",
                name,
                detail,
                name
            );
        }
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
        let mut failures = Vec::new();
        for plist in service_files {
            let output = std::process::Command::new("launchctl")
                .args(["unload", "-w"])
                .arg(&plist)
                .output()?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                failures.push(stderr.trim().to_string());
            }
        }

        if !failures.is_empty() {
            bail!("Failed to stop {}: {}", name, failures.join("; "));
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
        let mut failures = Vec::new();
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
                failures.push(format!("{}: {}", label, stderr.trim()));
            }
        }

        if !failures.is_empty() {
            bail!("Failed to run {}: {}", name, failures.join("; "));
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

    if let Some(code) = status.last_exit_status {
        if code != 0 {
            crate::output::say(format!(
                "  {}: {}{}",
                style("Last exit status").dim(),
                code,
                exit_status_note(code)
            ));
        }
    }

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

    // Orphaned plist detection/removal is not implemented. Reporting "No
    // unused services found" would be a lie, so fail explicitly instead.
    bail!("service cleanup is not implemented yet")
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
                    crate::output::warn(stderr.trim());
                }
                Err(e) => {
                    crate::output::warn(format!("Failed to stop service for {}: {}", name, e));
                }
            }
        }
        if stopped_any {
            crate::outln!("  {} Stopped service for {}", style("✓").green(), name);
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
                        let last_exit_status = if running {
                            None
                        } else {
                            status.parse::<i32>().ok()
                        };
                        let schedulable = last_exit_status == Some(0) && !running;
                        return ServiceStatus {
                            running,
                            loaded: true,
                            schedulable,
                            last_exit_status,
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
            last_exit_status: None,
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = name;
        ServiceStatus {
            running: false,
            loaded: false,
            schedulable: false,
            last_exit_status: None,
        }
    }
}

/// Wait briefly for a freshly loaded job to either start or record an exit.
#[cfg(target_os = "macos")]
async fn wait_for_service(name: &str) -> ServiceStatus {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let status = get_service_status(name);
        if status.running || status.last_exit_status.is_some() {
            return status;
        }
        if tokio::time::Instant::now() >= deadline {
            return status;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Create the directories a launchd job needs before it is loaded.
///
/// launchd refuses to spawn a job whose `WorkingDirectory` does not exist and
/// records exit status 78 (`EX_CONFIG`), so a job configured with a `var/...`
/// working dir crash-loops until that directory exists. Homebrew creates these
/// paths before loading a service; do the same.
#[cfg(target_os = "macos")]
fn ensure_service_paths(plist: &std::path::Path) {
    let output = match std::process::Command::new("plutil")
        .args(["-convert", "json", "-o", "-", "--"])
        .arg(plist)
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return,
    };

    let Ok(contents) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return;
    };

    let mut dirs = Vec::new();
    for key in ["WorkingDirectory", "RootDirectory"] {
        if let Some(dir) = contents.get(key).and_then(|value| value.as_str()) {
            dirs.push(PathBuf::from(dir));
        }
    }
    for key in ["StandardInPath", "StandardOutPath", "StandardErrorPath"] {
        if let Some(path) = contents.get(key).and_then(|value| value.as_str()) {
            if let Some(parent) = std::path::Path::new(path).parent() {
                dirs.push(parent.to_path_buf());
            }
        }
    }

    for dir in dirs {
        if !dir.is_absolute() {
            continue;
        }
        if let Err(err) = std::fs::create_dir_all(&dir) {
            crate::output::warn(format!(
                "Could not create service directory {}: {}",
                dir.display(),
                err
            ));
        }
    }
}

/// Human-readable name for the sysexits value launchd records on failure.
fn exit_status_note(code: i32) -> &'static str {
    match code {
        64 => " (EX_USAGE)",
        65 => " (EX_DATAERR)",
        66 => " (EX_NOINPUT)",
        67 => " (EX_NOUSER)",
        68 => " (EX_NOHOST)",
        69 => " (EX_UNAVAILABLE)",
        70 => " (EX_SOFTWARE)",
        71 => " (EX_OSERR)",
        72 => " (EX_OSFILE)",
        73 => " (EX_CANTCREAT)",
        74 => " (EX_IOERR)",
        75 => " (EX_TEMPFAIL)",
        76 => " (EX_PROTOCOL)",
        77 => " (EX_NOPERM)",
        78 => " (EX_CONFIG)",
        _ => "",
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::ensure_service_paths;

    #[test]
    fn creates_directories_referenced_by_plist() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        let root_dir = root.path().join("root");
        let log = root.path().join("log");
        let input = root.path().join("in");
        let plist = root.path().join("sh.brew.test.plist");

        std::fs::write(
            &plist,
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>WorkingDirectory</key><string>{}</string>
    <key>RootDirectory</key><string>{}</string>
    <key>StandardInPath</key><string>{}</string>
    <key>StandardOutPath</key><string>{}</string>
    <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
                work.display(),
                root_dir.display(),
                input.join("stdin").display(),
                log.join("out.log").display(),
                log.join("err.log").display(),
            ),
        )
        .unwrap();

        ensure_service_paths(&plist);

        assert!(work.is_dir());
        assert!(root_dir.is_dir());
        assert!(log.is_dir());
        assert!(input.is_dir());
    }

    #[test]
    fn ignores_unreadable_plist() {
        let root = tempfile::tempdir().unwrap();
        let plist = root.path().join("missing.plist");
        ensure_service_paths(&plist);
    }
}
