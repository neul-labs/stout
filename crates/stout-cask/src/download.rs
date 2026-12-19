//! Cask artifact downloading

use crate::error::{Error, Result};
use std::path::{Path, PathBuf};
use tracing::debug;

/// Maximum size of a single cask artifact (8 GiB).
const MAX_CASK_DOWNLOAD_BYTES: u64 = 8 * 1024 * 1024 * 1024;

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
///
/// `progress` is the reporter the transfer draws its bar on. Pass a shared
/// reporter when several artifacts are downloaded concurrently (indicatif
/// cannot coordinate separate reporter groups); `None` creates a private one.
pub async fn download_cask_artifact(
    url: &str,
    dest_dir: &Path,
    token: &str,
    expected_sha256: Option<&str>,
    artifact_type: ArtifactType,
    progress: Option<&stout_fetch::ProgressReporter>,
) -> Result<PathBuf> {
    // The token is used as a filename component below; reject anything that
    // could escape the cache directory (tokens can come from an untrusted index).
    if !crate::is_safe_filename_component(token) {
        return Err(Error::InstallFailed(format!("unsafe cask token: {token}")));
    }

    let filename = format!("{}.{}", token, artifact_type.extension());
    let dest_path = dest_dir.join(&filename);
    debug!(
        "Downloading {} to {}",
        stout_util::redact_url(url),
        dest_path.display()
    );

    // Shared download stack: streaming, size cap, checksum verification,
    // truncation detection, atomic publish, and retry/backoff on transient
    // failures (the cask path previously had none of the retry behaviour).
    // An empty hash is malformed metadata, not "no checksum": refuse it
    // rather than silently downloading an unverified artifact. `Some("no_check")`
    // (from `--no-verify`) is the only explicit opt-out; metadata without a
    // checksum is a hard error.
    let expected_sha256 = match expected_sha256 {
        Some("") => {
            return Err(Error::InstallFailed(format!(
                "cask '{token}' has an empty sha256; refusing unverified download"
            )))
        }
        None => {
            return Err(Error::InstallFailed(format!(
                "cask '{token}' has no sha256; refusing unverified download \
                 (pass --no-verify to override)"
            )))
        }
        other => other,
    };

    let downloader = stout_fetch::FileDownloader::new()?;
    let fallback = progress.is_none().then(stout_fetch::ProgressReporter::new);
    let progress = progress.or(fallback.as_ref());
    downloader
        .download(stout_fetch::FileDownload {
            label: token,
            url,
            dest: &dest_path,
            expected_sha256,
            max_bytes: MAX_CASK_DOWNLOAD_BYTES,
            progress,
            bearer_token: None,
            sync_to_disk: true,
        })
        .await?;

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

    // Formats with an unambiguous leading signature.
    let by_magic = match magic {
        // ZIP: PK\x03\x04 (also PK\x05\x06 empty / PK\x07\x08 spanned)
        [0x50, 0x4B, 0x03, 0x04] | [0x50, 0x4B, 0x05, 0x06] | [0x50, 0x4B, 0x07, 0x08] => {
            Some(ArtifactType::Zip)
        }
        // XAR (used by macOS .pkg): xar!
        [0x78, 0x61, 0x72, 0x21] => Some(ArtifactType::Pkg),
        // 7z, zstd - formats stout cannot extract.
        [0x37, 0x7A, 0xBC, 0xAF] => Some(ArtifactType::Unsupported),
        [0x28, 0xB5, 0x2F, 0xFD] => Some(ArtifactType::Unsupported),
        _ => None,
    };

    if let Some(t) = by_magic {
        return Some(t);
    }

    // A UDIF disk image ends in a 512-byte trailer beginning with "koly".
    // Check this *before* classifying compressed leading bytes: UDIF images can
    // themselves begin with a gzip/bzip2/xz/zlib stream (brave-browser ships an
    // xz-compressed DMG), and those must not be mistaken for tarballs.
    if detect_dmg_trailer(&mut f) {
        return Some(ArtifactType::Dmg);
    }

    // Compressed streams that are not disk images are tarballs.
    let by_compression = match magic {
        // gzip (tar.gz)
        [0x1F, 0x8B, _, _] => Some(ArtifactType::TarGz),
        // bzip2 (tar.bz2)
        [0x42, 0x5A, 0x68, _] => Some(ArtifactType::TarBz2),
        // xz (tar.xz)
        [0xFD, 0x37, 0x7A, 0x58] => Some(ArtifactType::TarXz),
        // zlib-compressed streams (78 xx) are used by compressed UDIF DMGs.
        [0x78, _, _, _] => Some(ArtifactType::Dmg),
        _ => None,
    };

    if let Some(t) = by_compression {
        return Some(t);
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
        let mut f = tempfile::Builder::new().suffix(&suffix).tempfile().unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
        f
    }

    #[test]
    fn magic_detects_known_formats() {
        assert_eq!(
            detect_artifact_type_from_magic(write_temp(b"PK\x03\x04rest", "zip").path()),
            Some(ArtifactType::Zip)
        );
        assert_eq!(
            detect_artifact_type_from_magic(write_temp(b"xar!rest", "pkg").path()),
            Some(ArtifactType::Pkg)
        );
        assert_eq!(
            detect_artifact_type_from_magic(write_temp(b"\x1f\x8b\x08\x00rest", "gz").path()),
            Some(ArtifactType::TarGz)
        );
        assert_eq!(
            detect_artifact_type_from_magic(write_temp(b"BZh9rest", "bz2").path()),
            Some(ArtifactType::TarBz2)
        );
        assert_eq!(
            detect_artifact_type_from_magic(write_temp(b"\xfd7zXrest", "xz").path()),
            Some(ArtifactType::TarXz)
        );
    }

    #[test]
    fn magic_rejects_unsupported_archives() {
        // 7z magic
        assert_eq!(
            detect_artifact_type_from_magic(write_temp(b"7z\xbc\xaf\x27\x1crest", "7z").path()),
            Some(ArtifactType::Unsupported)
        );
        // zstd magic
        assert_eq!(
            detect_artifact_type_from_magic(write_temp(b"\x28\xb5\x2f\xfdrest", "zst").path()),
            Some(ArtifactType::Unsupported)
        );
    }

    #[test]
    fn magic_unknown_is_unsupported_not_dmg() {
        // An unrecognised header with no helpful extension must not be
        // silently classified as a DMG.
        assert_eq!(
            detect_artifact_type_from_magic(write_temp(b"\x00\x01\x02\x03rest", "bin").path()),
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
            detect_artifact_type_from_magic(write_temp(&data, "img").path()),
            Some(ArtifactType::Dmg)
        );
    }

    #[test]
    fn magic_prefers_dmg_trailer_over_compression() {
        // UDIF images may start with a compression stream (brave-browser's DMG
        // begins with xz). The `koly` trailer must win over the tar guess.
        let mut data = b"\xfd7zXZ\x00compressed".to_vec();
        data.resize(1024, 0);
        data.extend_from_slice(b"koly");
        data.extend_from_slice(&[0u8; 508]);
        assert_eq!(
            detect_artifact_type_from_magic(write_temp(&data, "dmg").path()),
            Some(ArtifactType::Dmg)
        );
    }
}

#[cfg(test)]
mod fail_closed_tests {
    use super::*;

    /// Cask metadata without a checksum must be refused before downloading.
    #[tokio::test]
    async fn missing_checksum_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let err = download_cask_artifact(
            "http://127.0.0.1:9/nope",
            tmp.path(),
            "some-cask",
            None,
            ArtifactType::Zip,
            None,
        )
        .await
        .unwrap_err();

        assert!(
            err.to_string().contains("no sha256"),
            "unexpected error: {err}"
        );
    }
}
