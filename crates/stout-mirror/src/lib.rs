//! Offline mirror support for stout
//!
//! This crate provides functionality to:
//! - Create local mirrors with specific packages
//! - Serve mirrors via built-in HTTP server
//! - Verify the signatures a mirror preserves from its upstream index
//!
//! Consuming a mirror bundle lives in the `stout` CLI (`mirror_bundle`), which
//! resolves bundle paths into ordinary `file://` downloads so they flow through
//! the same fetch/verify path as every other artifact.

mod create;
mod error;
mod fsutil;
mod manifest;
#[cfg(feature = "serve")]
mod serve;
mod verify;

pub use create::{create_mirror, detect_platform, MirrorConfig};
pub use error::{Error, Result};
pub use fsutil::{safe_join, sha256_file, validate_relative_path};
pub use manifest::{BottleInfo, CaskInfo, MirrorManifest, PackageInfo};
#[cfg(feature = "serve")]
pub use serve::{serve_mirror, ServeConfig};
pub use verify::{verify_mirror_signature, verify_upstream_signature};
