//! User configuration

use crate::error::Result;
use crate::paths::Paths;
use serde::{Deserialize, Serialize};

/// User configuration
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub index: IndexConfig,
    #[serde(default)]
    pub install: InstallConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub security: SecurityConfig,
    #[serde(default)]
    pub sync: SyncConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexConfig {
    /// Base URL for stout-index repository
    #[serde(default = "default_base_url")]
    pub base_url: String,
    /// Automatically update index
    #[serde(default = "default_true")]
    pub auto_update: bool,
    /// Update interval in seconds
    #[serde(default = "default_update_interval")]
    pub update_interval: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallConfig {
    /// Homebrew Cellar path
    #[serde(default = "default_cellar")]
    pub cellar: String,
    /// Homebrew prefix path
    #[serde(default = "default_prefix")]
    pub prefix: String,
    /// Number of parallel downloads
    #[serde(default = "default_parallel")]
    pub parallel_downloads: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityConfig {
    /// Require valid Ed25519 signatures on index updates.
    ///
    /// Defaults to `false` until the upstream index server publishes signed
    /// manifests; flip this (and `allow_unsigned`) once it does.
    #[serde(default = "default_require_signature")]
    pub require_signature: bool,
    /// Allow unsigned indexes (for development/testing).
    ///
    /// Defaults to `true` for the same reason as `require_signature`.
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

fn default_update_interval() -> u64 {
    1800 // 30 minutes
}

fn default_cellar() -> String {
    format!("{}/Cellar", default_prefix())
}

fn default_prefix() -> String {
    crate::detect_homebrew_prefix()
        .to_string_lossy()
        .into_owned()
}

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
    // TODO: Enable signature requirement once index server implements signing
    false
}

fn default_allow_unsigned() -> bool {
    // TODO: Set to false once index server implements signing
    true
}

fn default_max_signature_age() -> u64 {
    604800 // 7 days
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            base_url: default_base_url(),
            auto_update: default_true(),
            update_interval: default_update_interval(),
        }
    }
}

impl Default for InstallConfig {
    fn default() -> Self {
        Self {
            cellar: default_cellar(),
            prefix: default_prefix(),
            parallel_downloads: default_parallel(),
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
    /// Convert to stout-index SecurityPolicy
    pub fn to_security_policy(&self) -> stout_index::SecurityPolicy {
        stout_index::SecurityPolicy {
            require_signature: self.require_signature,
            max_signature_age: self.max_signature_age,
            additional_keys: self.additional_trusted_keys.clone(),
            allow_unsigned: self.allow_unsigned,
        }
    }
}

impl Config {
    /// Load config from file, or return defaults if not found
    pub fn load(paths: &Paths) -> Result<Self> {
        let config_path = paths.config_file();

        if config_path.exists() {
            let contents = std::fs::read_to_string(&config_path)?;
            let config: Config = toml::from_str(&contents)?;
            Ok(config)
        } else {
            Ok(Self::default())
        }
    }

    /// Save config to file.
    ///
    /// Acquires the state lock for the duration of the write only. Use
    /// [`Config::update`] for an atomic read-modify-write.
    pub fn save(&self, paths: &Paths) -> Result<()> {
        crate::io::with_state_lock(paths.config_file(), |lock| self.save_locked(paths, lock))
    }

    /// Write the config without acquiring the lock (the caller must hold it).
    fn save_unlocked(&self, paths: &Paths) -> Result<()> {
        let contents = toml::to_string_pretty(self)?;
        crate::io::write_atomic(paths.config_file(), contents)
    }

    /// Load the config while holding the state lock, returning the guard
    /// alongside the loaded data.
    ///
    /// Keep the returned [`StateLock`](crate::io::StateLock) alive for the whole
    /// read-modify-write and finish with [`save_locked`](Self::save_locked).
    pub fn load_locked(paths: &Paths) -> Result<(crate::io::StateLock, Self)> {
        let lock = crate::io::StateLock::acquire(paths.config_file())?;
        let state = Self::load(paths)?;
        Ok((lock, state))
    }

    /// Persist the config without re-acquiring the lock.
    ///
    /// `_lock` must be the guard returned by [`load_locked`](Self::load_locked)
    /// for the same paths.
    pub fn save_locked(&self, paths: &Paths, _lock: &crate::io::StateLock) -> Result<()> {
        self.save_unlocked(paths)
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
        Self::update_with(paths, |state| {
            f(state);
            Ok(())
        })
        .map(|(state, ())| state)
    }

    /// Fallible variant of [`update`](Self::update): the closure may fail (and
    /// return a value), in which case nothing is written and the error is
    /// propagated.
    pub fn update_with<F, T>(paths: &Paths, f: F) -> Result<(Self, T)>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        crate::io::with_state_lock(paths.config_file(), |lock| {
            let mut state = Self::load(paths)?;
            let out = f(&mut state)?;
            state.save_locked(paths, lock)?;
            Ok((state, out))
        })
    }

    /// Async counterpart of [`load_locked`](Self::load_locked).
    pub async fn load_locked_async(paths: &Paths) -> Result<(crate::io::StateLock, Self)> {
        let lock = crate::io::StateLock::acquire_async(paths.config_file()).await?;
        let state = Self::load(paths)?;
        Ok((lock, state))
    }

    /// Async counterpart of [`update`](Self::update).
    pub async fn update_async<F>(paths: &Paths, f: F) -> Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        Self::update_with_async(paths, |state| {
            f(state);
            Ok(())
        })
        .await
        .map(|(state, ())| state)
    }

    /// Async counterpart of [`update_with`](Self::update_with).
    pub async fn update_with_async<F, T>(paths: &Paths, f: F) -> Result<(Self, T)>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        crate::io::with_state_lock_async(paths.config_file(), |lock| {
            let mut state = Self::load(paths)?;
            let out = f(&mut state)?;
            state.save_locked(paths, lock)?;
            Ok((state, out))
        })
        .await
    }
}
