//! Mirror manifest types

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

/// Mirror manifest containing package metadata and checksums
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorManifest {
    /// Version of the manifest format
    pub version: String,

    /// When the mirror was created
    pub created_at: String,

    /// stout version used to create the mirror
    pub stout_version: String,

    /// Platforms included in this mirror
    pub platforms: Vec<String>,

    /// Formula packages
    #[serde(default)]
    pub formulas: FormulaManifest,

    /// Cask packages (macOS apps)
    #[serde(default)]
    pub casks: CaskManifest,

    /// Linux apps
    #[serde(default)]
    pub linux_apps: LinuxAppManifest,

    /// Index file checksums
    #[serde(default)]
    pub checksums: HashMap<String, String>,

    /// Total size of the mirror in bytes
    #[serde(default)]
    pub total_size: u64,

    /// Upstream index signature (copied from source)
    /// This allows verification that the mirror contains authentic data
    #[serde(default)]
    pub upstream_signature: Option<UpstreamSignature>,

    /// Mirror signature (optional, for enterprise deployments)
    /// Enterprises can sign their mirrors with their own keys
    #[serde(default)]
    pub mirror_signature: Option<String>,

    /// Unix timestamp when mirror was signed
    #[serde(default)]
    pub signed_at: Option<u64>,
}

/// Upstream signature information copied from the original index
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamSignature {
    /// Original index SHA256
    pub index_sha256: String,
    /// Original signature
    pub signature: String,
    /// Original signed_at timestamp
    pub signed_at: u64,
    /// Original index version
    pub index_version: String,
    /// Formula count at time of signing
    pub formula_count: u32,
    /// Cask count at time of signing
    pub cask_count: u32,
}

impl MirrorManifest {
    /// Create a new empty manifest
    pub fn new() -> Self {
        Self {
            version: "1.0".to_string(),
            created_at: chrono_lite_now(),
            stout_version: env!("CARGO_PKG_VERSION").to_string(),
            platforms: Vec::new(),
            formulas: FormulaManifest::default(),
            casks: CaskManifest::default(),
            linux_apps: LinuxAppManifest::default(),
            checksums: HashMap::new(),
            total_size: 0,
            upstream_signature: None,
            mirror_signature: None,
            signed_at: None,
        }
    }

    /// Set the upstream signature from the original index manifest
    pub fn set_upstream_signature(&mut self, sig: UpstreamSignature) {
        self.upstream_signature = Some(sig);
    }

    /// Check if the mirror has a valid upstream signature
    pub fn has_upstream_signature(&self) -> bool {
        self.upstream_signature.is_some()
    }

    /// Check if the mirror has been signed by the mirror operator
    pub fn has_mirror_signature(&self) -> bool {
        self.mirror_signature.is_some()
    }

    /// Load manifest from file
    pub fn load(path: &Path) -> crate::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        let manifest = serde_json::from_str(&content)?;
        Ok(manifest)
    }

    /// Save manifest to file atomically
    pub fn save(&self, path: &Path) -> crate::Result<()> {
        let content = serde_json::to_string_pretty(self)?;
        crate::fsutil::write_atomic(path, content.as_bytes())?;
        Ok(())
    }

    /// Add a formula to the manifest, incrementing the count only for new keys.
    pub fn add_formula(&mut self, name: &str, info: PackageInfo) {
        if self
            .formulas
            .packages
            .insert(name.to_string(), info)
            .is_none()
        {
            self.formulas.count = self.formulas.packages.len();
        }
    }

    /// Add a cask to the manifest, incrementing the count only for new keys.
    pub fn add_cask(&mut self, token: &str, info: CaskInfo) {
        if self
            .casks
            .packages
            .insert(token.to_string(), info)
            .is_none()
        {
            self.casks.count = self.casks.packages.len();
        }
    }

    /// Get a formula from the manifest
    pub fn get_formula(&self, name: &str) -> Option<&PackageInfo> {
        self.formulas.packages.get(name)
    }

    /// Get a cask from the manifest
    pub fn get_cask(&self, token: &str) -> Option<&CaskInfo> {
        self.casks.packages.get(token)
    }

    /// Add a checksum for a file
    pub fn add_checksum(&mut self, path: &str, checksum: &str) {
        self.checksums
            .insert(path.to_string(), checksum.to_string());
    }
}

impl Default for MirrorManifest {
    fn default() -> Self {
        Self::new()
    }
}

/// Formula manifest section
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FormulaManifest {
    pub count: usize,
    #[serde(default)]
    pub packages: HashMap<String, PackageInfo>,
}

/// Cask manifest section
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct CaskManifest {
    pub count: usize,
    #[serde(default)]
    pub packages: HashMap<String, CaskInfo>,
}

/// Linux app manifest section
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct LinuxAppManifest {
    pub count: usize,
    #[serde(default)]
    pub packages: HashMap<String, LinuxAppInfo>,
}

/// Formula package information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageInfo {
    pub version: String,
    #[serde(default)]
    pub revision: u32,
    pub json_path: String,
    #[serde(default)]
    pub bottles: HashMap<String, BottleInfo>,
}

/// Bottle (binary package) information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BottleInfo {
    pub path: String,
    pub sha256: String,
    pub size: u64,
}

/// Cask package information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaskInfo {
    pub version: String,
    pub json_path: String,
    #[serde(default)]
    pub artifact: Option<ArtifactInfo>,
}

/// Artifact (DMG/PKG/ZIP) information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactInfo {
    pub path: String,
    pub sha256: String,
    pub size: u64,
}

/// Linux app information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinuxAppInfo {
    pub json_path: String,
    #[serde(default)]
    pub appimage: Option<ArtifactInfo>,
    #[serde(default)]
    pub flatpak_id: Option<String>,
}

/// Current time as a sortable RFC 3339 UTC string.
///
/// Delegates to the shared [`stout_state::now_rfc3339`] helper. The previous
/// hand-rolled implementation used a 365-day year and 30-day month and
/// produced incorrect calendar dates.
fn chrono_lite_now() -> String {
    stout_state::timestamp::now_utc()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrono_lite_now_is_iso8601_utc() {
        let now = chrono_lite_now();
        assert!(stout_state::timestamp::is_iso8601_utc(&now), "{now}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(version: &str) -> PackageInfo {
        PackageInfo {
            version: version.to_string(),
            revision: 0,
            json_path: "formulas/data/j/jq.json.zst".to_string(),
            bottles: HashMap::new(),
        }
    }

    fn cask(version: &str) -> CaskInfo {
        CaskInfo {
            version: version.to_string(),
            json_path: "casks/data/j/jq.json.zst".to_string(),
            artifact: None,
        }
    }

    #[test]
    fn add_formula_does_not_inflate_count_on_overwrite() {
        let mut m = MirrorManifest::new();
        m.add_formula("jq", pkg("1.7"));
        m.add_formula("jq", pkg("1.7.1"));
        assert_eq!(m.formulas.count, 1);
        assert_eq!(m.get_formula("jq").unwrap().version, "1.7.1");
    }

    #[test]
    fn add_cask_does_not_inflate_count_on_overwrite() {
        let mut m = MirrorManifest::new();
        m.add_cask("docker", cask("1.0"));
        m.add_cask("docker", cask("1.1"));
        m.add_cask("iterm2", cask("3.0"));
        assert_eq!(m.casks.count, 2);
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");
        let mut m = MirrorManifest::new();
        m.add_formula("jq", pkg("1.7"));
        m.save(&path).unwrap();
        let loaded = MirrorManifest::load(&path).unwrap();
        assert_eq!(loaded.formulas.count, 1);
        assert_eq!(loaded.get_formula("jq").unwrap().version, "1.7");
    }

    #[test]
    fn chrono_lite_now_is_a_valid_rfc3339_utc_timestamp() {
        let ts = chrono_lite_now();
        // Fixed width: YYYY-MM-DDTHH:MM:SSZ
        assert_eq!(ts.len(), 20, "unexpected timestamp: {ts}");
        assert!(ts.ends_with('Z'));
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[7..8], "-");
        assert_eq!(&ts[10..11], "T");
        assert_eq!(&ts[13..14], ":");
        assert_eq!(&ts[16..17], ":");

        // The old hand-rolled generator could drift years and emit bogus
        // months/days; a real calendar date must be in range.
        let year: i32 = ts[0..4].parse().unwrap();
        let month: u32 = ts[5..7].parse().unwrap();
        let day: u32 = ts[8..10].parse().unwrap();
        assert!((2024..2100).contains(&year), "bogus year in {ts}");
        assert!((1..=12).contains(&month), "bogus month in {ts}");
        assert!((1..=31).contains(&day), "bogus day in {ts}");
    }
}
