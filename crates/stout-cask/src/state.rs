//! Installed cask state tracking

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Information about an installed cask
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledCask {
    pub version: String,
    pub installed_at: String,
    pub artifact_path: PathBuf,
    #[serde(default)]
    pub auto_updates: bool,
    #[serde(default)]
    pub artifacts: Vec<InstalledArtifact>,
}

/// An artifact that was installed
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledArtifact {
    pub artifact_type: String,
    pub source: String,
    pub installed_path: PathBuf,
    /// True when the path already existed and was left untouched (no `--force`).
    /// Such paths must never be removed on uninstall: stout did not create them.
    #[serde(default)]
    pub preexisting: bool,
}

/// Collection of installed casks
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct InstalledCasks {
    #[serde(default)]
    pub casks: HashMap<String, InstalledCask>,
}

impl InstalledCasks {
    /// Load installed casks from file
    pub fn load(path: &Path) -> Result<Self> {
        if path.exists() {
            let contents = std::fs::read_to_string(path)
                .map_err(|e| Error::State(format!("Failed to read casks file: {}", e)))?;
            let casks: InstalledCasks = serde_json::from_str(&contents)
                .map_err(|e| Error::State(format!("Failed to parse casks file: {}", e)))?;
            Ok(casks)
        } else {
            Ok(Self::default())
        }
    }

    /// Save installed casks to file.
    ///
    /// Writers are serialised with a [`stout_state::StateLock`] and the file is
    /// replaced atomically via [`stout_state::write_atomic`], so concurrent
    /// `stout` processes cannot interleave writes or observe a partial file.
    pub fn save(&self, path: &Path) -> Result<()> {
        let _lock = stout_state::StateLock::acquire(path)
            .map_err(|e| Error::State(format!("Failed to lock casks file: {}", e)))?;
        self.save_unlocked(path)
    }

    /// Write without acquiring the lock (the caller must hold it).
    fn save_unlocked(&self, path: &Path) -> Result<()> {
        let contents = serde_json::to_string_pretty(self)
            .map_err(|e| Error::State(format!("Failed to serialize casks: {}", e)))?;
        stout_state::write_atomic(path, contents)
            .map_err(|e| Error::State(format!("Failed to write casks file: {}", e)))?;
        Ok(())
    }

    /// Atomically load, mutate and save the cask state while holding the state
    /// lock for the whole read-modify-write cycle.
    pub fn update<F>(path: &Path, f: F) -> Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        let lock = stout_state::StateLock::acquire(path)
            .map_err(|e| Error::State(format!("Failed to lock casks file: {}", e)))?;
        let mut state = Self::load(path)?;
        f(&mut state);
        state.save_unlocked(path)?;
        drop(lock);
        Ok(state)
    }

    /// Add an installed cask
    pub fn add(&mut self, token: &str, cask: InstalledCask) {
        self.casks.insert(token.to_string(), cask);
    }

    /// Remove an installed cask
    pub fn remove(&mut self, token: &str) -> Option<InstalledCask> {
        self.casks.remove(token)
    }

    /// Get an installed cask
    pub fn get(&self, token: &str) -> Option<&InstalledCask> {
        self.casks.get(token)
    }

    /// Get a mutable reference to an installed cask
    pub fn get_mut(&mut self, token: &str) -> Option<&mut InstalledCask> {
        self.casks.get_mut(token)
    }

    /// Check if a cask is installed
    pub fn is_installed(&self, token: &str) -> bool {
        self.casks.contains_key(token)
    }

    /// Get all installed cask tokens
    pub fn tokens(&self) -> impl Iterator<Item = &String> {
        self.casks.keys()
    }

    /// Get count of installed casks
    pub fn count(&self) -> usize {
        self.casks.len()
    }

    /// Iterate over all installed casks
    pub fn iter(&self) -> impl Iterator<Item = (&String, &InstalledCask)> {
        self.casks.iter()
    }
}

/// Current UTC timestamp in RFC 3339 form (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn now_timestamp() -> String {
    stout_state::timestamp::now_utc()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_timestamp_is_iso8601_utc() {
        let now = now_timestamp();
        assert!(stout_state::timestamp::is_iso8601_utc(&now), "{now}");
    }
}
