//! stout-fetch: Download management for stout
//!
//! This crate handles:
//! - Parallel bottle downloads
//! - Checksum verification
//! - Download progress reporting
//! - Local download cache

mod cache;
mod client;
mod error;
mod manifest;
mod progress;
mod verify;

#[cfg(test)]
mod tests;

pub use cache::DownloadCache;
pub use client::{
    allow_local_source_root, bottle_download_identity, BottleDownloadEvent, BottleSpec,
    DownloadClient, FileDownload, FileDownloader,
};
pub use error::{Error, Result};
pub use manifest::{BottleManifest, MAX_MANIFEST_SIZE};
pub use progress::{DownloadProgress, ProgressReporter};
pub use verify::{
    invalidate_verified_hash, record_verified_hash, verify_sha256, verify_sha256_cached,
};
