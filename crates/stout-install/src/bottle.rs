//! Bottle creation from installed packages
//!
//! This module provides functionality to create Homebrew-compatible bottle
//! archives from packages that have been installed (either from source or
//! from existing bottles).

use crate::error::{Error, Result};
use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tar::Builder;
use tracing::{debug, info};

/// Result of bottle creation
#[derive(Debug)]
pub struct BottleResult {
    /// Path to the created bottle
    pub path: PathBuf,
    /// Size in bytes
    pub size: u64,
    /// SHA256 hash of the bottle
    pub sha256: String,
    /// Number of files included
    pub file_count: usize,
}

/// Create a bottle from an installed package
///
/// # Arguments
///
/// * `install_path` - Path to the installed package (e.g., /opt/homebrew/Cellar/jq/1.7.1)
/// * `output_path` - Path where the bottle should be written
/// * `name` - Package name
/// * `version` - Package version
///
/// # Returns
///
/// A `BottleResult` containing information about the created bottle
pub fn create_bottle(
    install_path: &Path,
    output_path: &Path,
    name: &str,
    version: &str,
) -> Result<BottleResult> {
    info!(
        "Creating bottle for {} {} from {:?}",
        name, version, install_path
    );

    if !install_path.exists() {
        return Err(Error::Bottle(format!(
            "Install path does not exist: {:?}",
            install_path
        )));
    }

    // The bottle stores the package as <name>/<version>/<contents>. Validate
    // first: both become archive paths, and a `..` component would let the
    // bottle write outside the keg when it is extracted.
    if !crate::extract::is_safe_component(name) || !crate::extract::is_safe_component(version) {
        return Err(Error::Bottle(format!(
            "unsafe package name/version for bottle: {name}/{version}"
        )));
    }

    // Create the tar.gz archive
    let output_file = File::create(output_path)
        .map_err(|e| Error::Bottle(format!("Failed to create output file: {}", e)))?;

    let encoder = GzEncoder::new(output_file, Compression::default());
    let mut builder = Builder::new(encoder);

    let base_path = format!("{}/{}", name, version);
    let mut file_count = 0;

    // Recursively add all files
    file_count += add_directory_to_tar(&mut builder, install_path, &base_path)?;

    // Finish the archive
    let encoder = builder
        .into_inner()
        .map_err(|e| Error::Bottle(format!("Failed to finish archive: {}", e)))?;

    encoder
        .finish()
        .map_err(|e| Error::Bottle(format!("Failed to finish gzip: {}", e)))?;

    // Calculate SHA256 by streaming the file, and get its size from metadata,
    // instead of reading the whole bottle back into memory.
    let mut bottle_file = File::open(output_path)
        .map_err(|e| Error::Bottle(format!("Failed to open bottle: {}", e)))?;

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = bottle_file
            .read(&mut buf)
            .map_err(|e| Error::Bottle(format!("Failed to hash bottle: {}", e)))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let sha256 = hex::encode(hasher.finalize());

    let size = std::fs::metadata(output_path)
        .map_err(|e| Error::Bottle(format!("Failed to stat bottle: {}", e)))?
        .len();

    info!("Created bottle: {} bytes, {} files", size, file_count);

    Ok(BottleResult {
        path: output_path.to_path_buf(),
        size,
        sha256,
        file_count,
    })
}

/// Append a `Directory` entry for `dir_path` at `archive_path`.
fn append_directory<W: Write>(
    builder: &mut Builder<W>,
    dir_path: &Path,
    archive_path: &str,
) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);

    if let Ok(metadata) = std::fs::metadata(dir_path) {
        header.set_mode(get_mode(&metadata));
        header.set_mtime(
            metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0),
        );
    }

    // The trailing slash marks the entry as a directory for extractors that
    // key off the path rather than the type flag.
    builder
        .append_data(&mut header, format!("{archive_path}/"), std::io::empty())
        .map_err(|e| Error::Bottle(format!("Failed to add directory to archive: {}", e)))?;
    debug!("Added directory: {}", archive_path);
    Ok(())
}

/// Add a directory and its contents to a tar archive
fn add_directory_to_tar<W: Write>(
    builder: &mut Builder<W>,
    dir_path: &Path,
    archive_base: &str,
) -> Result<usize> {
    let mut count = 0;

    for entry in std::fs::read_dir(dir_path)
        .map_err(|e| Error::Bottle(format!("Failed to read directory: {}", e)))?
    {
        let entry =
            entry.map_err(|e| Error::Bottle(format!("Failed to read directory entry: {}", e)))?;
        let path = entry.path();
        let file_name = entry.file_name();
        let archive_path = format!("{}/{}", archive_base, file_name.to_string_lossy());

        // `DirEntry::file_type` does not follow symlinks, so a symlink to a
        // directory is reported as a symlink and is never recursed into.
        let file_type = entry
            .file_type()
            .map_err(|e| Error::Bottle(format!("Failed to stat directory entry: {}", e)))?;

        if file_type.is_symlink() {
            // Handle symlinks
            let link_target = std::fs::read_link(&path)
                .map_err(|e| Error::Bottle(format!("Failed to read symlink: {}", e)))?;

            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);

            // Get file metadata for permissions
            if let Ok(metadata) = std::fs::symlink_metadata(&path) {
                header.set_mode(get_mode(&metadata));
                header.set_mtime(
                    metadata
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                );
            }

            builder
                .append_link(&mut header, &archive_path, &link_target)
                .map_err(|e| Error::Bottle(format!("Failed to add symlink to archive: {}", e)))?;

            debug!("Added symlink: {} -> {:?}", archive_path, link_target);
            count += 1;
        } else if file_type.is_dir() {
            // Emit the directory itself before its contents, otherwise empty
            // directories vanish from the bottle and from the reinstall.
            append_directory(builder, &path, &archive_path)?;
            count += 1;
            count += add_directory_to_tar(builder, &path, &archive_path)?;
        } else if file_type.is_file() {
            // Regular file
            let metadata = std::fs::metadata(&path)
                .map_err(|e| Error::Bottle(format!("Failed to get file metadata: {}", e)))?;

            let mut header = tar::Header::new_gnu();
            header.set_size(metadata.len());
            header.set_mode(get_mode(&metadata));
            header.set_mtime(
                metadata
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
            );

            let mut file = File::open(&path)
                .map_err(|e| Error::Bottle(format!("Failed to open file: {}", e)))?;

            builder
                .append_data(&mut header, &archive_path, &mut file)
                .map_err(|e| Error::Bottle(format!("Failed to add file to archive: {}", e)))?;

            debug!("Added file: {}", archive_path);
            count += 1;
        }
    }

    Ok(count)
}

/// Get the file mode from metadata.
///
/// Only permission bits are recorded. Setuid/setgid/sticky bits must never be
/// embedded in a bottle: consumers that extract with elevated privileges would
/// otherwise create privileged files.
fn get_mode(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        if metadata.is_dir() {
            0o755
        } else {
            0o644
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_create_bottle() {
        let temp_dir = TempDir::new().unwrap();
        let install_path = temp_dir.path().join("test-pkg/1.0.0");
        let bin_dir = install_path.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        // Create a test binary
        fs::write(bin_dir.join("test-binary"), b"#!/bin/sh\necho hello").unwrap();

        let bottle_path = temp_dir.path().join("test-pkg-1.0.0.bottle.tar.gz");

        let result = create_bottle(&install_path, &bottle_path, "test-pkg", "1.0.0").unwrap();

        assert!(result.path.exists());
        assert!(result.size > 0);
        assert!(!result.sha256.is_empty());
        assert!(result.file_count > 0);
    }

    #[test]
    fn test_create_bottle_preserves_empty_directories() {
        let temp_dir = TempDir::new().unwrap();
        let install_path = temp_dir.path().join("test-pkg/1.0.0");
        fs::create_dir_all(install_path.join("var/log")).unwrap();
        fs::create_dir_all(install_path.join("empty")).unwrap();
        fs::write(install_path.join("var/log/app.log"), b"log").unwrap();

        let bottle_path = temp_dir.path().join("test-pkg-1.0.0.bottle.tar.gz");
        create_bottle(&install_path, &bottle_path, "test-pkg", "1.0.0").unwrap();

        let file = File::open(&bottle_path).unwrap();
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
        let dirs: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.header().entry_type().is_dir())
            .map(|e| e.path().unwrap().display().to_string())
            .collect();

        assert!(
            dirs.iter().any(|p| p == "test-pkg/1.0.0/empty/"),
            "{dirs:?}"
        );
        assert!(
            dirs.iter().any(|p| p == "test-pkg/1.0.0/var/log/"),
            "{dirs:?}"
        );
    }

    #[test]
    fn test_create_bottle_rejects_unsafe_name() {
        let temp_dir = TempDir::new().unwrap();
        let install_path = temp_dir.path().join("test-pkg/1.0.0");
        fs::create_dir_all(&install_path).unwrap();
        let bottle_path = temp_dir.path().join("out.bottle.tar.gz");

        let err = create_bottle(&install_path, &bottle_path, "..", "1.0.0").unwrap_err();
        assert!(matches!(err, Error::Bottle(_)), "{err}");
        assert!(!bottle_path.exists());
    }

    #[test]
    fn test_create_bottle_keeps_revision_in_archive_base() {
        let temp_dir = TempDir::new().unwrap();
        let install_path = temp_dir.path().join("test-pkg/1.2.3_1");
        let bin_dir = install_path.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("test-binary"), b"x").unwrap();

        let bottle_path = temp_dir.path().join("test-pkg-1.2.3_1.bottle.tar.gz");
        create_bottle(&install_path, &bottle_path, "test-pkg", "1.2.3_1").unwrap();

        let file = File::open(&bottle_path).unwrap();
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
        let paths: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().display().to_string())
            .collect();
        assert!(!paths.is_empty());
        assert!(
            paths.iter().all(|p| p.starts_with("test-pkg/1.2.3_1/")),
            "{paths:?}"
        );
    }
}
