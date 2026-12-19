//! Mirror creation functionality
//!
//! `create_mirror` produces a self-contained, usable mirror: a filtered SQLite
//! index containing only the requested packages, the formula/cask JSON
//! documents, and the actual bottles/artifacts referenced by those documents.
//! Failures (network, checksum, missing data) are propagated so that a broken
//! mirror is never reported as a success.

use crate::error::{Error, Result};
use crate::fsutil;
use crate::manifest::{
    ArtifactInfo, BottleInfo, CaskInfo, MirrorManifest, PackageInfo, UpstreamSignature,
};
use crate::verify;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use stout_index::{Cask, Database, Formula};
use tracing::{debug, info, warn};

/// Environment variable to override the source index used when populating a mirror.
const MIRROR_SOURCE_URL_ENV: &str = "STOUT_MIRROR_SOURCE_URL";

/// Configuration for creating a mirror
#[derive(Debug, Clone)]
pub struct MirrorConfig {
    /// Output directory for the mirror
    pub output: PathBuf,

    /// Formula packages to include
    pub packages: Vec<String>,

    /// Cask packages to include
    pub casks: Vec<String>,

    /// Linux apps to include
    pub linux_apps: Vec<String>,

    /// Platforms to include (e.g., "arm64_sonoma", "x86_64_linux")
    pub platforms: Vec<String>,

    /// Include dependencies
    pub include_deps: bool,

    /// Path to Brewfile (alternative to explicit packages)
    pub brewfile: Option<PathBuf>,
}

impl Default for MirrorConfig {
    fn default() -> Self {
        Self {
            output: PathBuf::from("./mirror"),
            packages: Vec::new(),
            casks: Vec::new(),
            linux_apps: Vec::new(),
            platforms: vec![detect_platform()],
            include_deps: true,
            brewfile: None,
        }
    }
}

/// Create a mirror with the specified packages.
///
/// The mirror is built in a sibling staging directory and published with
/// `manifest.json` last, so a failure (network, checksum, missing data) leaves
/// any existing mirror untouched. `manifest.json` is the commit point: clients
/// never observe a new index or bottles paired with a stale manifest.
pub async fn create_mirror(config: MirrorConfig, db: &Database) -> Result<MirrorManifest> {
    info!("Creating mirror at {:?}", config.output);

    if !config.linux_apps.is_empty() {
        return Err(Error::Unsupported(format!(
            "linux app mirrors are not implemented yet (requested: {})",
            config.linux_apps.join(", ")
        )));
    }

    // Serialize concurrent creations that target the same final directory.
    // Without this, two `mirror create` (or create + update) runs write the
    // same manifest/index/bottles and the last writer wins with a mixture.
    let _creation_lock = stout_state::StateLock::acquire_async(&config.output).await?;

    let staging = staging_dir(&config.output);
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }

    match create_mirror_staged(&config, db, &staging).await {
        Ok(manifest) => {
            if let Err(e) = publish_staging(&staging, &config.output) {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(e);
            }
            Ok(manifest)
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            Err(e)
        }
    }
}

/// Build a mirror into `staging`; publish it only after this succeeds.
async fn create_mirror_staged(
    config: &MirrorConfig,
    db: &Database,
    output: &Path,
) -> Result<MirrorManifest> {
    let mut manifest = MirrorManifest::new();
    manifest.platforms = config.platforms.clone();

    create_mirror_dirs(output)?;

    // Per-file fsync inside the loops below dominates wall time on a large
    // mirror. Metadata is written without syncing and each touched directory
    // is synced once at the end instead.
    let mut deferred_dirs: HashSet<PathBuf> = HashSet::new();

    // Resolve packages with dependencies
    let packages = if config.include_deps {
        resolve_with_deps(&config.packages, db)?
    } else {
        config.packages.clone()
    };

    if packages.is_empty() && config.casks.is_empty() {
        return Err(Error::Manifest(
            "no formulas or casks selected for the mirror".to_string(),
        ));
    }

    info!(
        "Mirror will include {} formulas and {} casks",
        packages.len(),
        config.casks.len()
    );

    let source = SourceIndex::new()?;

    // Build a filtered index containing only the requested packages.
    if !packages.is_empty() {
        let index_path = build_filtered_formula_index(output, db, &packages)?;
        manifest.add_checksum("formulas/index.db.zst", &fsutil::sha256_file(&index_path)?);
    }

    if !config.casks.is_empty() {
        let index_path = build_filtered_cask_index(output, db, &config.casks)?;
        manifest.add_checksum("casks/index.db.zst", &fsutil::sha256_file(&index_path)?);
    }

    // Preserve the upstream signature so clients can verify authenticity.
    match source.fetch_upstream_signature().await {
        Ok(Some(sig)) => {
            verify::verify_upstream_signature(&sig)?;
            manifest.set_upstream_signature(sig);
            info!("Preserved upstream index signature");
        }
        Ok(None) => {
            warn!("Source index is not signed; mirror will be unsigned");
        }
        Err(e) => return Err(e),
    }

    // Download formula JSON documents and bottles
    for package in &packages {
        info!("Processing formula: {}", package);

        let formula_info = db
            .get_formula(package)?
            .ok_or_else(|| Error::PackageNotFound(package.clone()))?;

        // Fetch the formula JSON (zstd-compressed on the index server).
        let json = source.fetch_zstd_json(&source.formula_url(package)).await?;

        // `json_hash` covers the compressed bytes, and preserving them keeps
        // the mirrored document byte-identical to the upstream index entry.
        let unhashed =
            verify_json_hash(package, &json.compressed, formula_info.json_hash.as_deref())?;

        let json_path = format!("formulas/data/{}/{}.json.zst", first_char(package), package);
        if let Some(hash) = &unhashed {
            manifest.add_checksum(&json_path, hash);
        }
        let json_dest = fsutil::safe_join(output, &json_path)?;
        fsutil::write_atomic_deferred(&json_dest, &json.compressed)?;
        if let Some(parent) = json_dest.parent() {
            deferred_dirs.insert(parent.to_path_buf());
        }

        let formula: Formula = serde_json::from_slice(&json.decompressed)?;

        let mut pkg_info = PackageInfo {
            version: formula_info.version.clone(),
            revision: formula_info.revision,
            version_scheme: formula_info.version_scheme,
            json_path,
            bottles: HashMap::new(),
        };

        if formula_info.has_bottle {
            for platform in &config.platforms {
                let Some(bottle) = formula.bottles.get(platform) else {
                    debug!("No bottle for {}/{}", package, platform);
                    continue;
                };

                let filename = format!(
                    "{}-{}.{}.bottle.tar.gz",
                    package, formula_info.version, platform
                );
                let bottle_path = format!("formulas/bottles/{}", filename);
                let bottle_dest = fsutil::safe_join(output, &bottle_path)?;
                if let Some(parent) = bottle_dest.parent() {
                    deferred_dirs.insert(parent.to_path_buf());
                }

                let size =
                    download_and_verify(&source.client, &bottle.url, &bottle.sha256, &bottle_dest)
                        .await?;

                pkg_info.bottles.insert(
                    platform.clone(),
                    BottleInfo {
                        path: bottle_path,
                        sha256: bottle.sha256.clone(),
                        size,
                    },
                );
                manifest.total_size += size;
            }
        }

        manifest.add_formula(package, pkg_info);
    }

    // Download cask JSON documents and artifacts
    for token in &config.casks {
        info!("Processing cask: {}", token);

        let cask_info = db
            .get_cask(token)?
            .ok_or_else(|| Error::PackageNotFound(token.clone()))?;

        let json = source.fetch_zstd_json(&source.cask_url(token)).await?;

        let unhashed = verify_json_hash(token, &json.compressed, cask_info.json_hash.as_deref())?;

        let json_path = format!("casks/data/{}/{}.json.zst", first_char(token), token);
        if let Some(hash) = &unhashed {
            manifest.add_checksum(&json_path, hash);
        }
        let json_dest = fsutil::safe_join(output, &json_path)?;
        fsutil::write_atomic_deferred(&json_dest, &json.compressed)?;
        if let Some(parent) = json_dest.parent() {
            deferred_dirs.insert(parent.to_path_buf());
        }

        let cask: Cask = serde_json::from_slice(&json.decompressed)?;
        let artifact = download_cask_artifact(&source.client, output, &cask).await?;
        if let Some(a) = &artifact {
            manifest.total_size += a.size;
            deferred_dirs.insert(output.join("casks/artifacts"));
        }

        manifest.add_cask(
            token,
            CaskInfo {
                version: cask_info.version.clone(),
                json_path,
                artifact,
            },
        );
    }

    // Save manifest atomically
    let manifest_path = output.join("manifest.json");
    manifest.save(&manifest_path)?;

    // One directory fsync per touched directory instead of one per file.
    for dir in &deferred_dirs {
        fsutil::sync_dir(dir);
    }

    info!(
        "Mirror created: {} formulas, {} casks, {} total size",
        manifest.formulas.count,
        manifest.casks.count,
        humansize::format_size(manifest.total_size, humansize::BINARY)
    );

    Ok(manifest)
}

/// Sibling directory used to build a mirror before publishing it.
///
/// Kept next to the final output so publishing can use same-filesystem
/// renames.
fn staging_dir(output: &Path) -> PathBuf {
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty());
    let name = output
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("mirror");
    let staging_name = format!(".{name}.stout-staging-{}", std::process::id());
    match parent {
        Some(parent) => parent.join(staging_name),
        None => PathBuf::from(staging_name),
    }
}

/// Move a completed staging directory into the live output, publishing
/// `manifest.json` last as the commit point.
fn publish_staging(staging: &Path, output: &Path) -> Result<()> {
    let mut manifest_file = None;
    publish_dir(staging, staging, output, &mut manifest_file)?;

    let manifest_file = manifest_file.ok_or_else(|| {
        Error::Manifest(format!(
            "staged mirror at {} is missing manifest.json",
            staging.display()
        ))
    })?;

    let dest = output.join("manifest.json");
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    replace_file(&manifest_file, &dest)?;

    let _ = std::fs::remove_dir_all(staging);
    Ok(())
}

/// Recursively move regular files from `dir` into `output`, holding back the
/// top-level `manifest.json`.
fn publish_dir(
    root: &Path,
    dir: &Path,
    output: &Path,
    manifest: &mut Option<PathBuf>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .map_err(|_| Error::Manifest("staged path escaped staging root".to_string()))?;

        if rel == Path::new("manifest.json") {
            *manifest = Some(path);
            continue;
        }

        if entry.file_type()?.is_dir() {
            publish_dir(root, &path, output, manifest)?;
        } else {
            let dest = output.join(rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            replace_file(&path, &dest)?;
        }
    }
    Ok(())
}

/// Rename `src` over `dest`, falling back to an atomic copy when rename cannot
/// replace an existing destination.
fn replace_file(src: &Path, dest: &Path) -> Result<()> {
    match std::fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            let bytes = std::fs::read(src)?;
            fsutil::write_atomic(dest, &bytes)?;
            std::fs::remove_file(src)?;
            Ok(())
        }
    }
}

/// Create the mirror directory structure
fn create_mirror_dirs(output: &Path) -> Result<()> {
    let dirs = [
        "",
        "formulas",
        "formulas/data",
        "formulas/bottles",
        "casks",
        "casks/data",
        "casks/artifacts",
        "linux-apps",
        "linux-apps/data",
        "linux-apps/artifacts",
    ];

    for dir in dirs {
        let path = output.join(dir);
        std::fs::create_dir_all(&path)?;
    }

    Ok(())
}

/// Resolve packages including all dependencies
fn resolve_with_deps(packages: &[String], db: &Database) -> Result<Vec<String>> {
    let mut all_packages: HashSet<String> = HashSet::new();
    let mut to_process: Vec<String> = packages.to_vec();

    while let Some(pkg) = to_process.pop() {
        if all_packages.contains(&pkg) {
            continue;
        }

        all_packages.insert(pkg.clone());

        for dep in db.get_dependencies(&pkg)? {
            // Only runtime dependencies are needed to run a package; build and
            // test dependencies are not installable requirements and would
            // bloat (or break) the mirror.
            if matches!(
                dep.dep_type,
                stout_index::DependencyType::Runtime | stout_index::DependencyType::Recommended
            ) && !all_packages.contains(&dep.name)
            {
                to_process.push(dep.name);
            }
        }
    }

    let mut result: Vec<String> = all_packages.into_iter().collect();
    result.sort();
    Ok(result)
}

/// Build a filtered SQLite index containing only `packages`.
fn build_filtered_formula_index(
    output: &Path,
    source: &Database,
    packages: &[String],
) -> Result<PathBuf> {
    let formulas_dir = output.join("formulas");
    std::fs::create_dir_all(&formulas_dir)?;

    // Build into a private temporary directory so two concurrent creations
    // never delete each other's open SQLite database. `TempDir` removes the
    // database and its WAL/SHM sidecars on drop, including every error path.
    let build_dir = tempfile::Builder::new()
        .prefix(".index-build-")
        .tempdir_in(&formulas_dir)?;
    let build_path = build_dir.path().join("index.db");
    let dest = formulas_dir.join("index.db.zst");

    {
        let mut build_db = Database::open(&build_path)?;
        let tx = build_db.transaction()?;

        for name in packages {
            let formula = source
                .get_formula(name)?
                .ok_or_else(|| Error::PackageNotFound(name.clone()))?;
            tx.upsert_formula(&formula)?;

            for dep in source.get_dependencies(name)? {
                tx.insert_dependency(name, &dep.name, dep.dep_type)?;
            }

            for platform in source.get_platforms(name)? {
                tx.insert_bottle(name, &platform)?;
            }
        }

        if let Some(version) = source.version()? {
            tx.set_meta("version", &version)?;
        }
        tx.set_meta("mirror_formula_count", &packages.len().to_string())?;

        tx.commit()?;
    }

    // Database is closed here; compress the filtered index atomically.
    let raw = std::fs::read(&build_path)?;
    fsutil::write_zstd_atomic(&dest, &raw)?;

    Ok(dest)
}

/// Build a filtered SQLite cask index containing only `tokens`.
fn build_filtered_cask_index(
    output: &Path,
    source: &Database,
    tokens: &[String],
) -> Result<PathBuf> {
    let casks_dir = output.join("casks");
    std::fs::create_dir_all(&casks_dir)?;

    // Private build directory per invocation; see build_filtered_formula_index.
    let build_dir = tempfile::Builder::new()
        .prefix(".index-build-")
        .tempdir_in(&casks_dir)?;
    let build_path = build_dir.path().join("index.db");
    let dest = casks_dir.join("index.db.zst");

    {
        let mut build_db = Database::open(&build_path)?;
        let tx = build_db.transaction()?;

        for token in tokens {
            let cask = source
                .get_cask(token)?
                .ok_or_else(|| Error::PackageNotFound(token.clone()))?;
            tx.upsert_cask(&cask)?;
        }

        tx.set_meta("mirror_cask_count", &tokens.len().to_string())?;
        tx.commit()?;
    }

    let raw = std::fs::read(&build_path)?;
    fsutil::write_zstd_atomic(&dest, &raw)?;

    Ok(dest)
}

/// Download a cask artifact (DMG/PKG/ZIP) referenced by the cask document.
async fn download_cask_artifact(
    client: &reqwest::Client,
    output: &Path,
    cask: &Cask,
) -> Result<Option<ArtifactInfo>> {
    let Some(url) = cask.download_url() else {
        return Ok(None);
    };

    let basename = url
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("artifact");

    let filename = format!("{}-{}", cask.token.replace('/', "-"), basename);
    let rel_path = format!("casks/artifacts/{}", filename);
    let dest = fsutil::safe_join(output, &rel_path)?;

    // Use the arch-aware accessor: the URL selected above may be an
    // architecture-specific `url_specs` entry whose checksum differs from the
    // top-level `sha256`.
    let expected = cask.download_sha256();
    if matches!(expected, Some("")) {
        return Err(Error::Manifest(format!(
            "cask '{}' has an empty sha256 in the index",
            cask.token
        )));
    }
    let sha = expected.ok_or_else(|| {
        Error::Manifest(format!(
            "cask '{}' has no sha256 in the index; refusing to mirror an \
             unverified artifact",
            cask.token
        ))
    })?;
    let size = download_and_verify(client, url, sha, &dest).await?;

    // `download_and_verify` already hashed the streamed bytes and compared
    // them to `sha`; re-reading the finished file would hash it twice.
    Ok(Some(ArtifactInfo {
        path: rel_path,
        sha256: sha.to_string(),
        size,
    }))
}

/// Download a file to `dest` and verify its SHA256.
async fn download_and_verify(
    client: &reqwest::Client,
    url: &str,
    expected_sha256: &str,
    dest: &Path,
) -> Result<u64> {
    download(client, url, expected_sha256, dest).await
}

/// Download `url` to `dest` with the shared streaming/retry/truncation logic.
///
/// The checksum is verified while streaming; a missing checksum is rejected
/// by callers before reaching this function.
async fn download(
    client: &reqwest::Client,
    url: &str,
    expected_sha256: &str,
    dest: &Path,
) -> Result<u64> {
    debug!("Downloading {}", stout_util::redact_url(&url));

    let downloader = stout_fetch::FileDownloader::from_client(client.clone());
    let path = downloader
        .download(stout_fetch::FileDownload {
            label: url,
            url,
            dest,
            expected_sha256: Some(expected_sha256),
            max_bytes: MAX_DOWNLOAD_SIZE,
            progress: None,
            bearer_token: None,
            sync_to_disk: false,
        })
        .await
        .map_err(map_fetch_error)?;

    Ok(std::fs::metadata(path)?.len())
}

fn map_fetch_error(err: stout_fetch::Error) -> Error {
    match err {
        stout_fetch::Error::ChecksumMismatch {
            path,
            expected,
            actual,
        } => Error::ChecksumMismatch(path, expected, actual),
        other => Error::Fetch(other),
    }
}

/// Maximum size of a single file downloaded while building a mirror (2 GiB).
const MAX_DOWNLOAD_SIZE: u64 = stout_util::MAX_DOWNLOAD_SIZE;

/// Get first character of a string (for directory sharding).
///
/// Matches the stout-index layout, which shards on the raw first character.
fn first_char(s: &str) -> char {
    s.chars().next().unwrap_or('_')
}

/// A JSON document downloaded from the source index, in both wire and
/// decompressed form.
struct ZstdJson {
    compressed: Vec<u8>,
    decompressed: Vec<u8>,
}

/// Verify a JSON document against the source index's `json_hash`.
///
/// The hash covers the compressed `.json.zst` bytes (see `documentation/docs/spec.md`), not
/// the decompressed JSON.
///
/// Returns the computed sha256 when the index entry has no `json_hash`. Older
/// index builds may leave the column NULL; in that case the mirror manifest
/// records the digest of the bytes it copied so later verification can at
/// least detect corruption or replacement in the mirror itself.
fn verify_json_hash(
    name: &str,
    compressed: &[u8],
    expected: Option<&str>,
) -> Result<Option<String>> {
    match expected {
        Some(expected) => {
            if !stout_util::json_hash_matches(compressed, expected) {
                let actual = stout_util::sha256_bytes(compressed);
                return Err(Error::ChecksumMismatch(
                    name.to_string(),
                    expected.to_string(),
                    actual,
                ));
            }
            Ok(None)
        }
        None => {
            warn!(
                "{} has no json_hash in the source index; recording the copied sha256",
                name
            );
            Ok(Some(stout_util::sha256_bytes(compressed)))
        }
    }
}

/// Detects and fetches source index data.
struct SourceIndex {
    base_url: String,
    client: reqwest::Client,
}

impl SourceIndex {
    fn new() -> Result<Self> {
        let base_url = std::env::var(MIRROR_SOURCE_URL_ENV)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| stout_index::DEFAULT_INDEX_URL.to_string());

        stout_util::install_crypto_provider();
        let client = stout_util::client_builder()
            .map_err(|e| Error::Config(e.to_string()))?
            .user_agent(concat!("stout/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(30))
            .timeout(std::time::Duration::from_secs(3600))
            .build()?;

        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client,
        })
    }

    fn formula_url(&self, name: &str) -> String {
        format!(
            "{}/formulas/data/{}/{}.json.zst",
            self.base_url,
            first_char(name),
            name
        )
    }

    fn cask_url(&self, token: &str) -> String {
        format!(
            "{}/casks/data/{}/{}.json.zst",
            self.base_url,
            first_char(token),
            token
        )
    }

    async fn fetch_zstd_json(&self, url: &str) -> Result<ZstdJson> {
        const MAX_JSON_COMPRESSED: u64 = 32 * 1024 * 1024;
        const MAX_JSON_DECOMPRESSED: u64 = 64 * 1024 * 1024;

        debug!("Fetching {}", stout_util::redact_url(&url));

        let mut response = self.client.get(url).send().await?;
        if !response.status().is_success() {
            return Err(Error::Network(response.error_for_status().unwrap_err()));
        }

        let mut compressed = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if compressed.len() as u64 + chunk.len() as u64 > MAX_JSON_COMPRESSED {
                return Err(Error::Manifest(format!(
                    "{url}: compressed JSON exceeds the {MAX_JSON_COMPRESSED} byte limit"
                )));
            }
            compressed.extend_from_slice(&chunk);
        }

        let decompressed = {
            let decoder = zstd::Decoder::new(std::io::Cursor::new(&compressed))?;
            let mut out = Vec::new();
            decoder
                .take(MAX_JSON_DECOMPRESSED + 1)
                .read_to_end(&mut out)?;
            if out.len() as u64 > MAX_JSON_DECOMPRESSED {
                return Err(Error::Manifest(format!(
                    "{url}: decompressed JSON exceeds the {MAX_JSON_DECOMPRESSED} byte limit"
                )));
            }
            out
        };

        Ok(ZstdJson {
            compressed,
            decompressed,
        })
    }

    /// Fetch the upstream signed manifest and extract its signature info.
    async fn fetch_upstream_signature(&self) -> Result<Option<UpstreamSignature>> {
        let url = format!("{}/manifest.json", self.base_url);
        let response = match self.client.get(&url).send().await {
            Ok(r) => r,
            Err(e) => {
                debug!(
                    "Source manifest unavailable at {}: {}",
                    stout_util::redact_url(&url),
                    e
                );
                return Ok(None);
            }
        };

        if !response.status().is_success() {
            debug!("Source manifest returned {}", response.status());
            return Ok(None);
        }

        const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
        let mut response = response;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() as u64 + chunk.len() as u64 > MAX_MANIFEST_BYTES {
                return Err(Error::Manifest(format!(
                    "{url}: manifest exceeds the {MAX_MANIFEST_BYTES} byte limit"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        let manifest: stout_index::Manifest = serde_json::from_slice(&body).map_err(|e| {
            Error::Manifest(format!("failed to parse source manifest at {url}: {e}"))
        })?;

        let Some(signature) = manifest.signature.clone() else {
            return Ok(None);
        };
        let Some(index_sha256) = manifest.formula_sha256().map(str::to_string) else {
            return Ok(None);
        };

        Ok(Some(UpstreamSignature {
            index_sha256,
            signature,
            signed_at: manifest.signed_at.unwrap_or(0),
            index_version: manifest.index_version.clone(),
            formula_count: manifest.formula_count(),
            cask_count: manifest.cask_count(),
        }))
    }
}

/// Detect the current platform
pub fn detect_platform() -> String {
    stout_util::detect_platform()
}

#[cfg(test)]
mod tests {
    use super::*;
    use stout_index::{Dependency, DependencyType, FormulaInfo};

    fn sample_db() -> Database {
        let mut db = Database::open_memory().unwrap();
        {
            let tx = db.transaction().unwrap();
            tx.upsert_formula(&FormulaInfo {
                name: "jq".to_string(),
                version: "1.7".to_string(),
                revision: 0,
                version_scheme: 0,
                desc: Some("JSON processor".to_string()),
                homepage: None,
                license: None,
                tap: "homebrew/core".to_string(),
                deprecated: false,
                disabled: false,
                has_bottle: true,
                json_hash: None,
            })
            .unwrap();
            tx.insert_dependency("jq", "oniguruma", DependencyType::Runtime)
                .unwrap();
            tx.insert_bottle("jq", "arm64_sonoma").unwrap();
            tx.upsert_formula(&FormulaInfo {
                name: "oniguruma".to_string(),
                version: "6.9".to_string(),
                revision: 0,
                version_scheme: 0,
                desc: None,
                homepage: None,
                license: None,
                tap: "homebrew/core".to_string(),
                deprecated: false,
                disabled: false,
                has_bottle: true,
                json_hash: None,
            })
            .unwrap();
            tx.commit().unwrap();
        }
        db
    }

    #[test]
    fn resolves_transitive_dependencies() {
        let db = sample_db();
        let resolved = resolve_with_deps(&["jq".to_string()], &db).unwrap();
        assert_eq!(resolved, vec!["jq".to_string(), "oniguruma".to_string()]);
    }

    #[test]
    fn json_hash_covers_compressed_bytes() {
        let raw = br#"{"name":"jq"}"#;
        let compressed = zstd::encode_all(raw.as_slice(), 19).unwrap();
        let expected = stout_util::sha256_bytes(&compressed);

        verify_json_hash("jq", &compressed, Some(&expected)).unwrap();

        let decompressed_hash = stout_util::sha256_bytes(raw);
        assert!(matches!(
            verify_json_hash("jq", &compressed, Some(&decompressed_hash)),
            Err(Error::ChecksumMismatch(_, _, _))
        ));

        // A missing json_hash is not accepted silently: callers record the
        // returned digest in the mirror manifest.
        let computed = verify_json_hash("jq", &compressed, None).unwrap();
        assert_eq!(computed.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn filtered_index_contains_only_requested_packages() {
        let db = sample_db();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();

        let path = build_filtered_formula_index(out, &db, &["jq".to_string()]).unwrap();
        assert!(path.exists());

        let raw = zstd::decode_all(std::fs::read(&path).unwrap().as_slice()).unwrap();
        let tmp_db = dir.path().join("verify.db");
        std::fs::write(&tmp_db, raw).unwrap();
        let mirror_db = Database::open_existing(&tmp_db).unwrap();

        assert_eq!(mirror_db.formula_count().unwrap(), 1);
        assert!(mirror_db.get_formula("jq").unwrap().is_some());
        assert!(mirror_db.get_formula("oniguruma").unwrap().is_none());
        let deps: Vec<Dependency> = mirror_db.get_dependencies("jq").unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "oniguruma");
        assert_eq!(
            mirror_db.get_platforms("jq").unwrap(),
            vec!["arm64_sonoma".to_string()]
        );
    }

    #[tokio::test]
    async fn linux_apps_are_rejected_loudly() {
        let db = sample_db();
        let dir = tempfile::tempdir().unwrap();
        let config = MirrorConfig {
            output: dir.path().to_path_buf(),
            packages: vec!["jq".to_string()],
            linux_apps: vec!["some-app".to_string()],
            ..Default::default()
        };
        let err = create_mirror(config, &db).await.unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)));
    }

    #[tokio::test]
    async fn empty_selection_is_rejected() {
        let db = sample_db();
        let dir = tempfile::tempdir().unwrap();
        let config = MirrorConfig {
            output: dir.path().to_path_buf(),
            packages: vec![],
            casks: vec![],
            ..Default::default()
        };
        assert!(create_mirror(config, &db).await.is_err());
    }
}
