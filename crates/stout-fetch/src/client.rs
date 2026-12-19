//! HTTP client for downloading bottles

use crate::cache::DownloadCache;
use crate::error::{Error, Result};
use crate::progress::ProgressReporter;
use futures::future::join_all;
use futures::StreamExt;
use reqwest::Client;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{RwLock, Semaphore};
use tokio::time::{sleep, Duration};
use tracing::{debug, info, warn};

/// GitHub Container Registry API v2 URL prefix for Homebrew bottles
const GHCR_V2_URL_PREFIX: &str = "https://ghcr.io/v2/";

/// Hard cap on a single download to avoid unbounded memory/disk use.
const MAX_DOWNLOAD_SIZE: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB

/// Number of attempts (including the first) for transient network failures.
const MAX_DOWNLOAD_ATTEMPTS: u32 = 3;

/// Whether an error is worth retrying.
fn is_transient_error(error: &Error) -> bool {
    match error {
        Error::Http(e) => e.is_timeout() || e.is_connect() || e.is_request() || e.is_body(),
        Error::Io(_) => true,
        Error::DownloadFailed(msg) => {
            msg.contains("HTTP 5") || msg.contains("timed out") || msg.contains("connection")
        }
        _ => false,
    }
}

/// Cached OAuth token and its expiry (`None` when the server omits one).
type TokenCache = Arc<RwLock<HashMap<String, (String, Option<Instant>)>>>;

/// Download client for bottles
#[derive(Clone)]
pub struct DownloadClient {
    client: Client,
    cache: Arc<DownloadCache>,
    /// Semaphore to limit concurrent downloads
    semaphore: Arc<Semaphore>,
    /// Cache for OAuth tokens (scope -> (token, expiry))
    token_cache: TokenCache,
}

impl DownloadClient {
    /// Create a new download client with specified concurrency limit
    pub fn new(cache: DownloadCache, max_concurrent: usize) -> Result<Self> {
        let client = Client::builder()
            .user_agent(concat!("stout/", env!("CARGO_PKG_VERSION")))
            // Bound connection setup and the overall request so a stalled
            // server cannot hang a download indefinitely.
            .connect_timeout(std::time::Duration::from_secs(30))
            .timeout(std::time::Duration::from_secs(3600))
            .build()
            .map_err(Error::Http)?;

        Ok(Self {
            client,
            cache: Arc::new(cache),
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            token_cache: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    /// Create with default concurrency (4 concurrent downloads)
    /// This balance between parallelism and avoiding network congestion
    pub fn with_cache(cache: DownloadCache) -> Result<Self> {
        Self::new(cache, 4)
    }

    /// Get a cached token or fetch a new one for ghcr.io
    async fn get_ghcr_token(&self, scope: &str) -> Result<String> {
        // Check cache first, honouring the token's expiry. GHCR tokens are
        // short-lived; a stale cached token would make every download 401.
        {
            let cache = self.token_cache.read().await;
            if let Some((token, expires_at)) = cache.get(scope) {
                if expires_at.is_none_or(|expiry| Instant::now() < expiry) {
                    return Ok(token.clone());
                }
            }
        }

        // Fetch new token
        let token_url = format!(
            "https://ghcr.io/token?service=ghcr.io&scope={}",
            urlencoding::encode(scope)
        );

        debug!("Fetching ghcr.io token for scope: {}", scope);

        let response = self.client.get(&token_url).send().await?;

        if !response.status().is_success() {
            return Err(Error::DownloadFailed(format!(
                "Failed to get ghcr.io token: HTTP {}",
                response.status()
            )));
        }

        #[derive(serde::Deserialize)]
        struct TokenResponse {
            token: String,
            #[serde(default)]
            expires_in: Option<u64>,
        }

        let token_resp: TokenResponse = response
            .json()
            .await
            .map_err(|e| Error::DownloadFailed(format!("Failed to parse token response: {}", e)))?;

        // Refresh a little early to avoid racing the expiry.
        let expires_at = token_resp
            .expires_in
            .map(|secs| Instant::now() + Duration::from_secs(secs.saturating_sub(30).max(1)));

        // Cache the token
        {
            let mut cache = self.token_cache.write().await;
            cache.insert(scope.to_string(), (token_resp.token.clone(), expires_at));
        }

        Ok(token_resp.token)
    }

    /// Extract the repository scope from a ghcr.io URL
    fn get_ghcr_scope(url: &str) -> Option<String> {
        // URL format: https://ghcr.io/v2/homebrew/core/PACKAGE/blobs/sha256:...
        // For versioned packages like openssl@3, the URL becomes:
        // https://ghcr.io/v2/homebrew/core/openssl/3/blobs/...
        if !url.starts_with(GHCR_V2_URL_PREFIX) {
            return None;
        }

        // Extract repository path: homebrew/core/PACKAGE or homebrew/core/PACKAGE/VERSION
        let path = url.strip_prefix(GHCR_V2_URL_PREFIX)?;
        let parts: Vec<&str> = path.split('/').collect();

        // Find the index of "blobs" or "manifests" to know where the repo path ends
        let end_idx = parts
            .iter()
            .position(|&p| p == "blobs" || p == "manifests")?;

        if end_idx >= 3 {
            // Join all parts up to (but not including) blobs/manifests
            let repo = parts[..end_idx].join("/");
            Some(format!("repository:{}:pull", repo))
        } else {
            None
        }
    }

    /// Download a bottle, returning the path to the downloaded file
    pub async fn download_bottle(
        &self,
        name: &str,
        version: &str,
        platform: &str,
        url: &str,
        expected_sha256: &str,
        progress: Option<&ProgressReporter>,
    ) -> Result<PathBuf> {
        // Revision is not part of the current public API; default to 0. A stale
        // same-version bottle is still caught by checksum verification below.
        let revision = 0u32;

        // Check cache first
        if let Some(path) = self.cache.get_bottle(name, version, platform, revision)? {
            // When no checksum is available (e.g. tap formulas without an
            // indexed sha256) we cannot verify the cached file. Do not trust
            // it silently — warn, then use it rather than refetching.
            if expected_sha256.is_empty() {
                warn!(
                    "Using cached bottle for {} without checksum verification (no expected sha256)",
                    name
                );
                return Ok(path);
            }
            // Verify cached file
            if crate::verify::verify_sha256(&path, expected_sha256).is_ok() {
                debug!("Using cached bottle for {}", name);
                return Ok(path);
            }
            // Cache corrupted, remove it
            self.cache
                .remove_bottle(name, version, platform, revision)?;
        }

        let mut last_error: Option<Error> = None;
        for attempt in 1..=MAX_DOWNLOAD_ATTEMPTS {
            if attempt > 1 {
                // Exponential-ish backoff: 500ms, 1000ms, ...
                let backoff = Duration::from_millis(500 * (1 << (attempt - 2)));
                warn!(
                    "Retrying download of {} (attempt {}/{}) after {}ms",
                    name,
                    attempt,
                    MAX_DOWNLOAD_ATTEMPTS,
                    backoff.as_millis()
                );
                sleep(backoff).await;
            }

            match self
                .download_once(
                    name,
                    version,
                    platform,
                    revision,
                    url,
                    expected_sha256,
                    progress,
                )
                .await
            {
                Ok(path) => {
                    info!("Downloaded {}-{}", name, version);
                    return Ok(path);
                }
                Err(e) => {
                    if is_transient_error(&e) && attempt < MAX_DOWNLOAD_ATTEMPTS {
                        warn!("Transient error downloading {}: {}", name, e);
                        last_error = Some(e);
                    } else {
                        return Err(e);
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            Error::DownloadFailed(format!("failed to download {} after retries", name))
        }))
    }

    /// Perform a single download attempt, streaming to a temp file.
    ///
    /// The body is streamed in chunks (never buffered whole), the size is
    /// capped, the SHA256 is computed incrementally, and the temp file is only
    /// moved into the cache after checksum verification succeeds.
    #[allow(clippy::too_many_arguments)]
    async fn download_once(
        &self,
        name: &str,
        version: &str,
        platform: &str,
        revision: u32,
        url: &str,
        expected_sha256: &str,
        progress: Option<&ProgressReporter>,
    ) -> Result<PathBuf> {
        // Download with authentication if needed
        debug!("Downloading {} from {}", name, url);

        // Check if this is a ghcr.io URL that needs authentication
        let response = if let Some(scope) = Self::get_ghcr_scope(url) {
            let token = self.get_ghcr_token(&scope).await?;
            let mut response = self
                .client
                .get(url)
                .header("Authorization", format!("Bearer {}", token))
                .send()
                .await?;

            // A token can expire between caching and use; drop it and retry
            // once with a freshly fetched token before treating it as final.
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                debug!("ghcr.io token rejected for {}, refreshing", scope);
                self.token_cache.write().await.remove(&scope);
                let token = self.get_ghcr_token(&scope).await?;
                response = self
                    .client
                    .get(url)
                    .header("Authorization", format!("Bearer {}", token))
                    .send()
                    .await?;
            }

            response
        } else {
            self.client.get(url).send().await?
        };

        if !response.status().is_success() {
            return Err(Error::DownloadFailed(format!(
                "HTTP {} {}: {}",
                response.status().as_u16(),
                response.status().canonical_reason().unwrap_or("Unknown"),
                url
            )));
        }

        let total_size = response.content_length().unwrap_or(0);
        if total_size > MAX_DOWNLOAD_SIZE {
            return Err(Error::DownloadFailed(format!(
                "{} is {} bytes, exceeding the {} byte download limit",
                url, total_size, MAX_DOWNLOAD_SIZE
            )));
        }

        let pb = progress.map(|p| p.new_download(name, total_size));

        // Stream into a unique temp file in the cache directory.
        let downloads_dir = self.cache.downloads_dir();
        std::fs::create_dir_all(&downloads_dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&downloads_dir).map_err(Error::Io)?;

        let mut stream = response.bytes_stream();
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;

        loop {
            // Bound the gap between chunks so a stalled connection cannot
            // occupy a download slot for the full 1-hour client timeout.
            let next = tokio::time::timeout(std::time::Duration::from_secs(120), stream.next())
                .await
                .map_err(|_| {
                    Error::DownloadFailed(format!("download stalled for 120s: {}", url))
                })?;
            let Some(chunk) = next else { break };
            let chunk = chunk?;
            downloaded += chunk.len() as u64;
            if downloaded > MAX_DOWNLOAD_SIZE {
                return Err(Error::DownloadFailed(format!(
                    "download of {} exceeded the {} byte limit",
                    url, MAX_DOWNLOAD_SIZE
                )));
            }
            hasher.update(&chunk);
            tmp.write_all(&chunk).map_err(Error::Io)?;
            if let Some(ref pb) = pb {
                pb.set_position(downloaded);
            }
        }

        tmp.as_file().sync_all().map_err(Error::Io)?;

        let actual_sha256 = hex::encode(hasher.finalize());

        // Verify checksum when one is available. Some sources (e.g. tap
        // formulas indexed without a sha256) provide an empty expected hash;
        // in that case we record the actual hash for traceability and accept
        // the download rather than failing with a meaningless "expected ,
        // got ..." error.
        if expected_sha256.is_empty() {
            warn!(
                "No checksum available for {} ({}); accepting download with sha256 {}",
                name, url, actual_sha256
            );
        } else if actual_sha256 != expected_sha256 {
            return Err(Error::ChecksumMismatch {
                path: url.to_string(),
                expected: expected_sha256.to_string(),
                actual: actual_sha256,
            });
        }

        // Atomically move the verified temp file into the cache.
        let path = self
            .cache
            .commit_bottle(name, version, platform, revision, tmp)?;

        if let Some(pb) = pb {
            pb.finish();
        }

        Ok(path)
    }

    /// Download a single bottle with semaphore (for use in parallel downloads)
    async fn download_bottle_with_semaphore(
        &self,
        spec: BottleSpec,
        progress: Arc<ProgressReporter>,
    ) -> Result<PathBuf> {
        // Acquire semaphore permit to limit concurrency
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| Error::DownloadFailed("Semaphore closed".to_string()))?;

        self.download_bottle(
            &spec.name,
            &spec.version,
            &spec.platform,
            &spec.url,
            &spec.sha256,
            Some(&progress),
        )
        .await
    }

    /// Download multiple bottles in parallel
    pub async fn download_bottles_parallel(
        &self,
        bottles: Vec<BottleSpec>,
        progress: Arc<ProgressReporter>,
    ) -> Vec<Result<PathBuf>> {
        let futures: Vec<_> = bottles
            .into_iter()
            .map(|spec| {
                let client = self.clone();
                let progress = Arc::clone(&progress);
                async move { client.download_bottle_with_semaphore(spec, progress).await }
            })
            .collect();

        join_all(futures).await
    }

    /// Download multiple bottles in parallel, failing fast on first error
    pub async fn download_bottles(
        &self,
        bottles: Vec<BottleSpec>,
        progress: Arc<ProgressReporter>,
    ) -> Result<Vec<PathBuf>> {
        let results = self.download_bottles_parallel(bottles, progress).await;

        // Collect results, returning first error if any
        let mut paths = Vec::with_capacity(results.len());
        for result in results {
            paths.push(result?);
        }
        Ok(paths)
    }

    /// Get the cache
    pub fn cache(&self) -> &DownloadCache {
        &self.cache
    }
}

/// Specification for a bottle to download
#[derive(Debug, Clone)]
pub struct BottleSpec {
    pub name: String,
    pub version: String,
    pub platform: String,
    pub url: String,
    pub sha256: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::sha256_bytes;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_client_creation() {
        let tmp = tempdir().unwrap();
        let cache = DownloadCache::new(tmp.path());
        let client = DownloadClient::new(cache, 4);
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn test_cache_check() {
        let tmp = tempdir().unwrap();
        let cache = DownloadCache::new(tmp.path());

        // Store a fake bottle
        let data = b"test bottle content";
        let _hash = sha256_bytes(data);
        cache
            .store_bottle("test", "1.0.0", "x86_64_linux", 0, data)
            .unwrap();

        let client = DownloadClient::new(cache, 4).unwrap();

        // Should find it in cache
        assert!(client
            .cache()
            .has_bottle("test", "1.0.0", "x86_64_linux", 0));
    }

    // ========================================================================
    // get_ghcr_scope tests
    // ========================================================================

    #[test]
    fn test_get_ghcr_scope_simple_package() {
        // Simple package like wget
        let url = &format!(
            "{}homebrew/core/wget/blobs/sha256:abc123",
            GHCR_V2_URL_PREFIX
        );
        let scope = DownloadClient::get_ghcr_scope(url);
        assert_eq!(
            scope,
            Some("repository:homebrew/core/wget:pull".to_string())
        );
    }

    #[test]
    fn test_get_ghcr_scope_versioned_package() {
        // Versioned package like openssl@3 -> openssl/3
        let url = &format!(
            "{}homebrew/core/openssl/3/blobs/sha256:abc123",
            GHCR_V2_URL_PREFIX
        );
        let scope = DownloadClient::get_ghcr_scope(url);
        assert_eq!(
            scope,
            Some("repository:homebrew/core/openssl/3:pull".to_string())
        );
    }

    #[test]
    fn test_get_ghcr_scope_python_versioned() {
        // Python with version like python@3.14 -> python/3.14
        let url = &format!(
            "{}homebrew/core/python/3.14/blobs/sha256:abc123",
            GHCR_V2_URL_PREFIX
        );
        let scope = DownloadClient::get_ghcr_scope(url);
        assert_eq!(
            scope,
            Some("repository:homebrew/core/python/3.14:pull".to_string())
        );
    }

    #[test]
    fn test_get_ghcr_scope_manifest_url() {
        // Manifest URL format
        let url = &format!("{}homebrew/core/wget/manifests/latest", GHCR_V2_URL_PREFIX);
        let scope = DownloadClient::get_ghcr_scope(url);
        assert_eq!(
            scope,
            Some("repository:homebrew/core/wget:pull".to_string())
        );
    }

    #[test]
    fn test_get_ghcr_scope_non_ghcr_url() {
        // Non-ghcr.io URL should return None
        let url = "https://example.com/bottle.tar.gz";
        let scope = DownloadClient::get_ghcr_scope(url);
        assert_eq!(scope, None);
    }

    #[test]
    fn test_get_ghcr_scope_too_short_path() {
        // Path too short (missing package name)
        let url = &format!("{}homebrew/core/blobs/sha256:abc123", GHCR_V2_URL_PREFIX);
        let scope = DownloadClient::get_ghcr_scope(url);
        assert_eq!(scope, None);
    }
}
