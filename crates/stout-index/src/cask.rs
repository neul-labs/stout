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

impl MacOsRequirement {
    /// Whether this requirement places no version constraint at all.
    ///
    /// Homebrew emits `depends_on macos: {}` for casks that are simply
    /// macOS-only; that must not be treated as an unsatisfiable requirement.
    pub fn is_unconstrained(&self) -> bool {
        match self {
            Self::Version(v) => v.trim().is_empty(),
            Self::Versions(v) => v.iter().all(|s| s.trim().is_empty()),
            Self::Comparison { op, version } => op.trim().is_empty() || version.trim().is_empty(),
            Self::ComparisonList(map) => map
                .iter()
                .all(|(op, versions)| op.trim().is_empty() || versions.is_empty()),
        }
    }

    /// Whether a machine running `current` satisfies this requirement.
    ///
    /// Mirrors Homebrew's Cask DSL semantics: a bare version/codename is a
    /// minimum, a list is an exact set of supported versions, and comparison
    /// operators are evaluated against the current version.
    pub fn satisfied_by(&self, current: (u32, u32)) -> bool {
        use stout_util::parse_macos_version;

        let current = comparable_macos_version(current);

        match self {
            Self::Version(v) => parse_macos_version(v).is_none_or(|min| current >= min),
            Self::Versions(list) => {
                let versions: Vec<_> = list.iter().filter_map(|v| parse_macos_version(v)).collect();
                versions.is_empty() || versions.contains(&current)
            }
            Self::Comparison { op, version } => {
                parse_macos_version(version).is_none_or(|v| compare_macos(current, v, op))
            }
            Self::ComparisonList(map) => map.iter().all(|(op, versions)| {
                let versions: Vec<_> = versions
                    .iter()
                    .filter_map(|v| parse_macos_version(v))
                    .collect();
                versions.is_empty() || versions.iter().any(|v| compare_macos(current, *v, op))
            }),
        }
    }
}

/// Normalise a macOS version for requirement comparisons.
///
/// Homebrew compares requirements against `MacOS.version`, which strips the
/// minor/patch components from Big Sur (11) onward. A cask listing
/// `:golden_gate` therefore matches any 27.x machine, not just 27.0. Keep the
/// minor for 10.x, where it is part of the release (10.15 is Catalina).
fn comparable_macos_version(current: (u32, u32)) -> (u32, u32) {
    if current.0 >= 11 {
        (current.0, 0)
    } else {
        current
    }
}

fn compare_macos(current: (u32, u32), required: (u32, u32), op: &str) -> bool {
    match op.trim() {
        ">=" => current >= required,
        ">" => current > required,
        "<=" => current <= required,
        "<" => current < required,
        "==" | "=" => current == required,
        "!=" => current != required,
        // Unknown operators are treated as unsatisfied rather than silently
        // allowing an install the cask author did not permit.
        _ => false,
    }
}

impl std::fmt::Display for MacOsRequirement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Version(v) => write!(f, ">= {v}"),
            Self::Versions(v) => write!(f, "one of {}", v.join(", ")),
            Self::Comparison { op, version } => write!(f, "{op} {version}"),
            Self::ComparisonList(map) => {
                let parts: Vec<String> = map
                    .iter()
                    .map(|(op, versions)| format!("{op} {}", versions.join(" or ")))
                    .collect();
                write!(f, "{}", parts.join(", "))
            }
        }
    }
}

impl Cask {
    /// Architecture key used by [`url_specs`](Self::url_specs) and
    /// [`download_url`](Self::download_url).
    fn current_arch() -> &'static str {
        stout_util::Arch::current().as_index()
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
