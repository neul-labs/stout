//! Error types for stout-bundle

use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Error, Debug)]
pub enum Error {
    #[error("Brewfile not found: {0}")]
    BrewfileNotFound(String),

    #[error("Parse error: {0}")]
    ParseError(String),

    #[error("Ruby parse error: {0}")]
    RubyError(String),

    #[error("Snapshot error: {0}")]
    SnapshotError(String),

    #[error("Snapshot not found: {0}")]
    SnapshotNotFound(String),

    #[error("Invalid snapshot name: {0}")]
    InvalidSnapshotName(String),

    #[error("Snapshot contains an invalid package name: {0}")]
    InvalidSnapshotPackage(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("state error: {0}")]
    State(#[from] stout_state::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}
