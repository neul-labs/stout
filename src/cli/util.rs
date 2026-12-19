//! Small helpers shared between CLI commands.

use anyhow::{Context, Result};
use std::path::PathBuf;
use stout_state::{InstalledPackage, InstalledPackages, PackageHistory, Paths};

/// Get the remote HEAD SHA without cloning (uses `git ls-remote`).
pub(crate) fn get_remote_head_sha(url: &str, branch: &Option<String>) -> Result<String> {
    let branch = branch.as_deref().unwrap_or("HEAD");
    if url.starts_with('-') || branch.starts_with('-') {
        anyhow::bail!("refusing unsafe git URL/branch");
    }

    // `git` supports transports that execute arbitrary commands (`ext::`), and
    // this helper runs on read-only commands such as `outdated`/`upgrade`.
    // Restrict URLs to normal network transports and disable the ext protocol.
    if url.starts_with("ext::") {
        anyhow::bail!("refusing unsafe git transport in URL");
    }
    if let Some((scheme, _)) = url.split_once("://") {
        if !matches!(scheme, "http" | "https" | "ssh" | "git") {
            anyhow::bail!("refusing unsupported git URL scheme '{}'", scheme);
        }
    }

    let output = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "protocol.file.allow=user",
            "ls-remote",
            "--",
            url,
            branch,
        ])
        .output()
        .context("git ls-remote failed")?;

    if !output.status.success() {
        anyhow::bail!("git ls-remote returned non-zero exit code");
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let sha = stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow::anyhow!("No SHA in git ls-remote output"))?;

    Ok(sha.to_string())
}

/// Cellar directory for an installed package.
pub(crate) fn keg_path(paths: &Paths, name: &str, pkg: &InstalledPackage) -> PathBuf {
    paths
        .cellar
        .join(name)
        .join(stout_state::version_string(&pkg.version, pkg.revision))
}

/// Load installed state and resolve the package and its Cellar directory.
pub(crate) fn resolve_keg(paths: &Paths, name: &str) -> Result<(InstalledPackage, PathBuf)> {
    let installed = InstalledPackages::load(paths)?;
    let pkg = installed
        .get(name)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Formula '{}' is not installed", name))?;
    let path = keg_path(paths, name, &pkg);
    Ok((pkg, path))
}

/// Record an upgrade/downgrade in the package history under the state lock.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_version_change(
    paths: &Paths,
    formula: &str,
    new_version: &str,
    new_revision: u32,
    old_version: &str,
    old_revision: u32,
    upgrade: bool,
) -> Result<()> {
    PackageHistory::update_async(paths, |history| {
        if upgrade {
            history.record_upgrade(
                formula,
                new_version,
                new_revision,
                old_version,
                old_revision,
            );
        } else {
            history.record_downgrade(
                formula,
                new_version,
                new_revision,
                old_version,
                old_revision,
            );
        }
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ext_transport() {
        let err = get_remote_head_sha("ext::sh -c 'touch /tmp/pwned'", &None).unwrap_err();
        assert!(err.to_string().contains("transport"));
    }

    #[test]
    fn rejects_unsupported_scheme() {
        let err = get_remote_head_sha("ftp://example.com/repo", &None).unwrap_err();
        assert!(err.to_string().contains("scheme"));
    }

    #[test]
    fn rejects_option_like_values() {
        assert!(get_remote_head_sha("--upload-pack=evil", &None).is_err());
        assert!(get_remote_head_sha("https://example.com/r.git", &Some("-x".into())).is_err());
    }
}
