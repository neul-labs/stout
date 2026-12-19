//! Installing from a `stout mirror create` bundle.
//!
//! A bundle is a directory (usually on removable media) with a
//! `manifest.json`, a filtered index per package type, and the bottles/artifacts
//! it references. Unlike an index mirror, which serves the index layout over
//! HTTP, a bundle is consumed from disk: `--mirror=file:///path/to/bundle`.
//!
//! The bundle is not a separate download stack. Bottles and cask artifacts are
//! resolved to `file://` URLs and flow through the ordinary fetch path, so
//! checksum verification, size caps and atomic publishing behave exactly as they
//! do for a network download.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{anyhow, bail, Context, Result};
use stout_index::{Cask, Database, Formula, IndexSync, SecurityPolicy};
use stout_mirror::{safe_join, validate_relative_path, MirrorManifest, PackageInfo};
use stout_state::Paths;
use tracing::{debug, warn};

/// Cap on a decompressed bundle index or JSON document, guarding against a
/// zstd bomb.
const MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;

/// Cap on a compressed bundle document read from disk.
const MAX_DOCUMENT_BYTES: u64 = 64 * 1024 * 1024;

/// A bundle detected at the configured mirror URL.
#[derive(Debug)]
pub struct MirrorBundle {
    /// Base URL as configured, used to build `file://` artifact URLs.
    base_url: String,
    root: PathBuf,
    manifest: MirrorManifest,
}

static ACTIVE: OnceLock<MirrorBundle> = OnceLock::new();

impl MirrorBundle {
    /// Path of the local file a manifest entry refers to, confined to the
    /// bundle root.
    fn local_path(&self, relative: &str) -> Result<PathBuf> {
        validate_relative_path(relative).map_err(|e| anyhow!("unsafe bundle path: {e}"))?;
        let joined =
            safe_join(&self.root, relative).map_err(|e| anyhow!("unsafe bundle path: {e}"))?;

        // `safe_join` is lexical, so a symlink planted in the bundle could still
        // point outside it. Re-check the resolved path when it exists.
        if let (Ok(root), Ok(path)) = (self.root.canonicalize(), joined.canonicalize()) {
            if !path.starts_with(&root) {
                bail!("bundle path escapes the bundle root via symlink: {relative}");
            }
        }
        Ok(joined)
    }

    /// `file://` URL for a bundle-relative artifact path.
    fn artifact_url(&self, relative: &str) -> String {
        format!("{}/{relative}", self.base_url.trim_end_matches('/'))
    }

    /// Read a bundle file, verifying it against the manifest checksum.
    fn read_checked(&self, relative: &str) -> Result<Vec<u8>> {
        let expected = self
            .manifest
            .checksums
            .get(relative)
            .with_context(|| format!("bundle manifest has no checksum for {relative}"))?;

        let path = self.local_path(relative)?;
        let bytes =
            std::fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
        let actual = stout_index::compute_sha256(&bytes);
        if !actual.eq_ignore_ascii_case(expected) {
            bail!("bundle file {relative} has sha256 {actual}, expected {expected}");
        }
        Ok(bytes)
    }

    /// Verify whatever signatures the bundle carries.
    ///
    /// A signature that is present but does not verify is always a hard error;
    /// silently ignoring it would let a tampered bundle look merely unsigned.
    fn verify_signatures(&self, policy: &SecurityPolicy) -> Result<bool> {
        let mut verified = false;

        if let Some(sig) = &self.manifest.upstream_signature {
            stout_mirror::verify_upstream_signature(sig)
                .context("bundle upstream index signature did not verify")?;
            verified = true;
        }
        if let Some(raw) = &self.manifest.mirror_signature {
            stout_mirror::verify_mirror_signature(raw)
                .context("bundle mirror signature did not verify")?;
            verified = true;
        }

        if !verified && (policy.require_signature || !policy.allow_unsigned) {
            bail!(
                "bundle at {} carries no verifiable signature and this \
                 configuration requires signed indexes",
                self.root.display()
            );
        }

        Ok(verified)
    }

    /// Whether the local index already came from this bundle.
    ///
    /// The bundle is treated as an immutable artifact: if the index database is
    /// at least as new as the bundle manifest (and is initialized), re-seeding it
    /// would only rewrite identical bytes.
    fn index_is_current(&self, paths: &Paths) -> bool {
        let manifest_path = self.root.join("manifest.json");
        let (Ok(db_meta), Ok(manifest_meta)) = (
            std::fs::metadata(paths.index_db()),
            std::fs::metadata(&manifest_path),
        ) else {
            return false;
        };
        let (Ok(db_time), Ok(manifest_time)) = (db_meta.modified(), manifest_meta.modified())
        else {
            return false;
        };
        if db_time < manifest_time {
            return false;
        }

        Database::open(paths.index_db())
            .map(|db| db.is_initialized().unwrap_or(false))
            .unwrap_or(false)
    }

    /// Install the bundle's formula (and cask) index into the stout directory.
    pub fn install_index(&self, paths: &Paths, policy: &SecurityPolicy, force: bool) -> Result<()> {
        let verified = self.verify_signatures(policy)?;

        if !force && self.index_is_current(paths) {
            debug!("Bundle index is already installed; skipping");
            return Ok(());
        }

        // Warn where it is actionable (installing this bundle's index), not on
        // every command that happens to run with the bundle configured.
        if !verified {
            warn!(
                "Bundle at {} is unsigned; its contents are only as trustworthy \
                 as the medium it came from",
                self.root.display()
            );
        }

        std::fs::create_dir_all(&paths.stout_dir)
            .with_context(|| format!("failed to create {}", paths.stout_dir.display()))?;

        let compressed = self.read_checked("formulas/index.db.zst")?;
        let bytes = decompress("formulas/index.db.zst", &compressed)?;
        stout_state::write_atomic(paths.index_db(), &bytes)
            .context("failed to install bundle formula index")?;

        debug!(
            "Installed bundle formula index ({} formulas)",
            self.manifest.formulas.count
        );

        if self.manifest.checksums.contains_key("casks/index.db.zst") {
            self.install_cask_index(paths)?;
        }

        Ok(())
    }

    /// Merge the bundle's cask index into the freshly installed formula index.
    fn install_cask_index(&self, paths: &Paths) -> Result<()> {
        let compressed = self.read_checked("casks/index.db.zst")?;
        let bytes = decompress("casks/index.db.zst", &compressed)?;

        let temp_path = paths.stout_dir.join("bundle-casks.db.tmp");
        std::fs::write(&temp_path, &bytes)
            .with_context(|| format!("failed to write {}", temp_path.display()))?;

        let result = (|| -> Result<()> {
            let cask_db = Database::open_existing(&temp_path)?;
            let mut main_db = Database::open(paths.index_db())?;
            main_db.import_casks_from(&cask_db)?;
            Ok(())
        })();

        let _ = std::fs::remove_file(&temp_path);
        result.context("failed to install bundle cask index")?;

        debug!(
            "Installed bundle cask index ({} casks)",
            self.manifest.casks.count
        );
        Ok(())
    }

    /// Read a bundle document (a zstd-compressed JSON file), authenticating the
    /// compressed bytes against the `json_hash` recorded in the index.
    ///
    /// `expected_hash` is `None` for documents the index does not hash (for
    /// example formula JSON fetched without a signed entry); the caller gets the
    /// same trust model it would have over HTTP.
    fn document(&self, relative: &str, expected_hash: Option<&str>) -> Result<Vec<u8>> {
        let path = self.local_path(relative)?;
        let metadata = std::fs::metadata(&path)
            .with_context(|| format!("bundle is missing {}", path.display()))?;
        if metadata.len() > MAX_DOCUMENT_BYTES {
            bail!(
                "bundle document {relative} is {} bytes, exceeding the {MAX_DOCUMENT_BYTES} byte limit",
                metadata.len()
            );
        }

        let compressed =
            std::fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
        if let Some(expected) = expected_hash {
            if !stout_util::json_hash_matches(&compressed, expected) {
                bail!(
                    "bundle document {relative} does not match the signed index hash                      (expected {expected}, got {})",
                    stout_util::sha256_bytes(&compressed)
                );
            }
        }

        decompress(relative, &compressed)
    }

    /// Load a formula document from the bundle, if the bundle contains it.
    fn formula_json(&self, name: &str, expected_hash: Option<&str>) -> Result<Option<Formula>> {
        let Some(info) = self.manifest.get_formula(name) else {
            return Ok(None);
        };
        let bytes = self.document(&info.json_path, expected_hash)?;
        let formula: Formula = serde_json::from_slice(&bytes)
            .with_context(|| format!("bundle formula {name} is not valid JSON"))?;
        Ok(Some(formula))
    }

    /// Load a cask document from the bundle, if the bundle contains it.
    fn cask_json(&self, token: &str, expected_hash: Option<&str>) -> Result<Option<Cask>> {
        let Some(info) = self.manifest.get_cask(token) else {
            return Ok(None);
        };
        let bytes = self.document(&info.json_path, expected_hash)?;
        let cask: Cask = serde_json::from_slice(&bytes)
            .with_context(|| format!("bundle cask {token} is not valid JSON"))?;
        Ok(Some(cask))
    }

    fn formula(&self, name: &str) -> Option<&PackageInfo> {
        self.manifest.get_formula(name)
    }

    /// `file://` URL and checksum for a formula's bottle on `platform`.
    fn bottle(&self, name: &str, platform: &str) -> Option<(String, String)> {
        let bottle = self.formula(name)?.bottles.get(platform)?;
        if let Err(e) = validate_relative_path(&bottle.path) {
            warn!("Skipping bottle with unsafe bundle path for {name}: {e}");
            return None;
        }
        Some((self.artifact_url(&bottle.path), bottle.sha256.clone()))
    }

    /// `file://` URL and checksum for a cask's artifact.
    fn cask_artifact(&self, token: &str) -> Option<(String, String)> {
        let artifact = self.manifest.get_cask(token)?.artifact.as_ref()?;
        if let Err(e) = validate_relative_path(&artifact.path) {
            warn!("Skipping cask artifact with unsafe bundle path for {token}: {e}");
            return None;
        }
        Some((self.artifact_url(&artifact.path), artifact.sha256.clone()))
    }

    /// Root directory of the bundle.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Number of formulas and casks in the bundle.
    pub fn counts(&self) -> (usize, usize) {
        (self.manifest.formulas.count, self.manifest.casks.count)
    }
}

/// Detect a bundle at `base_url` (a `file://` URL) and record it for the rest
/// of the process.
///
/// A directory holding an index-layout mirror also has a `manifest.json`, so
/// detection keys off the bundle shape (`stout_version` plus a `formulas` map)
/// rather than the file's presence.
pub fn detect(base_url: &str) -> Result<()> {
    if ACTIVE.get().is_some() {
        return Ok(());
    }
    let Some(bundle) = load_bundle(base_url)? else {
        return Ok(());
    };

    // Losing the race is fine: the winner stored the same bundle.
    let _ = ACTIVE.set(bundle);
    Ok(())
}

/// Read a bundle at `base_url`, if the URL points at one.
fn load_bundle(base_url: &str) -> Result<Option<MirrorBundle>> {
    let Some(root) = file_root(base_url) else {
        return Ok(None);
    };
    let manifest_path = root.join("manifest.json");
    if !manifest_path.is_file() {
        return Ok(None);
    }

    let contents = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&contents)
        .with_context(|| format!("{} is not valid JSON", manifest_path.display()))?;

    let is_bundle = value.get("stout_version").is_some() && value.get("formulas").is_some();
    if !is_bundle {
        return Ok(None);
    }

    let manifest: MirrorManifest = serde_json::from_value(value)
        .with_context(|| format!("{} is not a valid bundle manifest", manifest_path.display()))?;

    // The bundle is the only legitimate source of `file://` downloads, so
    // confine the fetch layer to its root. Without this, a `file://` URL from
    // any formula/cask metadata could copy an arbitrary readable file into the
    // cache.
    stout_fetch::allow_local_source_root(&root);

    debug!(
        "Detected mirror bundle at {} ({} formulas, {} casks)",
        root.display(),
        manifest.formulas.count,
        manifest.casks.count
    );

    Ok(Some(MirrorBundle {
        base_url: base_url.trim_end_matches('/').to_string(),
        root,
        manifest,
    }))
}

/// The bundle active for this process, if `--mirror` pointed at one.
pub fn active() -> Option<&'static MirrorBundle> {
    ACTIVE.get()
}

/// `file://` URL and checksum for a bottle available in the active bundle.
pub fn bottle(name: &str, platform: &str) -> Option<(String, String)> {
    active()?.bottle(name, platform)
}

/// `file://` URL and checksum for a cask artifact available in the active
/// bundle.
pub fn cask_artifact(token: &str) -> Option<(String, String)> {
    active()?.cask_artifact(token)
}

/// Fetch a formula from the active bundle, falling back to `sync`.
///
/// Callers treat bundle failures as index failures: a bundle that lists a
/// package but cannot deliver a verified copy of its metadata is as broken as a
/// mirror serving a bad document.
pub async fn fetch_formula(
    sync: &IndexSync,
    name: &str,
    expected_hash: Option<&str>,
) -> stout_index::Result<Formula> {
    if let Some(bundle) = active() {
        match bundle.formula_json(name, expected_hash) {
            Ok(Some(formula)) => return Ok(formula),
            Ok(None) => {}
            Err(e) => return Err(to_index_error(e)),
        }
    }
    sync.fetch_formula_cached(name, expected_hash).await
}

/// Fetch a cask from the active bundle, falling back to `sync`.
pub async fn fetch_cask(
    sync: &IndexSync,
    token: &str,
    expected_hash: Option<&str>,
) -> stout_index::Result<Cask> {
    if let Some(bundle) = active() {
        match bundle.cask_json(token, expected_hash) {
            Ok(Some(cask)) => return Ok(cask),
            Ok(None) => {}
            Err(e) => return Err(to_index_error(e)),
        }
    }
    sync.fetch_cask_cached(token, expected_hash).await
}

fn to_index_error(err: anyhow::Error) -> stout_index::Error {
    stout_index::Error::InvalidIndex(format!("{err:#}"))
}

/// Re-install the index from the active bundle, or sync it from the configured
/// index server.
///
/// Used where the CLI would otherwise refresh a stale index. A bundle refresh
/// forces the reinstall because the caller's local index is known to disagree
/// with the bundle.
pub async fn refresh_index(config: &stout_state::Config, paths: &Paths) -> Result<()> {
    if let Some(bundle) = active() {
        bundle.install_index(paths, &config.security.to_security_policy(), true)?;
        return Ok(());
    }

    super::index_sync(config, paths)?
        .sync_index(paths.index_db())
        .await?;
    Ok(())
}

/// Parse a `file://` URL into a local path.
fn file_root(base_url: &str) -> Option<PathBuf> {
    let rest = base_url.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    Some(PathBuf::from(rest))
}

fn decompress(relative: &str, compressed: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = zstd::Decoder::new(compressed)
        .with_context(|| format!("bundle file {relative} is not zstd-compressed"))?;
    let mut out = Vec::new();
    decoder
        .by_ref()
        .take(MAX_INDEX_BYTES + 1)
        .read_to_end(&mut out)
        .with_context(|| format!("failed to decompress {relative}"))?;
    if out.len() as u64 > MAX_INDEX_BYTES {
        bail!("bundle index {relative} decompresses beyond {MAX_INDEX_BYTES} bytes");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use stout_index::FormulaInfo;
    use stout_mirror::{BottleInfo, PackageInfo};
    use tempfile::tempdir;

    fn write_index(
        bundle_root: &Path,
        formula: &str,
        version: &str,
        json_hash: Option<&str>,
    ) -> Vec<u8> {
        let build_dir = bundle_root.join("formulas");
        std::fs::create_dir_all(&build_dir).unwrap();
        let build_path = build_dir.join(".index-build.db");
        {
            let mut db = Database::open(&build_path).unwrap();
            let tx = db.transaction().unwrap();
            tx.upsert_formula(&FormulaInfo {
                name: formula.to_string(),
                version: version.to_string(),
                revision: 0,
                version_scheme: 0,
                desc: None,
                homepage: None,
                license: None,
                tap: "homebrew/core".to_string(),
                deprecated: false,
                disabled: false,
                has_bottle: true,
                json_hash: json_hash.map(str::to_string),
            })
            .unwrap();
            tx.set_meta("version", "2025.01.01").unwrap();
            tx.commit().unwrap();
        }
        let raw = std::fs::read(&build_path).unwrap();
        std::fs::remove_file(&build_path).unwrap();
        zstd::encode_all(raw.as_slice(), 19).unwrap()
    }

    /// Build a minimal bundle: one formula, one bottle file, a real index.
    fn build_bundle(root: &Path) -> MirrorManifest {
        let bottle_bytes = b"fake bottle";
        let bottle_dir = root.join("formulas").join("bottles");
        std::fs::create_dir_all(&bottle_dir).unwrap();
        std::fs::write(
            bottle_dir.join("jq-1.7.arm64_sonoma.bottle.tar.gz"),
            bottle_bytes,
        )
        .unwrap();

        let json = serde_json::to_vec(&Formula {
            name: "jq".to_string(),
            version: "1.7".to_string(),
            revision: 0,
            version_scheme: 0,
            desc: None,
            homepage: None,
            license: None,
            tap: "homebrew/core".to_string(),
            urls: Default::default(),
            bottles: HashMap::new(),
            dependencies: Default::default(),
            caveats: None,
            flags: Default::default(),
        })
        .unwrap();
        let compressed = zstd::encode_all(json.as_slice(), 19).unwrap();
        let json_hash = stout_util::sha256_bytes(&compressed);
        let json_dir = root.join("formulas").join("data").join("j");
        std::fs::create_dir_all(&json_dir).unwrap();
        std::fs::write(json_dir.join("jq.json.zst"), &compressed).unwrap();

        let index = write_index(root, "jq", "1.7", Some(&json_hash));
        std::fs::write(root.join("formulas/index.db.zst"), &index).unwrap();

        let mut manifest = MirrorManifest::new();
        manifest.platforms = vec!["arm64_sonoma".to_string()];
        manifest.add_checksum(
            "formulas/index.db.zst",
            &stout_index::compute_sha256(&index),
        );
        manifest.add_formula(
            "jq",
            PackageInfo {
                version: "1.7".to_string(),
                revision: 0,
                version_scheme: 0,
                json_path: "formulas/data/j/jq.json.zst".to_string(),
                bottles: HashMap::from([(
                    "arm64_sonoma".to_string(),
                    BottleInfo {
                        path: "formulas/bottles/jq-1.7.arm64_sonoma.bottle.tar.gz".to_string(),
                        sha256: stout_index::compute_sha256(bottle_bytes),
                        size: bottle_bytes.len() as u64,
                    },
                )]),
            },
        );
        manifest.save(&root.join("manifest.json")).unwrap();
        manifest
    }

    fn permissive() -> SecurityPolicy {
        SecurityPolicy {
            require_signature: false,
            max_signature_age: 0,
            additional_keys: Vec::new(),
            allow_unsigned: true,
        }
    }

    #[test]
    fn detects_bundle_and_resolves_bottles() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("bundle");
        std::fs::create_dir_all(&root).unwrap();
        build_bundle(&root);

        let url = format!("file://{}", root.display());
        let bundle = load_bundle(&url).unwrap().expect("bundle detected");

        let (bottle_url, sha) = bundle.bottle("jq", "arm64_sonoma").unwrap();
        assert_eq!(
            bottle_url,
            format!(
                "file://{}/formulas/bottles/jq-1.7.arm64_sonoma.bottle.tar.gz",
                root.display()
            )
        );
        assert_eq!(sha.len(), 64);
        assert!(bundle.bottle("jq", "x86_64_linux").is_none());
        assert!(bundle.bottle("absent", "arm64_sonoma").is_none());
    }

    #[test]
    fn serves_a_verified_formula_document() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("bundle");
        std::fs::create_dir_all(&root).unwrap();
        build_bundle(&root);

        let bundle = load_bundle(&format!("file://{}", root.display()))
            .unwrap()
            .unwrap();
        let compressed = std::fs::read(root.join("formulas/data/j/jq.json.zst")).unwrap();
        let hash = stout_util::sha256_bytes(&compressed);

        let formula = bundle.formula_json("jq", Some(&hash)).unwrap().unwrap();
        assert_eq!(formula.version, "1.7");

        // An unhashed read still works; a wrong hash is a hard error.
        assert!(bundle.formula_json("jq", None).unwrap().is_some());
        assert!(bundle.formula_json("jq", Some(&"00".repeat(32))).is_err());
        assert!(bundle.formula_json("absent", None).unwrap().is_none());
    }

    #[test]
    fn rejects_a_tampered_formula_document() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("bundle");
        std::fs::create_dir_all(&root).unwrap();
        build_bundle(&root);

        let compressed = std::fs::read(root.join("formulas/data/j/jq.json.zst")).unwrap();
        let hash = stout_util::sha256_bytes(&compressed);

        // Replace the document with a differently-versioned one. The signed
        // index hash must still catch it.
        let tampered = serde_json::to_vec(&Formula {
            name: "jq".to_string(),
            version: "9.9".to_string(),
            revision: 0,
            version_scheme: 0,
            desc: None,
            homepage: None,
            license: None,
            tap: "homebrew/core".to_string(),
            urls: Default::default(),
            bottles: HashMap::new(),
            dependencies: Default::default(),
            caveats: None,
            flags: Default::default(),
        })
        .unwrap();
        std::fs::write(
            root.join("formulas/data/j/jq.json.zst"),
            zstd::encode_all(tampered.as_slice(), 19).unwrap(),
        )
        .unwrap();

        let bundle = load_bundle(&format!("file://{}", root.display()))
            .unwrap()
            .unwrap();
        assert!(bundle.formula_json("jq", Some(&hash)).is_err());
    }

    #[test]
    fn ignores_an_index_layout_mirror() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("index-mirror");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("manifest.json"),
            r#"{"version":"2025.01.01","created_at":"x","index_sha256":"abc"}"#,
        )
        .unwrap();

        let url = format!("file://{}", root.display());
        assert!(load_bundle(&url).unwrap().is_none());
    }

    #[test]
    fn ignores_non_file_mirrors_and_missing_manifest() {
        assert!(load_bundle("https://example.com/stout-index")
            .unwrap()
            .is_none());

        let tmp = tempdir().unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(load_bundle(&format!("file://{}", empty.display()))
            .unwrap()
            .is_none());
    }

    #[test]
    fn installs_the_bundle_index() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("bundle");
        std::fs::create_dir_all(&root).unwrap();
        build_bundle(&root);

        let paths = Paths::new(tmp.path().join("state"), tmp.path().join("prefix"));
        std::fs::create_dir_all(&paths.stout_dir).unwrap();

        let bundle = load_bundle(&format!("file://{}", root.display()))
            .unwrap()
            .unwrap();
        bundle.install_index(&paths, &permissive(), false).unwrap();

        let db = Database::open(paths.index_db()).unwrap();
        assert!(db.is_initialized().unwrap());
        assert_eq!(db.get_formula("jq").unwrap().unwrap().version, "1.7");
    }

    #[test]
    fn rejects_a_tampered_bundle_index() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("bundle");
        std::fs::create_dir_all(&root).unwrap();
        build_bundle(&root);

        let index_path = root.join("formulas/index.db.zst");
        std::fs::write(&index_path, b"not the index").unwrap();

        let paths = Paths::new(tmp.path().join("state"), tmp.path().join("prefix"));
        std::fs::create_dir_all(&paths.stout_dir).unwrap();

        let bundle = load_bundle(&format!("file://{}", root.display()))
            .unwrap()
            .unwrap();
        let err = bundle
            .install_index(&paths, &permissive(), false)
            .unwrap_err();

        assert!(
            format!("{err:#}").contains("checksum") || format!("{err:#}").contains("sha256"),
            "unexpected error: {err:#}"
        );
        assert!(!paths.index_db().exists());
    }

    #[test]
    fn unsigned_bundle_is_refused_when_signatures_are_required() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("bundle");
        std::fs::create_dir_all(&root).unwrap();
        build_bundle(&root);

        let paths = Paths::new(tmp.path().join("state"), tmp.path().join("prefix"));
        std::fs::create_dir_all(&paths.stout_dir).unwrap();

        let bundle = load_bundle(&format!("file://{}", root.display()))
            .unwrap()
            .unwrap();
        let strict = SecurityPolicy {
            require_signature: true,
            ..permissive()
        };

        let err = bundle.install_index(&paths, &strict, false).unwrap_err();
        assert!(
            format!("{err:#}").contains("no verifiable signature"),
            "unexpected error: {err:#}"
        );
        assert!(!paths.index_db().exists());
    }

    #[test]
    fn refuses_bottle_paths_outside_the_bundle() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("bundle");
        std::fs::create_dir_all(&root).unwrap();
        let mut manifest = build_bundle(&root);

        manifest.add_formula(
            "evil",
            PackageInfo {
                version: "1.0".to_string(),
                revision: 0,
                version_scheme: 0,
                json_path: "formulas/data/e/evil.json.zst".to_string(),
                bottles: HashMap::from([(
                    "arm64_sonoma".to_string(),
                    BottleInfo {
                        path: "../../etc/passwd".to_string(),
                        sha256: "00".repeat(32),
                        size: 1,
                    },
                )]),
            },
        );
        manifest.save(&root.join("manifest.json")).unwrap();

        let bundle = load_bundle(&format!("file://{}", root.display()))
            .unwrap()
            .unwrap();
        assert!(bundle.bottle("evil", "arm64_sonoma").is_none());
    }
}
