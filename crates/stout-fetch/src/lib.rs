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
mod progress;
mod verify;

#[cfg(test)]
mod tests;

pub use cache::DownloadCache;
pub use client::{
    allow_local_source_root, BottleSpec, DownloadClient, FileDownload, FileDownloader,
};
pub use error::{Error, Result};
pub use progress::{DownloadProgress, ProgressReporter};
pub use verify::{
    invalidate_verified_hash, record_verified_hash, verify_sha256, verify_sha256_cached,
};
