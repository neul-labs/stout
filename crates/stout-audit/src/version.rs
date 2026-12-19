//! Version comparison utilities for vulnerability matching

pub use stout_state::compare_versions;

/// Check if an installed version is affected by a vulnerability
///
/// Returns true if the installed version is potentially affected. Uses
/// conservative (fail-closed) matching: when a range is unrecognised or
/// ambiguous, the package is treated as affected so a vulnerability is never
/// silently hidden.
pub fn version_affected(
    installed: &str,
    affected_range: Option<&str>,
    fixed_version: Option<&str>,
) -> bool {
    let mut had_signal = false;
    let mut affected = false;

    // If we have an affected range, parse and check it.
    if let Some(range) = affected_range {
        if !range.trim().is_empty() {
            had_signal = true;
            if version_in_range(installed, range) {
                affected = true;
            }
        }
    }

    // A fixed version is an independent (OR) signal. It is deliberately not
    // given precedence over the range: advisories that fix multiple branches
    // store a single `fixed_version`, and short-circuiting on it would hide the
    // other affected branch.
    if let Some(fixed) = fixed_version {
        if !fixed.is_empty() {
            had_signal = true;
            if compare_versions(installed, fixed) == std::cmp::Ordering::Less {
                affected = true;
            }
        }
    }

    // If no version info was available at all, conservatively assume affected.
    if !had_signal {
        return true;
    }

    affected
}

/// Check if a version is in a given range expression
fn version_in_range(version: &str, range: &str) -> bool {
    // Handle common range formats:
    // - ">=1.0, <2.0"
    // - ">=1.0; <2.0"
    // - "1.0, 1.1, 1.2" (explicit versions)
    // - ">= 1.0"
    // - "< 2.0"
    // - "<= 1.5"

    let constraints: Vec<&str> = range
        .split([',', ';'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    if constraints.is_empty() {
        return true; // No constraints means affected
    }

    // Check if it looks like explicit versions (no operators)
    let has_operators = constraints.iter().any(|c| {
        c.starts_with(">=") || c.starts_with("<=") || c.starts_with('>') || c.starts_with('<')
    });

    if !has_operators {
        // Explicit version list (e.g. "1.0, 1.1") *or* a construct we do not
        // understand. If any token is not a plain version, fail closed rather
        // than risk reporting "not affected".
        let all_plain_versions = constraints.iter().all(|c| {
            !c.starts_with('=')
                && !c.contains('*')
                && !c.contains('!')
                && !c.contains('~')
                && !c.contains('^')
                && !c.contains(' ')
        });
        if !all_plain_versions {
            return true;
        }
        return constraints
            .iter()
            .any(|c| compare_versions(version, c) == std::cmp::Ordering::Equal);
    }

    // Range constraints - all must be satisfied
    for constraint in constraints {
        let constraint = constraint.trim();

        if let Some(v) = constraint.strip_prefix(">=") {
            let v = v.trim();
            if compare_versions(version, v) == std::cmp::Ordering::Less {
                return false;
            }
        } else if let Some(v) = constraint.strip_prefix("<=") {
            let v = v.trim();
            if compare_versions(version, v) == std::cmp::Ordering::Greater {
                return false;
            }
        } else if let Some(v) = constraint.strip_prefix('>') {
            let v = v.trim();
            if compare_versions(version, v) != std::cmp::Ordering::Greater {
                return false;
            }
        } else if let Some(v) = constraint.strip_prefix('<') {
            let v = v.trim();
            if compare_versions(version, v) != std::cmp::Ordering::Less {
                return false;
            }
        } else {
            // A token we cannot interpret inside an operator-bearing range.
            // Fail closed rather than silently ignoring it.
            return true;
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version_in_range() {
        assert!(version_in_range("1.5", ">=1.0, <2.0"));
        assert!(!version_in_range("0.5", ">=1.0, <2.0"));
        assert!(!version_in_range("2.5", ">=1.0, <2.0"));

        assert!(version_in_range("1.0", "1.0, 1.1, 1.2"));
        assert!(version_in_range("1.2", "1.0, 1.1, 1.2"));
        assert!(!version_in_range("1.3", "1.0, 1.1, 1.2"));
    }

    #[test]
    fn test_version_in_range_trailing_zero_equivalence() {
        // A version that differs only by trailing zero components must be
        // treated as equal, so `<=1.0` still matches `1.0.0` (no false
        // negative).
        assert!(version_in_range("1.0.0", "<=1.0"));
        assert!(version_in_range("1.0", "<=1.0.0"));
        assert!(version_in_range("2.0.0", ">=1.0.0, <3.0"));
        assert!(!version_in_range("3.0.0", ">=1.0.0, <3.0"));
        // Explicit equality lists honour the same equivalence.
        assert!(version_in_range("1.0.0", "1.0, 1.1"));
        assert!(version_in_range("1.0", "1.0.0, 1.1"));
    }

    #[test]
    fn test_version_affected_trailing_zero_false_negative() {
        // Regression: this used to report "not affected".
        assert!(version_affected("1.0.0", Some("<=1.0"), None));
    }

    #[test]
    fn test_version_in_range_fails_closed_on_unknown_operators() {
        // Unrecognised constraint syntax must not report "not affected".
        assert!(version_in_range("2.5", "!=2.5"));
        assert!(version_in_range("1.0", "*"));
        assert!(version_in_range("1.0", "=1.0"));
        assert!(version_in_range("1.0", "2.0 3.0"));
        assert!(version_in_range("1.0", ">=1.0, !2.0"));
    }

    #[test]
    fn test_version_affected_unions_range_and_fixed() {
        // A version outside the range but below `fixed` is still reported
        // affected (fail-closed) rather than hidden by fixed precedence.
        assert!(version_affected("1.5", Some(">=2.0, <3.0"), Some("2.5")));
        // Outside both signals -> not affected.
        assert!(!version_affected("3.5", Some(">=1.0, <2.0"), Some("1.5")));
    }

    #[test]
    fn test_version_affected() {
        // Fixed version specified
        assert!(version_affected("1.0", None, Some("1.5")));
        assert!(!version_affected("2.0", None, Some("1.5")));

        // Range specified
        assert!(version_affected("1.5", Some(">=1.0, <2.0"), None));
        assert!(!version_affected("2.5", Some(">=1.0, <2.0"), None));

        // Both specified - fixed takes precedence
        assert!(!version_affected("2.0", Some(">=1.0, <2.0"), Some("1.5")));
    }
}
