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
///
/// The range check has to happen in `from_second`: it validates the instant,
/// while `from_nanosecond` only checks the second count fits an `i64` and then
/// formats unchecked, which panics on a year past 9999. Receipt timestamps are
/// third-party input (a millisecond value such as `1700000000000` is a common
/// mistake), so the fallback has to be reachable.
pub fn rfc3339_from_unix(secs: u64) -> String {
    let ts = i64::try_from(secs)
        .ok()
        .and_then(|secs| jiff::Timestamp::from_second(secs).ok())
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    ts.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Current time as whole UNIX epoch seconds (for numeric consumers).
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_in_range_epoch_seconds() {
        assert_eq!(rfc3339_from_unix(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(rfc3339_from_unix(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn out_of_range_epoch_seconds_fall_back_to_epoch() {
        // 253402300800 is 10000-01-01: past the range jiff can format.
        assert_eq!(rfc3339_from_unix(253_402_300_800), "1970-01-01T00:00:00Z");
        // A millisecond timestamp, the realistic way to hit this.
        assert_eq!(rfc3339_from_unix(1_700_000_000_000), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_from_unix(u64::MAX), "1970-01-01T00:00:00Z");
    }
}
