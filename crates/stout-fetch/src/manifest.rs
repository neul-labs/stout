//! Homebrew bottle manifests (the OCI `sh.brew.tab` annotation).
//!
//! A bottle is published as an OCI image; its manifest carries an annotation
//! describing which files need relocation and which prefix the bottle was
//! built for. The manifest is optional: bottles published without one are
//! installed with the full-keg relocation scan.

use crate::error::{Error, Result};
use serde::Deserialize;
use std::path::{Component, PathBuf};

/// Hard cap on a bottle manifest body. Manifests describe a single bottle and
/// are ordinarily a few kilobytes; anything larger is rejected so a hostile
/// server cannot exhaust memory.
pub const MAX_MANIFEST_SIZE: u64 = 1024 * 1024;

/// Maximum number of paths accepted in one manifest list.
const MAX_MANIFEST_PATHS: usize = 100_000;

/// Relocation hints carried by a bottle manifest.
///
/// All paths are relative to the keg root. The list is only an optimization:
/// callers must fall back to a full scan when it is absent or invalid.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BottleManifest {
    /// Files whose text contents may embed the build prefix.
    pub changed_files: Vec<PathBuf>,
    /// Mach-O files whose load commands may embed the build prefix.
    pub linkage_files: Vec<PathBuf>,
    /// Prefix the bottle was built with, when recorded.
    pub built_prefix: Option<String>,
    /// Padded prefix (`<built prefix>` plus padding) recorded by the bottle.
    pub padded_prefix: Option<String>,
    /// The bottle declares that no relocation is required.
    pub skip_relocation: bool,
}

impl BottleManifest {
    /// Whether the manifest identifies any relocation work.
    pub fn has_relocation_hints(&self) -> bool {
        !self.changed_files.is_empty() || !self.linkage_files.is_empty()
    }

    /// Whether relocation can be skipped because the bottle was built for
    /// `prefix` (or the manifest explicitly marks it as already relocated).
    pub fn relocation_unnecessary(&self, prefix: &str) -> bool {
        if self.skip_relocation {
            return true;
        }
        self.built_prefix.as_deref() == Some(prefix)
            || self.padded_prefix.as_deref() == Some(prefix)
    }
}

#[derive(Debug, Deserialize)]
struct RawBottleManifest {
    #[serde(default)]
    changed_files: Vec<String>,
    #[serde(default)]
    linkage_files: Vec<String>,
    #[serde(default)]
    built_prefix: Option<String>,
    #[serde(default)]
    padded_prefix: Option<String>,
    #[serde(default)]
    skip_relocation: bool,
    /// Some publishers spell the skip hint this way; accept either.
    #[serde(default)]
    relocation_skipped: bool,
}

/// Parse the JSON value of a `sh.brew.tab` annotation.
///
/// The result is validated before use: paths must be relative, must not escape
/// the keg, and the total number of entries is bounded. An invalid manifest is
/// an error so callers can fall back to the full relocation scan instead of
/// installing with a partial hint set.
pub fn parse_tab(tab: &str) -> Result<BottleManifest> {
    let raw: RawBottleManifest = serde_json::from_str(tab)
        .map_err(|e| Error::InvalidInput(format!("invalid bottle manifest: {e}")))?;

    let changed_files = validate_paths(raw.changed_files, "changed_files")?;
    let linkage_files = validate_paths(raw.linkage_files, "linkage_files")?;

    Ok(BottleManifest {
        changed_files,
        linkage_files,
        built_prefix: raw.built_prefix,
        padded_prefix: raw.padded_prefix,
        skip_relocation: raw.skip_relocation || raw.relocation_skipped,
    })
}

fn validate_paths(paths: Vec<String>, field: &str) -> Result<Vec<PathBuf>> {
    if paths.len() > MAX_MANIFEST_PATHS {
        return Err(Error::InvalidInput(format!(
            "bottle manifest {field} has too many entries"
        )));
    }

    let mut validated = Vec::with_capacity(paths.len());
    for path in paths {
        if path.is_empty() || path.contains('\0') {
            return Err(Error::InvalidInput(format!(
                "bottle manifest {field} contains an empty or NUL path"
            )));
        }
        let candidate = PathBuf::from(&path);
        if candidate.is_absolute()
            || candidate
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(Error::InvalidInput(format!(
                "bottle manifest {field} contains an unsafe path: {path}"
            )));
        }
        validated.push(candidate);
    }
    Ok(validated)
}

#[derive(Debug, Deserialize)]
struct OciManifest {
    #[serde(default)]
    annotations: std::collections::HashMap<String, serde_json::Value>,
}

/// Extract and parse `annotations["sh.brew.tab"]` from an OCI manifest body.
///
/// Returns `Ok(None)` when the manifest carries no `sh.brew.tab` annotation,
/// which is a normal, supported state for older bottles.
pub fn parse_oci_manifest(body: &[u8]) -> Result<Option<BottleManifest>> {
    let manifest: OciManifest = serde_json::from_slice(body)
        .map_err(|e| Error::InvalidInput(format!("invalid OCI manifest: {e}")))?;
    let Some(tab) = manifest.annotations.get("sh.brew.tab") else {
        return Ok(None);
    };

    // OCI annotations are strings, but tolerate a JSON object in case a
    // publisher emitted one directly.
    let tab = match tab {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    parse_tab(&tab).map(Some)
}

/// Build the OCI tag for a bottle.
///
/// Bottle tags use `<version>[-_revision]-<platform>`; a revision of zero is
/// omitted and the universal platform `all` has no suffix.
pub fn bottle_tag(version: &str, revision: u32, platform: &str) -> String {
    let mut tag = if revision == 0 {
        version.to_string()
    } else {
        format!("{version}_{revision}")
    };
    if !platform.is_empty() && platform != "all" {
        tag.push('-');
        tag.push_str(platform);
    }
    tag
}

/// Derive the manifest URL for a GHCR bottle blob URL.
///
/// Returns `None` for non-GHCR sources (mirrors, local bundles), which have no
/// OCI manifest to fetch.
pub fn manifest_url(blob_url: &str, tag: &str) -> Option<String> {
    let path = blob_url.strip_prefix("https://ghcr.io/v2/")?;
    let (repo, rest) = path.split_once('/')?;
    if repo.is_empty() {
        return None;
    }
    let repo_path = if let Some((repo_path, _)) = rest.split_once("/blobs/") {
        repo_path
    } else if let Some((repo_path, _)) = rest.split_once("/manifests/") {
        repo_path
    } else {
        return None;
    };
    if repo_path.is_empty() {
        return None;
    }
    Some(format!(
        "https://ghcr.io/v2/{repo}/{repo_path}/manifests/{tag}"
    ))
}

/// Stable cache key for a manifest, derived from the repository path and tag.
pub fn manifest_cache_key(blob_url: &str, tag: &str) -> String {
    let repo = manifest_url(blob_url, tag).unwrap_or_else(|| blob_url.to_string());
    format!("{repo}\0{tag}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tab_annotation() {
        let manifest = parse_tab(
            r#"{
                "changed_files": ["bin/tool", "share/x"],
                "linkage_files": ["lib/libx.dylib"],
                "built_prefix": "/opt/homebrew",
                "padded_prefix": "/opt/homebrew",
                "skip_relocation": true
            }"#,
        )
        .unwrap();

        assert_eq!(
            manifest.changed_files,
            vec![PathBuf::from("bin/tool"), PathBuf::from("share/x")]
        );
        assert_eq!(
            manifest.linkage_files,
            vec![PathBuf::from("lib/libx.dylib")]
        );
        assert_eq!(manifest.built_prefix.as_deref(), Some("/opt/homebrew"));
        assert!(manifest.skip_relocation);
        assert!(manifest.relocation_unnecessary("/opt/homebrew"));
    }

    #[test]
    fn rejects_unsafe_paths() {
        for path in ["../etc/passwd", "/etc/passwd", "a/../../b", "a\0b", ""] {
            let body = format!(r#"{{"changed_files":["{path}"]}}"#);
            assert!(parse_tab(&body).is_err(), "accepted {path:?}");
        }
    }

    #[test]
    fn missing_annotation_is_not_an_error() {
        assert!(parse_oci_manifest(br#"{"schemaVersion":2}"#)
            .unwrap()
            .is_none());
    }

    #[test]
    fn parses_string_annotation() {
        let body = br#"{
            "schemaVersion": 2,
            "annotations": {
                "sh.brew.tab": "{\"changed_files\":[\"bin/x\"]}"
            }
        }"#;
        let manifest = parse_oci_manifest(body).unwrap().unwrap();
        assert_eq!(manifest.changed_files, vec![PathBuf::from("bin/x")]);
    }

    #[test]
    fn derives_manifest_url_from_blob_url() {
        let url = "https://ghcr.io/v2/homebrew/core/openssl/3/blobs/sha256:abc";
        assert_eq!(
            manifest_url(url, "3.4.0-arm64_sonoma").as_deref(),
            Some("https://ghcr.io/v2/homebrew/core/openssl/3/manifests/3.4.0-arm64_sonoma")
        );
        assert!(manifest_url("file:///tmp/bottle.tar.gz", "tag").is_none());
    }

    #[test]
    fn builds_bottle_tags() {
        assert_eq!(bottle_tag("1.2.3", 0, "arm64_sonoma"), "1.2.3-arm64_sonoma");
        assert_eq!(
            bottle_tag("1.2.3", 2, "arm64_sonoma"),
            "1.2.3_2-arm64_sonoma"
        );
        assert_eq!(bottle_tag("1.2.3", 0, "all"), "1.2.3");
    }

    #[test]
    fn rejects_absurd_manifests() {
        let paths = vec!["x"; MAX_MANIFEST_PATHS + 1];
        let body = serde_json::json!({ "changed_files": paths }).to_string();
        assert!(parse_tab(&body).is_err());
    }
}
