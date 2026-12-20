//! Lexical and real-path helpers shared by the extractors.
//!
//! Path containment must never be decided by string/component comparison
//! alone: `..` and symlink chains can make a lexically-contained path resolve
//! outside its root. These helpers are the single implementation used by both
//! stout-install and stout-cask.

use std::path::{Component, Path, PathBuf};

/// Normalize a path lexically (resolve `.` and `..`) without touching disk.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve `path` through symlinks, canonicalising the deepest part that
/// exists and appending any non-existent suffix lexically.
pub fn resolve_real_path(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(&existing) {
            Ok(mut real) => {
                for name in suffix.iter().rev() {
                    real.push(name);
                }
                return normalize_lexical(&real);
            }
            Err(_) => match existing.file_name() {
                Some(name) => {
                    suffix.push(name.to_os_string());
                    if !existing.pop() {
                        break;
                    }
                }
                None => break,
            },
        }
    }
    normalize_lexical(path)
}

/// Resolve `path` component by component, following existing symlinks at the
/// moment they are encountered (as the kernel does), using `root` as the base
/// for relative paths.
///
/// Unlike lexical normalization, this preserves the "follow the link, then
/// apply the rest of the path" semantics: `esc -> ..` followed by
/// `esc/../etc/passwd` resolves outside the tree even though a lexical
/// normalization would cancel `esc/..`.
pub fn resolve_path_through_symlinks(root: &Path, path: &Path) -> Result<PathBuf, String> {
    use std::collections::VecDeque;
    use std::ffi::OsString;

    enum Pending {
        Root,
        Cur,
        Parent,
        Normal(OsString),
    }

    fn split(path: &Path) -> VecDeque<Pending> {
        path.components()
            .map(|c| match c {
                Component::RootDir => Pending::Root,
                Component::CurDir => Pending::Cur,
                Component::ParentDir => Pending::Parent,
                Component::Prefix(_) => Pending::Root,
                Component::Normal(name) => Pending::Normal(name.to_os_string()),
            })
            .collect()
    }

    let root_norm = normalize_lexical(root);
    let mut out = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        root_norm
    };
    let mut pending = split(path);
    let mut hops = 0usize;

    while let Some(component) = pending.pop_front() {
        match component {
            Pending::Root => out = PathBuf::from("/"),
            Pending::Cur => {}
            Pending::Parent => {
                out.pop();
            }
            Pending::Normal(name) => {
                out.push(name);
                let is_symlink = out
                    .symlink_metadata()
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if is_symlink {
                    hops += 1;
                    if hops > 32 {
                        return Err(format!(
                            "too many symlink levels while resolving {}",
                            path.display()
                        ));
                    }
                    let target = std::fs::read_link(&out)
                        .map_err(|e| format!("failed to read symlink {}: {}", out.display(), e))?;
                    out.pop();
                    if target.is_absolute() {
                        out = PathBuf::from("/");
                    }
                    let mut next = split(&target);
                    next.append(&mut pending);
                    pending = next;
                }
            }
        }
    }

    Ok(out)
}

/// Ensure `path` stays within `root` even after following existing symlinks.
///
/// Both sides are resolved the way the kernel would resolve them: the root is
/// canonicalised first (so a tempdir under `/var` on macOS matches its
/// `/private/var` target), then `path` is walked component by component with
/// existing symlinks followed. The result is the resolved path.
pub fn ensure_within_root(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let root_norm = if root.is_absolute() {
        resolve_path_through_symlinks(Path::new("/"), root)
            .unwrap_or_else(|_| normalize_lexical(root))
    } else {
        normalize_lexical(root)
    };
    let resolved = resolve_path_through_symlinks(&root_norm, path)?;
    if !resolved.starts_with(&root_norm) {
        return Err(format!(
            "path '{}' escapes '{}' (resolves to {})",
            path.display(),
            root.display(),
            resolved.display()
        ));
    }
    Ok(resolved)
}

/// Walk an extracted tree and reject any symlink whose real target escapes
/// `root`. A root-level symlink named `Applications` may resolve into one of
/// `allowed_targets` (the DMG drag-and-drop hint); no other symlink may.
///
/// Symlinks are inspected without being followed, so the walk never descends
/// through a symlinked directory. Errors are returned as human-readable
/// strings so each crate can wrap them in its own error type.
pub fn verify_symlink_tree(root: &Path, allowed_targets: &[PathBuf]) -> Result<(), String> {
    if !root.exists() {
        return Ok(());
    }

    let root_real = resolve_real_path(root);
    let allowed_real: Vec<PathBuf> = allowed_targets
        .iter()
        .map(|target| resolve_real_path(target))
        .collect();

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // Read-only volumes routinely carry macOS metadata directories
            // (`.Trashes`, `.fseventsd`, ...) that are not readable by the
            // mounting user. A directory we cannot read cannot be traversed
            // by the install either, so any symlink inside it is unreachable
            // and skipping it cannot let an escape be followed. Failing here
            // would reject an otherwise valid cask.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(e) => {
                return Err(format!(
                    "failed to walk extracted tree at {}: {}",
                    dir.display(),
                    e
                ))
            }
        };

        for entry in entries {
            let entry = entry.map_err(|e| format!("failed to walk extracted tree: {}", e))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|e| format!("failed to stat {}: {}", path.display(), e))?;

            if file_type.is_symlink() {
                let target = std::fs::read_link(&path)
                    .map_err(|e| format!("failed to read symlink {}: {}", path.display(), e))?;
                let resolved = if target.is_absolute() {
                    target.clone()
                } else {
                    path.parent().unwrap_or(root).join(&target)
                };
                // Follow real symlink chains: lexical normalization alone misses
                // `d -> .` plus `evil -> d/../x`.
                let real = resolve_path_through_symlinks(&root_real, &resolved)
                    .map_err(|e| format!("failed to resolve symlink {}: {}", path.display(), e))?;
                // An allowlisted destination is a drag-and-drop hint, not a
                // general escape hatch: only a symlink literally named
                // `Applications` at the root of the tree may point outside.
                // Anything else (e.g. `Foo.app -> /Applications`) could make
                // the installer copy the destination into itself.
                let root_level = path
                    .strip_prefix(root)
                    .map(|rel| rel.components().count() == 1)
                    .unwrap_or(false);
                let is_applications_hint = root_level
                    && path
                        .file_name()
                        .map(|name| name == "Applications")
                        .unwrap_or(false);
                let allowed = real.starts_with(&root_real)
                    || (is_applications_hint
                        && allowed_real.iter().any(|dest| real.starts_with(dest)));
                if !allowed {
                    return Err(format!(
                        "archive symlink escapes extraction directory: {} -> {}",
                        path.display(),
                        target.display()
                    ));
                }
            } else if file_type.is_dir() {
                stack.push(path);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_resolves_dot_segments() {
        assert_eq!(
            normalize_lexical(Path::new("/a/./b/../c")),
            PathBuf::from("/a/c")
        );
    }

    #[test]
    fn verify_rejects_symlink_chain_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(tmp.path().join("escape"), b"x").unwrap();

        std::os::unix::fs::symlink(".", root.join("d")).unwrap();
        std::os::unix::fs::symlink("d/../escape", root.join("evil")).unwrap();

        assert!(verify_symlink_tree(&root, &[]).is_err());
    }

    #[test]
    fn verify_skips_unreadable_directories() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        // A read-only DMG gets a root-owned `.Trashes` directory that the
        // mounting user cannot read.
        let locked = root.join(".Trashes");
        std::fs::create_dir_all(&locked).unwrap();
        std::os::unix::fs::symlink("/etc", locked.join("evil")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Running as root bypasses the permission check, leaving nothing to test.
        if std::fs::read_dir(&locked).is_err() {
            assert!(verify_symlink_tree(&root, &[]).is_ok());
        }

        // Restore permissions so the tempdir can be removed.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}
