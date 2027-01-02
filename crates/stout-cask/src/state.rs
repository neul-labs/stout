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
}

/// Collection of installed casks
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct InstalledCasks {
    #[serde(default)]
    pub casks: HashMap<String, InstalledCask>,
}

impl stout_state::StateData for InstalledCasks {
    type Context = ();
}

fn state_error(err: stout_state::Error) -> Error {
    Error::State(format!("Failed to access casks file: {err}"))
}

impl InstalledCasks {
    fn file(path: &Path) -> stout_state::StateFile<Self> {
        stout_state::StateFile::new(
            path.to_path_buf(),
            stout_state::Format::Json,
            stout_state::Privacy::Shared,
        )
    }

    /// Load installed casks from file
    pub fn load(path: &Path) -> Result<Self> {
        Self::file(path).load(&()).map_err(state_error)
    }

    /// Save installed casks to file.
    ///
    /// Writes atomically through [`stout_state::write_atomic`] while holding
    /// the state lock for the duration of the write.
    pub fn save(&self, path: &Path) -> Result<()> {
        Self::file(path).save(self, &()).map_err(state_error)
    }

    /// Atomically load, mutate and save the cask state while holding the state
    /// lock for the whole cycle.
    pub fn update<F>(path: &Path, f: F) -> Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        Self::file(path).update(&(), f).map_err(state_error)
    }

    /// Fallible [`update`](Self::update); nothing is written when `f` fails.
    pub fn update_with<F, T>(path: &Path, f: F) -> Result<(Self, T)>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        Self::file(path)
            .update_with(&(), |state| {
                f(state).map_err(|e| stout_state::Error::State(e.to_string()))
            })
            .map_err(state_error)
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

/// Simple timestamp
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

    #[test]
    fn save_is_atomic_locked_and_update_round_trips() {
        let dir =
            std::env::temp_dir().join(format!("stout-cask-state-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("casks.json");

        let mut casks = InstalledCasks::default();
        casks.add(
            "iterm2",
            InstalledCask {
                version: "3.5".to_string(),
                installed_at: "2026-01-01T00:00:00Z".to_string(),
                artifact_path: std::path::PathBuf::from("/Applications/iTerm.app"),
                auto_updates: false,
                artifacts: Vec::new(),
            },
        );
        casks.save(&path).unwrap();
        assert!(InstalledCasks::load(&path).unwrap().is_installed("iterm2"));

        // The write lock must be released once `save` returns.
        let lock =
            stout_state::StateLock::acquire_timeout(&path, std::time::Duration::from_millis(100));
        assert!(lock.is_ok());
        drop(lock);

        InstalledCasks::update(&path, |casks| {
            casks.remove("iterm2");
        })
        .unwrap();
        assert!(!InstalledCasks::load(&path).unwrap().is_installed("iterm2"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
