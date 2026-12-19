//! Linux-specific cask installation (AppImage, Flatpak)

use crate::download::ArtifactType;
use crate::error::{Error, Result};
use crate::install::CaskInstallOptions;
use crate::state::InstalledArtifact;
use crate::{validate_archive_members, validate_token, verify_extracted_tree};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use stout_index::Cask;
use tracing::{debug, info, warn};

/// Install artifact on Linux
pub async fn install_artifact(
    cask: &Cask,
    artifact_path: &Path,
    artifact_type: ArtifactType,
    options: &CaskInstallOptions,
) -> Result<(PathBuf, Vec<InstalledArtifact>)> {
    // Delegate to sync version
    install_artifact_sync(cask, artifact_path, artifact_type, options)
}

/// Synchronous version for use with spawn_blocking
pub fn install_artifact_sync(
    cask: &Cask,
    artifact_path: &Path,
    artifact_type: ArtifactType,
    options: &CaskInstallOptions,
) -> Result<(PathBuf, Vec<InstalledArtifact>)> {
    match artifact_type {
        ArtifactType::AppImage => install_appimage_sync(cask, artifact_path, options),
        ArtifactType::Zip | ArtifactType::TarGz | ArtifactType::TarBz2 | ArtifactType::TarXz => {
            install_from_archive_sync(cask, artifact_path, artifact_type, options)
        }
        ArtifactType::Dmg | ArtifactType::Pkg => Err(Error::UnsupportedPlatform(
            "DMG and PKG are macOS-only formats".to_string(),
        )),
        ArtifactType::Unsupported => Err(Error::UnsupportedArchive(format!(
            "{} uses an archive format that stout cannot extract",
            cask.token
        ))),
    }
}

/// Install an AppImage (synchronous)
fn install_appimage_sync(
    cask: &Cask,
    appimage_path: &Path,
    options: &CaskInstallOptions,
) -> Result<(PathBuf, Vec<InstalledArtifact>)> {
    let token = &cask.token;
    // Token becomes a filename below; validate at this public entry point too
    // (the archive path validates separately).
    validate_token(token)?;

    // Determine install location
    let appimage_dir = dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("~/.local/share"))
        .join("stout")
        .join("appimages");
    std::fs::create_dir_all(&appimage_dir)?;

    let dest = appimage_dir.join(format!("{}.AppImage", token));

    // Copy AppImage. `fs::copy` truncates, so refuse to clobber an existing
    // installation unless --force was requested.
    if dest.exists() {
        if !options.force {
            return Err(Error::InstallFailed(format!(
                "{} is already installed at {} (use --force to overwrite)",
                token,
                dest.display()
            )));
        }
        std::fs::remove_file(&dest)?;
    }

    info!("Installing {} to {}", token, dest.display());
    std::fs::copy(appimage_path, &dest)?;

    // Make executable
    let mut perms = std::fs::metadata(&dest)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&dest, perms)?;

    // Create symlink in ~/.local/bin
    let bin_dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("~"))
        .join(".local")
        .join("bin");
    std::fs::create_dir_all(&bin_dir)?;

    let bin_link = bin_dir.join(token);
    // Never clobber a user's own file/link without --force. A stale link to our
    // own AppImage may be replaced silently (this is a reinstall/upgrade).
    match std::fs::symlink_metadata(&bin_link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let points_to_us = std::fs::read_link(&bin_link)
                .map(|target| target == dest)
                .unwrap_or(false);
            if !points_to_us && !options.force {
                return Err(Error::InstallFailed(format!(
                    "{} already exists at {} (use --force to overwrite)",
                    token,
                    bin_link.display()
                )));
            }
            std::fs::remove_file(&bin_link)?;
        }
        Ok(_) => {
            if !options.force {
                return Err(Error::InstallFailed(format!(
                    "{} already exists at {} (use --force to overwrite)",
                    token,
                    bin_link.display()
                )));
            }
            std::fs::remove_file(&bin_link)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    std::os::unix::fs::symlink(&dest, &bin_link)?;

    info!(
        "Created symlink {} -> {}",
        bin_link.display(),
        dest.display()
    );

    // Try to extract .desktop file
    if let Err(e) = extract_desktop_file(&dest, token) {
        debug!("Could not extract desktop file: {}", e);
    }

    let artifacts = vec![
        InstalledArtifact {
            artifact_type: "appimage".to_string(),
            source: token.clone(),
            installed_path: dest.clone(),
            preexisting: false,
        },
        InstalledArtifact {
            artifact_type: "binary".to_string(),
            source: token.clone(),
            installed_path: bin_link,
            preexisting: false,
        },
    ];

    Ok((dest, artifacts))
}

/// Install from archive on Linux (synchronous)
fn install_from_archive_sync(
    cask: &Cask,
    archive_path: &Path,
    artifact_type: ArtifactType,
    options: &CaskInstallOptions,
) -> Result<(PathBuf, Vec<InstalledArtifact>)> {
    let token = &cask.token;

    // Validate token to prevent path traversal
    validate_token(token)?;

    // A unique, 0700 temp directory avoids the predictable-name attack where
    // another local user pre-creates `stout-<token>` with files that would then
    // be picked up and installed (or executed).
    let temp = tempfile::Builder::new()
        .prefix(&format!("stout-{}-", token))
        .tempdir()?;
    let temp_dir = temp.path().to_path_buf();

    // Reject hostile member names before extracting anything.
    match artifact_type {
        ArtifactType::Zip => validate_archive_members("unzip", &["-Z1"], archive_path, &temp_dir)?,
        ArtifactType::TarGz | ArtifactType::TarBz2 | ArtifactType::TarXz => {
            validate_archive_members("tar", &["-tf"], archive_path, &temp_dir)?
        }
        _ => {}
    }

    // Extract archive
    let extract_args: Vec<&str> = match artifact_type {
        ArtifactType::Zip => vec!["-xf"],
        ArtifactType::TarGz => vec!["-xzf"],
        ArtifactType::TarBz2 => vec!["-xjf"],
        ArtifactType::TarXz => vec!["-xJf"],
        _ => {
            return Err(Error::UnsupportedPlatform(
                "Unknown archive type".to_string(),
            ))
        }
    };

    let cmd = if artifact_type == ArtifactType::Zip {
        "unzip"
    } else {
        "tar"
    };

    let output = if artifact_type == ArtifactType::Zip {
        Command::new("unzip")
            .args(["-q", "-o"])
            .arg(archive_path)
            .args(["-d"])
            .arg(&temp_dir)
            .output()
    } else {
        Command::new("tar")
            .args(&extract_args)
            .arg(archive_path)
            .args(["-C"])
            .arg(&temp_dir)
            .output()
    }
    .map_err(|e| Error::CommandFailed {
        cmd: cmd.to_string(),
        message: e.to_string(),
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::InstallFailed(format!("Extract failed: {}", stderr)));
    }

    // Refuse symlinks that point outside the extraction directory.
    verify_extracted_tree(&temp_dir)?;

    // Look for AppImage or executable
    if let Some(appimage) = find_file_by_extension(&temp_dir, "AppImage")? {
        return install_appimage_sync(cask, &appimage, options);
    }

    // Look for executable binary
    if let Some(binary) = find_executable(&temp_dir, token)? {
        let bin_dir = dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("~"))
            .join(".local")
            .join("bin");
        std::fs::create_dir_all(&bin_dir)?;

        let dest = bin_dir.join(token);
        if dest.exists() {
            if !options.force {
                return Err(Error::InstallFailed(format!(
                    "{} already exists at {} (use --force to overwrite)",
                    token,
                    dest.display()
                )));
            }
            std::fs::remove_file(&dest)?;
        }

        std::fs::copy(&binary, &dest)?;

        // Make executable
        let mut perms = std::fs::metadata(&dest)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&dest, perms)?;

        let artifacts = vec![InstalledArtifact {
            artifact_type: "binary".to_string(),
            source: token.clone(),
            installed_path: dest.clone(),
            preexisting: false,
        }];
        return Ok((dest, artifacts));
    }

    Err(Error::ArtifactNotFound(
        "No AppImage or executable found in archive".to_string(),
    ))
}

/// Find a file by extension in a directory (recursive)
fn find_file_by_extension(dir: &Path, ext: &str) -> Result<Option<PathBuf>> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();

        // Do not follow symlinks: an archive can contain a link back to an
        // ancestor (`sub/up -> ..`) that would recurse forever, and following
        // links could escape the extraction directory.
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }

        if meta.is_file() {
            if let Some(file_ext) = path.extension() {
                if file_ext == ext {
                    return Ok(Some(path));
                }
            }
            // Also check if filename ends with extension (e.g., "foo.AppImage")
            if path.to_string_lossy().ends_with(&format!(".{}", ext)) {
                return Ok(Some(path));
            }
        } else if meta.is_dir() {
            if let Some(found) = find_file_by_extension(&path, ext)? {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

/// Find an executable in a directory
fn find_executable(dir: &Path, preferred_name: &str) -> Result<Option<PathBuf>> {
    // First try to find one with the preferred name
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();

        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }

        if meta.is_file() {
            let name = path.file_name().unwrap().to_string_lossy();
            if name.to_lowercase() == preferred_name.to_lowercase() && is_executable(&path) {
                return Ok(Some(path));
            }
        } else if meta.is_dir() {
            if let Some(found) = find_executable(&path, preferred_name)? {
                return Ok(Some(found));
            }
        }
    }

    // Fall back to any executable
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();

        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.is_file() && is_executable(&path) {
            return Ok(Some(path));
        }
    }

    Ok(None)
}

/// Check if a file is executable
fn is_executable(path: &Path) -> bool {
    if let Ok(metadata) = std::fs::metadata(path) {
        let mode = metadata.permissions().mode();
        mode & 0o111 != 0
    } else {
        false
    }
}

/// Extract .desktop file from AppImage
fn extract_desktop_file(appimage_path: &Path, token: &str) -> Result<()> {
    // Validate token to prevent path traversal
    validate_token(token)?;

    let applications_dir = dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("~/.local/share"))
        .join("applications");
    std::fs::create_dir_all(&applications_dir)?;

    // Security: Verify AppImage is a regular executable file before executing
    if !appimage_path.is_file() {
        warn!("AppImage path is not a file: {}", appimage_path.display());
        return Err(Error::InstallFailed(format!(
            "AppImage is not a file: {}",
            appimage_path.display()
        )));
    }

    // Run the AppImage inside a per-token directory: `--appimage-extract`
    // always writes to `./squashfs-root`, so a shared global cwd would let
    // concurrent installs clobber each other.
    let temp = tempfile::Builder::new()
        .prefix(&format!("stout-desktop-{}-", token))
        .tempdir()?;
    let temp_dir = temp.path().to_path_buf();

    // Try to extract using --appimage-extract (works with most AppImages)
    let output = Command::new(appimage_path)
        .args(["--appimage-extract", "*.desktop"])
        .current_dir(&temp_dir)
        .env("APPDIR", &temp_dir)
        .output();

    if let Ok(output) = output {
        if output.status.success() {
            // Look for .desktop file in this token's squashfs-root
            let squashfs_root = temp_dir.join("squashfs-root");
            if let Some(desktop) = find_file_by_extension(&squashfs_root, "desktop")? {
                let dest = applications_dir.join(format!("{}.desktop", token));
                std::fs::copy(&desktop, &dest)?;
                info!("Installed desktop file to {}", dest.display());
            }
        }
    }

    Ok(())
}

/// Install via Flatpak (if available)
#[allow(dead_code)]
pub async fn install_flatpak(app_id: &str, remote: &str) -> Result<PathBuf> {
    info!("Installing {} via Flatpak...", app_id);

    let output = Command::new("flatpak")
        .args(["install", "--user", "-y", remote, app_id])
        .output()
        .map_err(|e| Error::CommandFailed {
            cmd: "flatpak install".to_string(),
            message: e.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::InstallFailed(format!(
            "Flatpak install failed: {}",
            stderr
        )));
    }

    // Flatpak manages its own paths
    Ok(PathBuf::from(format!("/var/lib/flatpak/app/{}", app_id)))
}

/// Uninstall a Flatpak app
#[allow(dead_code)]
pub async fn uninstall_flatpak(app_id: &str) -> Result<()> {
    info!("Uninstalling {} via Flatpak...", app_id);

    let output = Command::new("flatpak")
        .args(["uninstall", "--user", "-y", app_id])
        .output()
        .map_err(|e| Error::CommandFailed {
            cmd: "flatpak uninstall".to_string(),
            message: e.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::UninstallFailed(format!(
            "Flatpak uninstall failed: {}",
            stderr
        )));
    }

    Ok(())
}

/// Derive the paths a Linux cask would install without actually installing it.
///
/// Linux casks are installed either as an AppImage plus a `~/.local/bin`
/// symlink or as an executable copied to `~/.local/bin`. Both candidates are
/// returned; uninstall skips paths that do not exist.
pub(crate) fn derive_installed_artifacts(
    cask: &Cask,
    _prefix: &Path,
    _appdir: &Path,
) -> Vec<InstalledArtifact> {
    let token = &cask.token;
    let appimage = dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("~/.local/share"))
        .join("stout")
        .join("appimages")
        .join(format!("{}.AppImage", token));
    let bin_link = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("~"))
        .join(".local")
        .join("bin")
        .join(token);

    vec![
        InstalledArtifact {
            artifact_type: "appimage".to_string(),
            source: token.clone(),
            installed_path: appimage,
            preexisting: false,
        },
        InstalledArtifact {
            artifact_type: "binary".to_string(),
            source: token.clone(),
            installed_path: bin_link,
            preexisting: false,
        },
    ]
}
