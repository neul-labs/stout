//! Mirror client functionality

use crate::error::{Error, Result};
use crate::fsutil;
use crate::manifest::{MirrorManifest, PackageInfo};
use std::path::{Path, PathBuf};
use tracing::{debug, info};

/// Maximum size of a single downloaded file held in memory (2 GiB).
const MAX_MIRROR_FILE_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// Build an HTTP client with connection/request timeouts so a stalled mirror
/// cannot hang the process indefinitely.
fn http_client() -> reqwest::Client {
    stout_util::install_crypto_provider();
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(3600))
        .user_agent(concat!("stout-mirror/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Reject a payload larger than [`MAX_MIRROR_FILE_SIZE`].
fn check_size(len: u64) -> Result<()> {
    if len > MAX_MIRROR_FILE_SIZE {
        return Err(Error::Manifest(format!(
            "download of {len} bytes exceeds the {MAX_MIRROR_FILE_SIZE}-byte mirror limit"
        )));
    }
    Ok(())
}

/// Configuration for the mirror client
#[derive(Debug, Clone)]
pub struct MirrorClientConfig {
    /// Mirror URL (http:// or file://)
    pub url: String,

    /// How to handle packages not in mirror
    pub fallback: Fallback,

    /// Whether to verify checksums
    pub verify_checksums: bool,

    /// Local cache directory
    pub cache_dir: PathBuf,
}

impl Default for MirrorClientConfig {
    fn default() -> Self {
        let cache_dir = dirs::cache_dir()
            .unwrap_or_else(|| PathBuf::from(".cache"))
            .join("stout")
            .join("mirror");

        Self {
            url: String::new(),
            fallback: Fallback::Error,
            verify_checksums: true,
            cache_dir,
        }
    }
}

/// How to handle packages not found in mirror
#[derive(Debug, Clone, Copy, Default)]
pub enum Fallback {
    /// Hard error if package not in mirror
    #[default]
    Error,
    /// Warn and try upstream
    Warn,
    /// Silently try upstream
    Silent,
}

impl std::str::FromStr for Fallback {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "error" => Ok(Self::Error),
            "warn" => Ok(Self::Warn),
            "silent" => Ok(Self::Silent),
            _ => Err(format!("Unknown fallback mode: {}", s)),
        }
    }
}

/// Mirror client for installing from a local or remote mirror
pub struct MirrorClient {
    config: MirrorClientConfig,
    manifest: Option<MirrorManifest>,
    is_file_mirror: bool,
}

impl MirrorClient {
    /// Create a new mirror client
    pub fn new(config: MirrorClientConfig) -> Self {
        let is_file_mirror = config.url.starts_with("file://");
        Self {
            config,
            manifest: None,
            is_file_mirror,
        }
    }

    /// Connect to the mirror and fetch manifest
    pub async fn connect(&mut self) -> Result<()> {
        info!("Connecting to mirror: {}", self.config.url);

        let manifest = if self.is_file_mirror {
            self.load_file_manifest()?
        } else {
            self.fetch_http_manifest().await?
        };

        // Verify preserved upstream / enterprise signatures before trusting data.
        self.verify_signatures(&manifest)?;

        info!(
            "Connected: {} formulas, {} casks available",
            manifest.formulas.count, manifest.casks.count
        );

        self.manifest = Some(manifest);
        Ok(())
    }

    /// Verify any signatures present in the manifest.
    ///
    /// Signatures that are present but cannot be verified are a hard error:
    /// silently ignoring them would allow a tampered mirror to be used.
    fn verify_signatures(&self, manifest: &MirrorManifest) -> Result<()> {
        if let Some(sig) = &manifest.upstream_signature {
            crate::verify::verify_upstream_signature(sig)?;
            debug!("Upstream index signature verified");
        }
        if let Some(raw) = &manifest.mirror_signature {
            crate::verify::verify_mirror_signature(raw)?;
            debug!("Mirror operator signature verified");
        }
        Ok(())
    }

    /// Load manifest from file:// URL
    fn load_file_manifest(&self) -> Result<MirrorManifest> {
        let path = self.file_path("manifest.json")?;
        MirrorManifest::load(&path)
    }

    /// Fetch manifest from http:// URL
    async fn fetch_http_manifest(&self) -> Result<MirrorManifest> {
        let url = format!("{}/manifest.json", self.config.url.trim_end_matches('/'));
        debug!("Fetching manifest from {}", url);

        const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

        let client = http_client();
        let mut response = client.get(&url).send().await?.error_for_status()?;
        if let Some(len) = response.content_length() {
            if len > MAX_MANIFEST_BYTES {
                return Err(Error::Manifest(format!(
                    "manifest is {len} bytes, exceeding the {MAX_MANIFEST_BYTES} byte limit"
                )));
            }
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() as u64 + chunk.len() as u64 > MAX_MANIFEST_BYTES {
                return Err(Error::Manifest(format!(
                    "manifest exceeds the {MAX_MANIFEST_BYTES} byte limit"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        let manifest = serde_json::from_slice(&body)?;

        Ok(manifest)
    }

    /// Get file path for file:// URLs, confined to the mirror root.
    fn file_path(&self, relative: &str) -> Result<PathBuf> {
        let base = self
            .config
            .url
            .strip_prefix("file://")
            .ok_or_else(|| Error::Manifest("Invalid file:// URL".to_string()))?;

        let root = Path::new(base);
        let joined = fsutil::safe_join(root, relative)?;

        // `safe_join` is lexical, so a symlink planted inside a local mirror
        // could still redirect the read outside the root. Re-check after
        // resolving the existing path.
        if let (Ok(root_canon), Ok(path_canon)) = (root.canonicalize(), joined.canonicalize()) {
            if !path_canon.starts_with(&root_canon) {
                return Err(Error::UnsafePath(format!(
                    "path escapes mirror root via symlink: {relative}"
                )));
            }
        }
        Ok(joined)
    }

    /// Check if a formula is in the mirror
    pub fn has_formula(&self, name: &str) -> bool {
        self.manifest
            .as_ref()
            .map(|m| m.formulas.packages.contains_key(name))
            .unwrap_or(false)
    }

    /// Get formula info from manifest
    pub fn get_formula(&self, name: &str) -> Option<&PackageInfo> {
        self.manifest.as_ref()?.get_formula(name)
    }

    /// Download a bottle from the mirror
    pub async fn download_bottle(
        &self,
        name: &str,
        platform: &str,
        dest: &Path,
    ) -> Result<PathBuf> {
        let manifest = self
            .manifest
            .as_ref()
            .ok_or_else(|| Error::Manifest("Not connected to mirror".to_string()))?;

        let formula = manifest
            .get_formula(name)
            .ok_or_else(|| Error::PackageNotFound(name.to_string()))?;

        let bottle = formula
            .bottles
            .get(platform)
            .ok_or_else(|| Error::PlatformNotAvailable(platform.to_string(), name.to_string()))?;

        // Reject manifest paths that could escape the mirror root.
        fsutil::validate_relative_path(&bottle.path)?;

        let bottle_path = if self.is_file_mirror {
            self.copy_file_bottle(&bottle.path, dest)?
        } else {
            self.download_http_bottle(&bottle.path, dest).await?
        };

        // Verify checksum when enabled (default).
        if self.config.verify_checksums {
            let actual = fsutil::sha256_file(&bottle_path)?;
            if actual != bottle.sha256 {
                return Err(Error::ChecksumMismatch(
                    name.to_string(),
                    bottle.sha256.clone(),
                    actual,
                ));
            }
            debug!("Checksum verified for {}", name);
        }

        Ok(bottle_path)
    }

    /// Copy bottle from file:// mirror
    fn copy_file_bottle(&self, relative_path: &str, dest: &Path) -> Result<PathBuf> {
        let src = self.file_path(relative_path)?;
        let filename = src
            .file_name()
            .ok_or_else(|| Error::Manifest("Invalid bottle path".to_string()))?;
        // Confine the destination to `dest` as well.
        let dest_file = fsutil::safe_join(dest, &filename.to_string_lossy())?;

        if let Some(parent) = dest_file.parent() {
            std::fs::create_dir_all(parent)?;
        }

        std::fs::copy(&src, &dest_file)?;
        Ok(dest_file)
    }

    /// Download bottle from http:// mirror
    async fn download_http_bottle(&self, relative_path: &str, dest: &Path) -> Result<PathBuf> {
        let url = format!(
            "{}/{}",
            self.config.url.trim_end_matches('/'),
            relative_path
        );

        debug!("Downloading bottle from {}", url);

        let client = http_client();
        let mut response = client.get(&url).send().await?;
        if !response.status().is_success() {
            return Err(Error::Network(response.error_for_status().unwrap_err()));
        }
        if let Some(len) = response.content_length() {
            check_size(len)?;
        }

        let filename = relative_path
            .rsplit('/')
            .next()
            .ok_or_else(|| Error::Manifest("Invalid bottle path".to_string()))?;

        let dest_file = fsutil::safe_join(dest, filename)?;

        if let Some(parent) = dest_file.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Stream to a temporary file in the destination directory so the whole
        // (up to 2 GiB) body is never buffered in memory, then persist
        // atomically.
        let parent = dest_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(Error::CreateDir)?;
        let mut total: u64 = 0;
        {
            use std::io::Write as _;
            let file = tmp.as_file_mut();
            while let Some(chunk) = response.chunk().await? {
                total += chunk.len() as u64;
                check_size(total)?;
                file.write_all(&chunk)?;
            }
            file.sync_all()?;
        }
        // NamedTempFile is created 0600; cached downloads should be readable
        // by other tools/users consuming the cache.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o644))
                .map_err(Error::CreateDir)?;
        }
        tmp.persist(&dest_file)
            .map_err(|e| Error::CreateDir(e.error))?;

        Ok(dest_file)
    }

    /// Get available platforms for a formula
    pub fn get_platforms(&self, name: &str) -> Vec<String> {
        self.manifest
            .as_ref()
            .and_then(|m| m.get_formula(name))
            .map(|f| f.bottles.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// List all formulas in the mirror
    pub fn list_formulas(&self) -> Vec<&str> {
        self.manifest
            .as_ref()
            .map(|m| m.formulas.packages.keys().map(|s| s.as_str()).collect())
            .unwrap_or_default()
    }

    /// Handle package not found based on fallback config
    pub fn handle_not_found(&self, name: &str) -> Result<()> {
        match self.config.fallback {
            Fallback::Error => Err(Error::PackageNotFound(name.to_string())),
            Fallback::Warn => {
                eprintln!("Warning: '{}' not in mirror, trying upstream...", name);
                Ok(())
            }
            Fallback::Silent => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client_for(dir: &Path) -> MirrorClient {
        MirrorClient::new(MirrorClientConfig {
            url: format!("file://{}", dir.display()),
            ..Default::default()
        })
    }

    #[test]
    fn verify_checksums_defaults_to_true() {
        assert!(MirrorClientConfig::default().verify_checksums);
    }

    #[test]
    fn file_path_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let client = client_for(dir.path());
        assert!(client.file_path("manifest.json").is_ok());
        assert!(client.file_path("../../etc/passwd").is_err());
        assert!(client.file_path("/etc/passwd").is_err());
    }

    #[tokio::test]
    async fn connect_accepts_unsigned_mirror() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = MirrorManifest::new();
        manifest.save(&dir.path().join("manifest.json")).unwrap();

        let mut client = client_for(dir.path());
        client.connect().await.unwrap();
        assert!(client.manifest.is_some());
    }

    #[tokio::test]
    async fn connect_rejects_present_but_unverifiable_signature() {
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = MirrorManifest::new();
        manifest.set_upstream_signature(crate::manifest::UpstreamSignature {
            index_sha256: "00".repeat(32),
            signature: "00".repeat(64),
            signed_at: 1,
            index_version: "test".to_string(),
            formula_count: 1,
            cask_count: 0,
        });
        manifest.save(&dir.path().join("manifest.json")).unwrap();

        let mut client = client_for(dir.path());
        let err = client.connect().await.unwrap_err();
        assert!(matches!(err, Error::SignatureInvalid(_) | Error::Index(_)));
    }

    #[tokio::test]
    async fn copy_file_bottle_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let mirror_root = dir.path().join("mirror");
        std::fs::create_dir_all(&mirror_root).unwrap();
        let mut client = client_for(&mirror_root);

        // Build a manifest pointing at a traversing path.
        let mut manifest = MirrorManifest::new();
        let mut bottles = std::collections::HashMap::new();
        bottles.insert(
            "arm64_sonoma".to_string(),
            crate::manifest::BottleInfo {
                path: "../../evil.tar.gz".to_string(),
                sha256: "00".to_string(),
                size: 0,
            },
        );
        manifest.add_formula(
            "jq",
            PackageInfo {
                version: "1.7".to_string(),
                revision: 0,
                json_path: "formulas/data/j/jq.json.zst".to_string(),
                bottles,
            },
        );
        manifest.save(&mirror_root.join("manifest.json")).unwrap();
        client.connect().await.unwrap();

        let dest = dir.path().join("out");
        std::fs::create_dir_all(&dest).unwrap();
        assert!(client
            .download_bottle("jq", "arm64_sonoma", &dest)
            .await
            .is_err());
    }
}
