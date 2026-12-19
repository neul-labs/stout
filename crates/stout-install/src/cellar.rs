//! Cellar scanning and Homebrew receipt parsing.
//!
//! The implementation lives in `stout-state` so installed-state loading can
//! reconcile against the Cellar without a dependency cycle.

pub use stout_state::cellar::*;
