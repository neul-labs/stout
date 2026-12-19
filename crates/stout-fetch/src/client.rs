//! HTTP client for downloading bottles

use crate::cache::DownloadCache;
use crate::error::{Error, Result};
use crate::progress::{DownloadProgress, ProgressReporter};
use futures::future::join_all;
use futures::StreamExt;
use reqwest::{Client, Url};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock as StdRwLock};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{RwLock, Semaphore};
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
    Client::builder()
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
            } else if crate::verify::verify_sha256(&path, expected_sha256).is_ok() {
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
            Ok(Some(_)) => return self.download_once(&req).await,
            Ok(None) => {}
            Err(e) => return Err(e),
        }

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

            match self.download_once(&req).await {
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

    async fn download_once(&self, req: &FileDownload<'_>) -> Result<PathBuf> {
        debug!(
            "Downloading {} from {}",
            req.label,
            stout_util::redact_url(req.url)
        );

        if let Some(source) = resolve_local_source(req.url)? {
            return self.copy_local(req, &source).await;
        }

        // Refuse plaintext HTTP to a remote host before any bytes leave the
        // machine. Redirect hops are re-checked by the client's policy.
        let url = Url::parse(req.url).map_err(|e| {
            Error::DownloadFailed(format!(
                "invalid URL {}: {e}",
                stout_util::redact_url(req.url)
            ))
        })?;
        ensure_secure_url(&url)?;

        let mut request = self.client.get(url);
        if let Some(token) = req.bearer_token {
            request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            return Err(Error::DownloadFailed(format!(
                "HTTP {} {}: {}",
                response.status().as_u16(),
                response.status().canonical_reason().unwrap_or("Unknown"),
                req.url
            )));
        }

        let total_size = response.content_length().unwrap_or(0);
        if total_size > req.max_bytes {
            return Err(Error::DownloadFailed(format!(
                "{} is {} bytes, exceeding the {} byte limit",
                req.url, total_size, req.max_bytes
            )));
        }

        let parent = req
            .dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(Error::Io)?;
        let tmp = tempfile::NamedTempFile::new_in(parent).map_err(Error::Io)?;

        // Write through a tokio file so chunk writes (and the final fsync) run
        // on the blocking pool instead of parking a runtime worker while the
        // download semaphore permit is held.
        let std_file = tmp.as_file().try_clone().map_err(Error::Io)?;
        let mut file = tokio::fs::File::from_std(std_file);

        let pb = req.progress.map(|p| p.new_download(req.label, total_size));
        let mut stream = response.bytes_stream();
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;

        loop {
            let next = tokio::time::timeout(Duration::from_secs(120), stream.next())
                .await
                .map_err(|_| Error::Stalled(format!("no data for 120s from {}", req.url)))?;
            let Some(chunk) = next else { break };
            let chunk = chunk?;
            downloaded += chunk.len() as u64;
            if downloaded > req.max_bytes {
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
        self.finish(req, tmp, actual_sha256, downloaded, total_size, pb)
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

        if total_size > 0 && downloaded != total_size {
            return Err(Error::DownloadFailed(format!(
                "{}: truncated download (expected {} bytes, got {})",
                req.label, total_size, downloaded
            )));
        }

        match req.expected_sha256 {
            // An empty expected hash means the metadata was malformed. Never
            // silently accept the body in that case.
            Some("") => {
                return Err(Error::DownloadFailed(format!(
                    "{}: empty expected sha256",
                    req.label
                )))
            }
            Some(expected) if expected != "no_check" => {
                if actual_sha256 != expected {
                    return Err(Error::ChecksumMismatch {
                        path: req.url.to_string(),
                        expected: expected.to_string(),
                        actual: actual_sha256,
                    });
                }
            }
            // `Some("no_check")` is an explicit opt-out: the caller verifies
            // the file itself (or intentionally accepts it), so do not warn.
            Some(_) => {}
            None => warn!(
                "No checksum available for {} ({}); accepting download with sha256 {}",
                req.label, req.url, actual_sha256
            ),
        }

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
}
