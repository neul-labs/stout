//! Package installation history tracking

use crate::error::Result;
use crate::paths::Paths;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Action that was performed on a package
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryAction {
    Install,
    Upgrade,
    Downgrade,
    Reinstall,
    Uninstall,
    /// An action written by a newer stout. Preserved so one unknown entry does
    /// not make the whole history file (and every later mutation) fail to parse.
    #[serde(other)]
    Unknown,
}

/// Maximum number of history entries retained per package. Unbounded growth
/// made every mutating command reparse and rewrite an ever-larger file.
const HISTORY_ENTRIES_PER_PACKAGE: usize = 100;

impl HistoryAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Upgrade => "upgrade",
            Self::Downgrade => "downgrade",
            Self::Reinstall => "reinstall",
            Self::Uninstall => "uninstall",
            Self::Unknown => "unknown",
        }
    }
}

/// A single history entry for a package
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub version: String,
    pub revision: u32,
    pub action: HistoryAction,
    pub timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_revision: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bottle_path: Option<String>,
}

/// Package history storage
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PackageHistory {
    #[serde(default)]
    pub packages: HashMap<String, Vec<HistoryEntry>>,
}

impl PackageHistory {
    /// Load history from file
    pub fn load(paths: &Paths) -> Result<Self> {
        let file_path = paths.history_file();

        if file_path.exists() {
            let contents = std::fs::read_to_string(&file_path)?;
            let history: PackageHistory = serde_json::from_str(&contents)?;
            Ok(history)
        } else {
            Ok(Self::default())
        }
    }

    /// Save history to file.
    ///
    /// Acquires the state lock for the duration of the write only. Callers that
    /// need an atomic read-modify-write must use [`PackageHistory::update`] (or
    /// `load_locked`/`save_locked`); calling this while already holding the
    /// lock for the same file would double-lock and time out.
    pub fn save(&self, paths: &Paths) -> Result<()> {
        crate::io::with_state_lock(paths.history_file(), |lock| self.save_locked(paths, lock))
    }

    /// Write the history without acquiring the lock (the caller must hold it).
    fn save_unlocked(&self, paths: &Paths) -> Result<()> {
        let contents = serde_json::to_string_pretty(self)?;
        crate::io::write_atomic(paths.history_file(), contents)
    }

    /// Load the history while holding the state lock, returning the guard
    /// alongside the loaded data.
    ///
    /// Keep the returned [`StateLock`](crate::io::StateLock) alive for the whole
    /// read-modify-write and finish with [`save_locked`](Self::save_locked).
    pub fn load_locked(paths: &Paths) -> Result<(crate::io::StateLock, Self)> {
        let lock = crate::io::StateLock::acquire(paths.history_file())?;
        let state = Self::load(paths)?;
        Ok((lock, state))
    }

    /// Persist the history without re-acquiring the lock.
    ///
    /// `_lock` must be the guard returned by [`load_locked`](Self::load_locked)
    /// for the same paths.
    pub fn save_locked(&self, paths: &Paths, lock: &crate::io::StateLock) -> Result<()> {
        lock.ensure_guards(paths.history_file())?;
        self.save_unlocked(paths)
    }

    /// Atomically load, mutate and save the history while holding the state
    /// lock for the entire sequence.
    ///
    /// Use this (rather than `load` + `save`) for every mutation: the lock is
    /// taken before the load and released only after the write, so concurrent
    /// runs cannot interleave and lose an update. The mutated state is returned.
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
        crate::io::with_state_lock(paths.history_file(), |lock| {
            let mut state = Self::load(paths)?;
            let out = f(&mut state)?;
            state.save_locked(paths, lock)?;
            Ok((state, out))
        })
    }

    /// Async counterpart of [`load_locked`](Self::load_locked).
    pub async fn load_locked_async(paths: &Paths) -> Result<(crate::io::StateLock, Self)> {
        let lock = crate::io::StateLock::acquire_async(paths.history_file()).await?;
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
        crate::io::with_state_lock_async(paths.history_file(), |lock| {
            let mut state = Self::load(paths)?;
            let out = f(&mut state)?;
            state.save_locked(paths, lock)?;
            Ok((state, out))
        })
        .await
    }

    /// Record an install action
    pub fn record_install(&mut self, name: &str, version: &str, revision: u32) {
        self.record(name, version, revision, HistoryAction::Install, None, None);
    }

    /// Record an upgrade action
    pub fn record_upgrade(
        &mut self,
        name: &str,
        version: &str,
        revision: u32,
        from_version: &str,
        from_revision: u32,
    ) {
        self.record(
            name,
            version,
            revision,
            HistoryAction::Upgrade,
            Some(from_version.to_string()),
            Some(from_revision),
        );
    }

    /// Record a downgrade action
    pub fn record_downgrade(
        &mut self,
        name: &str,
        version: &str,
        revision: u32,
        from_version: &str,
        from_revision: u32,
    ) {
        self.record(
            name,
            version,
            revision,
            HistoryAction::Downgrade,
            Some(from_version.to_string()),
            Some(from_revision),
        );
    }

    /// Record a reinstall action
    pub fn record_reinstall(&mut self, name: &str, version: &str, revision: u32) {
        self.record(
            name,
            version,
            revision,
            HistoryAction::Reinstall,
            None,
            None,
        );
    }

    /// Record an uninstall action
    pub fn record_uninstall(&mut self, name: &str, version: &str, revision: u32) {
        self.record(
            name,
            version,
            revision,
            HistoryAction::Uninstall,
            None,
            None,
        );
    }

    /// Record a history entry
    fn record(
        &mut self,
        name: &str,
        version: &str,
        revision: u32,
        action: HistoryAction,
        from_version: Option<String>,
        from_revision: Option<u32>,
    ) {
        let entry = HistoryEntry {
            version: version.to_string(),
            revision,
            action,
            timestamp: crate::time::now_rfc3339(),
            from_version,
            from_revision,
            bottle_path: None,
        };

        self.packages
            .entry(name.to_string())
            .or_default()
            .push(entry);
        self.prune(HISTORY_ENTRIES_PER_PACKAGE);
    }

    /// Get history for a specific package
    pub fn get(&self, name: &str) -> Option<&Vec<HistoryEntry>> {
        self.packages.get(name)
    }

    /// Get the most recent entry for a package
    pub fn get_latest(&self, name: &str) -> Option<&HistoryEntry> {
        self.packages.get(name).and_then(|entries| entries.last())
    }

    /// Get the previous version for a package (before current)
    pub fn get_previous(&self, name: &str) -> Option<&HistoryEntry> {
        self.packages.get(name).and_then(|entries| {
            if entries.len() >= 2 {
                // Find the most recent non-uninstall entry before the last one
                entries
                    .iter()
                    .rev()
                    .skip(1)
                    .find(|e| e.action != HistoryAction::Uninstall)
            } else {
                None
            }
        })
    }

    /// Get all versions that were installed for a package
    pub fn get_installed_versions(&self, name: &str) -> Vec<(String, u32)> {
        self.packages
            .get(name)
            .map(|entries| {
                // Deduplicate while preserving first-seen order. A plain
                // `dedup()` only removes *consecutive* duplicates, so an
                // install -> upgrade -> downgrade sequence could yield repeats.
                let mut seen = HashSet::new();
                entries
                    .iter()
                    .filter(|e| e.action != HistoryAction::Uninstall)
                    .map(|e| (e.version.clone(), e.revision))
                    .filter(|v| seen.insert(v.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Check if a package has any history
    pub fn has_history(&self, name: &str) -> bool {
        self.packages
            .get(name)
            .map(|e| !e.is_empty())
            .unwrap_or(false)
    }

    /// Prune history to keep only the last N entries per package
    pub fn prune(&mut self, keep: usize) {
        for entries in self.packages.values_mut() {
            if entries.len() > keep {
                let start = entries.len() - keep;
                *entries = entries.drain(start..).collect();
            }
        }
    }

    /// Remove all history for a package
    pub fn remove(&mut self, name: &str) {
        self.packages.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrono_lite_now_is_iso8601_utc() {
        let now = crate::timestamp::now_utc();
        assert!(crate::timestamp::is_iso8601_utc(&now), "{now}");
    }

    #[test]
    fn test_record_history() {
        let mut history = PackageHistory::default();

        history.record_install("jq", "1.7", 0);
        history.record_upgrade("jq", "1.7.1", 0, "1.7", 0);

        let entries = history.get("jq").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].action, HistoryAction::Install);
        assert_eq!(entries[1].action, HistoryAction::Upgrade);
        assert_eq!(entries[1].from_version, Some("1.7".to_string()));
    }

    #[test]
    fn test_get_previous() {
        let mut history = PackageHistory::default();

        history.record_install("jq", "1.6", 0);
        history.record_upgrade("jq", "1.7", 0, "1.6", 0);
        history.record_upgrade("jq", "1.7.1", 0, "1.7", 0);

        let prev = history.get_previous("jq").unwrap();
        assert_eq!(prev.version, "1.7");
    }

    #[test]
    fn test_get_installed_versions_dedups_non_consecutive_repeats() {
        let mut history = PackageHistory::default();

        // install -> upgrade -> downgrade produces the 1.7 version twice, with
        // 1.7.1 between them (non-consecutive duplicates).
        history.record_install("jq", "1.7", 0);
        history.record_upgrade("jq", "1.7.1", 0, "1.7", 0);
        history.record_downgrade("jq", "1.7", 0, "1.7.1", 0);

        let versions = history.get_installed_versions("jq");
        assert_eq!(
            versions,
            vec![("1.7".to_string(), 0), ("1.7.1".to_string(), 0)]
        );

        // Uninstall entries are excluded from the result.
        history.record_uninstall("jq", "1.7.1", 0);
        let versions = history.get_installed_versions("jq");
        assert_eq!(
            versions,
            vec![("1.7".to_string(), 0), ("1.7.1".to_string(), 0)]
        );
    }

    #[test]
    fn test_record_prunes_to_limit() {
        let mut history = PackageHistory::default();

        for i in 0..(HISTORY_ENTRIES_PER_PACKAGE + 5) {
            history.record_install("jq", &format!("1.{i}"), 0);
        }

        let entries = history.get("jq").unwrap();
        assert_eq!(entries.len(), HISTORY_ENTRIES_PER_PACKAGE);
        assert_eq!(
            entries.last().unwrap().version,
            format!("1.{}", HISTORY_ENTRIES_PER_PACKAGE + 4)
        );
    }

    #[test]
    fn test_unknown_action_does_not_break_parsing() {
        let json = r#"{"packages":{"jq":[{"version":"1.7","revision":0,"action":"future_action","timestamp":"2026-01-01T00:00:00Z"}]}}"#;
        let history: PackageHistory = serde_json::from_str(json).unwrap();
        let entry = &history.get("jq").unwrap()[0];
        assert_eq!(entry.action, HistoryAction::Unknown);
        // Unknown actions must round-trip through the file.
        let rendered = serde_json::to_string(&history).unwrap();
        assert!(rendered.contains("\"action\":\"unknown\""));
    }

    #[test]
    fn test_prune() {
        let mut history = PackageHistory::default();

        history.record_install("jq", "1.5", 0);
        history.record_upgrade("jq", "1.6", 0, "1.5", 0);
        history.record_upgrade("jq", "1.7", 0, "1.6", 0);
        history.record_upgrade("jq", "1.7.1", 0, "1.7", 0);

        history.prune(2);

        let entries = history.get("jq").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].version, "1.7");
        assert_eq!(entries[1].version, "1.7.1");
    }
}
