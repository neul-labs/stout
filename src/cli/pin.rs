//! Pin command - prevent packages from being upgraded

use anyhow::{bail, Result};
use clap::Args as ClapArgs;
use console::style;
use stout_state::{InstalledPackages, Paths};

#[derive(ClapArgs)]
pub struct Args {
    /// Formulas to pin
    pub formulas: Vec<String>,
}

pub async fn run(args: Args) -> Result<()> {
    if args.formulas.is_empty() {
        // List pinned packages
        let paths = Paths::default();
        let installed = InstalledPackages::load(&paths)?;

        let pinned: Vec<_> = installed.pinned().collect();

        if pinned.is_empty() {
            println!("{}", style("No pinned packages.").dim());
        } else {
            println!("{} Pinned packages:", style("==>").blue().bold());
            for (name, pkg) in pinned {
                println!(
                    "  {} {} {}",
                    style("•").dim(),
                    name,
                    style(&pkg.version).dim()
                );
            }
        }
        return Ok(());
    }

    let paths = Paths::default();
    let _operation_lock = super::lock_prefix(&paths).await?;
    let mut installed = InstalledPackages::load(&paths)?;

    let mut pinned_count = 0;
    let mut missing = Vec::new();

    for name in &args.formulas {
        if !installed.is_installed(name) {
            eprintln!("{} {} is not installed", style("error:").red().bold(), name);
            missing.push(name.as_str());
            continue;
        }

        if installed.is_pinned(name) {
            println!("{} {} is already pinned", style("•").dim(), name);
            continue;
        }

        installed.pin(name);
        pinned_count += 1;
        println!("{} Pinned {}", style("✓").green(), name);
    }

    if pinned_count > 0 {
        installed.save(&paths)?;
    }

    if !missing.is_empty() {
        bail!(
            "{} package(s) are not installed: {}",
            missing.len(),
            missing.join(", ")
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::MutexGuard;

    fn lock_home() -> MutexGuard<'static, ()> {
        crate::cli::HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn test_home(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-state")
            .join(format!("{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct HomeEnv(Option<std::ffi::OsString>);

    impl HomeEnv {
        fn set(home: &std::path::Path) -> Self {
            let old = std::env::var_os("HOME");
            std::env::set_var("HOME", home);
            Self(old)
        }
    }

    impl Drop for HomeEnv {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn reports_missing_package_but_still_pins_installed_ones() {
        let _guard = lock_home();
        let home = test_home("pin");
        let paths = Paths::new(home.join(".stout"), home.join(".local/stout"));
        let mut installed = InstalledPackages::default();
        installed.add("jq", "1.7", 0, true);
        installed.save(&paths).unwrap();

        let result = {
            let _env = HomeEnv::set(&home);
            run(Args {
                formulas: vec!["jq".to_string(), "notinstalled".to_string()],
            })
            .await
        };

        let err = result.expect_err("a missing package must make the command fail");
        assert!(err.to_string().contains("notinstalled"), "{err}");
        let saved = InstalledPackages::load(&paths).unwrap();
        assert!(saved.is_pinned("jq"));
        let _ = std::fs::remove_dir_all(&home);
    }
}
