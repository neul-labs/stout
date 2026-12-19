//! Cask types and structures for macOS applications

use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;

/// Helper to deserialize null as default bool value
fn deserialize_null_bool_as_default<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<bool>::deserialize(deserializer)?;
    Ok(opt.unwrap_or(false))
}

/// Basic cask info stored in the SQLite index (fast queries)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaskInfo {
    pub token: String,
    pub name: Option<String>,
    pub version: String,
    pub desc: Option<String>,
    pub homepage: Option<String>,
    pub tap: String,
    pub deprecated: bool,
    pub disabled: bool,
    pub artifact_type: Option<String>,
    pub json_hash: Option<String>,
}

/// Full cask data from individual JSON files
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cask {
    pub token: String,

    #[serde(default)]
    pub name: Vec<String>,

    pub version: String,

    pub desc: Option<String>,
    pub homepage: Option<String>,

    #[serde(default)]
    pub tap: String,

    pub url: Option<String>,

    #[serde(default)]
    pub sha256: CaskSha256,

    #[serde(default)]
    pub artifacts: Vec<CaskArtifact>,

    #[serde(default)]
    pub depends_on: CaskDependsOn,

    pub caveats: Option<String>,

    #[serde(default, deserialize_with = "deserialize_null_bool_as_default")]
    pub auto_updates: bool,

    #[serde(default, deserialize_with = "deserialize_null_bool_as_default")]
    pub deprecated: bool,

    #[serde(default, deserialize_with = "deserialize_null_bool_as_default")]
    pub disabled: bool,

    /// Container type (e.g., "dmg", "zip", "pkg")
    pub container: Option<ContainerSpec>,

    /// URL specs for different architectures
    #[serde(default)]
    pub url_specs: HashMap<String, UrlSpec>,
}

/// SHA256 can be a string or "no_check"
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CaskSha256 {
    Hash(String),
    #[default]
    NoCheck,
}

impl CaskSha256 {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            CaskSha256::Hash(s) => Some(s),
            CaskSha256::NoCheck => None,
        }
    }
}

/// Cask artifact - what gets installed (normalized format from index)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaskArtifact {
    #[serde(rename = "type")]
    pub artifact_type: String,
    pub source: Option<String>,
    pub stanza: Option<Vec<serde_json::Value>>,
}

/// Container specification
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerSpec {
    #[serde(rename = "type")]
    pub container_type: Option<String>,
    pub nested: Option<String>,
}

/// URL specification for architecture-specific downloads
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UrlSpec {
    pub url: String,
    pub sha256: Option<String>,
}

/// Cask dependencies
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CaskDependsOn {
    #[serde(default)]
    pub formula: Vec<String>,

    #[serde(default)]
    pub cask: Vec<String>,

    #[serde(default)]
    pub macos: Option<MacOsRequirement>,
}

/// macOS version requirement
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MacOsRequirement {
    Version(String),
    Versions(Vec<String>),
    Comparison { op: String, version: String },
    ComparisonList(std::collections::HashMap<String, Vec<String>>),
}

impl Cask {
    /// Architecture key used by [`url_specs`](Self::url_specs) and
    /// [`download_url`](Self::download_url).
    fn current_arch() -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "intel"
        }
    }

    /// Get the display name (first name or token)
    pub fn display_name(&self) -> &str {
        self.name.first().map(|s| s.as_str()).unwrap_or(&self.token)
    }

    /// Get the primary artifact type (first non-cleanup artifact)
    pub fn primary_artifact_type(&self) -> &str {
        for artifact in &self.artifacts {
            // Skip cleanup artifacts, return first installable type
            match artifact.artifact_type.as_str() {
                "zap" | "uninstall" => continue,
                t => return t,
            }
        }
        "unknown"
    }

    /// Get all app artifacts
    pub fn apps(&self) -> Vec<&str> {
        self.artifacts
            .iter()
            .filter(|a| a.artifact_type == "app")
            .filter_map(|a| a.source.as_deref())
            .collect()
    }

    /// Get the download URL for the current architecture
    pub fn download_url(&self) -> Option<&str> {
        // Check architecture-specific URLs first
        if let Some(spec) = self.url_specs.get(Self::current_arch()) {
            return Some(&spec.url);
        }

        self.url.as_deref()
    }

    /// Get the SHA256 for the artifact selected by [`download_url`](Self::download_url).
    ///
    /// The top-level `sha256` is parsed for the index builder's architecture,
    /// which may differ from the client's. When the current architecture has a
    /// URL spec, its checksum is the one that matches the URL we will download.
    pub fn download_sha256(&self) -> Option<&str> {
        if let Some(spec) = self.url_specs.get(Self::current_arch()) {
            if let Some(hash) = &spec.sha256 {
                return Some(hash);
            }
        }
        self.sha256.as_str()
    }

    /// Get formula dependencies
    pub fn formula_deps(&self) -> &[String] {
        &self.depends_on.formula
    }

    /// Get cask dependencies
    pub fn cask_deps(&self) -> &[String] {
        &self.depends_on.cask
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cask(url_specs: HashMap<String, UrlSpec>, sha256: CaskSha256) -> Cask {
        Cask {
            token: "test".to_string(),
            name: Vec::new(),
            version: "1.0".to_string(),
            desc: None,
            homepage: None,
            tap: String::new(),
            url: Some("https://example.com/generic.dmg".to_string()),
            sha256,
            artifacts: Vec::new(),
            depends_on: CaskDependsOn::default(),
            caveats: None,
            auto_updates: false,
            deprecated: false,
            disabled: false,
            container: None,
            url_specs,
        }
    }

    #[test]
    fn download_sha256_matches_the_selected_architecture() {
        let mut url_specs = HashMap::new();
        url_specs.insert(
            Cask::current_arch().to_string(),
            UrlSpec {
                url: "https://example.com/current.dmg".to_string(),
                sha256: Some("current-hash".to_string()),
            },
        );
        // A spec for the other architecture must never be used.
        let other = if Cask::current_arch() == "arm64" {
            "intel"
        } else {
            "arm64"
        };
        url_specs.insert(
            other.to_string(),
            UrlSpec {
                url: "https://example.com/other.dmg".to_string(),
                sha256: Some("other-hash".to_string()),
            },
        );

        let cask = cask(url_specs, CaskSha256::Hash("generic-hash".to_string()));
        assert_eq!(cask.download_url(), Some("https://example.com/current.dmg"));
        assert_eq!(cask.download_sha256(), Some("current-hash"));
    }

    #[test]
    fn download_sha256_falls_back_to_the_top_level_hash() {
        let cask = cask(HashMap::new(), CaskSha256::Hash("generic-hash".to_string()));
        assert_eq!(cask.download_url(), Some("https://example.com/generic.dmg"));
        assert_eq!(cask.download_sha256(), Some("generic-hash"));
    }
}
