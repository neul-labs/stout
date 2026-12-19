//! stout-cask: Cask installation and management for stout
//!
//! This crate handles:
//! - Cask artifact downloading (DMG, PKG, ZIP)
//! - macOS app installation (mount DMG, copy .app)
//! - PKG installer execution
//! - Quarantine attribute removal
//! - Cask state tracking
//! - Linux app support (AppImage, Flatpak)

mod download;
mod error;
mod install;
mod state;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
mod linux;

pub use download::{detect_artifact_type_from_magic, download_cask_artifact, ArtifactType};
pub use error::{Error, Result};
pub use install::{
    install_artifact_only, install_artifact_sync, install_cask, uninstall_cask, CaskInstallOptions,
};
pub use state::{now_timestamp, InstalledCask, InstalledCasks};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use stout_index::Cask;
use tracing::warn;

/// Reject cask tokens that could escape a directory when used as a filename
/// (e.g. a server-supplied token of `../../x` from an untrusted index).
pub(crate) fn is_safe_filename_component(token: &str) -> bool {
    if token.is_empty() || token == "." || token == ".." {
        return false;
    }
    !token.contains('/') && !token.contains('\\') && !token.contains('\0')
}

/// Validate a cask token for safe use in filesystem paths.
///
/// Tokens end up in temp-dir names, mount points, etc., so a malformed token
/// must not be able to traverse out of its directory.
pub(crate) fn validate_token(token: &str) -> Result<()> {
    if token.is_empty() {
        return Err(Error::InvalidInput(
            "cask token cannot be empty".to_string(),
        ));
    }
    if token.contains("..") || token.contains('/') || token.contains('\0') {
        return Err(Error::InvalidInput(format!(
            "cask token '{}' contains invalid characters for file path",
            token
        )));
    }
    Ok(())
}

/// Lexical containment test: true if every component of `root` is a prefix of
/// `child`. Neither path needs to exist.
pub(crate) fn is_within(child: &Path, root: &Path) -> bool {
    let mut c = child.components();
    for rc in root.components() {
        match c.next() {
            Some(cc) if cc == rc => {}
            _ => return false,
        }
    }
    true
}

/// Remove a directory tree only if it is a genuine child of the temp dir.
pub(crate) fn remove_temp_dir(path: &Path) -> Result<()> {
    let base = std::env::temp_dir();
    if path == base || !is_within(path, &base) {
        return Err(Error::InvalidInput(format!(
            "refusing to remove non-temp directory: {}",
            path.display()
        )));
    }
    if path.exists() {
        std::fs::remove_dir_all(path)?;
    }
    Ok(())
}

/// RAII guard for temporary directory cleanup.
pub(crate) struct TempDirGuard(pub(crate) PathBuf);

impl TempDirGuard {
    #[allow(dead_code)]
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(path)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            if let Err(e) = remove_temp_dir(&self.0) {
                warn!(
                    "Failed to clean up temp directory {}: {}",
                    self.0.display(),
                    e
                );
            }
        }
    }
}

/// Reject archive member names that would escape the extraction directory.
pub(crate) fn validate_archive_member(name: &str, root: &Path) -> Result<()> {
    if name.is_empty() || name.contains('\0') {
        return Err(Error::InstallFailed(format!(
            "archive contains an invalid member name: {:?}",
            name
        )));
    }
    let p = Path::new(name);
    for comp in p.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::InstallFailed(format!(
                    "archive member has an unsafe path: {}",
                    name
                )));
            }
            _ => {}
        }
    }
    if !is_within(&root.join(p), root) {
        return Err(Error::InstallFailed(format!(
            "archive member escapes extraction directory: {}",
            name
        )));
    }
    Ok(())
}

/// List archive members with a system tool and reject unsafe names *before*
/// extraction.
pub(crate) fn validate_archive_members(
    cmd: &str,
    list_args: &[&str],
    archive: &Path,
    root: &Path,
) -> Result<()> {
    let output = Command::new(cmd)
        .args(list_args)
        .arg(archive)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| Error::CommandFailed {
            cmd: cmd.to_string(),
            message: e.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::InstallFailed(format!(
            "failed to list archive {}: {}",
            archive.display(),
            stderr
        )));
    }

    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let name = line.trim();
        if name.is_empty() {
            continue;
        }
        validate_archive_member(name, root)?;
    }
    Ok(())
}

/// Normalize a path lexically (resolving `.` and `..` without touching disk).
pub(crate) fn normalize_lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Walk an extracted tree and refuse any symlink whose target escapes `root`.
pub(crate) fn verify_extracted_tree(root: &Path) -> Result<()> {
    verify_extracted_tree_allowing(root, &[])
}

/// Like [`verify_extracted_tree`], but symlinks that resolve into one of
/// `allowed_targets` are accepted even though they leave `root`.
///
/// Mounted DMGs conventionally carry a top-level `Applications` symlink
/// pointing at the real `/Applications` as a drag-and-drop hint; that is a
/// legitimate destination, not an escape. Any other out-of-tree target is
/// still rejected.
pub(crate) fn verify_extracted_tree_allowing(
    root: &Path,
    allowed_targets: &[PathBuf],
) -> Result<()> {
    for entry in walkdir::WalkDir::new(root).follow_links(false).into_iter() {
        let entry = entry
            .map_err(|e| Error::InstallFailed(format!("failed to walk extracted tree: {}", e)))?;
        if !entry.file_type().is_symlink() {
            continue;
        }
        let path = entry.path();
        let target = std::fs::read_link(path)?;
        let resolved = if target.is_absolute() {
            target.clone()
        } else {
            path.parent().unwrap_or(root).join(&target)
        };
        let normalized = normalize_lexical(&resolved);
        let allowed = is_within(&normalized, root)
            || allowed_targets
                .iter()
                .any(|dest| is_within(&normalized, dest));
        if !allowed {
            return Err(Error::InstallFailed(format!(
                "archive symlink escapes extraction directory: {} -> {}",
                path.display(),
                target.display()
            )));
        }
    }
    Ok(())
}

/// Home-directory locations where casks legitimately install artifacts.
///
/// Deliberately excludes the home directory itself (and therefore things like
/// `~/.ssh`, `~/Documents`, or dotfiles), so a hostile cask cannot write to or
/// delete them.
#[cfg(target_os = "macos")]
pub(crate) fn home_artifact_roots() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    const SUBDIRS: &[&str] = &["Library", "bin", ".local/bin", ".local/share"];
    SUBDIRS.iter().map(|sub| home.join(sub)).collect()
}

/// Detect the artifact type from a URL or path.
///
/// First tries the path component of the URL (before `?`); if that has no
/// recognisable extension it searches the whole URL string to catch patterns
/// like `rotation.php?file=HandBrake.dmg&update=true`.
pub fn detect_artifact_type(url: &str) -> ArtifactType {
    // 1. Check path portion only (before query string / fragment)
    let path = url.split('?').next().unwrap_or(url);
    let path = path.split('#').next().unwrap_or(path);
    let path_lower = path.to_lowercase();

    if path_lower.ends_with(".dmg") {
        return ArtifactType::Dmg;
    } else if path_lower.ends_with(".pkg") {
        return ArtifactType::Pkg;
    } else if path_lower.ends_with(".zip") {
        return ArtifactType::Zip;
    } else if path_lower.ends_with(".tar.gz") || path_lower.ends_with(".tgz") {
        return ArtifactType::TarGz;
    } else if path_lower.ends_with(".tar.bz2") || path_lower.ends_with(".tbz2") {
        return ArtifactType::TarBz2;
    } else if path_lower.ends_with(".tar.xz") || path_lower.ends_with(".txz") {
        return ArtifactType::TarXz;
    } else if path_lower.ends_with(".appimage") {
        return ArtifactType::AppImage;
    }

    // 2. Search the full URL string (catches extension in query params)
    let url_lower = url.to_lowercase();
    if url_lower.contains(".dmg") {
        ArtifactType::Dmg
    } else if url_lower.contains(".pkg") {
        ArtifactType::Pkg
    } else if url_lower.contains(".zip") {
        ArtifactType::Zip
    } else if url_lower.contains(".tar.gz") || url_lower.contains(".tgz") {
        ArtifactType::TarGz
    } else if url_lower.contains(".tar.bz2") || url_lower.contains(".tbz2") {
        ArtifactType::TarBz2
    } else if url_lower.contains(".tar.xz") || url_lower.contains(".txz") {
        ArtifactType::TarXz
    } else if url_lower.contains(".appimage") {
        ArtifactType::AppImage
    } else {
        // No extension found anywhere — caller should use magic-byte detection
        // after downloading. Return Zip as a placeholder.
        ArtifactType::Zip
    }
}

/// Detect artifact type from cask metadata (preferred) or URL fallback
pub fn detect_artifact_type_from_cask(cask: &Cask, url: &str) -> ArtifactType {
    // Check cask container type first (most reliable)
    if let Some(ref container) = cask.container {
        if let Some(ref container_type) = container.container_type {
            match container_type.to_lowercase().as_str() {
                "dmg" => return ArtifactType::Dmg,
                "pkg" => return ArtifactType::Pkg,
                "zip" => return ArtifactType::Zip,
                "tar" | "tar_gz" | "tgz" => return ArtifactType::TarGz,
                "tar_bz2" | "tbz2" => return ArtifactType::TarBz2,
                "bz2" | "bzip2" => return ArtifactType::TarBz2,
                "tar_xz" | "txz" | "xz" => return ArtifactType::TarXz,
                "7z" | "seven_zip" => {
                    // stout has no 7z extractor. Return an explicit unsupported
                    // type so installation fails loudly instead of running
                    // `tar -xzf` on a 7z archive (which silently fails).
                    return ArtifactType::Unsupported;
                }
                "naked" => {
                    // Naked container - the file itself is the artifact (no extraction)
                    // This is typically for binaries, check URL for actual format
                }
                _ => {}
            }
        }
    }

    // Check primary artifact type - PKG installs are special
    let primary_type = cask.primary_artifact_type();
    if primary_type == "pkg" {
        return ArtifactType::Pkg;
    }

    // Fallback to URL-based detection
    detect_artifact_type(url)
}

/// Get the file extension to use when downloading based on container type
pub fn get_download_extension(cask: &Cask, url: &str) -> &'static str {
    // Check cask container type first
    if let Some(ref container) = cask.container {
        if let Some(ref container_type) = container.container_type {
            match container_type.to_lowercase().as_str() {
                "dmg" => return "dmg",
                "pkg" => return "pkg",
                "zip" => return "zip",
                "tar" | "tar_gz" | "tgz" => return "tar.gz",
                "tar_bz2" | "tbz2" | "bz2" | "bzip2" => return "tar.bz2",
                "tar_xz" | "txz" | "xz" => return "tar.xz",
                "7z" | "seven_zip" => return "7z",
                "naked" => {
                    // For naked containers, extract from URL
                }
                _ => {}
            }
        }
    }

    // Check primary artifact type
    if cask.primary_artifact_type() == "pkg" {
        return "pkg";
    }

    // Fallback to URL extension
    let url_lower = url.to_lowercase();
    if url_lower.ends_with(".dmg") {
        "dmg"
    } else if url_lower.ends_with(".pkg") {
        "pkg"
    } else if url_lower.ends_with(".zip") {
        "zip"
    } else if url_lower.ends_with(".tar.gz") || url_lower.ends_with(".tgz") {
        "tar.gz"
    } else if url_lower.ends_with(".tar.bz2") || url_lower.ends_with(".tbz2") {
        "tar.bz2"
    } else if url_lower.ends_with(".tar.xz") || url_lower.ends_with(".txz") {
        "tar.xz"
    } else {
        "tar.gz" // Default: prefer a format our archive extractor always supports
    }
}

#[cfg(test)]
mod tree_tests {
    use super::{verify_extracted_tree, verify_extracted_tree_allowing};
    use std::os::unix::fs::symlink;

    #[test]
    fn allows_symlink_into_allowlisted_destination_only() {
        let root = tempfile::tempdir().unwrap();
        let appdir = tempfile::tempdir().unwrap();
        symlink(appdir.path(), root.path().join("Applications")).unwrap();

        // Without an allowlist the out-of-tree link is rejected.
        assert!(verify_extracted_tree(root.path()).is_err());
        // With the install destination allowlisted it is accepted.
        assert!(
            verify_extracted_tree_allowing(root.path(), &[appdir.path().to_path_buf()]).is_ok()
        );

        // Any other out-of-tree link is still rejected.
        symlink("/etc", root.path().join("Evil")).unwrap();
        assert!(
            verify_extracted_tree_allowing(root.path(), &[appdir.path().to_path_buf()]).is_err()
        );
    }

    #[test]
    fn accepts_symlinks_inside_the_tree() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        symlink("sub", root.path().join("link")).unwrap();
        assert!(verify_extracted_tree(root.path()).is_ok());
    }
}

#[cfg(test)]
mod detection_tests {
    use super::detect_artifact_type;
    use super::ArtifactType;

    #[test]
    fn detects_tar_xz_url() {
        // Nerd Font casks ship `.tar.xz`; this must not fall through to a DMG
        // or a bogus ZIP guess.
        assert_eq!(
            detect_artifact_type(
                "https://github.com/ryanoasis/nerd-fonts/releases/download/v3.5.1/Hack.tar.xz"
            ),
            ArtifactType::TarXz
        );
        assert_eq!(
            detect_artifact_type("https://example.com/thing.txz"),
            ArtifactType::TarXz
        );
    }

    #[test]
    fn detects_other_archives() {
        assert_eq!(
            detect_artifact_type("https://example.com/a.dmg"),
            ArtifactType::Dmg
        );
        assert_eq!(
            detect_artifact_type("https://example.com/a.tar.gz"),
            ArtifactType::TarGz
        );
        assert_eq!(
            detect_artifact_type("https://example.com/a.tar.bz2"),
            ArtifactType::TarBz2
        );
    }
}
