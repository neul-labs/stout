//! Snapshot management for stout
//!
//! Snapshots capture the current state of installed packages for quick
//! backup and restoration.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tracing::info;

/// A snapshot of installed packages
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    /// Snapshot name
    pub name: String,

    /// Optional description
    #[serde(default)]
    pub description: Option<String>,

    /// When the snapshot was created
    pub created_at: String,

    /// stout version that created this snapshot
    pub stout_version: String,

    /// Installed formulas
    #[serde(default)]
    pub formulas: Vec<FormulaSnapshot>,

    /// Installed casks
    #[serde(default)]
    pub casks: Vec<CaskSnapshot>,

    /// Pinned packages
    #[serde(default)]
    pub pinned: Vec<String>,

    /// Active taps, including their URLs.
    #[serde(default)]
    pub taps: Vec<TapSnapshot>,

    /// App Store apps (`mas` entries).
    #[serde(default)]
    pub mas: Vec<MasSnapshot>,

    /// Whalebrew container tools.
    #[serde(default)]
    pub whalebrew: Vec<WhalebrewSnapshot>,

    /// Editor extensions (`vscode` entries).
    #[serde(default)]
    pub vscode: Vec<VscodeSnapshot>,
}

/// Tap in a snapshot.
///
/// Older snapshots stored only the tap name as a string; deserialization still
/// accepts that form, while new snapshots record the URL and pin state too.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TapSnapshot {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned: bool,
}

impl<'de> Deserialize<'de> for TapSnapshot {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Name(String),
            Entry {
                name: String,
                #[serde(default)]
                url: Option<String>,
                #[serde(default)]
                pinned: bool,
            },
        }

        Ok(match Repr::deserialize(deserializer)? {
            Repr::Name(name) => TapSnapshot {
                name,
                url: None,
                pinned: false,
            },
            Repr::Entry { name, url, pinned } => TapSnapshot { name, url, pinned },
        })
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// App Store app in a snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasSnapshot {
    pub name: String,
    pub id: u64,
}

/// Whalebrew tool in a snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhalebrewSnapshot {
    pub name: String,
}

/// Editor extension in a snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VscodeSnapshot {
    pub name: String,
}

/// Formula in a snapshot
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormulaSnapshot {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub revision: u32,
    /// Whether this was explicitly installed (vs dependency)
    #[serde(default)]
    pub requested: bool,
}

/// Cask in a snapshot
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaskSnapshot {
    pub token: String,
    pub version: String,
}

impl Snapshot {
    /// Validate every package entry before the snapshot is stored or used.
    ///
    /// Snapshot JSON can be imported from an untrusted file, and restore feeds
    /// the names directly into the installer. Reject empty/flag-like names and
    /// anything that could escape a package directory.
    pub fn validate(&self) -> Result<()> {
        for formula in &self.formulas {
            validate_restore_name("formula", &formula.name, true)?;
        }
        for cask in &self.casks {
            validate_restore_name("cask", &cask.token, false)?;
        }
        for tap in &self.taps {
            validate_restore_name("tap", &tap.name, true)?;
        }
        for app in &self.mas {
            validate_restore_name("mas app", &app.name, false)?;
        }
        for tool in &self.whalebrew {
            validate_restore_name("whalebrew tool", &tool.name, true)?;
        }
        for extension in &self.vscode {
            validate_restore_name("vscode extension", &extension.name, true)?;
        }
        Ok(())
    }

    /// Create a new snapshot
    pub fn new(name: &str, description: Option<&str>) -> Self {
        Self {
            name: name.to_string(),
            description: description.map(|s| s.to_string()),
            created_at: current_timestamp(),
            stout_version: env!("CARGO_PKG_VERSION").to_string(),
            formulas: Vec::new(),
            casks: Vec::new(),
            pinned: Vec::new(),
            taps: Vec::new(),
            mas: Vec::new(),
            whalebrew: Vec::new(),
            vscode: Vec::new(),
        }
    }

    /// Add a formula to the snapshot
    pub fn add_formula(&mut self, name: &str, version: &str, revision: u32, requested: bool) {
        self.formulas.push(FormulaSnapshot {
            name: name.to_string(),
            version: version.to_string(),
            revision,
            requested,
        });
    }

    /// Add a cask to the snapshot
    pub fn add_cask(&mut self, token: &str, version: &str) {
        self.casks.push(CaskSnapshot {
            token: token.to_string(),
            version: version.to_string(),
        });
    }

    /// Add a tap, including its URL and pin state.
    pub fn add_tap(&mut self, name: &str, url: Option<&str>, pinned: bool) {
        self.taps.push(TapSnapshot {
            name: name.to_string(),
            url: url.map(str::to_string),
            pinned,
        });
    }

    /// Add an App Store app.
    pub fn add_mas(&mut self, name: &str, id: u64) {
        self.mas.push(MasSnapshot {
            name: name.to_string(),
            id,
        });
    }

    /// Add a Whalebrew tool.
    pub fn add_whalebrew(&mut self, name: &str) {
        self.whalebrew.push(WhalebrewSnapshot {
            name: name.to_string(),
        });
    }

    /// Add an editor extension.
    pub fn add_vscode(&mut self, name: &str) {
        self.vscode.push(VscodeSnapshot {
            name: name.to_string(),
        });
    }

    /// Get formula count
    pub fn formula_count(&self) -> usize {
        self.formulas.len()
    }

    /// Get cask count
    pub fn cask_count(&self) -> usize {
        self.casks.len()
    }

    /// Get requested formula names
    pub fn requested_formulas(&self) -> Vec<&str> {
        self.formulas
            .iter()
            .filter(|f| f.requested)
            .map(|f| f.name.as_str())
            .collect()
    }
}

/// Validate a package/token that a snapshot restore will hand to the
/// installer. Formula names may be tap-qualified (`user/tap/formula`).
fn validate_restore_name(kind: &str, value: &str, allow_tap: bool) -> Result<()> {
    let invalid = value.is_empty()
        || value.starts_with('-')
        || value.chars().any(|c| c.is_whitespace() || c.is_control());
    let parts: Vec<&str> = value.split('/').collect();
    let invalid = invalid
        || (!allow_tap && parts.len() != 1)
        || parts.len() > 3
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains('\\'));

    if invalid {
        return Err(Error::InvalidSnapshotPackage(format!("{kind} '{value}'")));
    }
    Ok(())
}

/// Manages snapshots on disk
pub struct SnapshotManager {
    snapshots_dir: PathBuf,
}

impl SnapshotManager {
    /// Create a new snapshot manager
    pub fn new(stout_dir: &Path) -> Self {
        Self {
            snapshots_dir: stout_dir.join("snapshots"),
        }
    }

    /// Ensure snapshots directory exists
    fn ensure_dir(&self) -> Result<()> {
        std::fs::create_dir_all(&self.snapshots_dir)?;
        Ok(())
    }

    /// Get path for a snapshot file
    ///
    /// Snapshot names are untrusted (they can come from imported JSON), so a
    /// name containing a path separator or `..` is rejected rather than joined
    /// into the snapshots directory.
    fn snapshot_path(&self, name: &str) -> Result<PathBuf> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
        {
            return Err(Error::InvalidSnapshotName(name.to_string()));
        }
        Ok(self.snapshots_dir.join(format!("{}.json", name)))
    }

    /// Save a snapshot to disk
    pub fn save(&self, snapshot: &Snapshot) -> Result<PathBuf> {
        snapshot.validate()?;
        self.ensure_dir()?;

        let path = self.snapshot_path(&snapshot.name)?;
        let json = serde_json::to_string_pretty(snapshot)?;
        stout_state::write_atomic(&path, json)?;

        info!("Saved snapshot '{}' to {}", snapshot.name, path.display());
        Ok(path)
    }

    /// Load a snapshot from disk
    pub fn load(&self, name: &str) -> Result<Snapshot> {
        let path = self.snapshot_path(name)?;

        if !path.exists() {
            return Err(Error::SnapshotNotFound(name.to_string()));
        }

        let json = std::fs::read_to_string(&path)?;
        let snapshot: Snapshot = serde_json::from_str(&json)?;
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// List all snapshots
    pub fn list(&self) -> Result<Vec<SnapshotInfo>> {
        self.ensure_dir()?;

        let mut snapshots = Vec::new();

        for entry in std::fs::read_dir(&self.snapshots_dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.extension().map(|e| e == "json").unwrap_or(false) {
                if let Ok(snapshot) = self.load_info(&path) {
                    snapshots.push(snapshot);
                }
            }
        }

        // Sort by creation time (newest first)
        snapshots.sort_by(|a, b| b.created_at.cmp(&a.created_at));

        Ok(snapshots)
    }

    /// Load basic snapshot info without full data
    fn load_info(&self, path: &Path) -> Result<SnapshotInfo> {
        let json = std::fs::read_to_string(path)?;
        let snapshot: Snapshot = serde_json::from_str(&json)?;

        Ok(SnapshotInfo {
            name: snapshot.name,
            description: snapshot.description,
            created_at: snapshot.created_at,
            formula_count: snapshot.formulas.len(),
            cask_count: snapshot.casks.len(),
        })
    }

    /// Delete a snapshot
    pub fn delete(&self, name: &str) -> Result<()> {
        let path = self.snapshot_path(name)?;

        if !path.exists() {
            return Err(Error::SnapshotNotFound(name.to_string()));
        }

        std::fs::remove_file(&path)?;
        info!("Deleted snapshot '{}'", name);
        Ok(())
    }

    /// Check if a snapshot exists
    pub fn exists(&self, name: &str) -> bool {
        self.snapshot_path(name)
            .map(|path| path.exists())
            .unwrap_or(false)
    }

    /// Export a snapshot to a writer
    pub fn export(&self, name: &str) -> Result<String> {
        let snapshot = self.load(name)?;
        Ok(serde_json::to_string_pretty(&snapshot)?)
    }

    /// Import a snapshot from JSON
    pub fn import(&self, json: &str) -> Result<String> {
        let snapshot: Snapshot = serde_json::from_str(json)?;
        self.save(&snapshot)?;
        Ok(snapshot.name)
    }
}

/// Basic snapshot info for listing
#[derive(Debug, Clone, Serialize)]
pub struct SnapshotInfo {
    pub name: String,
    pub description: Option<String>,
    pub created_at: String,
    pub formula_count: usize,
    pub cask_count: usize,
}

/// Generate current timestamp as a sortable RFC 3339 UTC string.
fn current_timestamp() -> String {
    stout_state::timestamp::now_utc()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_timestamp_is_iso8601_utc() {
        let now = current_timestamp();
        assert!(stout_state::timestamp::is_iso8601_utc(&now), "{now}");
    }
    use tempfile::tempdir;

    #[test]
    fn test_snapshot_creation() {
        let mut snapshot = Snapshot::new("test", Some("Test snapshot"));

        snapshot.add_formula("jq", "1.7.1", 0, true);
        snapshot.add_formula("oniguruma", "6.9.9", 0, false);
        snapshot.add_cask("firefox", "130.0");

        assert_eq!(snapshot.formula_count(), 2);
        assert_eq!(snapshot.cask_count(), 1);
        assert_eq!(snapshot.requested_formulas(), vec!["jq"]);
    }

    #[test]
    fn legacy_taps_as_strings_still_deserialize() {
        let snapshot: Snapshot = serde_json::from_str(
            r#"{
                "name": "old",
                "created_at": "2024-01-01T00:00:00Z",
                "stout_version": "0.3.0",
                "taps": ["user/tap"]
            }"#,
        )
        .unwrap();
        assert_eq!(snapshot.taps.len(), 1);
        assert_eq!(snapshot.taps[0].name, "user/tap");
        assert_eq!(snapshot.taps[0].url, None);
        assert!(!snapshot.taps[0].pinned);
    }

    #[test]
    fn extended_state_roundtrips() {
        let dir = tempdir().unwrap();
        let manager = SnapshotManager::new(dir.path());

        let mut snapshot = Snapshot::new("full", None);
        snapshot.add_formula("jq", "1.7.1", 0, true);
        snapshot.add_cask("firefox", "130.0");
        snapshot.add_tap("user/tap", Some("https://example.com/tap"), true);
        snapshot.add_mas("Xcode", 497799835);
        snapshot.add_whalebrew("whalebrew/wget");
        snapshot.add_vscode("ms-python.python");

        manager.save(&snapshot).unwrap();
        let loaded = manager.load("full").unwrap();

        assert_eq!(loaded.taps[0].name, "user/tap");
        assert_eq!(
            loaded.taps[0].url.as_deref(),
            Some("https://example.com/tap")
        );
        assert!(loaded.taps[0].pinned);
        assert_eq!(loaded.mas[0].id, 497799835);
        assert_eq!(loaded.whalebrew[0].name, "whalebrew/wget");
        assert_eq!(loaded.vscode[0].name, "ms-python.python");
    }

    #[test]
    fn flag_like_unmanaged_entries_are_rejected() {
        let mut snapshot = Snapshot::new("evil", None);
        snapshot.add_mas("--force", 1);
        assert!(matches!(
            snapshot.validate(),
            Err(Error::InvalidSnapshotPackage(_))
        ));
    }

    #[test]
    fn test_snapshot_manager() {
        let dir = tempdir().unwrap();
        let manager = SnapshotManager::new(dir.path());

        let mut snapshot = Snapshot::new("test", Some("Test"));
        snapshot.add_formula("jq", "1.7.1", 0, true);

        // Save
        manager.save(&snapshot).unwrap();
        assert!(manager.exists("test"));

        // Load
        let loaded = manager.load("test").unwrap();
        assert_eq!(loaded.name, "test");
        assert_eq!(loaded.formula_count(), 1);

        // List
        let list = manager.list().unwrap();
        assert_eq!(list.len(), 1);

        // Delete
        manager.delete("test").unwrap();
        assert!(!manager.exists("test"));
    }

    #[test]
    fn imported_snapshot_with_flag_like_name_is_rejected() {
        let dir = tempdir().unwrap();
        let manager = SnapshotManager::new(dir.path());

        let json = r#"{
            "name": "evil",
            "created_at": "2024-01-01T00:00:00Z",
            "stout_version": "0.3.0",
            "formulas": [{"name": "--force", "version": "1.0"}],
            "casks": []
        }"#;
        let err = manager.import(json).unwrap_err();
        assert!(matches!(err, Error::InvalidSnapshotPackage(_)), "{err}");
        assert!(!manager.exists("evil"));
    }

    #[test]
    fn load_rejects_tampered_package_names() {
        let dir = tempdir().unwrap();
        let manager = SnapshotManager::new(dir.path());
        std::fs::create_dir_all(dir.path().join("snapshots")).unwrap();
        std::fs::write(
            dir.path().join("snapshots/bad.json"),
            r#"{
                "name": "bad",
                "created_at": "2024-01-01T00:00:00Z",
                "stout_version": "0.3.0",
                "formulas": [],
                "casks": [{"token": "../../etc/passwd", "version": "1.0"}]
            }"#,
        )
        .unwrap();

        let err = manager.load("bad").unwrap_err();
        assert!(matches!(err, Error::InvalidSnapshotPackage(_)), "{err}");
    }

    #[test]
    fn tap_qualified_formula_names_are_accepted() {
        let dir = tempdir().unwrap();
        let manager = SnapshotManager::new(dir.path());

        let mut snapshot = Snapshot::new("taps", None);
        snapshot.add_formula("user/tap/formula", "1.0", 0, true);
        manager.save(&snapshot).unwrap();
        assert_eq!(manager.load("taps").unwrap().formula_count(), 1);
    }

    #[test]
    fn test_timestamp_is_sortable_rfc3339() {
        let ts = current_timestamp();
        assert_eq!(ts.len(), 20, "got {ts}");
        assert!(ts.ends_with('Z'), "got {ts}");
        assert!(ts.contains('T'), "got {ts}");
        // Lexicographic ordering must match chronological ordering.
        assert!("2000-01-01T00:00:00Z" < ts.as_str());
        assert!(ts.as_str() < "2100-01-01T00:00:00Z");
    }

    #[test]
    fn test_list_sorts_newest_first_by_created_at() {
        let dir = tempdir().unwrap();
        let manager = SnapshotManager::new(dir.path());

        let mut older = Snapshot::new("older", None);
        older.created_at = "2020-01-01T00:00:00Z".to_string();
        let mut newer = Snapshot::new("newer", None);
        newer.created_at = "2030-01-01T00:00:00Z".to_string();

        // Save out of order.
        manager.save(&older).unwrap();
        manager.save(&newer).unwrap();

        let list = manager.list().unwrap();
        assert_eq!(list[0].name, "newer");
        assert_eq!(list[1].name, "older");
    }
}
