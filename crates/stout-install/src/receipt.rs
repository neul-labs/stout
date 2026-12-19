//! INSTALL_RECEIPT.json handling

use crate::error::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// INSTALL_RECEIPT.json structure (Homebrew compatible)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallReceipt {
    /// Version string written by the installer. Stout writes its own version
    /// here; Homebrew only parses it as an opaque version string.
    pub homebrew_version: String,
    pub installed_as_dependency: bool,
    pub installed_on_request: bool,
    pub install_time: u64,
    pub source: ReceiptSource,
    #[serde(default)]
    pub runtime_dependencies: Vec<RuntimeDependency>,
    #[serde(default)]
    pub poured_from_bottle: bool,
    #[serde(default)]
    pub built_as_bottle: bool,
    /// Files rewritten during placeholder relocation (relative to the keg).
    #[serde(default)]
    pub changed_files: Vec<String>,
    /// Mach-O files whose load commands were rewritten (relative to the keg).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linkage_files: Vec<String>,
    /// Prefix the bottle was built for (when known from a bottle manifest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_prefix: Option<String>,
    /// Padded prefix recorded by the bottle (when known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padded_prefix: Option<String>,
    /// Architecture the keg was installed for (`arm64` or `x86_64`).
    #[serde(default)]
    pub arch: String,
    /// Build options used for a source build (always empty for bottles).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub used_options: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptSource {
    pub tap: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Installed version(s) from this source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub versions: Vec<String>,
    /// Git revision of the tap when a source build was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tap_git_head: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeDependency {
    pub full_name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
}

impl InstallReceipt {
    /// Record the files rewritten by placeholder relocation.
    pub fn set_relocation(&mut self, report: &crate::extract::RelocationReport) {
        self.changed_files = report
            .changed_files
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        self.linkage_files = report
            .linkage_files
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
    }

    /// Record manifest metadata (build prefix) without implying relocation
    /// changed any files.
    pub fn set_manifest(&mut self, manifest: &stout_fetch::BottleManifest) {
        self.built_prefix = manifest.built_prefix.clone();
        self.padded_prefix = manifest.padded_prefix.clone();
    }

    /// Record the installed version in `source.versions`.
    pub fn set_source_version(&mut self, version: impl Into<String>) {
        self.source.versions = vec![version.into()];
    }

    /// Create a new receipt for a bottle installation
    pub fn new_bottle(tap: &str, on_request: bool, dependencies: Vec<RuntimeDependency>) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        Self {
            homebrew_version: env!("CARGO_PKG_VERSION").to_string(),
            installed_as_dependency: !on_request,
            installed_on_request: on_request,
            install_time: now,
            source: ReceiptSource {
                tap: tap.to_string(),
                path: None,
                versions: Vec::new(),
                tap_git_head: None,
            },
            runtime_dependencies: dependencies,
            poured_from_bottle: true,
            built_as_bottle: true,
            changed_files: Vec::new(),
            linkage_files: Vec::new(),
            built_prefix: None,
            padded_prefix: None,
            arch: stout_util::Arch::current().as_bottle().to_string(),
            used_options: Vec::new(),
        }
    }

    /// Create a new receipt for a source-built installation
    pub fn new_source(tap: &str, on_request: bool, dependencies: Vec<RuntimeDependency>) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        Self {
            homebrew_version: env!("CARGO_PKG_VERSION").to_string(),
            installed_as_dependency: !on_request,
            installed_on_request: on_request,
            install_time: now,
            source: ReceiptSource {
                tap: tap.to_string(),
                path: None,
                versions: Vec::new(),
                tap_git_head: None,
            },
            runtime_dependencies: dependencies,
            poured_from_bottle: false, // Built from source
            built_as_bottle: false,
            changed_files: Vec::new(),
            linkage_files: Vec::new(),
            built_prefix: None,
            padded_prefix: None,
            arch: stout_util::Arch::current().as_bottle().to_string(),
            used_options: Vec::new(),
        }
    }
}

/// Write an INSTALL_RECEIPT.json file
pub fn write_receipt(install_path: impl AsRef<Path>, receipt: &InstallReceipt) -> Result<()> {
    let path = install_path.as_ref().join("INSTALL_RECEIPT.json");
    let json = serde_json::to_string_pretty(receipt)?;
    // Write atomically so an interrupted install cannot leave a truncated
    // receipt that later fails to parse.
    stout_state::write_atomic(&path, json).map_err(|e| crate::Error::Other(e.to_string()))?;
    Ok(())
}

/// Read an existing INSTALL_RECEIPT.json (used in tests).
#[cfg(test)]
pub fn read_receipt(install_path: impl AsRef<Path>) -> Result<InstallReceipt> {
    let path = install_path.as_ref().join("INSTALL_RECEIPT.json");
    let json = std::fs::read_to_string(&path)?;
    let receipt: InstallReceipt = serde_json::from_str(&json)?;
    Ok(receipt)
}
