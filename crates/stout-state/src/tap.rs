//! Tap management for custom formula repositories

use crate::error::Result;
use crate::paths::Paths;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A tap (custom formula repository)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tap {
    /// Tap name (e.g., "user/repo")
    pub name: String,
    /// Base URL for the tap's index
    pub url: String,
    /// Whether this tap is pinned (prevents updates)
    #[serde(default)]
    pub pinned: bool,
}

/// Manages installed taps
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TapManager {
    #[serde(default)]
    taps: HashMap<String, Tap>,
}

impl Default for TapManager {
    fn default() -> Self {
        let mut taps = HashMap::new();

        // Default tap is the stout-index
        taps.insert(
            "neul-labs/stout-index".to_string(),
            Tap {
                name: "neul-labs/stout-index".to_string(),
                url: "https://raw.githubusercontent.com/neul-labs/stout-index/main".to_string(),
                pinned: false,
            },
        );

        Self { taps }
    }
}

impl TapManager {
    /// Path of the taps state file (`taps.toml` inside the stout dir).
    fn state_file(paths: &Paths) -> std::path::PathBuf {
        paths.stout_dir.join("taps.toml")
    }

    /// Load taps from file
    pub fn load(paths: &Paths) -> Result<Self> {
        let taps_file = Self::state_file(paths);

        if taps_file.exists() {
            let contents = std::fs::read_to_string(&taps_file)?;
            let manager: TapManager = toml::from_str(&contents)?;
            Ok(manager)
        } else {
            Ok(Self::default())
        }
    }

    /// Save taps to file.
    ///
    /// Acquires the state lock for the duration of the write only. Use
    /// [`TapManager::update`] for an atomic read-modify-write.
    pub fn save(&self, paths: &Paths) -> Result<()> {
        crate::io::with_state_lock(Self::state_file(paths), |lock| {
            self.save_locked(paths, lock)
        })
    }

    /// Write the taps without acquiring the lock (the caller must hold it).
    fn save_unlocked(&self, paths: &Paths) -> Result<()> {
        let contents = toml::to_string_pretty(self)?;
        crate::io::write_atomic_private(Self::state_file(paths), contents)
    }

    /// Load the taps while holding the state lock, returning the guard
    /// alongside the loaded data.
    ///
    /// Keep the returned [`StateLock`](crate::io::StateLock) alive for the whole
    /// read-modify-write and finish with [`save_locked`](Self::save_locked).
    pub fn load_locked(paths: &Paths) -> Result<(crate::io::StateLock, Self)> {
        let lock = crate::io::StateLock::acquire(Self::state_file(paths))?;
        let state = Self::load(paths)?;
        Ok((lock, state))
    }

    /// Persist the taps without re-acquiring the lock.
    ///
    /// `_lock` must be the guard returned by [`load_locked`](Self::load_locked)
    /// for the same paths.
    pub fn save_locked(&self, paths: &Paths, lock: &crate::io::StateLock) -> Result<()> {
        lock.ensure_guards(Self::state_file(paths))?;
        self.save_unlocked(paths)
    }

    /// Atomically load, mutate and save the taps while holding the state lock
    /// for the entire sequence.
    ///
    /// A missing `taps.toml` loads as [`TapManager::default()`] (which contains
    /// the core tap), so this also creates the file.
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
        crate::io::with_state_lock(Self::state_file(paths), |lock| {
            let mut state = Self::load(paths)?;
            let out = f(&mut state)?;
            state.save_locked(paths, lock)?;
            Ok((state, out))
        })
    }

    /// Async counterpart of [`load_locked`](Self::load_locked).
    pub async fn load_locked_async(paths: &Paths) -> Result<(crate::io::StateLock, Self)> {
        let lock = crate::io::StateLock::acquire_async(Self::state_file(paths)).await?;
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
        crate::io::with_state_lock_async(Self::state_file(paths), |lock| {
            let mut state = Self::load(paths)?;
            let out = f(&mut state)?;
            state.save_locked(paths, lock)?;
            Ok((state, out))
        })
        .await
    }

    /// Add a tap
    pub fn add(&mut self, tap: Tap) {
        self.taps.insert(tap.name.clone(), tap);
    }

    /// Remove a tap
    pub fn remove(&mut self, name: &str) {
        self.taps.remove(name);
    }

    /// Get a tap by name
    pub fn get(&self, name: &str) -> Option<&Tap> {
        self.taps.get(name)
    }

    /// List all taps
    pub fn list(&self) -> Vec<&Tap> {
        let mut taps: Vec<_> = self.taps.values().collect();
        taps.sort_by(|a, b| a.name.cmp(&b.name));
        taps
    }

    /// Get all tap URLs
    pub fn urls(&self) -> Vec<(&str, &str)> {
        self.taps
            .iter()
            .map(|(name, tap)| (name.as_str(), tap.url.as_str()))
            .collect()
    }

    /// Check if a tap exists
    pub fn contains(&self, name: &str) -> bool {
        self.taps.contains_key(name)
    }

    /// Pin a tap (prevent updates)
    pub fn pin(&mut self, name: &str) -> bool {
        if let Some(tap) = self.taps.get_mut(name) {
            tap.pinned = true;
            true
        } else {
            false
        }
    }

    /// Unpin a tap
    pub fn unpin(&mut self, name: &str) -> bool {
        if let Some(tap) = self.taps.get_mut(name) {
            tap.pinned = false;
            true
        } else {
            false
        }
    }
}
