//! User configuration

use crate::error::{Error, Result};
use crate::paths::Paths;
use serde::{Deserialize, Serialize};

/// User configuration
///
/// This file is read-only at runtime: stout never writes it. Users edit it by
/// hand (or generate it with a configuration management tool).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub index: IndexConfig,
    #[serde(default)]
    pub install: InstallConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub analytics: AnalyticsConfig,
    #[serde(default)]
    pub security: SecurityConfig,
    #[serde(default)]
    pub sync: SyncConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexConfig {
    /// Base URL for stout-index repository
    #[serde(default = "default_base_url")]
    pub base_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallConfig {
    /// Number of parallel downloads.
    ///
    /// Auto-tuned from the CPU count unless overridden. Kept well below
    /// unbounded parallelism so disk and memory use stay predictable.
    #[serde(default = "default_download_parallel")]
    pub parallel_downloads: u32,
    /// Number of casks installed concurrently (transfers and artifact installs)
    #[serde(default = "default_parallel")]
    pub parallel_installs: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    /// Maximum cache size
    #[serde(default = "default_max_size")]
    pub max_size: String,
    /// Formula cache TTL in seconds
    #[serde(default = "default_formula_ttl")]
    pub formula_ttl: u64,
    /// Download cache TTL in seconds
    #[serde(default = "default_download_ttl")]
    pub download_ttl: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyticsConfig {
    /// Enable anonymous usage analytics (opt-in)
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityConfig {
    /// Require valid Ed25519 signatures on index updates.
    ///
    /// Defaults to `false` until the published index is signed, so a stock
    /// install can still sync. Verification never depends on the build
    /// profile: enabling this setting (or `allow_unsigned = false`) is what
    /// turns strict mode on.
    #[serde(default = "default_require_signature")]
    pub require_signature: bool,
    /// Allow unsigned indexes (for development/testing).
    ///
    /// This also permits non-HTTPS index URLs, so it must stay off outside
    /// development. Defaults to `true` until the published index is signed.
    #[serde(default = "default_allow_unsigned")]
    pub allow_unsigned: bool,
    /// Maximum age of signature in seconds before rejecting
    /// Default: 7 days (604800 seconds)
    #[serde(default = "default_max_signature_age")]
    pub max_signature_age: u64,
    /// Additional trusted public keys (hex-encoded Ed25519 public keys)
    /// The default stout-index key is always trusted
    #[serde(default)]
    pub additional_trusted_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncConfig {
    /// Run full Cellar sync after `stout update`
    #[serde(default = "default_true")]
    pub sync_on_update: bool,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            sync_on_update: true,
        }
    }
}

// Defaults
fn default_base_url() -> String {
    "https://raw.githubusercontent.com/neul-labs/stout-index/main".to_string()
}

fn default_true() -> bool {
    true
}

/// Maximum auto-tuned download concurrency.
const MAX_AUTO_DOWNLOAD_PARALLEL: u32 = 16;

/// Default download concurrency: `2 × CPU cores`, clamped to `[4, 16]`.
///
/// Measured on a 10-core arm64 host downloading 11 small core bottles from
/// ghcr.io (cold cache, two runs each): 4 workers took 1.88 s, 8 took 0.91 s,
/// and 20 took 0.65 s. Sixteen keeps most of the gain while bounding socket
/// and memory use on many-core hosts; the floor of four never regresses a
/// low-core machine compared with the old fixed default.
fn default_download_parallel() -> u32 {
    let cores = std::thread::available_parallelism()
        .map(|parallelism| parallelism.get() as u32)
        .unwrap_or(2);
    cores.saturating_mul(2).clamp(4, MAX_AUTO_DOWNLOAD_PARALLEL)
}

/// Fixed default for concurrency that has not been benchmarked.
fn default_parallel() -> u32 {
    4
}

fn default_max_size() -> String {
    "2GB".to_string()
}

fn default_formula_ttl() -> u64 {
    86400 // 1 day
}

fn default_download_ttl() -> u64 {
    604800 // 7 days
}

fn default_require_signature() -> bool {
    // TODO: Enable signature requirement once the index server implements
    // signing. Flipping this before then makes every `stout update`/`install`
    // fail with `SignatureMissing` against the published index.
    false
}

fn default_allow_unsigned() -> bool {
    // TODO: Set to false once the index server implements signing.
    true
}

/// Whether the explicit development escape hatch is enabled.
///
/// `STOUT_ALLOW_UNSIGNED=1` (or `true`/`yes`/`on`) forces unsigned index mode,
/// overriding the configuration file. It is intentionally spelled out rather
/// than inferred from the build profile so a shipped debug binary stays
/// secure.
fn allow_unsigned_from_env() -> bool {
    std::env::var("STOUT_ALLOW_UNSIGNED")
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}

fn default_max_signature_age() -> u64 {
    604800 // 7 days
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            base_url: default_base_url(),
        }
    }
}

impl Default for InstallConfig {
    fn default() -> Self {
        Self {
            parallel_downloads: default_download_parallel(),
            parallel_installs: default_parallel(),
        }
    }
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_size: default_max_size(),
            formula_ttl: default_formula_ttl(),
            download_ttl: default_download_ttl(),
        }
    }
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            require_signature: default_require_signature(),
            allow_unsigned: default_allow_unsigned(),
            max_signature_age: default_max_signature_age(),
            additional_trusted_keys: vec![],
        }
    }
}

impl SecurityConfig {
    /// Convert to stout-index SecurityPolicy.
    ///
    /// `STOUT_ALLOW_UNSIGNED=1` is an explicit development escape hatch that
    /// forces permissive mode regardless of the configuration file. Signatures
    /// are never disabled implicitly (for example by a debug build).
    pub fn to_security_policy(&self) -> stout_index::SecurityPolicy {
        let mut policy = stout_index::SecurityPolicy {
            require_signature: self.require_signature,
            max_signature_age: self.max_signature_age,
            additional_keys: self.additional_trusted_keys.clone(),
            allow_unsigned: self.allow_unsigned,
        };
        if allow_unsigned_from_env() {
            policy.require_signature = false;
            policy.allow_unsigned = true;
        }
        policy
    }
}

impl crate::state_file::StateData for Config {
    type Context = ();

    fn validate(&self) -> Result<()> {
        Config::validate(self)
    }
}

impl Config {
    fn file(paths: &Paths) -> crate::state_file::StateFile<Self> {
        crate::state_file::StateFile::new(
            paths.config_file(),
            crate::state_file::Format::Toml,
            crate::state_file::Privacy::Private,
        )
    }

    /// Load config from file, or return defaults if not found
    pub fn load(paths: &Paths) -> Result<Self> {
        Self::file(paths).load(&())
    }

    /// Reject values that would break at runtime.
    ///
    /// A concurrency of zero builds a zero-permit semaphore, so every command
    /// that downloads anything would wait forever with no error message.
    fn validate(&self) -> Result<()> {
        for (name, value) in [
            (
                "install.parallel_downloads",
                self.install.parallel_downloads,
            ),
            ("install.parallel_installs", self.install.parallel_installs),
        ] {
            if value == 0 {
                return Err(Error::InvalidConfig(format!("{name} must be at least 1")));
            }
        }
        Ok(())
    }

    /// Save config to file.
    ///
    /// Acquires the state lock for the duration of the write only. Use
    /// [`Config::update`] for an atomic read-modify-write.
    pub fn save(&self, paths: &Paths) -> Result<()> {
        Self::file(paths).save(self, &())
    }

    /// Load the config while holding the state lock, returning the guard
    /// alongside the loaded data.
    ///
    /// Keep the returned [`StateLock`](crate::io::StateLock) alive for the whole
    /// read-modify-write and finish with [`save_locked`](Self::save_locked).
    pub fn load_locked(paths: &Paths) -> Result<(crate::io::StateLock, Self)> {
        Self::file(paths).load_locked(&())
    }

    /// Persist the config without re-acquiring the lock.
    ///
    /// `_lock` must be the guard returned by [`load_locked`](Self::load_locked)
    /// for the same paths.
    pub fn save_locked(&self, paths: &Paths, lock: &crate::io::StateLock) -> Result<()> {
        Self::file(paths).save_locked(self, lock, &())
    }

    /// Atomically load, mutate and save the config while holding the state lock
    /// for the entire sequence.
    ///
    /// A missing config file loads as [`Config::default()`], so this also
    /// creates the file.
    pub fn update<F>(paths: &Paths, f: F) -> Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        Self::file(paths).update(&(), f)
    }

    /// Fallible variant of [`update`](Self::update): the closure may fail (and
    /// return a value), in which case nothing is written and the error is
    /// propagated.
    pub fn update_with<F, T>(paths: &Paths, f: F) -> Result<(Self, T)>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        Self::file(paths).update_with(&(), f)
    }

    /// Async counterpart of [`load_locked`](Self::load_locked).
    pub async fn load_locked_async(paths: &Paths) -> Result<(crate::io::StateLock, Self)> {
        Self::file(paths).load_locked_async(&()).await
    }

    /// Async counterpart of [`update`](Self::update).
    pub async fn update_async<F>(paths: &Paths, f: F) -> Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        Self::file(paths).update_async(&(), f).await
    }

    /// Async counterpart of [`update_with`](Self::update_with).
    pub async fn update_with_async<F, T>(paths: &Paths, f: F) -> Result<(Self, T)>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        Self::file(paths).update_with_async(&(), f).await
    }
}

/// Keys this build recognizes, per (dotted) table path. The empty path is the
/// root table.
const KNOWN_KEYS: &[(&str, &[&str])] = &[
    (
        "",
        &["index", "install", "cache", "analytics", "security", "sync"],
    ),
    ("analytics", &["enabled"]),
    ("index", &["base_url"]),
    ("install", &["parallel_downloads", "parallel_installs"]),
    ("cache", &["max_size", "formula_ttl", "download_ttl"]),
    (
        "security",
        &[
            "require_signature",
            "allow_unsigned",
            "max_signature_age",
            "additional_trusted_keys",
        ],
    ),
    ("sync", &["sync_on_update"]),
];

/// Keys present in the config file that this build does not recognize.
///
/// [`Config::load`] ignores unknown keys, so a typo — or a setting removed in a
/// newer release — silently does nothing. `stout doctor` reports these dotted
/// paths instead of leaving the user to guess why their setting has no effect.
pub fn unknown_keys(paths: &Paths) -> Result<Vec<String>> {
    let path = paths.config_file();
    if !path.exists() {
        return Ok(Vec::new());
    }

    let contents = std::fs::read_to_string(&path)?;
    let value: toml::Value = toml::from_str(&contents)?;

    let mut unknown = Vec::new();
    collect_unknown("", &value, &mut unknown);
    Ok(unknown)
}

fn collect_unknown(prefix: &str, value: &toml::Value, out: &mut Vec<String>) {
    let Some(table) = value.as_table() else {
        return;
    };
    let known = KNOWN_KEYS
        .iter()
        .find(|(name, _)| *name == prefix)
        .map(|(_, keys)| *keys);

    for (key, child) in table {
        let dotted = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };

        let recognized = known.is_some_and(|keys| keys.contains(&key.as_str()));
        match (recognized, child.is_table()) {
            // A recognized table: keep checking its own children.
            (true, true) => collect_unknown(&dotted, child, out),
            // An unknown table: report its leaves so the message names what is
            // actually being ignored, not just the table.
            (false, true) => {
                let before = out.len();
                collect_unknown(&dotted, child, out);
                if out.len() == before {
                    out.push(dotted);
                }
            }
            (true, false) | (false, false) => {
                if !recognized {
                    out.push(dotted);
                }
            }
        }
    }
}
