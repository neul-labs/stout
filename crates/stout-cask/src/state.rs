//! Installed cask state tracking

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use stout_state::{caskroom, Paths};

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
    /// Path of the cache/overlay file inside the stout state directory.
    fn state_file(paths: &Paths) -> PathBuf {
        paths.stout_dir.join("casks.json")
    }

    /// Load the cache/overlay file without consulting the Caskroom.
    pub fn load_file(path: &Path) -> Result<Self> {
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

    /// Load installed casks, reconciling with the Caskroom.
    ///
    /// The Caskroom is the source of truth: every `<prefix>/Caskroom/<token>`
    /// is read, preferring the per-version `stout-install.json` metadata
    /// written at install time. `casks.json` is a cache and a migration
    /// fallback for entries created before metadata was recorded. Entries
    /// whose Caskroom directory has disappeared are dropped.
    pub fn load(paths: &Paths) -> Result<Self> {
        let mut casks = Self::load_file(&Self::state_file(paths))?;
        casks.reconcile_with_caskroom(paths);
        Ok(casks)
    }

    fn reconcile_with_caskroom(&mut self, paths: &Paths) {
        if !caskroom::caskroom_path(&paths.prefix).is_dir() {
            return;
        }

        let entries = match caskroom::scan_caskroom(&paths.prefix) {
            Ok(entries) => entries,
            Err(err) => {
                tracing::debug!("skipping Caskroom reconciliation: {}", err);
                return;
            }
        };

        let mut seen = HashSet::new();
        for entry in entries {
            seen.insert(entry.token.clone());
            let version = entry.version.clone().unwrap_or_default();

            let metadata = if version.is_empty() {
                None
            } else {
                caskroom::read_install_metadata(&paths.prefix, &entry.token, &version)
                    .and_then(|json| serde_json::from_str::<InstalledCask>(&json).ok())
            };

            // One-time migration: entries created before Caskroom metadata
            // existed are in the cache but not on disk. Only reuse the cache
            // when its version matches the Caskroom: artifacts from a
            // different version may point at paths the new version did not
            // install.
            let cache_entry = self
                .casks
                .get(&entry.token)
                .filter(|cask| version.is_empty() || cask.version == version)
                .cloned();
            let migrate_from_cache = metadata.is_none() && cache_entry.is_some();

            let cask = metadata.or(cache_entry).unwrap_or_else(|| InstalledCask {
                version: version.clone(),
                installed_at: now_timestamp(),
                artifact_path: if version.is_empty() {
                    entry.path.clone()
                } else {
                    entry.path.join(&version)
                },
                auto_updates: false,
                artifacts: Vec::new(),
            });

            if migrate_from_cache && !version.is_empty() {
                if let Ok(json) = serde_json::to_string_pretty(&cask) {
                    let _ = caskroom::write_install_metadata(
                        &paths.prefix,
                        &entry.token,
                        &version,
                        &json,
                    );
                }
            }

            self.casks.insert(entry.token, cask);
        }

        // A Caskroom entry is the only thing that makes a cask installed.
        self.casks.retain(|token, _| seen.contains(token));
    }

    /// Save installed casks to the cache and write provenance into the
    /// Caskroom so the state can always be rebuilt from disk.
    ///
    /// Writers are serialised with a [`stout_state::StateLock`] and both files
    /// are replaced atomically, so concurrent `stout` processes cannot
    /// interleave writes or observe partial data.
    pub fn save(&self, paths: &Paths) -> Result<()> {
        let file_path = Self::state_file(paths);
        let _lock = stout_state::StateLock::acquire(&file_path)
            .map_err(|e| Error::State(format!("Failed to lock casks file: {}", e)))?;
        self.save_unlocked(paths)
    }

    /// Write without acquiring the lock (the caller must hold it).
    fn save_unlocked(&self, paths: &Paths) -> Result<()> {
        // Write the Caskroom metadata first: if the cache write then fails, the
        // authoritative copy is still on disk and `load` can rebuild it.
        for (token, cask) in &self.casks {
            caskroom::register_cask_in_caskroom(&paths.prefix, token, &cask.version).map_err(
                |e| Error::State(format!("Failed to register {} in Caskroom: {}", token, e)),
            )?;
            let json = serde_json::to_string_pretty(cask)
                .map_err(|e| Error::State(format!("Failed to serialize {}: {}", token, e)))?;
            caskroom::write_install_metadata(&paths.prefix, token, &cask.version, &json)
                .map_err(|e| Error::State(format!("Failed to write Caskroom metadata: {}", e)))?;
        }

        let contents = serde_json::to_string_pretty(self)
            .map_err(|e| Error::State(format!("Failed to serialize casks: {}", e)))?;
        stout_state::write_atomic(Self::state_file(paths), contents)
            .map_err(|e| Error::State(format!("Failed to write casks file: {}", e)))?;
        Ok(())
    }

    /// Atomically load, mutate and save the cask state while holding the state
    /// lock for the whole read-modify-write cycle.
    pub fn update<F>(paths: &Paths, f: F) -> Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        let file_path = Self::state_file(paths);
        let lock = stout_state::StateLock::acquire(&file_path)
            .map_err(|e| Error::State(format!("Failed to lock casks file: {}", e)))?;
        let mut state = Self::load(paths)?;
        f(&mut state);
        state.save_unlocked(paths)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(tmp: &tempfile::TempDir) -> Paths {
        Paths::new(tmp.path().join("stout"), tmp.path().join("prefix"))
    }

    fn installed(version: &str, artifact: &str) -> InstalledCask {
        InstalledCask {
            version: version.to_string(),
            installed_at: "2024-01-01T00:00:00Z".to_string(),
            artifact_path: PathBuf::from(artifact),
            auto_updates: false,
            artifacts: vec![InstalledArtifact {
                artifact_type: "app".to_string(),
                source: "Firefox.app".to_string(),
                installed_path: PathBuf::from(artifact),
                preexisting: false,
            }],
        }
    }

    #[test]
    fn load_prefers_caskroom_metadata_and_drops_stale_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths(&tmp);

        let version_dir = caskroom::caskroom_path(&paths.prefix).join("firefox/120.0");
        std::fs::create_dir_all(&version_dir).unwrap();
        let cask = installed("120.0", "/Applications/Firefox.app");
        caskroom::write_install_metadata(
            &paths.prefix,
            "firefox",
            "120.0",
            &serde_json::to_string(&cask).unwrap(),
        )
        .unwrap();

        // A stale cache entry whose Caskroom directory is gone must be dropped.
        std::fs::create_dir_all(paths.stout_dir.join("state")).unwrap();
        std::fs::write(
            paths.stout_dir.join("casks.json"),
            r#"{"casks":{"stale":{"version":"1","installed_at":"x","artifact_path":"/Applications/Stale.app","artifacts":[]}}}"#,
        )
        .unwrap();

        let casks = InstalledCasks::load(&paths).unwrap();
        assert!(casks.is_installed("firefox"));
        assert!(!casks.is_installed("stale"));
        assert_eq!(casks.get("firefox").unwrap().artifacts.len(), 1);
    }

    #[test]
    fn save_writes_metadata_that_rebuilds_state_without_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths(&tmp);

        let mut casks = InstalledCasks::default();
        casks.add("firefox", installed("120.0", "/Applications/Firefox.app"));
        casks.save(&paths).unwrap();

        // Simulate losing the cache: the Caskroom metadata alone must suffice.
        std::fs::remove_file(paths.stout_dir.join("casks.json")).unwrap();
        let rebuilt = InstalledCasks::load(&paths).unwrap();
        let cask = rebuilt.get("firefox").expect("rebuilt from Caskroom");
        assert_eq!(cask.version, "120.0");
        assert_eq!(cask.artifacts.len(), 1);
    }

    #[test]
    fn load_migrates_cache_entry_into_caskroom_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths(&tmp);
        std::fs::create_dir_all(caskroom::caskroom_path(&paths.prefix).join("firefox/120.0"))
            .unwrap();

        let mut cache = InstalledCasks::default();
        cache.add("firefox", installed("120.0", "/Applications/Firefox.app"));
        std::fs::create_dir_all(paths.stout_dir.join("state")).unwrap();
        std::fs::write(
            paths.stout_dir.join("casks.json"),
            serde_json::to_string(&cache).unwrap(),
        )
        .unwrap();

        let loaded = InstalledCasks::load(&paths).unwrap();
        assert!(loaded.is_installed("firefox"));
        assert!(
            caskroom::read_install_metadata(&paths.prefix, "firefox", "120.0").is_some(),
            "load should persist legacy cache provenance into the Caskroom"
        );
    }

    #[test]
    fn load_does_not_apply_stale_cache_artifacts_to_a_newer_version() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths(&tmp);
        std::fs::create_dir_all(caskroom::caskroom_path(&paths.prefix).join("firefox/2.0"))
            .unwrap();

        let mut cache = InstalledCasks::default();
        cache.add("firefox", installed("1.0", "/Applications/Firefox.app"));
        std::fs::create_dir_all(paths.stout_dir.join("state")).unwrap();
        std::fs::write(
            paths.stout_dir.join("casks.json"),
            serde_json::to_string(&cache).unwrap(),
        )
        .unwrap();

        let loaded = InstalledCasks::load(&paths).unwrap();
        let cask = loaded.get("firefox").unwrap();
        assert_eq!(cask.version, "2.0");
        assert!(
            cask.artifacts.is_empty(),
            "artifacts from 1.0 must not be attributed to 2.0"
        );
    }

    #[test]
    fn load_adds_untracked_caskroom_entries_without_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths(&tmp);
        std::fs::create_dir_all(caskroom::caskroom_path(&paths.prefix).join("foo/1.0")).unwrap();

        let casks = InstalledCasks::load(&paths).unwrap();
        let cask = casks.get("foo").expect("untracked Caskroom entry");
        assert_eq!(cask.version, "1.0");
        assert!(cask.artifacts.is_empty());
    }
}
