//! UTC timestamps in the `YYYY-MM-DDTHH:MM:SSZ` format used in stout's state
//! files.

use jiff::Timestamp;

const FORMAT: &str = "%Y-%m-%dT%H:%M:%SZ";

/// The current time as an ISO 8601 UTC string, e.g. `2025-01-01T00:00:00Z`.
pub fn now_utc() -> String {
    Timestamp::now().strftime(FORMAT).to_string()
}

/// Format Unix seconds as an ISO 8601 UTC string. Out-of-range values
/// format as the Unix epoch.
pub fn format_utc(secs: i64) -> String {
    Timestamp::from_second(secs)
        .unwrap_or(Timestamp::UNIX_EPOCH)
        .strftime(FORMAT)
        .to_string()
}

/// True if `s` has the shape `YYYY-MM-DDTHH:MM:SSZ`.
pub fn is_iso8601_utc(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 20
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'T',
            13 | 16 => *c == b':',
            19 => *c == b'Z',
            _ => c.is_ascii_digit(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_timestamps() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_735_689_600), "2025-01-01T00:00:00Z");
        // Leap day and a 31st, which the old 30-day-month math could not produce.
        assert_eq!(format_utc(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(format_utc(1_798_761_599), "2026-12-31T23:59:59Z");
    }

    #[test]
    fn now_has_the_expected_shape() {
        let now = now_utc();
        assert!(is_iso8601_utc(&now), "{now}");
    }

    #[test]
    fn shape_check_rejects_other_formats() {
        assert!(is_iso8601_utc("2025-01-01T00:00:00Z"));
        assert!(!is_iso8601_utc("2025-01-01 00:00:00 UTC"));
        assert!(!is_iso8601_utc("2025-1-01T00:00:00Z"));
    }
}
