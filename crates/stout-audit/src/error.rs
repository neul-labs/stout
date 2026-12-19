//! Error types for stout-audit

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Vulnerability database not found at {0}")]
    DatabaseNotFound(PathBuf),

    #[error("Failed to open database: {0}")]
    DatabaseOpen(#[from] rusqlite::Error),

    #[error("Failed to decompress database: {0}")]
    Decompress(String),

    #[error("Vulnerability database checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },

    #[error("Vulnerability database is corrupt or not a SQLite database")]
    CorruptDatabase,

    #[error("Network error: {0}")]
    Network(#[from] reqwest::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Formula not found: {0}")]
    FormulaNotFound(String),

    #[error("No vulnerability data available for formula: {0}")]
    NoVulnData(String),

    #[error("HTTP configuration error: {0}")]
    Config(String),

    #[error("State error: {0}")]
    State(#[from] stout_state::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
