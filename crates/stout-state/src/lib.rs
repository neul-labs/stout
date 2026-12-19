//! stout-state: Local state management for stout
//!
//! This crate handles:
//! - User configuration (config.toml)
//! - Installed packages tracking (installed.toml)
//! - Tap management (taps.toml)
//! - Lockfile support (stout.lock)
//! - Package history tracking (history.json)
//! - Directory paths and defaults
//!
//! ## Shared helpers
//!
//! Two cross-cutting helpers are exposed for use by CLI and sibling crates so
//! that persisted state stays crash-safe and correctly timestamped:
//!
//! - [`write_atomic`] writes a state file via a same-directory temp file +
//!   rename, and [`StateLock`] provides a dependency-free advisory lock. Every
//!   state type writes through both, either via `save` (which serialises the
//!   write) or via `update`/`update_with` (which serialise the whole
//!   load -> mutate -> save cycle, and are what mutation sites should use).
//! - [`now_rfc3339`] / [`now_timestamp`] produce a correct, lexicographically
//!   sortable RFC 3339 UTC timestamp (use these instead of hand-rolled epoch
//!   arithmetic).

pub mod caskroom;
pub mod cellar;
mod config;
mod error;
mod history;
mod installed;
mod io;
mod lockfile;
mod paths;
mod state_file;
mod tap;
pub mod timestamp;
mod time;
mod version;

#[cfg(test)]
mod tests;

pub use caskroom::{
    caskroom_path, count_caskroom_casks, metadata_dir, metadata_file, read_install_metadata,
    register_cask_in_caskroom, scan_caskroom, unregister_cask_from_caskroom,
    write_install_metadata, InstalledBrewCask,
};
pub use cellar::{
    count_cellar_packages, parse_brew_receipt, scan_cellar, scan_cellar_detailed,
    scan_cellar_package, timestamp_to_iso, BrewReceipt, BrewRuntimeDep, CellarPackage,
};
pub use config::{unknown_keys, Config, SyncConfig};
pub use error::{Error, Result};
pub use history::{HistoryAction, HistoryEntry, PackageHistory};
pub use installed::{InstalledPackage, InstalledPackages};
pub use io::{
    sync_dir, write_atomic, write_atomic_private, write_atomic_unsynced, StateLock,
    DEFAULT_LOCK_TIMEOUT, STALE_LOCK_AGE,
};
pub use lockfile::{LockedPackage, Lockfile};
pub use paths::{detect_homebrew_prefix, is_safe_component, Paths};
pub use state_file::{Format, Missing, Privacy, StateData, StateFile};
pub use tap::{Tap, TapManager};
pub use time::{now_rfc3339, now_timestamp, now_unix_secs, rfc3339_from_unix};
pub use version::{
    bare_version, compare_bare_versions, compare_package_versions, compare_versions,
    split_version_revision, version_string,
};
