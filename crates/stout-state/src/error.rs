//! Error types for stout-state

use thiserror::Error;

#[derive(Error, Debug)]
pub enum Error {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("TOML parse error: {0}")]
    TomlParse(#[from] toml::de::Error),

    #[error("TOML serialize error: {0}")]
    TomlSerialize(#[from] toml::ser::Error),

    #[error("JSON parse error: {0}")]
    JsonParse(#[from] serde_json::Error),

    #[error("state file is locked by another process: {0}")]
    LockBusy(String),

    #[error("Config not found: {0}")]
    ConfigNotFound(String),

    #[error("Invalid config: {0}")]
    InvalidConfig(String),

    #[error("unsupported lockfile version {found}; this stout writes version {supported}")]
    UnsupportedLockfileVersion { found: u32, supported: u32 },

    #[error("invalid lockfile: {0}")]
    InvalidLockfile(String),

    /// Generic state error with a caller-supplied message.
    ///
    /// Used by `update`/`update_with` closures that need to abort a
    /// read-modify-write with a domain error; the message is rendered verbatim.
    #[error("{0}")]
    State(String),
}

pub type Result<T> = std::result::Result<T, Error>;
