//! HTTP client for downloading bottles

use crate::cache::DownloadCache;
use crate::error::{Error, Result};
use crate::manifest::BottleManifest;
use crate::progress::{DownloadProgress, ProgressReporter};
use futures::future::join_all;
use futures::StreamExt;
use reqwest::{Client, Url};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, RwLock as StdRwLock};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, RwLock, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{sleep, Duration};
use tracing::{debug, info, warn};

/// GitHub Container Registry API v2 URL prefix for Homebrew bottles
const GHCR_V2_URL_PREFIX: &str = "https://ghcr.io/v2/";

/// True when `url` points at the local machine.
///
/// Plaintext HTTP is allowed only here, so tests and offline mirrors can run
/// a local server without weakening the transport for remote hosts.
fn is_loopback(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    // IPv6 hosts are serialised with brackets, which `IpAddr` does not parse.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost")
}

/// Reject a request URL that would expose the download to plaintext.
fn ensure_secure_url(url: &Url) -> Result<()> {
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback(url) => Ok(()),
        "http" => Err(Error::DownloadFailed(format!(
            "refusing plaintext HTTP URL {}: use https:// (only loopback hosts may use http)",
            stout_util::redact_url(url.as_str())
        ))),
        scheme => Err(Error::DownloadFailed(format!(
            "unsupported URL scheme `{scheme}` in {}",
            stout_util::redact_url(url.as_str())
        ))),
    }
}

/// Redirect policy that keeps every hop on HTTPS.
///
/// reqwest's default follows up to 10 redirects with no scheme check, so a
/// malicious host could downgrade an HTTPS artifact to plaintext. Cross-host
/// redirects stay allowed because CDNs legitimately use them, but a hop to
/// plaintext HTTP is refused unless it targets the local machine.
fn secure_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() > 10 {
            return attempt.error("too many redirects");
        }
        let url = attempt.url();
        let scheme = url.scheme().to_string();
        if scheme == "https" || (scheme == "http" && is_loopback(url)) {
            attempt.follow()
        } else {
            attempt.error(format!("refusing redirect to insecure `{scheme}` URL"))
        }
    })
}

/// Build the shared HTTP client used for artifact downloads.
fn build_client() -> Result<Client> {
    stout_util::client_builder()
        .map_err(|e| Error::DownloadFailed(e.to_string()))?
        .user_agent(concat!("stout/", env!("CARGO_PKG_VERSION")))
        // Bound connection setup only. A total request deadline would cap the
        // whole body against the size limit, so large artifacts would fail on
        // slow links; the body reader enforces a per-chunk stall timeout
        // instead (see `FileDownloader::download_once`).
        .connect_timeout(std::time::Duration::from_secs(30))
        .redirect(secure_redirect_policy())
        .build()
        .map_err(Error::Http)
}

/// Hard cap on a single download to avoid unbounded memory/disk use.
const MAX_DOWNLOAD_SIZE: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB

/// Number of attempts (including the first) for transient network failures.
const MAX_DOWNLOAD_ATTEMPTS: u32 = 3;

/// Whether an error is worth retrying.
fn is_transient_error(error: &Error) -> bool {
    match error {
        // `is_decode()` covers a body cut short by the server (reqwest wraps
        // the underlying `Body` error in a `Decode` error).
        Error::Http(e) => {
            e.is_timeout() || e.is_connect() || e.is_request() || e.is_body() || e.is_decode()
        }
        Error::Io(_) => true,
        // A stalled transfer is exactly the transient failure retries exist for.
        Error::Stalled(_) => true,
        Error::DownloadFailed(msg) => {
            msg.contains("HTTP 5")
                || msg.contains("timed out")
                || msg.contains("connection")
                || msg.contains("truncated")
                // A validator change mid-download is retried from zero.
                || msg.contains("remote artifact changed")
        }
        _ => false,
    }
}

/// Cached OAuth token and its expiry (`None` when the server omits one).
type TokenCache = Arc<RwLock<HashMap<String, (String, Option<Instant>)>>>;

/// Suffix for the in-progress download file kept across retry attempts.
fn partial_path(dest: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_string());
    dest.with_file_name(format!(
        ".{name}.{}.{}.stout-part",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Sidecar holding the validators (`ETag`, `Last-Modified`) for a partial file.
fn partial_meta_path(partial: &Path) -> PathBuf {
    let mut name = partial.as_os_str().to_os_string();
    name.push(".meta");
    PathBuf::from(name)
}

fn read_partial_validators(partial: &Path) -> (Option<String>, Option<String>) {
    let Ok(text) = std::fs::read_to_string(partial_meta_path(partial)) else {
        return (None, None);
    };
    let mut lines = text.lines();
    let etag = lines.next().and_then(|l| {
        let l = l.trim();
        (!l.is_empty()).then(|| l.to_string())
    });
    let last_modified = lines.next().and_then(|l| {
        let l = l.trim();
        (!l.is_empty()).then(|| l.to_string())
    });
    (etag, last_modified)
}

fn write_partial_validators(partial: &Path, etag: Option<&str>, last_modified: Option<&str>) {
    if etag.is_none() && last_modified.is_none() {
        let _ = std::fs::remove_file(partial_meta_path(partial));
        return;
    }
    let contents = format!(
        "{}\n{}\n",
        etag.unwrap_or_default(),
        last_modified.unwrap_or_default()
    );
    let _ = std::fs::write(partial_meta_path(partial), contents);
}

fn remove_partial(partial: &Path) {
    let _ = std::fs::remove_file(partial);
    let _ = std::fs::remove_file(partial_meta_path(partial));
}

/// Parse `Content-Range: bytes <start>-<end>/<total|*>`.
fn parse_content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let value = value.strip_prefix("bytes ")?;
    let (range, total) = value.split_once('/')?;
    let (start, _end) = range.split_once('-')?;
    let start = start.trim().parse().ok()?;
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse().ok()?)
    };
    Some((start, total))
}

/// Download client for bottles
#[derive(Clone)]
pub struct DownloadClient {
    client: Client,
    cache: Arc<DownloadCache>,
    /// Semaphore to limit concurrent downloads
    semaphore: Arc<Semaphore>,
    /// Cache for OAuth tokens (scope -> (token, expiry))
    token_cache: TokenCache,
    /// Accept downloads whose metadata has no checksum. Off by default: an
    /// unverified artifact is a security hole, so callers must opt in (for
    /// example via `--no-verify`).
    allow_unverified: bool,
}

/// Roots beneath which `file://` downloads are permitted.
///
/// `file://` is only produced for offline mirror bundles, so without a
/// registered root an attacker-controlled tap could point a metadata URL at any
/// file the user can read and have stout copy it into a shared cache.
static LOCAL_SOURCE_ROOTS: LazyLock<StdRwLock<Vec<PathBuf>>> =
    LazyLock::new(|| StdRwLock::new(Vec::new()));

/// Permit `file://` downloads from files beneath `root`.
///
/// Roots accumulate because several bundles (and tests) can be active in one
/// process. Registering a root does not grant access to anything outside it.
pub fn allow_local_source_root(root: impl Into<PathBuf>) {
    let root = root.into();
    let root = root.canonicalize().unwrap_or(root);
    let mut roots = LOCAL_SOURCE_ROOTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !roots.contains(&root) {
        roots.push(root);
    }
}

/// Parse a `file://` URL into a local path, without checking confinement.
///
/// Accepts `file:///abs/path`, `file://localhost/abs/path`, and the
/// percent-encoded form produced by `Url::from_file_path`. Returns `None` for
/// every other scheme, which keeps the HTTP path untouched.
fn file_url_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    // A literal `%` in the path would fail to decode; fall back to the raw
    // string rather than rejecting an otherwise valid local path.
    let decoded = urlencoding::decode(rest)
        .map(|c| c.into_owned())
        .unwrap_or_else(|_| rest.to_string());
    Some(PathBuf::from(decoded))
}

/// Resolve a `file://` source to a canonical path, confined to a registered
/// offline-mirror root.
///
/// `Ok(None)` means the URL is not a `file://` URL. A `file://` URL with no
/// registered root, a relative path, or a target that escapes every root is an
/// error: silently ignoring it would let a hostile source bypass the offline
/// mode that is the only thing `file://` exists to serve.
fn resolve_local_source(url: &str) -> Result<Option<PathBuf>> {
    let Some(path) = file_url_path(url) else {
        return Ok(None);
    };
    if !path.is_absolute() {
        return Err(Error::DownloadFailed(format!(
            "refusing relative file:// source: {url}"
        )));
    }

    let canonical = path.canonicalize().map_err(Error::Io)?;
    let roots = LOCAL_SOURCE_ROOTS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !roots.iter().any(|root| canonical.starts_with(root)) {
        return Err(Error::DownloadFailed(format!(
            "refusing file:// source outside an allowed offline-mirror root: {}",
            path.display()
        )));
    }
    Ok(Some(canonical))
}

/// Whether `url` names a local file rather than a network resource.
fn is_local_url(url: &str) -> bool {
    file_url_path(url).is_some()
}

impl DownloadClient {
    /// Create a new download client with specified concurrency limit
    pub fn new(cache: DownloadCache, max_concurrent: usize) -> Result<Self> {
        stout_util::install_crypto_provider();
        // A zero-permit semaphore never yields a permit, so every download
        // would hang forever. Callers validate the config value; this keeps a
        // stray zero from deadlocking the command.
        let max_concurrent = max_concurrent.max(1);
        let client = build_client()?;

        Ok(Self {
            client,
            cache: Arc::new(cache),
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            token_cache: Arc::new(RwLock::new(HashMap::new())),
            allow_unverified: false,
        })
    }

    /// Opt in to accepting bottles that have no expected checksum.
    ///
    /// Only for explicit user overrides such as `--no-verify`; the default is
    /// to reject them, since an unverified bottle cannot be trusted.
    pub fn allow_unverified(mut self, allow: bool) -> Self {
        self.allow_unverified = allow;
        self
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
    #[allow(clippy::too_many_arguments)]
    pub async fn download_bottle(
        &self,
        name: &str,
        version: &str,
        revision: u32,
        platform: &str,
        url: &str,
        expected_sha256: &str,
        progress: Option<&ProgressReporter>,
    ) -> Result<PathBuf> {
        // Fail closed when the metadata carries no checksum. A bottle without
        // one cannot be authenticated, and silently accepting it would defeat
        // the rest of the verification chain.
        if expected_sha256.is_empty() && !self.allow_unverified {
            return Err(Error::MissingChecksum {
                path: format!("{name}-{version} ({platform})"),
            });
        }

        // The cache key is derived from the expected digest when one is known,
        // and from the URL otherwise, so an artifact cached for one source is
        // never mistaken for the same name/version from another source.
        let source_key = if expected_sha256.is_empty() {
            url
        } else {
            expected_sha256
        };

        // Check cache first
        if let Some(path) = self
            .cache
            .get_bottle(name, version, platform, revision, source_key)?
        {
            // When no checksum is available (e.g. tap formulas without an
            // indexed sha256) a cached file cannot be authenticated. Never
            // trust it: discard and re-download. `allow_unverified` is the
            // caller's explicit opt-out of verification for the download, not
            // permission to reuse an unauthenticated cache entry.
            if expected_sha256.is_empty() {
                warn!(
                    "Discarding cached bottle for {} without checksum verification (no expected sha256)",
                    name
                );
                self.cache
                    .remove_bottle(name, version, platform, revision, source_key)?;
            } else if self
                .cache
                .recorded_hash(&path)
                .is_some_and(|recorded| recorded.eq_ignore_ascii_case(expected_sha256))
            {
                // The digest was verified while streaming this exact file into
                // the cache; reuse it instead of re-reading the bottle.
                debug!("Using cached bottle for {} (recorded digest)", name);
                return Ok(path);
            } else if crate::verify::verify_sha256_cached(&path, expected_sha256).is_ok() {
                // Backfill the sidecar so the next hit does not have to hash
                // the file again.
                if let Err(e) = self.cache.record_verified_hash(&path, expected_sha256) {
                    debug!("Could not record cache digest for {}: {}", name, e);
                }
                debug!("Using cached bottle for {}", name);
                return Ok(path);
            } else {
                // Cache corrupted, remove it
                self.cache
                    .remove_bottle(name, version, platform, revision, source_key)?;
            }
        }

        // Use the shared download stack for streaming/retry/verification.
        // ghcr credentials are resolved here (and refreshed once on a 401)
        // because they are bottle-specific.
        let scope = Self::get_ghcr_scope(url);
        let mut token = match &scope {
            Some(scope) => Some(self.get_ghcr_token(scope).await?),
            None => None,
        };
        let mut refreshed = false;
        let dest = self
            .cache
            .bottle_path(name, version, platform, revision, source_key)?;
        let label = format!("{name}-{version}");
        let downloader = FileDownloader::from_client(self.client.clone());

        loop {
            let request = FileDownload {
                label: &label,
                url,
                dest: &dest,
                expected_sha256: if expected_sha256.is_empty() {
                    None
                } else {
                    Some(expected_sha256)
                },
                max_bytes: MAX_DOWNLOAD_SIZE,
                progress,
                bearer_token: token.as_deref(),
                sync_to_disk: true,
            };

            match downloader.download(request).await {
                Ok(path) => {
                    // The streamed bytes were verified against
                    // `expected_sha256`; remember that so later cache hits can
                    // skip re-hashing the file.
                    if !expected_sha256.is_empty() {
                        if let Err(e) = self.cache.record_verified_hash(&path, expected_sha256) {
                            debug!(
                                "Could not record cache digest for {}-{}: {}",
                                name, version, e
                            );
                        }
                    }
                    info!("Downloaded {}-{}", name, version);
                    return Ok(path);
                }
                Err(Error::DownloadFailed(message))
                    if !refreshed && message.contains("HTTP 401") && scope.is_some() =>
                {
                    let scope = scope.as_ref().expect("checked above");
                    debug!("ghcr.io token rejected for {}, refreshing", scope);
                    self.token_cache.write().await.remove(scope);
                    token = Some(self.get_ghcr_token(scope).await?);
                    refreshed = true;
                }
                Err(e) => return Err(e),
            }
        }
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
            spec.revision,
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

    /// Fetch a bottle's OCI manifest and return its relocation hints.
    ///
    /// Returns `Ok(None)` when the bottle has no manifest (non-GHCR source or
    /// HTTP 404). A cached manifest is reused after validating its digest.
    pub async fn fetch_bottle_manifest(&self, spec: &BottleSpec) -> Result<Option<BottleManifest>> {
        let tag = crate::manifest::bottle_tag(&spec.version, spec.revision, &spec.platform);
        let Some(url) = crate::manifest::manifest_url(&spec.url, &tag) else {
            return Ok(None);
        };
        let key = crate::manifest::manifest_cache_key(&spec.url, &tag);

        if let Some(body) = self.cache.get_manifest(&key)? {
            return crate::manifest::parse_oci_manifest(&body);
        }

        let scope = Self::get_ghcr_scope(&url);
        let mut token = match &scope {
            Some(scope) => Some(self.get_ghcr_token(scope).await?),
            None => None,
        };
        let mut refreshed = false;

        loop {
            match self.download_manifest(&url, token.as_deref()).await {
                Ok(Some(body)) => {
                    match self.cache.record_manifest(&key, &body) {
                        Ok(digest) => {
                            debug!("Cached bottle manifest {} ({})", key, digest);
                        }
                        Err(e) => debug!("Could not cache bottle manifest {}: {}", key, e),
                    }
                    return crate::manifest::parse_oci_manifest(&body);
                }
                Ok(None) => return Ok(None),
                Err(Error::DownloadFailed(message))
                    if !refreshed && message.contains("HTTP 401") && scope.is_some() =>
                {
                    let scope = scope.as_ref().expect("checked above");
                    debug!("ghcr.io token rejected for manifest {}, refreshing", scope);
                    self.token_cache.write().await.remove(scope);
                    token = Some(self.get_ghcr_token(scope).await?);
                    refreshed = true;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Prefetch manifests for many bottles with bounded concurrency.
    ///
    /// Errors are reported per bottle; callers must treat them as a fallback to
    /// the full relocation scan, never as an install failure.
    pub async fn fetch_bottle_manifests_parallel(
        &self,
        bottles: &[BottleSpec],
    ) -> Vec<Result<Option<BottleManifest>>> {
        let limit = Arc::new(Semaphore::new(8));
        let futures = bottles.iter().cloned().map(|spec| {
            let client = self.clone();
            let limit = Arc::clone(&limit);
            async move {
                let _permit = limit
                    .acquire()
                    .await
                    .map_err(|_| Error::DownloadFailed("Semaphore closed".to_string()))?;
                client.fetch_bottle_manifest(&spec).await
            }
        });
        join_all(futures).await
    }

    /// Fetch a manifest body, enforcing the size cap and the registry digest.
    async fn download_manifest(&self, url: &str, token: Option<&str>) -> Result<Option<Vec<u8>>> {
        let mut request = self.client.get(url).header(
            reqwest::header::ACCEPT,
            "application/vnd.oci.image.manifest.v1+json, \
             application/vnd.docker.distribution.manifest.v2+json",
        );
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }

        let response = request.send().await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(Error::DownloadFailed(format!(
                "Failed to fetch bottle manifest: HTTP {}",
                response.status()
            )));
        }
        if response
            .content_length()
            .is_some_and(|len| len > crate::manifest::MAX_MANIFEST_SIZE)
        {
            return Err(Error::InvalidInput(format!(
                "bottle manifest at {} exceeds the {} byte limit",
                stout_util::redact_url(url),
                crate::manifest::MAX_MANIFEST_SIZE
            )));
        }

        let declared_digest = response
            .headers()
            .get("docker-content-digest")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("sha256:"))
            .map(|value| value.to_ascii_lowercase());

        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if body.len() as u64 + chunk.len() as u64 > crate::manifest::MAX_MANIFEST_SIZE {
                return Err(Error::InvalidInput(format!(
                    "bottle manifest at {} exceeds the {} byte limit",
                    stout_util::redact_url(url),
                    crate::manifest::MAX_MANIFEST_SIZE
                )));
            }
            body.extend_from_slice(&chunk);
        }

        if let Some(expected) = declared_digest {
            let actual = hex::encode(Sha256::digest(&body));
            if expected != actual {
                return Err(Error::DownloadFailed(format!(
                    "bottle manifest digest mismatch for {}: expected sha256:{}, got sha256:{}",
                    stout_util::redact_url(url),
                    expected,
                    actual
                )));
            }
        }

        Ok(Some(body))
    }

    /// Start downloads and stream each completed item to a bounded channel.
    ///
    /// Specs that resolve to the same cache identity share a single transfer:
    /// every index in the group receives the same result. Events may arrive in
    /// any order; callers index into their own slots to restore input order.
    /// `cancel` is checked cooperatively between transfers.
    pub fn download_bottles_channel(
        &self,
        bottles: Vec<BottleSpec>,
        progress: Arc<ProgressReporter>,
        cancel: Arc<AtomicBool>,
        capacity: usize,
    ) -> mpsc::Receiver<BottleDownloadEvent> {
        let (sender, receiver) = mpsc::channel(capacity.max(1));
        let client = self.clone();

        tokio::spawn(async move {
            // Group duplicate specifications so a repeated request performs a
            // single transfer.
            let mut groups: Vec<Vec<usize>> = Vec::new();
            let mut representatives: Vec<BottleSpec> = Vec::new();
            let mut by_identity: HashMap<String, usize> = HashMap::new();
            for (index, spec) in bottles.into_iter().enumerate() {
                let identity = bottle_download_identity(&spec);
                match by_identity.get(&identity).copied() {
                    Some(group) => groups[group].push(index),
                    None => {
                        by_identity.insert(identity, groups.len());
                        groups.push(vec![index]);
                        representatives.push(spec);
                    }
                }
            }

            let mut tasks = JoinSet::new();
            for (spec, indices) in representatives.into_iter().zip(groups) {
                let client = client.clone();
                let progress = Arc::clone(&progress);
                let cancel = Arc::clone(&cancel);
                let sender = sender.clone();
                tasks.spawn(async move {
                    if cancel.load(Ordering::Acquire) {
                        for index in indices {
                            let _ = sender
                                .send(BottleDownloadEvent {
                                    index,
                                    result: Err(cancelled_error()),
                                })
                                .await;
                        }
                        return;
                    }

                    let result = client.download_bottle_with_semaphore(spec, progress).await;
                    if indices.len() == 1 {
                        let _ = sender
                            .send(BottleDownloadEvent {
                                index: indices[0],
                                result,
                            })
                            .await;
                        return;
                    }
                    // `Error` is not Clone; duplicates get the same path or an
                    // equivalent error message.
                    for index in indices {
                        let result = match &result {
                            Ok(path) => Ok(path.clone()),
                            Err(e) => Err(Error::DownloadFailed(e.to_string())),
                        };
                        let _ = sender.send(BottleDownloadEvent { index, result }).await;
                    }
                });
            }

            drop(sender);
            while tasks.join_next().await.is_some() {}
        });

        receiver
    }

    /// Get the cache
    pub fn cache(&self) -> &DownloadCache {
        &self.cache
    }
}

/// A completed bottle download addressed by its position in the request.
#[derive(Debug)]
pub struct BottleDownloadEvent {
    pub index: usize,
    pub result: Result<PathBuf>,
}

/// Identity used to deduplicate in-flight downloads.
///
/// Mirrors the bottle cache key: the package identity plus the expected digest
/// when known, otherwise the source URL.
pub fn bottle_download_identity(spec: &BottleSpec) -> String {
    let source = if spec.sha256.is_empty() {
        &spec.url
    } else {
        &spec.sha256
    };
    format!(
        "{}\0{}\0{}\0{}\0{}",
        spec.name, spec.version, spec.platform, spec.revision, source
    )
}

fn cancelled_error() -> Error {
    Error::DownloadFailed("download cancelled".to_string())
}

/// A generic file download (not tied to the bottle cache).
pub struct FileDownload<'a> {
    /// Short label used in progress output and logs.
    pub label: &'a str,
    pub url: &'a str,
    /// Final path; the body is written to a temp file in this directory and
    /// atomically renamed into place.
    pub dest: &'a Path,
    /// `None` or `"no_check"` skips checksum verification.
    pub expected_sha256: Option<&'a str>,
    /// Hard cap on the number of bytes accepted.
    pub max_bytes: u64,
    pub progress: Option<&'a ProgressReporter>,
    /// Optional bearer token (e.g. a ghcr.io pull token).
    pub bearer_token: Option<&'a str>,
    /// `fsync` the finished file (and its directory) before returning.
    ///
    /// Bulk mirror generation sets this to `false` and syncs its metadata
    /// directories in one batch at the end, instead of paying a per-file
    /// `fsync` inside the download loop.
    pub sync_to_disk: bool,
}

/// Reusable downloader with retry/backoff, streaming, size caps and checksum
/// verification.
///
/// This is the shared implementation used by non-bottle downloads (casks) and by
/// `file://` sources such as an offline mirror bundle. `DownloadClient` keeps its
/// bottle-specific cache/auth logic on top.
pub struct FileDownloader {
    client: Client,
}

impl FileDownloader {
    /// Reuse an existing HTTP client (connection pool, timeouts, UA).
    pub fn from_client(client: Client) -> Self {
        Self { client }
    }

    pub fn new() -> Result<Self> {
        stout_util::install_crypto_provider();
        let client = build_client()?;
        Ok(Self { client })
    }

    /// Download `req.url` to `req.dest`, retrying transient failures.
    pub async fn download(&self, req: FileDownload<'_>) -> Result<PathBuf> {
        // A `file://` copy fails or succeeds deterministically, so retrying
        // would only add delay before the same error is reported. Resolve the
        // source here so an unconfined path fails before any work is done.
        match resolve_local_source(req.url) {
            Ok(Some(_)) => return self.download_once(&req, None).await,
            Ok(None) => {}
            Err(e) => return Err(e),
        }

        // Keep one partial file for the whole retry loop so a truncated
        // transfer resumes instead of restarting. It is removed on success
        // (renamed into place) and on terminal failure.
        let partial = partial_path(req.dest);
        let result = self.download_http_with_retries(&req, &partial).await;
        if result.is_err() {
            remove_partial(&partial);
        }
        result
    }

    async fn download_http_with_retries(
        &self,
        req: &FileDownload<'_>,
        partial: &Path,
    ) -> Result<PathBuf> {
        let mut last_error: Option<Error> = None;
        for attempt in 1..=MAX_DOWNLOAD_ATTEMPTS {
            if attempt > 1 {
                let backoff = Duration::from_millis(500 * (1 << (attempt - 2)));
                warn!(
                    "Retrying download of {} (attempt {}/{}) after {}ms",
                    req.label,
                    attempt,
                    MAX_DOWNLOAD_ATTEMPTS,
                    backoff.as_millis()
                );
                sleep(backoff).await;
            }

            match self.download_once(req, Some(partial)).await {
                Ok(path) => return Ok(path),
                Err(e) => {
                    if is_transient_error(&e) && attempt < MAX_DOWNLOAD_ATTEMPTS {
                        warn!("Transient error downloading {}: {}", req.label, e);
                        last_error = Some(e);
                    } else {
                        return Err(e);
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            Error::DownloadFailed(format!("failed to download {} after retries", req.label))
        }))
    }

    async fn download_once(
        &self,
        req: &FileDownload<'_>,
        partial: Option<&Path>,
    ) -> Result<PathBuf> {
        debug!(
            "Downloading {} from {}",
            req.label,
            stout_util::redact_url(req.url)
        );

        if let Some(source) = resolve_local_source(req.url)? {
            return self.copy_local(req, &source).await;
        }

        let partial = partial.ok_or_else(|| {
            Error::DownloadFailed(format!("no partial path for download of {}", req.url))
        })?;

        // Refuse plaintext HTTP to a remote host before any bytes leave the
        // machine. Redirect hops are re-checked by the client's policy.
        let url = Url::parse(req.url).map_err(|e| {
            Error::DownloadFailed(format!(
                "invalid URL {}: {e}",
                stout_util::redact_url(req.url)
            ))
        })?;
        ensure_secure_url(&url)?;

        let resume_from = std::fs::metadata(partial).map(|m| m.len()).unwrap_or(0);
        let (stored_etag, stored_last_modified) = read_partial_validators(partial);

        let mut request = self.client.get(url);
        if let Some(token) = req.bearer_token {
            request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if resume_from > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
            // If the validator changed, the server must send the whole body
            // instead of appending to bytes from a different artifact version.
            if let Some(validator) = stored_etag.as_deref().or(stored_last_modified.as_deref()) {
                request = request.header(reqwest::header::IF_RANGE, validator);
            }
        }

        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            // A range past the end of the file means the partial is useless;
            // drop it so the retry starts from zero.
            if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && resume_from > 0 {
                remove_partial(partial);
            }
            return Err(Error::DownloadFailed(format!(
                "HTTP {} {}: {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or("Unknown"),
                req.url
            )));
        }

        let response_etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let response_last_modified = response
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let resuming = status == reqwest::StatusCode::PARTIAL_CONTENT && resume_from > 0;

        // If the server honours the range but the validator changed, the
        // partial belongs to a different artifact. Restart instead of
        // producing a mixed file.
        let validator_changed = resuming
            && ((stored_etag.is_some() && response_etag != stored_etag)
                || (stored_etag.is_none()
                    && stored_last_modified.is_some()
                    && response_last_modified != stored_last_modified));
        if validator_changed {
            remove_partial(partial);
            return Err(Error::DownloadFailed(format!(
                "{}: remote artifact changed while resuming (validator mismatch)",
                req.url
            )));
        }

        let (start_offset, total_size) = if resuming {
            let content_range = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    Error::DownloadFailed(format!(
                        "{}: 206 response without a valid Content-Range",
                        req.url
                    ))
                })?;
            let (start, total) = parse_content_range(content_range).ok_or_else(|| {
                Error::DownloadFailed(format!(
                    "{}: malformed Content-Range `{content_range}`",
                    req.url
                ))
            })?;
            if start != resume_from {
                remove_partial(partial);
                return Err(Error::DownloadFailed(format!(
                    "{}: server resumed at byte {start}, expected {resume_from}",
                    req.url
                )));
            }
            // Without a total from the server, derive it from the remaining
            // body length. A missing Content-Length leaves it unknown.
            let total = total.or_else(|| {
                response
                    .content_length()
                    .map(|remaining| resume_from + remaining)
            });
            (resume_from, total.unwrap_or(0))
        } else {
            // A 200 response means the server ignored the range: start over.
            if resume_from > 0 {
                remove_partial(partial);
            }
            (0, response.content_length().unwrap_or(0))
        };

        if total_size > req.max_bytes {
            remove_partial(partial);
            return Err(Error::DownloadFailed(format!(
                "{} is {} bytes, exceeding the {} byte limit",
                req.url, total_size, req.max_bytes
            )));
        }

        write_partial_validators(
            partial,
            response_etag.as_deref(),
            response_last_modified.as_deref(),
        );

        let parent = req
            .dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(Error::Io)?;

        // Write through a tokio file so chunk writes (and the final fsync) run
        // on the blocking pool instead of parking a runtime worker while the
        // download semaphore permit is held.
        let mut file = if start_offset > 0 {
            tokio::fs::OpenOptions::new()
                .read(true)
                .append(true)
                .open(partial)
                .await
                .map_err(Error::Io)?
        } else {
            tokio::fs::File::create(partial).await.map_err(Error::Io)?
        };

        let pb = req.progress.map(|p| p.new_download(req.label, total_size));
        let mut hasher = Sha256::new();
        let mut downloaded = start_offset;

        // A resumed file must still be hashed over the bytes already on disk:
        // the final checksum covers the complete artifact.
        if start_offset > 0 {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let read = file.read(&mut buf).await.map_err(Error::Io)?;
                if read == 0 {
                    break;
                }
                hasher.update(&buf[..read]);
            }
            if let Some(ref pb) = pb {
                pb.set_position(start_offset);
            }
        }

        let mut stream = response.bytes_stream();
        loop {
            let next = tokio::time::timeout(Duration::from_secs(120), stream.next())
                .await
                .map_err(|_| Error::Stalled(format!("no data for 120s from {}", req.url)))?;
            let Some(chunk) = next else { break };
            let chunk = chunk?;
            downloaded += chunk.len() as u64;
            if downloaded > req.max_bytes {
                remove_partial(partial);
                return Err(Error::DownloadFailed(format!(
                    "download of {} exceeded the {} byte limit",
                    req.url, req.max_bytes
                )));
            }
            hasher.update(&chunk);
            file.write_all(&chunk).await.map_err(Error::Io)?;
            if let Some(ref pb) = pb {
                pb.set_position(downloaded);
            }
        }

        file.flush().await.map_err(Error::Io)?;
        if req.sync_to_disk {
            file.sync_all().await.map_err(Error::Io)?;
        }
        drop(file);

        let actual_sha256 = hex::encode(hasher.finalize());
        self.finish_partial(req, partial, actual_sha256, downloaded, total_size, pb)
            .await
    }

    /// Copy a local file into `req.dest`, hashing as it goes.
    ///
    /// This is the `file://` equivalent of the HTTP path: an offline mirror
    /// bundle is read and verified with exactly the same checksum rules, so a
    /// tampered file fails like a tampered download would.
    async fn copy_local(&self, req: &FileDownload<'_>, source: &Path) -> Result<PathBuf> {
        let metadata = tokio::fs::metadata(source).await.map_err(Error::Io)?;
        if !metadata.is_file() {
            return Err(Error::DownloadFailed(format!(
                "{} is not a file",
                source.display()
            )));
        }
        let total_size = metadata.len();
        if total_size > req.max_bytes {
            return Err(Error::DownloadFailed(format!(
                "{} is {} bytes, exceeding the {} byte limit",
                source.display(),
                total_size,
                req.max_bytes
            )));
        }

        let parent = req
            .dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(Error::Io)?;
        let tmp = tempfile::NamedTempFile::new_in(parent).map_err(Error::Io)?;

        let mut reader = tokio::fs::File::open(source).await.map_err(Error::Io)?;
        let std_file = tmp.as_file().try_clone().map_err(Error::Io)?;
        let mut writer = tokio::fs::File::from_std(std_file);

        let pb = req.progress.map(|p| p.new_download(req.label, total_size));
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut buf = vec![0u8; 64 * 1024];

        loop {
            let read = reader.read(&mut buf).await.map_err(Error::Io)?;
            if read == 0 {
                break;
            }
            downloaded += read as u64;
            if downloaded > req.max_bytes {
                return Err(Error::DownloadFailed(format!(
                    "copy of {} exceeded the {} byte limit",
                    source.display(),
                    req.max_bytes
                )));
            }
            hasher.update(&buf[..read]);
            writer.write_all(&buf[..read]).await.map_err(Error::Io)?;
            if let Some(ref pb) = pb {
                pb.set_position(downloaded);
            }
        }

        writer.flush().await.map_err(Error::Io)?;
        if req.sync_to_disk {
            writer.sync_all().await.map_err(Error::Io)?;
        }
        drop(writer);

        let actual_sha256 = hex::encode(hasher.finalize());
        self.finish(req, tmp, actual_sha256, downloaded, total_size, pb)
            .await
    }

    /// Verify the written bytes against the expected checksum, then publish the
    /// temp file at `req.dest`.
    async fn finish(
        &self,
        req: &FileDownload<'_>,
        tmp: tempfile::NamedTempFile,
        actual_sha256: String,
        downloaded: u64,
        total_size: u64,
        pb: Option<DownloadProgress>,
    ) -> Result<PathBuf> {
        let parent = req
            .dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        Self::verify_download(req, &actual_sha256, downloaded, total_size)?;

        // NamedTempFile is 0600; network artifacts should be readable. Local
        // copies keep the private mode: widening a copied file's permissions
        // is exactly what turns a stray `file://` into an information leak.
        #[cfg(unix)]
        if !is_local_url(req.url) {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o644))
                .map_err(Error::Io)?;
        }

        tmp.persist(req.dest).map_err(|e| Error::Io(e.error))?;

        if req.sync_to_disk {
            // Persist the rename itself so the new directory entry survives a
            // power loss. Best-effort, like the state writer's directory sync.
            let parent = parent.to_path_buf();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(dir) = std::fs::File::open(&parent) {
                    let _ = dir.sync_all();
                }
            })
            .await;
        }

        if let Some(pb) = pb {
            pb.finish();
        }

        Ok(req.dest.to_path_buf())
    }

    /// Verify, then atomically move the partial file into place.
    async fn finish_partial(
        &self,
        req: &FileDownload<'_>,
        partial: &Path,
        actual_sha256: String,
        downloaded: u64,
        total_size: u64,
        pb: Option<DownloadProgress>,
    ) -> Result<PathBuf> {
        if let Err(e) = Self::verify_download(req, &actual_sha256, downloaded, total_size) {
            // Never let a bad partial file survive to poison a later resume.
            remove_partial(partial);
            return Err(e);
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(partial, std::fs::Permissions::from_mode(0o644))
                .map_err(Error::Io)?;
        }

        std::fs::rename(partial, req.dest).map_err(Error::Io)?;
        let _ = std::fs::remove_file(partial_meta_path(partial));

        if req.sync_to_disk {
            let parent = req
                .dest
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(dir) = std::fs::File::open(&parent) {
                    let _ = dir.sync_all();
                }
            })
            .await;
        }

        if let Some(pb) = pb {
            pb.finish();
        }

        Ok(req.dest.to_path_buf())
    }

    /// Reject truncated bodies and checksum mismatches.
    fn verify_download(
        req: &FileDownload<'_>,
        actual_sha256: &str,
        downloaded: u64,
        total_size: u64,
    ) -> Result<()> {
        if total_size > 0 && downloaded != total_size {
            return Err(Error::DownloadFailed(format!(
                "{}: truncated download (expected {} bytes, got {})",
                req.label, total_size, downloaded
            )));
        }

        match req.expected_sha256 {
            // An empty expected hash means the metadata was malformed. Never
            // silently accept the body in that case.
            Some("") => Err(Error::DownloadFailed(format!(
                "{}: empty expected sha256",
                req.label
            ))),
            Some(expected) if expected != "no_check" => {
                if !actual_sha256.eq_ignore_ascii_case(expected) {
                    Err(Error::ChecksumMismatch {
                        path: req.url.to_string(),
                        expected: expected.to_string(),
                        actual: actual_sha256.to_string(),
                    })
                } else {
                    Ok(())
                }
            }
            // `Some("no_check")` is an explicit opt-out: the caller verifies
            // the file itself (or intentionally accepts it), so do not warn.
            Some(_) => Ok(()),
            None => {
                warn!(
                    "No checksum available for {} ({}); accepting download with sha256 {}",
                    req.label, req.url, actual_sha256
                );
                Ok(())
            }
        }
    }
}

/// Specification for a bottle to download
#[derive(Debug, Clone)]
pub struct BottleSpec {
    pub name: String,
    pub version: String,
    /// Homebrew formula revision. Part of the download cache identity so two
    /// rebuilds of the same version never collide.
    pub revision: u32,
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

    #[test]
    fn plaintext_http_is_only_allowed_for_loopback() {
        let ok = |u: &str| ensure_secure_url(&Url::parse(u).unwrap()).is_ok();

        assert!(ok("https://example.com/bottle.tar.gz"));
        assert!(ok("http://127.0.0.1:8080/bottle.tar.gz"));
        assert!(ok("http://localhost:8080/bottle.tar.gz"));
        assert!(ok("http://[::1]:8080/bottle.tar.gz"));

        assert!(!ok("http://example.com/bottle.tar.gz"));
        assert!(!ok("http://127.0.0.1.evil.example/bottle.tar.gz"));
        assert!(!ok("ftp://example.com/bottle.tar.gz"));
    }

    #[test]
    fn stalled_downloads_are_retried() {
        assert!(is_transient_error(&Error::Stalled("no data".into())));
    }

    #[tokio::test]
    async fn test_cache_check() {
        let tmp = tempdir().unwrap();
        let cache = DownloadCache::new(tmp.path());

        // Place a fake bottle directly in the cache.
        let data = b"test bottle content";
        let _hash = sha256_bytes(data);
        let path = cache
            .bottle_path("test", "1.0.0", "x86_64_linux", 0, "src")
            .unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, data).unwrap();

        let client = DownloadClient::new(cache, 4).unwrap();

        // Should find it in cache
        assert!(client
            .cache()
            .has_bottle("test", "1.0.0", "x86_64_linux", 0, "src"));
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

    /// Serve one canned HTTP response for manifest tests.
    async fn spawn_manifest_server(
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: Vec<u8>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let mut header = format!("HTTP/1.1 {status} OK\r\nContent-Length: {}\r\n", body.len());
            for (name, value) in headers {
                header.push_str(&format!("{name}: {value}\r\n"));
            }
            header.push_str("Connection: close\r\n\r\n");
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&body).await;
            let _ = socket.shutdown().await;
        });
        (format!("http://{addr}/manifest"), handle)
    }

    #[tokio::test]
    async fn manifest_digest_mismatch_is_rejected() {
        let tmp = tempdir().unwrap();
        let cache = DownloadCache::new(tmp.path());
        let client = DownloadClient::new(cache, 1).unwrap();
        let body = br#"{"schemaVersion":2}"#.to_vec();
        let (url, server) = spawn_manifest_server(
            200,
            vec![("Docker-Content-Digest", "sha256:deadbeef".to_string())],
            body,
        )
        .await;

        let err = client.download_manifest(&url, None).await.unwrap_err();
        assert!(matches!(err, Error::DownloadFailed(_)));
        assert!(err.to_string().contains("digest mismatch"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn manifest_404_is_a_supported_fallback() {
        let tmp = tempdir().unwrap();
        let cache = DownloadCache::new(tmp.path());
        let client = DownloadClient::new(cache, 1).unwrap();
        let (url, server) = spawn_manifest_server(404, Vec::new(), Vec::new()).await;

        assert!(client
            .download_manifest(&url, None)
            .await
            .unwrap()
            .is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn manifest_body_cap_is_enforced() {
        let tmp = tempdir().unwrap();
        let cache = DownloadCache::new(tmp.path());
        let client = DownloadClient::new(cache, 1).unwrap();
        let body = vec![b'x'; crate::manifest::MAX_MANIFEST_SIZE as usize + 1];
        let (url, server) = spawn_manifest_server(200, Vec::new(), body).await;

        let err = client.download_manifest(&url, None).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
        server.await.unwrap();
    }
}
