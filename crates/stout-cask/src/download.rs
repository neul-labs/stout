//! Cask artifact downloading

use crate::error::{Error, Result};
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::Client;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tracing::debug;

/// Artifact type detected from URL
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactType {
    Dmg,
    Pkg,
    Zip,
    TarGz,
    TarBz2,
    TarXz,
    AppImage,
    /// The artifact is a format stout cannot extract (e.g. 7z, xz, zstd).
    /// Installers must surface an explicit unsupported-archive error.
    Unsupported,
}

impl ArtifactType {
    pub fn extension(&self) -> &'static str {
        match self {
            Self::Dmg => "dmg",
            Self::Pkg => "pkg",
            Self::Zip => "zip",
            Self::TarGz => "tar.gz",
            Self::TarBz2 => "tar.bz2",
            Self::TarXz => "tar.xz",
            Self::AppImage => "AppImage",
            Self::Unsupported => "unknown",
        }
    }
}

/// Download a cask artifact.
///
/// The download is written to a temporary sibling file and only renamed into
/// place after a successful transfer (and checksum verification), so a timeout
/// or interruption never leaves a partial artifact for the installer to use.
pub async fn download_cask_artifact(
    url: &str,
    dest_dir: &Path,
    token: &str,
    expected_sha256: Option<&str>,
    artifact_type: ArtifactType,
) -> Result<PathBuf> {
    // The token is used as a filename component below; reject anything that
    // could escape the cache directory (tokens can come from an untrusted index).
    if !crate::is_safe_filename_component(token) {
        return Err(Error::InstallFailed(format!("unsafe cask token: {token}")));
    }

    let client = Client::builder()
        .user_agent(format!("stout/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(600)) // 10 min total
        .build()
        .map_err(Error::Http)?;

    let filename = format!("{}.{}", token, artifact_type.extension());
    let dest_path = dest_dir.join(&filename);

    debug!("Downloading {} to {}", url, dest_path.display());

    // Start download
    let response = client.get(url).send().await.map_err(Error::Http)?;

    if !response.status().is_success() {
        return Err(Error::DownloadFailed(format!(
            "HTTP {}: {}",
            response.status(),
            url
        )));
    }

    const MAX_CASK_DOWNLOAD_BYTES: u64 = 8 * 1024 * 1024 * 1024;

    let total_size = response.content_length().unwrap_or(0);
    if total_size > MAX_CASK_DOWNLOAD_BYTES {
        return Err(Error::DownloadFailed(format!(
            "{}: declared size {} exceeds the {} byte limit",
            token, total_size, MAX_CASK_DOWNLOAD_BYTES
        )));
    }

    // Ensure parent directory exists
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    // A unique temp file in the destination directory prevents two concurrent
    // downloads from unlinking each other's partial data (and then verifying
    // one file while publishing another). `tempfile` also guarantees 0600 and
    // automatic cleanup on every error path.
    let tmp = tempfile::Builder::new()
        .prefix(".stout-download-")
        .suffix(".part")
        .tempfile_in(dest_dir)?;
    let (std_file, tmp_path) = tmp.into_parts();

    // Create progress bar
    let pb = ProgressBar::new(total_size);
    pb.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})")
            .unwrap()
            .progress_chars("#>-"),
    );

    // Perform the streaming download into the temp file. Any error removes the
    // partial file before it is surfaced.
    let result: Result<()> = async {
        let mut file = tokio::fs::File::from_std(std_file);
        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;

        // Throttle progress bar redraws to ~10 fps to avoid screen flashing.
        let mut last_draw = std::time::Instant::now();
        const DRAW_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

        let mut stream = response.bytes_stream();
        use futures_util::StreamExt;

        while let Some(chunk) =
            tokio::time::timeout(std::time::Duration::from_secs(120), stream.next())
                .await
                .map_err(|_| {
                    Error::DownloadFailed(format!(
                        "download timed out for {} (no data for 120s)",
                        token
                    ))
                })?
        {
            let chunk = chunk.map_err(Error::Http)?;
            downloaded += chunk.len() as u64;
            if downloaded > MAX_CASK_DOWNLOAD_BYTES {
                return Err(Error::DownloadFailed(format!(
                    "{}: download exceeds the {} byte limit",
                    token, MAX_CASK_DOWNLOAD_BYTES
                )));
            }
            file.write_all(&chunk).await?;
            hasher.update(&chunk);
            if last_draw.elapsed() >= DRAW_INTERVAL {
                pb.set_position(downloaded);
                last_draw = std::time::Instant::now();
            }
        }
        pb.set_position(downloaded); // ensure final value is shown
        file.flush().await?;
        file.sync_all().await?;

        // Verify checksum if provided
        if let Some(expected) = expected_sha256 {
            if expected != "no_check" {
                let actual = hex::encode(hasher.finalize());
                if actual != expected {
                    return Err(Error::ChecksumMismatch {
                        expected: expected.to_string(),
                        actual,
                    });
                }
                debug!("Checksum verified: {}", actual);
            }
        }

        Ok(())
    }
    .await;

    pb.finish_and_clear();

    // On error, `tmp_path` is a TempPath and removes the partial file on drop.
    result?;

    // Atomically publish the completed download.
    tmp_path.persist(&dest_path).map_err(|e| {
        Error::InstallFailed(format!(
            "Failed to move downloaded artifact into place: {}",
            e.error
        ))
    })?;

    debug!("Downloaded {} to {}", token, dest_path.display());
    Ok(dest_path)
}

/// Detect artifact type from a downloaded file's magic bytes.
///
/// URL-based detection can be wrong when the URL has no file extension (e.g.
/// `download?build=arm`) or hides the extension in a query parameter (e.g.
/// `rotation.php?file=HandBrake.dmg`). Reading the actual bytes gives a more
/// reliable answer.
///
/// Returns `None` only if the file cannot be read. Genuinely unrecognised
/// formats return [`ArtifactType::Unsupported`] rather than silently assuming
/// a DMG, so callers fail loudly instead of mis-installing.
pub fn detect_artifact_type_from_magic(path: &Path) -> Option<ArtifactType> {
    use std::io::Read;

    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 8];
    let n = f.read(&mut buf).ok()?;
    if n < 4 {
        return None;
    }

    let magic = &buf[..4];
    let by_magic = match magic {
        // ZIP: PK\x03\x04 (also PK\x05\x06 empty / PK\x07\x08 spanned)
        [0x50, 0x4B, 0x03, 0x04] | [0x50, 0x4B, 0x05, 0x06] | [0x50, 0x4B, 0x07, 0x08] => {
            Some(ArtifactType::Zip)
        }
        // XAR (used by macOS .pkg): xar!
        [0x78, 0x61, 0x72, 0x21] => Some(ArtifactType::Pkg),
        // gzip (tar.gz)
        [0x1F, 0x8B, _, _] => Some(ArtifactType::TarGz),
        // bzip2 (tar.bz2)
        [0x42, 0x5A, 0x68, _] => Some(ArtifactType::TarBz2),
        // xz (tar.xz)
        [0xFD, 0x37, 0x7A, 0x58] => Some(ArtifactType::TarXz),
        // 7z, zstd - formats stout cannot extract.
        [0x37, 0x7A, 0xBC, 0xAF] => Some(ArtifactType::Unsupported),
        [0x28, 0xB5, 0x2F, 0xFD] => Some(ArtifactType::Unsupported),
        // zlib-compressed streams (78 xx) are used by compressed UDIF DMGs.
        [0x78, _, _, _] => Some(ArtifactType::Dmg),
        _ => None,
    };

    if let Some(t) = by_magic {
        return Some(t);
    }

    // A UDIF disk image ends in a 512-byte trailer beginning with "koly".
    if detect_dmg_trailer(&mut f) {
        return Some(ArtifactType::Dmg);
    }

    // Fall back to the file extension when the header is inconclusive: macOS
    // cask DMGs (raw UDIF) have no reliable leading magic, but they are always
    // downloaded with a `.dmg` extension.
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("dmg") => Some(ArtifactType::Dmg),
        Some("appimage") => Some(ArtifactType::AppImage),
        Some("pkg") => Some(ArtifactType::Pkg),
        Some("zip") => Some(ArtifactType::Zip),
        _ => Some(ArtifactType::Unsupported),
    }
}

/// Check the trailing 512-byte UDIF trailer for the `koly` signature.
fn detect_dmg_trailer(f: &mut std::fs::File) -> bool {
    use std::io::{Read, Seek, SeekFrom};

    let len = match f.metadata() {
        Ok(m) => m.len(),
        Err(_) => return false,
    };
    if len < 512 {
        return false;
    }
    if f.seek(SeekFrom::Start(len - 512)).is_err() {
        return false;
    }
    let mut trailer = [0u8; 512];
    match f.read_exact(&mut trailer) {
        Ok(()) => trailer.starts_with(b"koly"),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_temp(bytes: &[u8], ext: &str) -> tempfile::NamedTempFile {
        use std::io::Write;
        let suffix = format!(".{}", ext);
        let mut f = tempfile::Builder::new()
            .suffix(&suffix)
            .tempfile()
            .unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
        f
    }

    #[test]
    fn magic_detects_known_formats() {
        assert_eq!(
            detect_artifact_type_from_magic(&write_temp(b"PK\x03\x04rest", "zip").path()),
            Some(ArtifactType::Zip)
        );
        assert_eq!(
            detect_artifact_type_from_magic(&write_temp(b"xar!rest", "pkg").path()),
            Some(ArtifactType::Pkg)
        );
        assert_eq!(
            detect_artifact_type_from_magic(&write_temp(b"\x1f\x8b\x08\x00rest", "gz").path()),
            Some(ArtifactType::TarGz)
        );
        assert_eq!(
            detect_artifact_type_from_magic(&write_temp(b"BZh9rest", "bz2").path()),
            Some(ArtifactType::TarBz2)
        );
        assert_eq!(
            detect_artifact_type_from_magic(&write_temp(b"\xfd7zXrest", "xz").path()),
            Some(ArtifactType::TarXz)
        );
    }

    #[test]
    fn magic_rejects_unsupported_archives() {
        // 7z magic
        assert_eq!(
            detect_artifact_type_from_magic(&write_temp(b"7z\xbc\xaf\x27\x1crest", "7z").path()),
            Some(ArtifactType::Unsupported)
        );
        // zstd magic
        assert_eq!(
            detect_artifact_type_from_magic(&write_temp(b"\x28\xb5\x2f\xfdrest", "zst").path()),
            Some(ArtifactType::Unsupported)
        );
    }

    #[test]
    fn magic_unknown_is_unsupported_not_dmg() {
        // An unrecognised header with no helpful extension must not be
        // silently classified as a DMG.
        assert_eq!(
            detect_artifact_type_from_magic(&write_temp(b"\x00\x01\x02\x03rest", "bin").path()),
            Some(ArtifactType::Unsupported)
        );
    }

    #[test]
    fn magic_uses_koly_trailer_for_dmg() {
        let mut data = Vec::new();
        data.extend_from_slice(&[0u8; 512]);
        data.extend_from_slice(&[0u8; 512]); // room before trailer
        data.extend_from_slice(b"koly");
        data.extend_from_slice(&[0u8; 508]);
        assert_eq!(
            detect_artifact_type_from_magic(&write_temp(&data, "img").path()),
            Some(ArtifactType::Dmg)
        );
    }
}
