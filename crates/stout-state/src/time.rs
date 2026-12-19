//! Correct, sortable timestamps for persisted state.
//!
//! Previously several modules hand-rolled timestamps from
//! `SystemTime::now().duration_since(UNIX_EPOCH)` using a 365-day year and a
//! 30-day month, which produced the wrong calendar date. These helpers use
//! `jiff` to emit a genuine RFC 3339 / ISO 8601 UTC string.
//!
//! The output format is fixed-width (`YYYY-MM-DDTHH:MM:SSZ`), so lexicographic
//! ordering of these strings matches chronological ordering of the instants
//! they represent. That property is relied on when history/state files are
//! sorted as text.

use std::time::{SystemTime, UNIX_EPOCH};

/// Current UTC time as a sortable RFC 3339 string, e.g. `2026-09-28T12:34:56Z`.
///
/// Lexicographic comparison of the returned strings is chronological.
pub fn now_rfc3339() -> String {
    jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// Alias for [`now_rfc3339`] for callers that prefer a generic name.
pub fn now_timestamp() -> String {
    now_rfc3339()
}

/// Convert a UNIX epoch second count into a sortable RFC 3339 UTC string.
///
/// Useful for normalising legacy state files that stored raw epoch seconds.
/// Out-of-range values fall back to the epoch itself rather than panicking.
pub fn rfc3339_from_unix(secs: u64) -> String {
    let nanos = i128::from(secs) * 1_000_000_000;
    match jiff::Timestamp::from_nanosecond(nanos) {
        Ok(ts) => ts.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
        Err(_) => jiff::Timestamp::UNIX_EPOCH
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string(),
    }
}

/// Current time as whole UNIX epoch seconds (for numeric consumers).
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
