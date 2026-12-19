//! stout-cask: Cask installation and management for stout
//!
//! This crate handles:
//! - Cask artifact downloading (DMG, PKG, ZIP)
//! - macOS app installation (mount DMG, copy .app)
//! - PKG installer execution
//! - Quarantine attribute removal
//! - Cask state tracking
//! - Linux app support (AppImage)

mod archive;
mod artifacts;
mod download;
mod error;
mod install;
mod state;
mod uninstall;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
mod linux;

pub use download::{detect_artifact_type_from_magic, download_cask_artifact, ArtifactType};
pub use error::{Error, Result};
pub use install::{
    install_cask, install_destinations, install_prepared_cask, prepare_cask_install,
    prepare_cask_install_with_progress, CaskInstallOptions, PreparedCaskInstall,
};
pub use state::{now_timestamp, InstalledCask, InstalledCasks, UNKNOWN_CASK_VERSION};
use std::path::{Component, Path, PathBuf};
use stout_index::Cask;
pub(crate) use stout_util::path::normalize_lexical;
use tracing::warn;
pub use uninstall::{uninstall_cask, UninstallDirectives, UninstallReport};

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
/// `child` and neither path contains a `..` component. Neither path needs to
/// exist.
///
/// `..` is rejected outright: a path like `/opt/homebrew/../etc/passwd`
/// textually starts with `/opt/homebrew` but resolves outside it, so lexical
/// prefix matching alone is not a containment check.
pub(crate) fn is_within(child: &Path, root: &Path) -> bool {
    if child
        .components()
        .any(|c| matches!(c, Component::ParentDir))
        || root.components().any(|c| matches!(c, Component::ParentDir))
    {
        return false;
    }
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
    let output = stout_util::tool_command(cmd)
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

/// Safely extract a gzipped tarball into `dest` using the shared hardened
/// extractor.
///
/// `tar::Archive::unpack` creates symlinks with their raw target, so a later
/// member could write through a symlink that points outside the destination.
/// The shared extractor validates every target, never creates directories
/// through a symlink, defers hardlinks, and disables xattrs.
pub(crate) fn extract_tar_gz_safely(archive_path: &Path, dest: &Path) -> Result<()> {
    const MAX_ENTRIES: usize = 200_000;
    const MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;

    let file = std::fs::File::open(archive_path)?;
    let decoder = flate2::read::GzDecoder::new(file);
    let options = stout_util::extract::ExtractOptions::new(
        stout_util::extract::ExtractLimits::new(MAX_ENTRIES, MAX_BYTES),
    );
    stout_util::extract::extract_tar(decoder, dest, &options, &mut stout_util::extract::NoopHook)?;
    Ok(())
}

/// Walk an extracted tree and refuse any symlink whose target escapes `root`.
pub(crate) fn verify_extracted_tree(root: &Path) -> Result<()> {
    verify_extracted_tree_allowing(root, &[])
}

/// Like [`verify_extracted_tree`], but a root-level symlink named
/// `Applications` may resolve into one of `allowed_targets`.
///
/// Mounted DMGs conventionally carry a top-level `Applications` symlink
/// pointing at the real `/Applications` as a drag-and-drop hint; that is a
/// legitimate destination, not an escape. Any other out-of-tree target, and
/// any other symlink name, is still rejected.
pub(crate) fn verify_extracted_tree_allowing(
    root: &Path,
    allowed_targets: &[PathBuf],
) -> Result<()> {
    stout_util::path::verify_symlink_tree(root, allowed_targets).map_err(Error::InstallFailed)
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
    const SUBDIRS: &[&str] = &[
        "Library",
        "Applications",
        "bin",
        ".local/bin",
        ".local/share",
    ];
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
    } else if path_lower.ends_with(".tar") {
        // Plain (uncompressed) tar is not supported by the archive extractor;
        // fail loudly instead of mislabelling it as a zip/tar.gz.
        return ArtifactType::Unsupported;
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
    } else if url_lower.contains(".tar") {
        ArtifactType::Unsupported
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
                "tar" => return ArtifactType::Unsupported,
                "tar_gz" | "tgz" => return ArtifactType::TarGz,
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
    fn allowlisted_destination_is_only_for_a_root_applications_hint() {
        let root = tempfile::tempdir().unwrap();
        let appdir = tempfile::tempdir().unwrap();
        let allowed = [appdir.path().to_path_buf()];

        // A bundle-shaped symlink to the destination is not a drag hint and
        // would make the installer copy the destination into itself.
        symlink(appdir.path(), root.path().join("Foo.app")).unwrap();
        assert!(verify_extracted_tree_allowing(root.path(), &allowed).is_err());

        // Nor is a nested link treated as the hint.
        let nested = root.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        symlink(appdir.path(), nested.join("Applications")).unwrap();
        assert!(verify_extracted_tree_allowing(root.path(), &allowed).is_err());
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

#[cfg(test)]
mod safety_tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::io::Cursor;

    fn tar_entry(
        path: &str,
        ty: tar::EntryType,
        link: Option<&str>,
        data: &[u8],
    ) -> (tar::Header, Vec<u8>) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(ty);
        header.set_mode(0o644);
        header.set_size(data.len() as u64);
        header.set_path(path).unwrap();
        if let Some(link) = link {
            header.set_link_name(link).unwrap();
        }
        header.set_cksum();
        (header, data.to_vec())
    }

    fn write_archive(path: &Path, entries: &[(tar::Header, Vec<u8>)]) {
        let file = std::fs::File::create(path).unwrap();
        let encoder = GzEncoder::new(file, Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (header, data) in entries {
            builder.append(header, Cursor::new(data)).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn is_within_rejects_parent_dir_traversal() {
        let root = Path::new("/opt/homebrew");
        assert!(is_within(Path::new("/opt/homebrew/Cellar/foo"), root));
        assert!(!is_within(
            Path::new("/opt/homebrew/../../Users/victim/.ssh/id_rsa"),
            root
        ));
        assert!(!is_within(Path::new("/opt/homebrew/../etc/passwd"), root));
        assert!(!is_within(Path::new("../opt/homebrew/x"), root));
        // A `..` in the root is equally unsound.
        assert!(!is_within(
            Path::new("/opt/homebrew/x"),
            Path::new("/opt/homebrew/..")
        ));
    }

    #[test]
    fn safe_extract_rejects_escaping_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside.txt");
        std::fs::write(&outside, b"secret").unwrap();

        let archive = tmp.path().join("bad.tar.gz");
        write_archive(
            &archive,
            &[
                tar_entry("evil", tar::EntryType::Symlink, Some("../outside.txt"), b""),
                tar_entry("evil/pwn", tar::EntryType::Regular, None, b"pwn"),
            ],
        );

        let dest = tmp.path().join("dest");
        let err = extract_tar_gz_safely(&archive, &dest).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert_eq!(std::fs::read(&outside).unwrap(), b"secret");
    }

    #[test]
    fn verify_tree_rejects_symlink_chain_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(tmp.path().join("escape"), b"x").unwrap();

        // Lexically this looks like `root/escape` (inside), but the kernel
        // resolves `d` first and `..` then leaves the root.
        std::os::unix::fs::symlink(".", root.join("d")).unwrap();
        std::os::unix::fs::symlink("d/../escape", root.join("evil")).unwrap();

        assert!(verify_extracted_tree(&root).is_err());
    }

    #[test]
    fn safe_extract_allows_in_tree_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("ok.tar.gz");
        write_archive(
            &archive,
            &[
                tar_entry("real.txt", tar::EntryType::Regular, None, b"hi"),
                tar_entry("link.txt", tar::EntryType::Symlink, Some("real.txt"), b""),
            ],
        );

        let dest = tmp.path().join("dest");
        extract_tar_gz_safely(&archive, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("link.txt")).unwrap(), b"hi");
        verify_extracted_tree(&dest).unwrap();
    }
}
