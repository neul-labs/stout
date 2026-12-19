//! Config command - show stout configuration

use anyhow::Result;
use clap::Args as ClapArgs;
use console::style;

use super::CliContext;

#[derive(ClapArgs)]
pub struct Args {}

pub async fn run(_args: Args) -> Result<()> {
    // Pure informational output: nothing to print under `--quiet`.
    if crate::output::is_quiet() {
        return Ok(());
    }

    let CliContext { paths, config } = CliContext::load()?;

    crate::outln!("{}", style("STOUT_VERSION").green().bold());
    crate::outln!("  {}", env!("CARGO_PKG_VERSION"));

    crate::outln!("\n{}", style("ORIGIN").green().bold());
    crate::outln!("  https://github.com/neul-labs/stout");

    crate::outln!("\n{}", style("HOMEBREW_PREFIX").green().bold());
    crate::outln!("  {}", paths.prefix.display());

    crate::outln!("\n{}", style("HOMEBREW_CELLAR").green().bold());
    crate::outln!("  {}", paths.cellar.display());

    crate::outln!("\n{}", style("STOUT_DIR").green().bold());
    crate::outln!("  {}", paths.stout_dir.display());

    crate::outln!("\n{}", style("STOUT_CACHE").green().bold());
    crate::outln!("  {}", paths.stout_dir.join("downloads").display());

    crate::outln!("\n{}", style("INDEX_URL").green().bold());
    crate::outln!("  {}", config.index.base_url);

    crate::outln!("\n{}", style("CONFIG_FILE").green().bold());
    crate::outln!("  {}", paths.config_file().display());

    crate::outln!("\n{}", style("INSTALLED_FILE").green().bold());
    crate::outln!("  {}", paths.installed_file().display());

    crate::outln!("\n{}", style("INDEX_DB").green().bold());
    crate::outln!("  {}", paths.index_db().display());

    // System info
    crate::outln!("\n{}", style("CPU").green().bold());
    crate::outln!("  {}", std::env::consts::ARCH);

    crate::outln!("\n{}", style("OS").green().bold());
    crate::outln!("  {}", std::env::consts::OS);

    #[cfg(target_os = "macos")]
    {
        crate::outln!("\n{}", style("MACOS_VERSION").green().bold());
        if let Ok(output) = std::process::Command::new("sw_vers")
            .args(["-productVersion"])
            .output()
        {
            let version = String::from_utf8_lossy(&output.stdout);
            crate::outln!("  {}", version.trim());
        }
    }

    #[cfg(target_os = "linux")]
    {
        crate::outln!("\n{}", style("LINUX_DISTRO").green().bold());
        if let Ok(content) = std::fs::read_to_string("/etc/os-release") {
            for line in content.lines() {
                if line.starts_with("PRETTY_NAME=") {
                    let name = line.trim_start_matches("PRETTY_NAME=").trim_matches('"');
                    crate::outln!("  {}", name);
                    break;
                }
            }
        }
    }

    // Rust info
    crate::outln!("\n{}", style("MINIMUM_RUST_VERSION").green().bold());
    crate::outln!("  {}", rustc_version());

    // Security info
    crate::outln!("\n{}", style("SECURITY").green().bold());
    let sig_status = if config.security.require_signature {
        style("Signatures required").green()
    } else {
        style("Signatures optional").yellow()
    };
    crate::outln!("  {}", sig_status);

    if config.security.allow_unsigned {
        crate::outln!(
            "  {} {}",
            style("⚠").yellow(),
            style("Unsigned indexes allowed").yellow()
        );
    } else {
        crate::outln!("  {} Unsigned indexes blocked", style("✓").green());
    }

    let max_age_days = config.security.max_signature_age / (24 * 60 * 60);
    crate::outln!("  Max signature age: {} days", max_age_days);

    if !config.security.additional_trusted_keys.is_empty() {
        crate::outln!(
            "  {} additional trusted keys configured",
            config.security.additional_trusted_keys.len()
        );
    }

    Ok(())
}

fn rustc_version() -> String {
    // This is set at compile time
    concat!("rustc ", env!("CARGO_PKG_RUST_VERSION"), " (minimum)").to_string()
}
