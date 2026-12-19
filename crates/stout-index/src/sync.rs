//! Index synchronization from remote

use crate::cask::Cask;
use crate::db::Database;
use crate::error::{Error, Result};
use crate::formula::{Formula, HomebrewFormula};
use crate::schema::meta_keys;
use crate::signature::{SignatureVerifier, SignedManifest};
use crate::DEFAULT_INDEX_URL;
use reqwest::Client;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

/// Upper bound on a compressed index payload we will buffer in memory.
const MAX_COMPRESSED_INDEX_SIZE: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB
/// Upper bound on a decompressed index payload (guards against zstd bombs from
/// a hostile or compromised mirror).
const MAX_DECOMPRESSED_INDEX_SIZE: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB
/// Manifest documents are tiny; a hard cap keeps an untrusted mirror from
/// forcing an unbounded `response.json()` allocation.
const MAX_MANIFEST_SIZE: u64 = 16 * 1024 * 1024; // 16 MiB
/// Per-formula/cask JSON documents are small too.
const MAX_JSON_COMPRESSED_SIZE: u64 = 32 * 1024 * 1024; // 32 MiB
const MAX_JSON_DECOMPRESSED_SIZE: u64 = 64 * 1024 * 1024; // 64 MiB
/// Ruby source files in taps are a few KiB; cap hostile/large responses.
const MAX_TAP_FILE_SIZE: u64 = 1024 * 1024; // 1 MiB
/// Maximum age of a cached JSON document when no expected index hash is known.
/// Bounds staleness for documents fetched from the Homebrew API fallback while
/// still deduplicating lookups within a command (and across quick re-runs).
const JSON_CACHE_TTL_SECS: u64 = 600; // 10 minutes

/// Best-effort check that `remote` is strictly older than `local`.
///
/// Only returns true when both versions yield a comparable sequence of numeric
/// segments; unfamiliar version schemes return false so we never block a
/// legitimate update.
fn version_is_older(remote: &str, local: &str) -> bool {
    fn segments(v: &str) -> Vec<u64> {
        v.split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse().ok())
            .collect()
    }
    let remote = segments(remote);
    let local = segments(local);
    if remote.is_empty() || local.is_empty() {
        return false;
    }
    remote < local
}

/// Whether `manifest` describes a newer index than the local database.
///
/// `version` is not covered by the manifest signature, so prefer the signed
/// `signed_at` (and `index_version` as a tie-breaker). Fall back to `version`
/// only for legacy manifests/databases that predate this metadata.
fn manifest_is_newer_than(manifest: &Manifest, db: &Database) -> Result<bool> {
    let Some(local_version) = db.version()? else {
        return Ok(true);
    };
    let local_signed_at = db
        .get_meta(meta_keys::SIGNED_AT)?
        .and_then(|value| value.parse::<u64>().ok());

    if let (Some(remote), Some(local)) = (manifest.signed_at, local_signed_at) {
        if remote != local {
            return Ok(remote > local);
        }
        let local_index_version = db.get_meta(meta_keys::INDEX_VERSION)?.unwrap_or_default();
        return Ok(manifest.index_version != local_index_version);
    }

    Ok(manifest.version != local_version)
}

/// Stream a response body into memory, aborting as soon as `max` bytes have
/// been exceeded rather than buffering the whole body first.
pub(crate) async fn read_capped(response: reqwest::Response, max: u64) -> Result<Vec<u8>> {
    stout_util::read_capped(response, max)
        .await
        .map_err(map_util_error)
}

/// Read a reader fully into memory, failing if it produces more than `max`
/// bytes.
///
/// Unlike `Read::take(max)`, which silently reports EOF at the cap, this reads
/// one byte past the limit so an oversized payload is detected and rejected
/// instead of being truncated and installed over the live index.
fn read_all_capped<R: Read>(reader: R, max: u64) -> Result<Vec<u8>> {
    stout_util::read_all_capped(reader, max).map_err(map_util_error)
}

fn map_util_error(error: stout_util::Error) -> Error {
    match error {
        stout_util::Error::TooLarge { .. } | stout_util::Error::Stalled(_) => {
            Error::InvalidIndex(error.to_string())
        }
        stout_util::Error::Config(message) => Error::Config(message),
        stout_util::Error::Http(inner) => Error::Http(inner),
        stout_util::Error::Io(inner) => Error::Io(inner),
    }
}

/// Verify a formula/cask JSON document against the signed index's `json_hash`.
///
/// `json_hash` covers the compressed `.json.zst` bytes as written by the index
/// builder (see `documentation/docs/spec.md`), so the digest must be computed before
/// decompression.
fn verify_json_hash(label: &str, compressed: &[u8], expected_hash: Option<&str>) -> Result<()> {
    if let Some(expected) = expected_hash {
        if !stout_util::json_hash_matches(compressed, expected) {
            let actual = stout_util::sha256_bytes(compressed);
            return Err(Error::ChecksumMismatch(format!(
                "{label}: expected {expected}, got {actual}"
            )));
        }
    }
    Ok(())
}

/// Path of the integrity sidecar written next to a cached JSON entry.
fn cache_hash_path(cache_path: &Path) -> PathBuf {
    let mut name = cache_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".sha256");
    cache_path.with_file_name(name)
}

/// Write a cache entry together with a sidecar recording the digest of the
/// exact bytes written and the expected index hash it corresponds to.
fn write_cache_entry(cache_path: &Path, contents: &str, expected_hash: Option<&str>) -> Result<()> {
    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(cache_path, contents)?;

    let file_hash = stout_util::sha256_bytes(contents.as_bytes());
    let sidecar = format!("{}\n{}\n", file_hash, expected_hash.unwrap_or(""));
    std::fs::write(cache_hash_path(cache_path), sidecar)?;
    Ok(())
}

/// Validate a cached JSON entry against its sidecar and, when provided, the
/// expected index hash. Returns false for a missing/foreign sidecar or a
/// modified payload so the caller re-fetches.
fn read_valid_cache_entry(cache_path: &Path, expected_hash: Option<&str>) -> Option<String> {
    // Without an index hash there is nothing binding the document to the
    // current index, so only trust it briefly (it may have come from the
    // Homebrew API fallback). Index updates clear the cache outright.
    if expected_hash.is_none() {
        let meta = std::fs::metadata(cache_path).ok()?;
        let modified = meta.modified().ok()?;
        if modified
            .elapsed()
            .map(|age| age.as_secs() > JSON_CACHE_TTL_SECS)
            .unwrap_or(false)
        {
            return None;
        }
    }

    let sidecar = std::fs::read_to_string(cache_hash_path(cache_path)).ok()?;
    let mut lines = sidecar.lines();
    let file_hash = lines.next().unwrap_or("");
    let recorded_expected = lines.next().unwrap_or("");

    if expected_hash.is_some_and(|expected| recorded_expected != expected) {
        return None;
    }

    // Read and hash once; the caller parses this same buffer.
    let contents = std::fs::read_to_string(cache_path).ok()?;
    let hash = stout_util::sha256_bytes(contents.as_bytes());
    (hash == file_hash).then_some(contents)
}

/// Validate a package name for safe use in file paths
/// Returns an error if the name contains path traversal characters or is empty
/// Allows slashes for tap formulas (e.g., user/tap/formula)
pub fn validate_package_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::InvalidInput(
            "package name cannot be empty".to_string(),
        ));
    }
    // Reject path traversal and null characters, but allow slashes for tap formulas
    if name.contains("..")
        || name.contains('\0')
        || name.contains('?')
        || name.contains('#')
        || name.contains('\\')
        || name.starts_with('-')
    {
        return Err(Error::InvalidInput(format!(
            "package name '{}' contains invalid characters for file path",
            name
        )));
    }
    Ok(())
}

/// Validate a single tap path component (the user or repo segment) for safe use
/// in a fetch URL. Only a conservative character set is allowed so that a
/// crafted component cannot introduce path traversal or query/URL syntax.
pub fn validate_tap_component(kind: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::InvalidInput(format!("tap {} cannot be empty", kind)));
    }
    if value == "." || value.contains("..") || value.contains('\0') {
        return Err(Error::InvalidInput(format!(
            "tap {} '{}' contains invalid characters",
            kind, value
        )));
    }
    let valid = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        return Err(Error::InvalidInput(format!(
            "tap {} '{}' contains invalid characters",
            kind, value
        )));
    }
    Ok(())
}

/// Validate a cask token for safe use in file paths
pub fn validate_cask_token(token: &str) -> Result<()> {
    if token.is_empty() {
        return Err(Error::InvalidInput(
            "cask token cannot be empty".to_string(),
        ));
    }
    // Reject path traversal and null characters, but allow slashes for
    // tap-qualified cask names (e.g., user/tap/cask).
    if token.contains("..")
        || token.contains('\0')
        || token.contains('?')
        || token.contains('#')
        || token.contains('\\')
        || token.starts_with('-')
    {
        return Err(Error::InvalidInput(format!(
            "cask token '{}' contains invalid characters for file path",
            token
        )));
    }
    Ok(())
}

/// Reject a downloaded cask index whose row count does not match the signed
/// manifest, before it is allowed to replace the live cask table.
pub(crate) fn verify_cask_count(cask_db: &Database, expected: u32) -> Result<()> {
    if expected > 0 {
        let found = cask_db.cask_count()?;
        if found != expected {
            return Err(Error::ChecksumMismatch(format!(
                "cask index contains {found} casks, manifest signed {expected}"
            )));
        }
    }
    Ok(())
}

/// Index entry in the manifest (formulas, casks, linux_apps, etc.)
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct IndexEntry {
    pub count: u32,
    pub db_sha256: String,
    pub db_size: u64,
    #[serde(default)]
    pub updated_at: Option<String>,
}

/// Indexes section of the manifest
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct Indexes {
    pub formulas: IndexEntry,
    #[serde(default)]
    pub casks: Option<IndexEntry>,
    #[serde(default)]
    pub linux_apps: Option<IndexEntry>,
    #[serde(default)]
    pub vulnerabilities: Option<IndexEntry>,
}

/// Whether a `manifest.json` body describes a `stout mirror create` bundle.
///
/// Bundle manifests carry a `stout_version` and per-package `formulas`/`casks`
/// maps; index manifests carry `indexes` (or the legacy flat `index_*`) fields
/// instead.
fn is_mirror_bundle_manifest(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    value.get("stout_version").is_some() && value.get("formulas").is_some()
}

/// Manifest file structure (supports both old flat format and new nested format)
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct Manifest {
    pub version: String,
    pub created_at: String,
    #[serde(default)]
    pub stout_min_version: Option<String>,

    // New nested format
    #[serde(default)]
    pub indexes: Option<Indexes>,

    // Legacy flat format fields (for backwards compatibility)
    #[serde(default)]
    pub index_version: String,
    #[serde(default)]
    pub index_sha256: Option<String>,
    #[serde(default)]
    pub index_size: Option<u64>,
    #[serde(default)]
    pub formula_count: Option<u32>,
    #[serde(default)]
    pub homebrew_commit: Option<String>,
    /// Ed25519 signature (hex-encoded) - required for verified sync
    #[serde(default)]
    pub signature: Option<String>,
    /// Unix timestamp when signed
    #[serde(default)]
    pub signed_at: Option<u64>,
    /// Cask count (optional, legacy)
    #[serde(default)]
    pub cask_count: Option<u32>,
}

impl Manifest {
    /// Get formula count from either new or legacy format
    pub fn formula_count(&self) -> u32 {
        if let Some(indexes) = &self.indexes {
            indexes.formulas.count
        } else {
            self.formula_count.unwrap_or(0)
        }
    }

    /// Get formula index SHA256 from either new or legacy format
    pub fn formula_sha256(&self) -> Option<&str> {
        if let Some(indexes) = &self.indexes {
            Some(&indexes.formulas.db_sha256)
        } else {
            self.index_sha256.as_deref()
        }
    }

    /// Get formula index size from either new or legacy format
    pub fn formula_size(&self) -> u64 {
        if let Some(indexes) = &self.indexes {
            indexes.formulas.db_size
        } else {
            self.index_size.unwrap_or(0)
        }
    }

    /// Get cask count from either new or legacy format
    pub fn cask_count(&self) -> u32 {
        if let Some(indexes) = &self.indexes {
            indexes.casks.as_ref().map(|c| c.count).unwrap_or(0)
        } else {
            self.cask_count.unwrap_or(0)
        }
    }

    /// Get cask index info if available
    pub fn cask_index(&self) -> Option<&IndexEntry> {
        self.indexes.as_ref().and_then(|i| i.casks.as_ref())
    }
}

/// Security policy for index synchronization
#[derive(Debug, Clone)]
pub struct SecurityPolicy {
    /// Require valid signatures (default: true)
    pub require_signature: bool,
    /// Maximum age of signature in seconds (default: 7 days)
    pub max_signature_age: u64,
    /// Additional trusted public keys (beyond the default)
    pub additional_keys: Vec<String>,
    /// Allow unsigned indexes (for development/testing)
    pub allow_unsigned: bool,
}

impl Default for SecurityPolicy {
    fn default() -> Self {
        // Always strict, including debug builds. Verification must not depend
        // on the build profile: a debug binary is still shipped in some
        // environments and must not silently trust unsigned metadata.
        // Development against an unsigned mirror is an explicit opt-in via
        // `SecurityPolicy::permissive()` or `STOUT_ALLOW_UNSIGNED=1`.
        Self {
            require_signature: true,
            max_signature_age: 7 * 24 * 60 * 60, // 7 days
            additional_keys: vec![],
            allow_unsigned: false,
        }
    }
}

impl SecurityPolicy {
    /// Create a strict policy (always require signatures)
    pub fn strict() -> Self {
        Self {
            require_signature: true,
            max_signature_age: 24 * 60 * 60, // 1 day
            additional_keys: vec![],
            allow_unsigned: false,
        }
    }

    /// Create a permissive policy (for development)
    pub fn permissive() -> Self {
        Self {
            require_signature: false,
            max_signature_age: u64::MAX,
            additional_keys: vec![],
            allow_unsigned: true,
        }
    }
}

/// Index synchronization handler
pub struct IndexSync {
    client: Client,
    base_url: String,
    cache_dir: PathBuf,
    security_policy: SecurityPolicy,
    verifier: SignatureVerifier,
}

impl IndexSync {
    /// Create a new IndexSync with default security policy
    pub fn new(base_url: Option<&str>, cache_dir: impl AsRef<Path>) -> Result<Self> {
        Self::with_security_policy(base_url, cache_dir, SecurityPolicy::default())
    }

    /// Create a new IndexSync with a specific security policy
    pub fn with_security_policy(
        base_url: Option<&str>,
        cache_dir: impl AsRef<Path>,
        security_policy: SecurityPolicy,
    ) -> Result<Self> {
        let base_url = base_url.unwrap_or(DEFAULT_INDEX_URL);

        // Loud, every-run warning when the development escape hatch is active:
        // in this mode index metadata (including bottle URLs and checksums)
        // is not authenticated.
        if security_policy.allow_unsigned {
            warn!(
                "UNSIGNED INDEX MODE: manifest signatures are not enforced; \
                 metadata from {} is unauthenticated. Unset STOUT_ALLOW_UNSIGNED \
                 and allow_unsigned to restore verification.",
                stout_util::redact_url(base_url)
            );
        }

        // Security: Validate URL
        Self::validate_base_url(base_url, &security_policy)?;

        stout_util::install_crypto_provider();
        let client = stout_util::client_builder()
            .map_err(|e| Error::Config(e.to_string()))?
            .user_agent(concat!("stout/", env!("CARGO_PKG_VERSION")))
            // Enforce TLS 1.2+ (reqwest default, but explicit for security)
            .min_tls_version(reqwest::tls::Version::TLS_1_2)
            // Bound connection setup only. A total request deadline would cap
            // the body against the multi-GiB index size, so a large but slow
            // sync could never finish; `read_capped` aborts on a stall instead.
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(Error::Http)?;

        // Build verifier with default key + any additional trusted keys
        let mut verifier = SignatureVerifier::new()?;
        for key in &security_policy.additional_keys {
            verifier.add_public_key(key)?;
        }
        // Apply freshness to any signature that is present. `require_signature`
        // controls whether an unsigned manifest is acceptable; it must not
        // disable replay protection for signed ones.
        verifier = verifier.with_max_age(security_policy.max_signature_age);

        Ok(Self {
            client,
            base_url: base_url.to_string(),
            cache_dir: cache_dir.as_ref().to_path_buf(),
            security_policy,
            verifier,
        })
    }

    /// Validate the base URL for security
    ///
    /// Note: Domain validation is intentionally permissive because signature
    /// verification is the primary security mechanism. Mirrors can be hosted
    /// anywhere as long as they serve properly signed manifests.
    fn validate_base_url(url: &str, policy: &SecurityPolicy) -> Result<()> {
        // In permissive mode, allow any URL (for development)
        if policy.allow_unsigned {
            return Ok(());
        }

        // Allow file:// URLs for local mirrors
        if url.starts_with("file://") {
            debug!("Using local file mirror: {}", stout_util::redact_url(url));
            return Ok(());
        }

        // Require HTTPS for remote URLs (not file://)
        if !url.starts_with("https://") {
            warn!(
                "Index URL does not use HTTPS: {}",
                stout_util::redact_url(url)
            );
            // Only error if signatures are required - the signature check is
            // the real security, HTTPS is defense in depth
            if policy.require_signature {
                return Err(Error::InvalidIndex(
                    "Remote index URL must use HTTPS. Use file:// for local mirrors.".to_string(),
                ));
            }
        }

        // No domain restrictions - signature verification protects against
        // untrusted sources. This allows:
        // - Enterprise mirrors on internal domains
        // - CDN-hosted mirrors
        // - Local development servers
        // The Ed25519 signature is what actually validates authenticity.

        Ok(())
    }

    /// Create with permissive security (for development/testing)
    pub fn permissive(base_url: Option<&str>, cache_dir: impl AsRef<Path>) -> Result<Self> {
        Self::with_security_policy(base_url, cache_dir, SecurityPolicy::permissive())
    }

    /// Create with strict security (production recommended)
    pub fn strict(base_url: Option<&str>, cache_dir: impl AsRef<Path>) -> Result<Self> {
        Self::with_security_policy(base_url, cache_dir, SecurityPolicy::strict())
    }

    /// Fetch the manifest
    pub async fn fetch_manifest(&self) -> Result<Manifest> {
        // The HTTP client cannot open a `file://` URL. Catch that here instead
        // of surfacing a bare "URL scheme is not allowed": the caller either
        // meant an offline bundle (which the CLI installs from disk) or an index
        // copy that still needs to be served over HTTP.
        if self.base_url.starts_with("file://") {
            let local = self.base_url.trim_start_matches("file://");
            let problem = if std::path::Path::new(local).is_dir() {
                "is a local path; an index mirror must be served over HTTP \
                 (for example `python3 -m http.server` in that directory)"
            } else {
                "does not exist (and an index mirror must be served over HTTP \
                 anyway)"
            };
            return Err(Error::InvalidIndex(format!(
                "{} {problem}. To install from a `stout mirror create` bundle, \
                 use `--mirror=file:///path/to/bundle`.",
                self.base_url
            )));
        }

        let url = format!("{}/manifest.json", self.base_url);
        debug!("Fetching manifest from {}", stout_util::redact_url(&url));

        let response = self.client.get(&url).send().await?.error_for_status()?;
        let body = read_capped(response, MAX_MANIFEST_SIZE).await?;

        // `stout mirror create` also writes a `manifest.json`, but it describes
        // a package bundle, not an index. Deserializing it as `Manifest`
        // succeeds (unknown fields are ignored) and fails later with an
        // unrelated "no formula index hash in manifest" error, so name the
        // actual problem here.
        if is_mirror_bundle_manifest(&body) {
            return Err(Error::InvalidIndex(format!(
                "{url} is a `stout mirror create` bundle, not an index mirror. \
                 Bundles are installed from a local directory: \
                 `stout --mirror=file:///path/to/bundle install <formula>`. \
                 To sync from an index mirror, point at a URL serving \
                 manifest.json plus formulas/index.db.zst."
            )));
        }

        let manifest: Manifest = serde_json::from_slice(&body)?;

        Ok(manifest)
    }

    /// Check if an update is available
    pub async fn check_update(&self, db: &Database) -> Result<Option<Manifest>> {
        let manifest = self.fetch_manifest().await?;
        // Do not trust unsigned metadata (`version` is not part of the signed
        // payload) before deciding an update is unnecessary.
        self.verify_manifest_signature(&manifest)?;

        if manifest_is_newer_than(&manifest, db)? {
            info!(
                "Update available: {} -> {}",
                db.version()?.unwrap_or_else(|| "none".to_string()),
                manifest.version
            );
            Ok(Some(manifest))
        } else {
            debug!(
                "Index is up to date ({})",
                db.version()?.unwrap_or_else(|| "unknown".to_string())
            );
            Ok(None)
        }
    }

    /// Refuse to downgrade an existing index. Prefer the signed `signed_at`
    /// when both sides have it; fall back to the (unsigned) version string for
    /// legacy databases/manifests.
    fn is_downgrade(manifest: &Manifest, existing: &Database) -> Result<bool> {
        let local_signed_at = existing
            .get_meta(meta_keys::SIGNED_AT)?
            .and_then(|value| value.parse::<u64>().ok());
        if let (Some(remote), Some(local)) = (manifest.signed_at, local_signed_at) {
            return Ok(remote < local);
        }
        match existing.version()? {
            Some(local) => Ok(version_is_older(&manifest.version, &local)),
            None => Ok(false),
        }
    }

    /// Verify manifest signature according to security policy
    fn verify_manifest_signature(&self, manifest: &Manifest) -> Result<()> {
        // Check if signature is present
        let signature = match &manifest.signature {
            Some(sig) => sig,
            None => {
                // `require_signature` must win over `allow_unsigned`: a policy
                // that asks for signatures must never accept an unsigned
                // manifest just because the development escape hatch is on.
                if !self.security_policy.require_signature && self.security_policy.allow_unsigned {
                    warn!("Manifest is unsigned, but policy allows unsigned indexes");
                    return Ok(());
                }
                return Err(Error::SignatureMissing);
            }
        };

        // Translate the (possibly legacy) manifest into the canonical signed
        // form and let the shared verifier handle decoding, signature checking
        // and freshness (its max age is configured from the security policy).
        let signed = SignedManifest {
            version: 1,
            index_sha256: manifest.formula_sha256().unwrap_or("").to_string(),
            signed_at: manifest.signed_at.unwrap_or(0),
            index_version: manifest.index_version.clone(),
            formula_count: manifest.formula_count() as usize,
            cask_count: Some(manifest.cask_count() as usize),
            signature: signature.clone(),
        };

        if self.verifier.verify_manifest(&signed)? {
            Ok(())
        } else {
            Err(Error::SignatureInvalid(
                "Signature verification failed".to_string(),
            ))
        }
    }

    /// Download and install the index
    pub async fn sync_index(&self, db_path: impl AsRef<Path>) -> Result<Manifest> {
        let manifest = self.fetch_manifest().await?;

        // Verify signature according to security policy
        self.verify_manifest_signature(&manifest)?;

        // Refuse to downgrade an existing index: an attacker replaying an older
        // (but still validly signed) manifest must not be able to roll the
        // client back to known-vulnerable data.
        if let Ok(existing) = Database::open(db_path.as_ref()) {
            if Self::is_downgrade(&manifest, &existing)? {
                return Err(Error::InvalidIndex(format!(
                    "refusing to downgrade index from {} to {}",
                    existing.version()?.unwrap_or_default(),
                    manifest.version
                )));
            }
        }

        // Download compressed formula index
        let url = format!("{}/formulas/index.db.zst", self.base_url);
        info!(
            "Downloading formula index from {}",
            stout_util::redact_url(&url)
        );

        let response = self.client.get(&url).send().await?;
        let compressed = read_capped(response, MAX_COMPRESSED_INDEX_SIZE).await?;

        // Verify checksum
        let expected_hash = manifest
            .formula_sha256()
            .ok_or_else(|| Error::InvalidIndex("No formula index hash in manifest".to_string()))?;

        if !stout_util::json_hash_matches(&compressed, expected_hash) {
            return Err(Error::ChecksumMismatch("formulas.db.zst".to_string()));
        }

        // Decompress
        debug!("Decompressing index ({} bytes)", compressed.len());
        let decoder = zstd::Decoder::new(Cursor::new(compressed))?;
        let decompressed = read_all_capped(decoder, MAX_DECOMPRESSED_INDEX_SIZE)?;

        // Write to a temp file next to the destination, annotate it with the
        // manifest-signed metadata, then fsync and rename. Annotating before
        // the rename keeps the signed metadata in the same atomic unit as the
        // index bytes, so a crash cannot publish an index whose
        // anti-downgrade/replay metadata is missing.
        let db_path = db_path.as_ref();
        let temp_path = db_path.with_extension("db.tmp");

        {
            let mut file = std::fs::File::create(&temp_path)?;
            file.write_all(&decompressed)?;
        }

        // These values are covered by the manifest signature, unlike `version`.
        {
            let db = Database::open_rw_existing(&temp_path)?;
            if let Some(signed_at) = manifest.signed_at {
                db.set_meta(meta_keys::SIGNED_AT, &signed_at.to_string())?;
            }
            if !manifest.index_version.is_empty() {
                db.set_meta(meta_keys::INDEX_VERSION, &manifest.index_version)?;
            }
            db.prepare_for_publish()?;
        }

        // Annotating may have produced WAL/SHM sidecars for the temp DB; the
        // published file must be self-contained.
        remove_sqlite_sidecars(&temp_path);
        {
            let file = std::fs::File::open(&temp_path)?;
            file.sync_all()?;
        }

        // The previous index's WAL/SHM sidecars belong to the file we are
        // replacing; remove them before the rename so they cannot be applied
        // to the new database.
        remove_sqlite_sidecars(db_path);
        std::fs::rename(&temp_path, db_path)?;
        // Make the rename itself durable.
        if let Some(parent) = db_path.parent() {
            sync_dir(parent);
        }

        info!(
            "Index updated to {} ({} formulas)",
            manifest.version,
            manifest.formula_count()
        );

        // Also sync cask index if available. A failure here is fatal: the
        // cask count is signed, so silently keeping stale/unauthenticated
        // cask metadata would defeat the integrity check.
        if manifest.cask_count() > 0 {
            self.sync_cask_index(db_path, &manifest).await?;
        }

        // Formula/cask JSON fetched from the previous index is now stale.
        self.invalidate_json_cache();

        Ok(manifest)
    }

    /// Download and merge the cask index into the existing database
    pub async fn sync_cask_index(
        &self,
        db_path: impl AsRef<Path>,
        manifest: &Manifest,
    ) -> Result<()> {
        let cask_entry = manifest
            .cask_index()
            .ok_or_else(|| Error::InvalidIndex("No cask index in manifest".to_string()))?;

        let url = format!("{}/casks/index.db.zst", self.base_url);
        info!(
            "Downloading cask index from {}",
            stout_util::redact_url(&url)
        );

        let response = self.client.get(&url).send().await?;
        let compressed = read_capped(response, MAX_COMPRESSED_INDEX_SIZE).await?;

        // Verify checksum
        if !stout_util::json_hash_matches(&compressed, &cask_entry.db_sha256) {
            return Err(Error::ChecksumMismatch("casks.db.zst".to_string()));
        }

        // Decompress to temp file
        debug!("Decompressing cask index ({} bytes)", compressed.len());
        let decoder = zstd::Decoder::new(Cursor::new(&*compressed))?;
        let decompressed = read_all_capped(decoder, MAX_DECOMPRESSED_INDEX_SIZE)?;

        // Write to a uniquely named temp file. `NamedTempFile` removes the file
        // on drop, so an early return (open/import/checksum failure) cannot
        // leak a multi-MB temp file into the cache directory.
        let parent = db_path.as_ref().parent().unwrap_or_else(|| Path::new("."));
        let mut temp = tempfile::Builder::new()
            .prefix(".casks-")
            .suffix(".db.tmp")
            .tempfile_in(parent)?;
        temp.write_all(&decompressed)?;
        temp.as_file().sync_all()?;
        let temp_path = temp.path();

        // Open both databases and merge casks. The downloaded cask index is
        // opened without schema init because its schema may diverge from the
        // current local schema (e.g. older builds may lack newer columns or
        // indexes).
        let cask_db = Database::open_existing(temp_path)?;

        // Reject a truncated or padded index *before* import_casks_from clears
        // and rewrites the live table. `cask_count` is covered by the manifest
        // signature; the cask index hash itself is not (legacy protocol).
        verify_cask_count(&cask_db, manifest.cask_count())?;

        let mut main_db = Database::open(db_path.as_ref())?;

        // Import casks from cask_db to main_db
        let cask_count = main_db.import_casks_from(&cask_db)?;
        debug_assert_eq!(cask_count, cask_db.cask_count()?);

        info!("Cask index updated ({} casks)", cask_count);
        self.invalidate_json_cache();

        Ok(())
    }

    /// Drop cached formula/cask JSON documents.
    ///
    /// Called after an index update so subsequent lookups cannot keep using
    /// metadata (URLs, versions, checksums) from the previous index.
    fn invalidate_json_cache(&self) {
        for sub in ["formulas", "casks"] {
            let dir = self.cache_dir.join(sub);
            if let Err(e) = std::fs::remove_dir_all(&dir) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!("Failed to clear JSON cache {}: {}", dir.display(), e);
                }
            }
        }
    }

    /// Fetch a formula's full JSON data
    ///
    /// Tries the stout-index first, then falls back to Homebrew's official API
    /// if the formula is not found in the index.
    pub async fn fetch_formula(&self, name: &str) -> Result<Formula> {
        self.fetch_formula_checked(name, None).await
    }

    /// Fetch a formula, verifying the index JSON against the signed database's
    /// `json_hash` when one is available.
    pub async fn fetch_formula_checked(
        &self,
        name: &str,
        expected_hash: Option<&str>,
    ) -> Result<Formula> {
        // Check if this is a tap formula (format: user/tap/formula)
        let parts: Vec<&str> = name.split('/').collect();
        if parts.len() == 3 {
            debug!("Fetching tap formula: {}", name);
            let tap_user = parts[0];
            let tap_repo = parts[1];
            let formula_name = parts[2];
            return self
                .fetch_tap_formula(tap_user, tap_repo, formula_name)
                .await;
        }
        validate_package_name(name)?;

        // Try stout-index first
        match self.fetch_formula_from_index(name, expected_hash).await {
            Ok(formula) => Ok(formula),
            // When the caller supplied a hash from the signed index, the
            // formula is known to exist; a miss means the mirror is broken or
            // hostile. Falling back would return an unauthenticated document,
            // silently bypassing the hash check.
            Err(Error::FormulaNotFound(_)) if expected_hash.is_none() => {
                // Fall back to Homebrew API
                debug!(
                    "Formula {} not found in stout-index, trying Homebrew API",
                    name
                );
                match self.fetch_formula_from_homebrew(name).await {
                    Ok(formula) => Ok(formula),
                    Err(Error::FormulaNotFound(_)) => {
                        // Final fallback: try brew info --json=v2 (for tap formulae)
                        debug!(
                            "Formula {} not found in Homebrew API, trying brew info",
                            name
                        );
                        self.fetch_formula_from_brew_info(name).await
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Fetch a formula from the stout-index mirror
    async fn fetch_formula_from_index(
        &self,
        name: &str,
        expected_hash: Option<&str>,
    ) -> Result<Formula> {
        let first_char = name.chars().next().unwrap_or('_');
        let url = format!(
            "{}/formulas/data/{}/{}.json.zst",
            self.base_url, first_char, name
        );

        debug!(
            "Fetching formula from stout-index: {}",
            stout_util::redact_url(&url)
        );

        let response = self.client.get(&url).send().await?;

        if !response.status().is_success() {
            return Err(Error::FormulaNotFound(name.to_string()));
        }

        let compressed = read_capped(response, MAX_JSON_COMPRESSED_SIZE).await?;

        // Authenticate the document against the hash stored in the signed
        // index database. Without this, a hostile mirror can serve arbitrary
        // `bottle.url`/`bottle.sha256` values with a valid index signature.
        verify_json_hash(
            &format!("formula '{}' JSON", name),
            &compressed,
            expected_hash,
        )?;

        // Decompress
        let decoder = zstd::Decoder::new(Cursor::new(compressed))?;
        let json_bytes = read_all_capped(decoder, MAX_JSON_DECOMPRESSED_SIZE)?;

        // Parse
        let formula: Formula = serde_json::from_slice(&json_bytes)?;

        Ok(formula)
    }

    /// Fetch a formula from Homebrew's official API (fallback)
    async fn fetch_formula_from_homebrew(&self, name: &str) -> Result<Formula> {
        let url = format!("https://formulae.brew.sh/api/formula/{}.json", name);

        debug!(
            "Fetching formula from Homebrew API: {}",
            stout_util::redact_url(&url)
        );

        let response = self.client.get(&url).send().await?;

        if !response.status().is_success() {
            return Err(Error::FormulaNotFound(name.to_string()));
        }

        let json_bytes = read_capped(response, MAX_COMPRESSED_INDEX_SIZE).await?;

        // Parse Homebrew API format and convert to stout format
        let homebrew_formula: HomebrewFormula =
            serde_json::from_slice(&json_bytes).map_err(|e| {
                warn!("Failed to parse Homebrew API response for {}: {}", name, e);
                Error::Json(e)
            })?;

        Ok(Formula::from(homebrew_formula))
    }

    /// Fetch a formula by running `brew info --json=v2` as a subprocess.
    ///
    /// This is the final fallback for formulae from Homebrew taps that are not
    /// available in the stout-index or the official Homebrew API.
    async fn fetch_formula_from_brew_info(&self, name: &str) -> Result<Formula> {
        let output = tokio::task::spawn_blocking({
            let name = name.to_string();
            move || {
                stout_util::tool_command("brew")
                    .args(["info", "--json=v2", "--"])
                    .arg(&name)
                    .output()
            }
        })
        .await
        .map_err(|e| Error::FormulaNotFound(format!("brew info spawn failed: {}", e)))?
        .map_err(|e| Error::FormulaNotFound(format!("brew info failed: {}", e)))?;

        if !output.status.success() {
            return Err(Error::FormulaNotFound(format!(
                "{} not found via brew info",
                name
            )));
        }

        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).map_err(Error::Json)?;

        let formula_data = json
            .get("formulae")
            .and_then(|f| f.get(0))
            .ok_or_else(|| Error::FormulaNotFound(format!("No formula data for {}", name)))?;

        let homebrew_formula: HomebrewFormula =
            serde_json::from_value(formula_data.clone()).map_err(Error::Json)?;

        Ok(Formula::from(homebrew_formula))
    }

    /// Fetch and cache a formula
    pub async fn fetch_formula_cached(
        &self,
        name: &str,
        expected_hash: Option<&str>,
    ) -> Result<Formula> {
        // Validate package name to prevent path traversal
        validate_package_name(name)?;

        // Convert slashes to dashes for safe cache filenames (tap formulas: user/tap/formula → user-tap-formula)
        let safe_name = name.replace('/', "-");
        let cache_path = self
            .cache_dir
            .join("formulas")
            .join(format!("{}.json", safe_name));

        // Check cache. The entry is trusted when its bytes still match the
        // recorded digest (and, if known, the expected index hash). The cache
        // is cleared whenever the index is updated, so it cannot pin stale
        // metadata indefinitely.
        if let Some(cached) = read_valid_cache_entry(&cache_path, expected_hash) {
            match serde_json::from_str(&cached).map_err(Error::from) {
                Ok(formula) => {
                    debug!("Using cached formula for {}", name);
                    return Ok(formula);
                }
                Err(e) => {
                    // A cache written by an older schema must not break the
                    // lookup; fall through and fetch a fresh document.
                    debug!("Ignoring unreadable cached formula {}: {}", name, e);
                }
            }
        }

        // Fetch fresh (and verify against the signed index hash, if known)
        let formula = self.fetch_formula_checked(name, expected_hash).await?;

        // Cache it
        let json = serde_json::to_string_pretty(&formula)?;
        write_cache_entry(&cache_path, &json, expected_hash)?;

        Ok(formula)
    }

    /// Fetch a cask's full JSON data
    ///
    /// Tries the stout-index first, then falls back to Homebrew's official API
    /// if the cask is not found in the index. Tap-qualified names
    /// (`user/tap/cask`) are fetched directly from the tap's GitHub repo.
    pub async fn fetch_cask(&self, token: &str) -> Result<Cask> {
        self.fetch_cask_checked(token, None).await
    }

    /// Fetch a cask, verifying the index JSON against the signed database's
    /// `json_hash` when one is available.
    pub async fn fetch_cask_checked(
        &self,
        token: &str,
        expected_hash: Option<&str>,
    ) -> Result<Cask> {
        // Check if this is a tap cask (format: user/tap/cask)
        let parts: Vec<&str> = token.split('/').collect();
        if parts.len() == 3 {
            debug!("Fetching tap cask: {}", token);
            let tap_user = parts[0];
            let tap_repo = parts[1];
            let cask_name = parts[2];
            return self.fetch_tap_cask(tap_user, tap_repo, cask_name).await;
        }
        validate_cask_token(token)?;

        // Try stout-index first
        match self.fetch_cask_from_index(token, expected_hash).await {
            Ok(cask) => Ok(cask),
            // See `fetch_formula_checked`: a hash from the signed index means
            // the cask must come from the mirror, authenticated.
            Err(Error::CaskNotFound(_)) if expected_hash.is_none() => {
                // Fall back to Homebrew API
                debug!(
                    "Cask {} not found in stout-index, trying Homebrew API",
                    token
                );
                self.fetch_cask_from_homebrew_api(token).await
            }
            Err(e) => Err(e),
        }
    }

    /// Fetch a cask from the stout-index mirror
    async fn fetch_cask_from_index(
        &self,
        token: &str,
        expected_hash: Option<&str>,
    ) -> Result<Cask> {
        let first_char = token.chars().next().unwrap_or('_');
        let url = format!(
            "{}/casks/data/{}/{}.json.zst",
            self.base_url, first_char, token
        );

        debug!(
            "Fetching cask from stout-index: {}",
            stout_util::redact_url(&url)
        );

        let response = self.client.get(&url).send().await?;

        if !response.status().is_success() {
            return Err(Error::CaskNotFound(token.to_string()));
        }

        let compressed = read_capped(response, MAX_JSON_COMPRESSED_SIZE).await?;

        // `json_hash` covers the compressed bytes; verify before decompressing.
        verify_json_hash(
            &format!("cask '{}' JSON", token),
            &compressed,
            expected_hash,
        )?;

        // Decompress
        let decoder = zstd::Decoder::new(Cursor::new(compressed))?;
        let json_bytes = read_all_capped(decoder, MAX_JSON_DECOMPRESSED_SIZE)?;

        // Parse
        let cask: Cask = serde_json::from_slice(&json_bytes)?;

        Ok(cask)
    }

    /// Fetch a cask from Homebrew's official API (fallback)
    async fn fetch_cask_from_homebrew_api(&self, token: &str) -> Result<Cask> {
        let url = format!("https://formulae.brew.sh/api/cask/{}.json", token);

        debug!(
            "Fetching cask from Homebrew API: {}",
            stout_util::redact_url(&url)
        );

        let response = self.client.get(&url).send().await?;

        if !response.status().is_success() {
            return Err(Error::CaskNotFound(token.to_string()));
        }

        let json_bytes = read_capped(response, MAX_COMPRESSED_INDEX_SIZE).await?;

        let cask: Cask = serde_json::from_slice(&json_bytes).map_err(|e| {
            warn!("Failed to parse Homebrew API response for {}: {}", token, e);
            Error::Json(e)
        })?;

        Ok(cask)
    }

    /// Fetch and cache a cask
    pub async fn fetch_cask_cached(
        &self,
        token: &str,
        expected_hash: Option<&str>,
    ) -> Result<Cask> {
        // Validate cask token to prevent path traversal
        validate_cask_token(token)?;

        // Convert slashes to dashes for safe cache filenames (tap casks: user/tap/cask → user-tap-cask)
        let safe_token = token.replace('/', "-");
        let cache_path = self
            .cache_dir
            .join("casks")
            .join(format!("{}.json", safe_token));

        // Check cache (see `fetch_formula_cached` for the validation rationale).
        if let Some(cached) = read_valid_cache_entry(&cache_path, expected_hash) {
            match serde_json::from_str(&cached).map_err(Error::from) {
                Ok(cask) => {
                    debug!("Using cached cask for {}", token);
                    return Ok(cask);
                }
                Err(e) => {
                    debug!("Ignoring unreadable cached cask {}: {}", token, e);
                }
            }
        }

        // Fetch fresh (and verify against the signed index hash, if known)
        let cask = self.fetch_cask_checked(token, expected_hash).await?;

        // Cache it
        let json = serde_json::to_string_pretty(&cask)?;
        write_cache_entry(&cache_path, &json, expected_hash)?;

        Ok(cask)
    }

    /// Try each repo naming convention, branch and directory combination for a
    /// tap file, returning the body of the first one that exists.
    ///
    /// Homebrew taps use the convention `user/homebrew-repo`, but some use
    /// `user/repo` directly.
    async fn fetch_tap_file(
        &self,
        tap_user: &str,
        tap_repo: &str,
        name: &str,
        kind: &str,
        dir_names: &[&str],
    ) -> Result<Option<String>> {
        let repo_patterns = [format!("homebrew-{}", tap_repo), tap_repo.to_string()];

        for repo_name in &repo_patterns {
            for branch in &["main", "master"] {
                for dir_name in dir_names {
                    let url = format!(
                        "https://raw.githubusercontent.com/{}/{}/{}/{}/{}.rb",
                        tap_user, repo_name, branch, dir_name, name
                    );

                    debug!(
                        "Trying to fetch tap {} from {}",
                        kind,
                        stout_util::redact_url(&url)
                    );

                    let response = self.client.get(&url).send().await?;

                    if response.status().is_success() {
                        let body = read_capped(response, MAX_TAP_FILE_SIZE).await?;
                        let text = String::from_utf8(body).map_err(|e| {
                            Error::InvalidInput(format!(
                                "tap {} file is not valid UTF-8: {e}",
                                kind
                            ))
                        })?;
                        return Ok(Some(text));
                    }
                }
            }
        }

        Ok(None)
    }

    /// Fetch a cask from a third-party tap by downloading and parsing
    /// its Ruby cask file from GitHub.
    pub async fn fetch_tap_cask(&self, tap_user: &str, tap_repo: &str, name: &str) -> Result<Cask> {
        // Validate all path components to prevent path traversal in the URL.
        validate_tap_component("user", tap_user)?;
        validate_tap_component("repo", tap_repo)?;
        validate_package_name(name)?;

        // Casks live in a `Casks` directory (rarely `HomebrewCasks`).
        let content = self
            .fetch_tap_file(
                tap_user,
                tap_repo,
                name,
                "cask",
                &["Casks", "HomebrewCasks"],
            )
            .await?
            .ok_or_else(|| {
                Error::CaskNotFound(format!(
                    "{}/{} cask '{}' not found on GitHub",
                    tap_user, tap_repo, name
                ))
            })?;

        let tap_name = format!("{}/{}", tap_user, tap_repo);
        crate::ruby_cask::parse_ruby_cask(&content, &tap_name, name)
    }

    /// Validate that a tap's GitHub repository exists.
    pub async fn validate_tap_repo(&self, tap_user: &str, tap_repo: &str) -> Result<()> {
        validate_tap_component("user", tap_user)?;
        validate_tap_component("repo", tap_repo)?;

        let url = format!("https://github.com/{}/homebrew-{}", tap_user, tap_repo);

        debug!("Validating tap repo at {}", stout_util::redact_url(&url));

        let response = self.client.head(&url).send().await?;

        if !response.status().is_success() {
            return Err(Error::InvalidInput(format!(
                "Tap '{}/{}' not found at {} (HTTP {})",
                tap_user,
                tap_repo,
                url,
                response.status()
            )));
        }

        Ok(())
    }

    /// Fetch a formula from a third-party tap by downloading and parsing
    /// its Ruby formula file from GitHub.
    pub async fn fetch_tap_formula(
        &self,
        tap_user: &str,
        tap_repo: &str,
        name: &str,
    ) -> Result<Formula> {
        // Validate all path components to prevent path traversal in the URL.
        validate_tap_component("user", tap_user)?;
        validate_tap_component("repo", tap_repo)?;
        validate_package_name(name)?;

        // Formula files live in a `Formula` directory (rarely `HomebrewFormula`).
        let content = self
            .fetch_tap_file(
                tap_user,
                tap_repo,
                name,
                "formula",
                &["Formula", "HomebrewFormula"],
            )
            .await?
            .ok_or_else(|| {
                Error::FormulaNotFound(format!(
                    "{}/{} formula '{}' not found on GitHub",
                    tap_user, tap_repo, name
                ))
            })?;

        let tap_name = format!("{}/{}", tap_user, tap_repo);
        crate::ruby_formula::parse_ruby_formula(&content, &tap_name, name)
    }
}

/// Remove SQLite's `-wal`/`-shm` sidecars for `db_path`.
fn remove_sqlite_sidecars(db_path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{}", db_path.display(), suffix));
        let _ = std::fs::remove_file(path);
    }
}

/// Best-effort fsync of a directory so a preceding rename is durable.
fn sync_dir(dir: &Path) {
    if let Ok(file) = std::fs::File::open(dir) {
        let _ = file.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signature::canonical_signed_string;
    use ed25519_dalek::{Signer, SigningKey};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn manifest(signature: Option<String>, sha: &str, signed_at: u64) -> Manifest {
        Manifest {
            version: "2024.01.01".to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            stout_min_version: None,
            indexes: None,
            index_version: "2024.01.01".to_string(),
            index_sha256: Some(sha.to_string()),
            index_size: Some(1),
            formula_count: Some(7),
            homebrew_commit: None,
            signature,
            signed_at: Some(signed_at),
            cask_count: Some(3),
        }
    }

    #[tokio::test]
    async fn file_url_mirror_reports_an_actionable_error() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = IndexSync::permissive(
            Some(&format!("file://{}", tmp.path().display())),
            tmp.path(),
        )
        .unwrap();

        let err = sync.fetch_manifest().await.unwrap_err();
        let message = err.to_string();
        assert!(message.contains("must be served over HTTP"), "{message}");
        assert!(message.contains("--mirror=file://"), "{message}");
    }

    #[test]
    fn detects_mirror_bundle_manifest() {
        let bundle = r#"{
            "version": "1.0",
            "created_at": "2025-01-01T00:00:00Z",
            "stout_version": "0.3.0",
            "platforms": ["arm64_sonoma"],
            "formulas": {"count": 1, "packages": {}},
            "casks": {"count": 0, "packages": {}},
            "checksums": {"formulas/index.db.zst": "abc"}
        }"#;
        assert!(is_mirror_bundle_manifest(bundle.as_bytes()));

        let index_manifest = r#"{
            "version": "2025.01.01",
            "created_at": "2025-01-01T00:00:00Z",
            "indexes": {
                "formulas": {"db_sha256": "abc", "db_size": 1, "count": 1},
                "casks": null
            }
        }"#;
        assert!(!is_mirror_bundle_manifest(index_manifest.as_bytes()));

        // Legacy flat index manifests are index manifests too.
        let legacy = r#"{"version": "1", "created_at": "x", "index_sha256": "abc"}"#;
        assert!(!is_mirror_bundle_manifest(legacy.as_bytes()));

        assert!(!is_mirror_bundle_manifest(b"not json"));
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    #[test]
    fn validate_tap_components_rejects_traversal() {
        for bad in ["..", "../..", "a/b", "a\\b", "", " ", "a?b", "a b"] {
            assert!(
                validate_tap_component("user", bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
        for good in ["Homebrew", "user-name", "user_name", "user.name", "a1"] {
            assert!(
                validate_tap_component("user", good).is_ok(),
                "expected {good:?} to be accepted"
            );
        }
    }

    #[test]
    fn version_is_older_detects_downgrades() {
        assert!(version_is_older("2024.01.01", "2024.02.01"));
        assert!(!version_is_older("2024.02.01", "2024.01.01"));
        assert!(!version_is_older("2024.01.01", "2024.01.01"));
        // Unfamiliar/opaque version schemes are never treated as older.
        assert!(!version_is_older("abc", "def"));
    }

    #[test]
    fn signed_at_controls_update_and_downgrade_decisions() {
        let db = Database::open_memory().unwrap();
        db.set_meta(meta_keys::VERSION, "v1").unwrap();
        db.set_meta(meta_keys::SIGNED_AT, "100").unwrap();
        db.set_meta(meta_keys::INDEX_VERSION, "2024.01.01").unwrap();

        let same = manifest(None, "sha", 100);
        assert!(!manifest_is_newer_than(&same, &db).unwrap());
        assert!(!IndexSync::is_downgrade(&same, &db).unwrap());

        // `version` is unsigned: a rewritten value must not freeze updates
        // when the signed timestamp is newer.
        let mut newer = manifest(None, "sha", 101);
        newer.version = "v1".to_string();
        assert!(manifest_is_newer_than(&newer, &db).unwrap());

        let older = manifest(None, "sha", 99);
        assert!(IndexSync::is_downgrade(&older, &db).unwrap());
    }

    #[test]
    fn default_policy_requires_signatures_in_every_build() {
        let policy = SecurityPolicy::default();
        assert!(policy.require_signature);
        assert!(!policy.allow_unsigned);
    }

    #[test]
    fn strict_policy_rejects_unsigned_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let sync = IndexSync::strict(Some("https://example.com"), dir.path()).unwrap();
        let m = manifest(None, &"00".repeat(32), now());
        assert!(matches!(
            sync.verify_manifest_signature(&m),
            Err(Error::SignatureMissing)
        ));
    }

    #[test]
    fn require_signature_wins_over_allow_unsigned() {
        let dir = tempfile::tempdir().unwrap();
        // A policy may enable the development escape hatch and still ask for
        // signatures; the latter must win.
        let policy = SecurityPolicy {
            require_signature: true,
            max_signature_age: 7 * 24 * 60 * 60,
            additional_keys: vec![],
            allow_unsigned: true,
        };
        let sync = IndexSync::with_security_policy(Some("https://example.com"), dir.path(), policy)
            .unwrap();
        let m = manifest(None, &"00".repeat(32), now());
        assert!(matches!(
            sync.verify_manifest_signature(&m),
            Err(Error::SignatureMissing)
        ));
    }

    #[test]
    fn strict_policy_accepts_valid_signature() {
        let signing_key = SigningKey::from_bytes(&[21u8; 32]);
        let pub_hex = hex::encode(signing_key.verifying_key().to_bytes());

        let dir = tempfile::tempdir().unwrap();
        let policy = SecurityPolicy {
            require_signature: true,
            max_signature_age: 7 * 24 * 60 * 60,
            additional_keys: vec![pub_hex],
            allow_unsigned: false,
        };
        let sync = IndexSync::with_security_policy(Some("https://example.com"), dir.path(), policy)
            .unwrap();

        let sha = "ab".repeat(32);
        let signed_at = now();
        let data = canonical_signed_string(1, &sha, signed_at, "2024.01.01", 7, 3);
        let signature = hex::encode(signing_key.sign(data.as_bytes()).to_bytes());

        let m = manifest(Some(signature), &sha, signed_at);
        sync.verify_manifest_signature(&m).unwrap();
    }

    #[test]
    fn json_hash_covers_compressed_bytes() {
        let raw = br#"{"name":"jq"}"#;
        let compressed = zstd::encode_all(raw.as_slice(), 19).unwrap();
        let expected = stout_util::sha256_bytes(&compressed);

        verify_json_hash("formula 'jq' JSON", &compressed, Some(&expected)).unwrap();

        // Hashing the decompressed document must not be accepted; this is the
        // regression that made every formula fetch fail against the published
        // index.
        let decompressed_hash = stout_util::sha256_bytes(raw);
        assert!(matches!(
            verify_json_hash("formula 'jq' JSON", &compressed, Some(&decompressed_hash)),
            Err(Error::ChecksumMismatch(_))
        ));
    }

    #[test]
    fn strict_policy_rejects_tampered_signature() {
        let signing_key = SigningKey::from_bytes(&[22u8; 32]);
        let pub_hex = hex::encode(signing_key.verifying_key().to_bytes());

        let dir = tempfile::tempdir().unwrap();
        let policy = SecurityPolicy {
            require_signature: true,
            max_signature_age: 7 * 24 * 60 * 60,
            additional_keys: vec![pub_hex],
            allow_unsigned: false,
        };
        let sync = IndexSync::with_security_policy(Some("https://example.com"), dir.path(), policy)
            .unwrap();

        let sha = "ab".repeat(32);
        let signed_at = now();
        // Sign a different payload than the manifest advertises.
        let data = canonical_signed_string(1, &"cd".repeat(32), signed_at, "2024.01.01", 7, 3);
        let signature = hex::encode(signing_key.sign(data.as_bytes()).to_bytes());

        let m = manifest(Some(signature), &sha, signed_at);
        assert!(matches!(
            sync.verify_manifest_signature(&m),
            Err(Error::SignatureInvalid(_))
        ));
    }
}
