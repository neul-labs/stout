//! Shared detection of packages with available updates.
//!
//! `outdated` (reporting) and `upgrade` (acting) must agree on what counts as
//! an update. Both scan the same index tables with the same version rules, so
//! the scans live here instead of being copied into each command.

use anyhow::Result;
use std::cmp::Ordering;
use stout_audit::compare_versions;
use stout_cask::InstalledCasks;
use stout_index::{Database, IndexSync};
use stout_state::{compare_package_versions, version_string, InstalledPackages};

use crate::cli::util::get_remote_head_sha;

/// An installed formula with a newer version in the index.
#[derive(Debug, serde::Serialize)]
pub struct FormulaUpdate {
    pub name: String,
    pub installed_version: String,
    pub current_version: String,
    pub pinned: bool,
    /// Whether the user explicitly asked for this formula, rather than it
    /// being pulled in as a dependency.
    #[serde(skip)]
    pub requested: bool,
    /// Version scheme of the index version, recorded when the upgrade is
    /// applied so the next comparison does not report it as outdated.
    #[serde(skip)]
    pub version_scheme: u32,
}

/// An installed cask with a newer version in the index.
#[derive(Debug, serde::Serialize)]
pub struct CaskUpdate {
    pub token: String,
    pub installed_version: String,
    pub current_version: String,
}

/// An installed HEAD formula whose upstream commit has moved.
#[derive(Debug, serde::Serialize)]
pub struct HeadUpdate {
    pub name: String,
    pub installed_sha: String,
    pub latest_sha: String,
}

/// Scan installed formulas for updates.
///
/// When `requested` is empty every installed formula is checked; otherwise
/// only the named ones (missing names are ignored). HEAD installs are skipped
/// because they are compared by commit, not version.
pub fn formula_updates(
    db: &Database,
    installed: &InstalledPackages,
    requested: &[String],
) -> Result<Vec<FormulaUpdate>> {
    let names: Vec<&String> = if requested.is_empty() {
        installed.names().collect()
    } else {
        requested.iter().collect()
    };

    let mut updates = Vec::new();
    for name in names {
        let Some(pkg) = installed.get(name) else {
            continue;
        };
        if pkg.is_head_install() {
            continue;
        }

        let Some(info) = db.get_formula(name)? else {
            continue;
        };

        // Compare effective versions (bare version + `_N` revision) so a
        // rebuild of the same base version is detected too. The version scheme
        // takes precedence: a bumped scheme is newer no matter how the version
        // strings order.
        let installed_version = version_string(&pkg.version, pkg.revision);
        let current_version = version_string(&info.version, info.revision);
        if compare_package_versions(
            pkg.version_scheme,
            &pkg.version,
            pkg.revision,
            info.version_scheme,
            &info.version,
            info.revision,
        ) == Ordering::Less
        {
            updates.push(FormulaUpdate {
                name: name.clone(),
                installed_version,
                current_version,
                pinned: pkg.pinned,
                requested: pkg.requested,
                version_scheme: info.version_scheme,
            });
        }
    }
    Ok(updates)
}

/// Scan installed casks for updates.
///
/// When `requested` is empty every installed cask is checked; otherwise only
/// the named ones (missing names are ignored). `include_auto_updates` controls
/// whether `version :latest` and `auto_updates` casks are reported: `outdated`
/// hides them unless `--greedy`, while `upgrade` acts on them.
pub fn cask_updates(
    db: &Database,
    casks: &InstalledCasks,
    requested: &[String],
    include_auto_updates: bool,
) -> Result<Vec<CaskUpdate>> {
    let requested: std::collections::HashSet<&str> = requested.iter().map(String::as_str).collect();

    let mut updates = Vec::new();
    for (token, cask) in casks.iter() {
        if !requested.is_empty() && !requested.contains(token.as_str()) {
            continue;
        }
        if cask.version == stout_cask::UNKNOWN_CASK_VERSION {
            continue;
        }

        let Some(info) = db.get_cask(token)? else {
            continue;
        };
        if !include_auto_updates && (cask.auto_updates || info.version == "latest") {
            continue;
        }
        if compare_versions(&cask.version, &info.version) == Ordering::Less {
            updates.push(CaskUpdate {
                token: token.clone(),
                installed_version: cask.version.clone(),
                current_version: info.version,
            });
        }
    }
    Ok(updates)
}

/// Check installed HEAD formulas for new upstream commits.
///
/// Failures to fetch a formula are skipped rather than reported: HEAD checks
/// are best-effort and must not fail the whole command.
pub async fn head_updates(sync: &IndexSync, installed: &InstalledPackages) -> Vec<HeadUpdate> {
    let mut updates = Vec::new();
    for (name, pkg) in installed.iter() {
        if !pkg.is_head_install() {
            continue;
        }

        let Ok(formula) = super::mirror_bundle::fetch_formula(sync, name, None).await else {
            continue;
        };
        let Some(head_url) = &formula.urls.head else {
            continue;
        };

        let remote_sha = get_remote_head_sha(&head_url.url, &head_url.branch).ok();
        if let (Some(current), Some(remote)) = (&pkg.head_sha, remote_sha) {
            if current != &remote {
                updates.push(HeadUpdate {
                    name: name.clone(),
                    installed_sha: pkg.short_sha().unwrap_or("?").to_string(),
                    latest_sha: remote.chars().take(7).collect(),
                });
            }
        }
    }
    updates
}
