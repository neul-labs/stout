//! Symlink management

use crate::error::Result;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use tracing::{debug, warn};

/// Validate the package name/version components of a Cellar install path.
fn validate_install_path(install_path: &Path) -> Result<()> {
    let name = install_path.parent().and_then(|p| p.file_name());
    let version = install_path.file_name();
    if let (Some(name), Some(version)) = (name, version) {
        let name = name.to_string_lossy();
        let version = version.to_string_lossy();
        if !crate::extract::is_safe_component(&name) || !crate::extract::is_safe_component(&version)
        {
            return Err(crate::error::Error::LinkFailed(format!(
                "unsafe package name/version in install path: {}",
                install_path.display()
            )));
        }
    }
    Ok(())
}

/// Return the parent directory of `path` or a typed error.
fn parent_of(path: &Path) -> Result<&Path> {
    path.parent().ok_or_else(|| {
        crate::error::Error::LinkFailed(format!("{} has no parent directory", path.display()))
    })
}

/// Return true when `resolved` points inside the Cellar directory of the
/// package that `install_path` belongs to.
///
/// `resolve_real_path` normalises `..` and canonicalises the deepest existing
/// part, so a relative Homebrew-style link such as
/// `../../Cellar/zstd/1.5.7_1/lib/cmake/zstd` is classified correctly even
/// when the linked keg has already been removed.
fn is_same_package_target(resolved: &Path, install_path: &Path) -> bool {
    let Some(package_dir) = install_path.parent() else {
        return false;
    };
    let resolved = stout_util::path::resolve_real_path(resolved);
    let package_dir = stout_util::path::resolve_real_path(package_dir);
    resolved.starts_with(package_dir)
}

/// Create `dir` as a real directory, replacing directory symlinks in its path
/// that belong to the package being linked.
///
/// `create_dir_all_force` refuses to traverse symlinked components, which is
/// correct for foreign or attacker-controlled links. Homebrew, however, links
/// keg directories as symlinks (`prefix/lib/cmake/zstd ->
/// ../Cellar/zstd/1.5.7_1/lib/cmake/zstd`). During an upgrade those stale
/// links point into this package's Cellar entry and must be replaced with real
/// directories; otherwise every nested file fails with "refusing to create
/// directory through symlink".
fn create_link_dirs(dir: &Path, prefix: &Path, install_path: &Path, overwrite: bool) -> Result<()> {
    let Ok(relative) = dir.strip_prefix(prefix) else {
        create_dirs(dir, overwrite)?;
        return Ok(());
    };

    let mut current = prefix.to_path_buf();
    for component in relative.components() {
        current.push(component);

        match current.symlink_metadata() {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link_target = std::fs::read_link(&current)?;
                let resolved = parent_of(&current)?.join(&link_target);
                if is_same_package_target(&resolved, install_path) || overwrite {
                    debug!(
                        "Replacing directory symlink {} -> {}",
                        current.display(),
                        link_target.display()
                    );
                    std::fs::remove_file(&current)?;
                    create_dirs(&current, overwrite)?;
                } else {
                    return Err(crate::error::Error::LinkFailed(format!(
                        "refusing to create directory through symlink: {}",
                        current.display()
                    )));
                }
            }
            Ok(meta) if meta.is_dir() => {}
            // A regular file (or other non-directory) sits where a directory
            // is needed. Only `--force` may destroy it.
            _ => create_dirs(&current, overwrite)?,
        }
    }

    Ok(())
}

/// Create a symlink, tolerating a concurrent creation of the same link.
///
/// Multiple install workers may race to link the same file (e.g. two packages
/// satisfying overlapping paths). If the link already exists and points at the
/// intended source we treat it as success. If it points elsewhere, returns
/// `Ok(false)` so the caller can apply its normal conflict policy (skip or
/// overwrite) instead of aborting the whole install.
fn create_symlink(target: &Path, source: &Path) -> Result<bool> {
    match symlink(source, target) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = std::fs::read_link(target).ok();
            Ok(existing.as_deref() == Some(source))
        }
        Err(e) => Err(crate::error::Error::LinkFailed(format!(
            "{} -> {}: {}",
            target.display(),
            source.display(),
            e
        ))),
    }
}

/// Directories to link from Cellar to prefix
const LINK_DIRS: &[&str] = &[
    "bin", "sbin", "lib", "include", "share", "etc", "var", "opt",
];

use crate::extract::create_dir_all_force;

/// Create `dir` (and parents), reporting conflicts and symlinks as link
/// failures rather than raw I/O errors.
fn create_dirs(dir: &Path, overwrite: bool) -> Result<()> {
    create_dir_all_force(dir, overwrite).map_err(|e| crate::error::Error::LinkFailed(e.to_string()))
}

/// Result of linking a package
#[derive(Debug, Default)]
pub struct LinkResult {
    /// Files that were linked
    pub linked: Vec<PathBuf>,
    /// Files that were overwritten (cross-package conflicts removed)
    pub overwritten: Vec<PathBuf>,
}

/// Link a package from Cellar to prefix
///
/// Creates symlinks: `<prefix>/bin/wget` -> `../Cellar/wget/1.24.5/bin/wget`
pub fn link_package(
    install_path: impl AsRef<Path>,
    prefix: impl AsRef<Path>,
    overwrite: bool,
) -> Result<LinkResult> {
    let install_path = install_path.as_ref();
    let prefix = prefix.as_ref();
    validate_install_path(install_path)?;

    let mut linked = Vec::new();
    let mut overwritten = Vec::new();

    macro_rules! overwrite_or_skip {
        ($overwrite_body:expr, $skip_body:expr, $target:expr) => {
            if overwrite {
                debug!("Overwriting {}: removing existing entry", $target.display());
                $overwrite_body;
                overwritten.push($target.clone());
            } else {
                $skip_body;
                continue;
            }
        };
    }

    for dir in LINK_DIRS {
        let source_dir = install_path.join(dir);
        if !source_dir.exists() {
            continue;
        }

        let target_dir = prefix.join(dir);
        create_link_dirs(&target_dir, prefix, install_path, overwrite)?;

        // Link files only: directories are created for real, never linked as
        // wholes.
        for entry in walkdir(&source_dir, false)? {
            let entry = entry?;
            let relative = entry.strip_prefix(&source_dir).map_err(|_| {
                crate::error::Error::LinkFailed(format!(
                    "{} is not under {}",
                    entry.display(),
                    source_dir.display()
                ))
            })?;
            let target = target_dir.join(relative);

            // Create parent directories for nested files
            if let Some(parent) = target.parent() {
                create_link_dirs(parent, prefix, install_path, overwrite)?;
            }

            // Check if target already exists
            let target_exists = target.exists() || target.symlink_metadata().is_ok();

            if target_exists {
                // Check if it's a symlink pointing to our file
                if let Ok(link_target) = std::fs::read_link(&target) {
                    // Resolve the link target relative to its parent
                    let resolved = parent_of(&target)?.join(&link_target);

                    // Compare canonicalized paths if possible
                    let matches = if let (Ok(resolved_canon), Ok(entry_canon)) =
                        (resolved.canonicalize(), entry.canonicalize())
                    {
                        resolved_canon == entry_canon
                    } else {
                        // Fall back to string comparison if canonicalization fails
                        link_target == entry || resolved == entry
                    };

                    if matches {
                        continue; // Already linked correctly
                    }
                    // Symlink points elsewhere — check if it's a stale
                    // same-package link from a previous version.
                    let is_same_package = is_same_package_target(&resolved, install_path);

                    if is_same_package {
                        // Stale link from prior version — remove and replace
                        debug!(
                            "Replacing stale same-package link: {} -> {}",
                            target.display(),
                            link_target.display()
                        );
                        std::fs::remove_file(&target)?;
                    } else {
                        overwrite_or_skip!(
                            std::fs::remove_file(&target)?,
                            {
                                warn!(
                                    "Skipping {}: symlink points to {} instead of {}",
                                    target.display(),
                                    link_target.display(),
                                    entry.display()
                                );
                            },
                            target
                        );
                    }
                }

                // Not a symlink - check if it's a regular file with matching content
                // (may still exist after stale-symlink removal was skipped above)
                if !target.exists() && target.symlink_metadata().is_err() {
                    // Target was removed (stale same-package link) — fall
                    // through to create the new symlink below.
                } else if target.is_file() && entry.is_file() {
                    if files_match(&target, &entry) {
                        overwrite_or_skip!(
                            std::fs::remove_file(&target)?,
                            {
                                debug!(
                                    "Skipping {}: regular file with matching content",
                                    target.display()
                                );
                            },
                            target
                        );
                    } else {
                        overwrite_or_skip!(
                            std::fs::remove_file(&target)?,
                            {
                                warn!(
                                    "Skipping {}: regular file exists with different content",
                                    target.display()
                                );
                            },
                            target
                        );
                    }
                } else {
                    overwrite_or_skip!(
                        {
                            if target.is_dir() {
                                debug!("Overwriting {}: removing directory", target.display());
                                std::fs::remove_dir_all(&target)?;
                            } else {
                                std::fs::remove_file(&target)?;
                            }
                        },
                        {
                            warn!(
                                "Skipping {}: already exists (not a symlink)",
                                target.display()
                            );
                        },
                        target
                    );
                }
            }

            // Create relative symlink
            let relative_source = pathdiff::diff_paths(&entry, parent_of(&target)?)
                .unwrap_or_else(|| entry.to_path_buf());

            debug!(
                "Linking {} -> {}",
                target.display(),
                relative_source.display()
            );
            if !create_symlink(&target, &relative_source)? {
                // Another worker created this path for a different package
                // between our existence check and the symlink call.
                warn!(
                    "Skipping {}: link was created concurrently for another package",
                    target.display()
                );
                continue;
            }
            linked.push(target);
        }
    }

    // Create opt link: <prefix>/opt/<name> -> ../Cellar/<name>/<version>
    let opt_dir = prefix.join("opt");
    create_link_dirs(&opt_dir, prefix, install_path, overwrite)?;

    if let Some(name) = install_path.parent().and_then(|p| p.file_name()) {
        let opt_link = opt_dir.join(name);
        let relative = pathdiff::diff_paths(install_path, &opt_dir)
            .unwrap_or_else(|| install_path.to_path_buf());

        // Check if opt_link exists (including broken symlinks via symlink_metadata)
        if opt_link.symlink_metadata().is_ok() {
            // Verify it points to the correct target
            if let Ok(link_target) = std::fs::read_link(&opt_link) {
                if link_target == relative {
                    // Already correctly linked
                    linked.push(opt_link);
                } else {
                    // Only replace a link that belongs to this package (a stale
                    // link from a previous version). A link owned by another
                    // package is a conflict and is only replaced with
                    // `overwrite`.
                    let resolved = parent_of(&opt_link)?.join(&link_target);
                    let same_package = install_path
                        .parent()
                        .map(|pkg_dir| resolved.starts_with(pkg_dir))
                        .unwrap_or(false);
                    if same_package || overwrite {
                        debug!("Removing stale opt link: {}", opt_link.display());
                        std::fs::remove_file(&opt_link)?;
                        if create_symlink(&opt_link, &relative)? {
                            linked.push(opt_link);
                        } else {
                            warn!(
                                "Skipping opt link {}: replaced concurrently by another package",
                                opt_link.display()
                            );
                        }
                    } else {
                        warn!(
                            "Skipping opt link {}: points to {} (use --force to replace)",
                            opt_link.display(),
                            link_target.display()
                        );
                    }
                }
            } else if overwrite {
                // Not a symlink (regular file): only replace when forced.
                debug!("Replacing opt link: {}", opt_link.display());
                std::fs::remove_file(&opt_link)?;
                if create_symlink(&opt_link, &relative)? {
                    linked.push(opt_link);
                } else {
                    warn!(
                        "Skipping opt link {}: replaced concurrently by another package",
                        opt_link.display()
                    );
                }
            } else {
                warn!(
                    "Skipping opt link {}: a regular file already exists (use --force to replace)",
                    opt_link.display()
                );
            }
        } else {
            if create_symlink(&opt_link, &relative)? {
                linked.push(opt_link);
            } else {
                warn!(
                    "Skipping opt link {}: created concurrently by another package",
                    opt_link.display()
                );
            }
        }
    }

    Ok(LinkResult {
        linked,
        overwritten,
    })
}

/// Unlink a package
pub fn unlink_package(
    install_path: impl AsRef<Path>,
    prefix: impl AsRef<Path>,
) -> Result<Vec<PathBuf>> {
    let install_path = install_path.as_ref();
    let prefix = prefix.as_ref();
    validate_install_path(install_path)?;

    let mut unlinked = Vec::new();

    for dir in LINK_DIRS {
        let source_dir = install_path.join(dir);
        if !source_dir.exists() {
            continue;
        }

        let target_dir = prefix.join(dir);
        if !target_dir.exists() {
            continue;
        }

        for entry in walkdir(&source_dir, true)? {
            let entry = entry?;
            let relative = entry.strip_prefix(&source_dir).map_err(|_| {
                crate::error::Error::LinkFailed(format!(
                    "{} is not under {}",
                    entry.display(),
                    source_dir.display()
                ))
            })?;
            let target = target_dir.join(relative);

            if let Ok(link_target) = std::fs::read_link(&target) {
                // Check if it points to our file. Require both paths to
                // canonicalize: `None == None` must not be treated as a match,
                // or a broken foreign link could be removed.
                let resolved = parent_of(&target)?.join(&link_target);
                let points_to_us = match (resolved.canonicalize(), entry.canonicalize()) {
                    (Ok(a), Ok(b)) => a == b,
                    _ => resolved == entry,
                };
                if points_to_us {
                    debug!("Unlinking {}", target.display());
                    std::fs::remove_file(&target)?;
                    unlinked.push(target);
                }
            }
        }
    }

    // Remove opt link, but only if it still points at *this* version. During
    // an upgrade the link already points at the new keg, and uninstalling an
    // old version must not remove it (or a user's regular file that happens to
    // share the name).
    let opt_dir = prefix.join("opt");
    if let Some(name) = install_path.parent().and_then(|p| p.file_name()) {
        let opt_link = opt_dir.join(name);
        if let Ok(link_target) = std::fs::read_link(&opt_link) {
            let resolved = parent_of(&opt_link)?.join(&link_target);
            let points_to_us = match (resolved.canonicalize(), install_path.canonicalize()) {
                (Ok(a), Ok(b)) => a == b,
                _ => resolved == install_path,
            };
            if points_to_us {
                std::fs::remove_file(&opt_link)?;
                unlinked.push(opt_link);
            }
        }
    }

    Ok(unlinked)
}

/// Simple directory walker that yields entries without following symlinks.
///
/// When `include_dirs` is true, real directories are yielded before their
/// contents so callers can unlink a directory symlink in the prefix instead of
/// descending through it. Symlinks are never followed.
fn walkdir(dir: &Path, include_dirs: bool) -> Result<impl Iterator<Item = Result<PathBuf>>> {
    fn walk_recursive(
        dir: &Path,
        include_dirs: bool,
        results: &mut Vec<PathBuf>,
    ) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let ft = path.symlink_metadata()?.file_type();
            if ft.is_dir() {
                if include_dirs {
                    results.push(path.clone());
                }
                walk_recursive(&path, include_dirs, results)?;
            } else if include_dirs || !ft.is_symlink() || !path.is_dir() {
                // Include regular files and symlinks to files, but not
                // symlinks to directories (which could create cycles).
                results.push(path);
            }
        }
        Ok(())
    }

    let mut results = Vec::new();
    walk_recursive(dir, include_dirs, &mut results)?;
    Ok(results.into_iter().map(Ok))
}

/// Compare two files to see if they have identical content
///
/// First compares sizes, then does a byte-by-byte comparison if sizes match.
/// Returns false if either file cannot be read.
fn files_match(a: &Path, b: &Path) -> bool {
    // Quick size check first
    let meta_a = match std::fs::metadata(a) {
        Ok(m) => m,
        Err(_) => return false,
    };
    let meta_b = match std::fs::metadata(b) {
        Ok(m) => m,
        Err(_) => return false,
    };

    if meta_a.len() != meta_b.len() {
        return false;
    }

    // Byte-by-byte comparison
    let Ok(mut file_a) = std::fs::File::open(a) else {
        return false;
    };
    let Ok(mut file_b) = std::fs::File::open(b) else {
        return false;
    };

    use std::io::Read;
    let mut buf_a = [0u8; 8192];
    let mut buf_b = [0u8; 8192];

    loop {
        let read_a = match file_a.read(&mut buf_a) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return false,
        };
        let read_b = match file_b.read(&mut buf_b) {
            Ok(n) if n == read_a => n,
            _ => return false,
        };
        if buf_a[..read_a] != buf_b[..read_b] {
            return false;
        }
    }

    true
}

// Add pathdiff as a dependency or inline a simple version
mod pathdiff {
    use std::path::{Path, PathBuf};

    pub fn diff_paths(path: &Path, base: &Path) -> Option<PathBuf> {
        let path = path.canonicalize().ok()?;
        let base = base.canonicalize().ok()?;

        let mut path_iter = path.components().peekable();
        let mut base_iter = base.components().peekable();

        // Skip common prefix
        while path_iter.peek() == base_iter.peek() {
            path_iter.next();
            if base_iter.next().is_none() {
                break;
            }
        }

        // Add ".." for remaining base components
        let mut result = PathBuf::new();
        for _ in base_iter {
            result.push("..");
        }

        // Add remaining path components
        for component in path_iter {
            result.push(component);
        }

        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn unlink_keeps_a_broken_foreign_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        let keg = prefix.join("Cellar/foo/1.0");
        std::fs::create_dir_all(keg.join("bin")).unwrap();
        // Both the keg entry and the prefix link are broken, so neither path
        // canonicalizes. That must not be treated as "points to us".
        symlink("missing-keg-target", keg.join("bin/foo")).unwrap();

        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        let target = prefix.join("bin/foo");
        symlink("../../somewhere/missing", &target).unwrap();

        let unlinked = unlink_package(&keg, &prefix).unwrap();
        assert!(!unlinked.contains(&target));
        assert!(target.symlink_metadata().is_ok());
    }
}
