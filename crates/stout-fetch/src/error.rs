//! Error types for stout-fetch

use thiserror::Error;

#[derive(Error, Debug)]
pub enum Error {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Checksum mismatch for {path}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        path: String,
        expected: String,
        actual: String,
    },

    #[error(
        "No checksum available for {path}: refusing to accept an unverified download \
         (pass --no-verify to override)"
    )]
    MissingChecksum { path: String },

    #[error("Download failed: {0}")]
    DownloadFailed(String),

    #[error("Download stalled: {0}")]
    Stalled(String),

    #[error("File not found in cache: {0}")]
    NotInCache(String),

    #[error("Invalid input: {0}")]
    InvalidInput(String),
}

pub type Result<T> = std::result::Result<T, Error>;
