//! Version comparison utilities for vulnerability matching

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

/// Compare two version strings
///
/// Returns Ordering::Less if v1 < v2, Equal if v1 == v2, Greater if v1 > v2
///
/// Handles Homebrew revision syntax: `1.24.4_1` means version 1.24.4, revision 1.
pub fn compare_versions(v1: &str, v2: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    // Extract revisions first
    let (base1, rev1) = split_revision(v1);
    let (base2, rev2) = split_revision(v2);

    // Parse and compare base versions.
    let parts1 = parse_version(&base1);
    let parts2 = parse_version(&base2);

    for (p1, p2) in parts1.iter().zip(parts2.iter()) {
        match p1.cmp(p2) {
            Ordering::Equal => continue,
            other => return other,
        }
    }

    // Handle remaining parts after common prefix. Trailing zero components in
    // the shorter version are equivalent to leading zero components in the
    // extra tail, so drop those first: this makes `1.0 == 1.0.0` (a security
    // false-negative fix) while still ordering pre-releases correctly
    // (`1.0-a1 < 1.0`, `1.0.0-a1 < 1.0`).
    if parts1.len() != parts2.len() {
        let (longer, shorter_len, is_v1_longer) = if parts1.len() > parts2.len() {
            (&parts1, parts2.len(), true)
        } else {
            (&parts2, parts1.len(), false)
        };

        let mut extra = &longer[shorter_len..];
        while matches!(extra.first(), Some(VersionPart::Number(0))) {
            extra = &extra[1..];
        }

        if extra.is_empty() {
            // The versions differ only by trailing zeros; base versions are
            // equal, so defer to the revision comparison below.
            return rev1.cmp(&rev2);
        }

        // Check if the extra parts start with a pre-release
        if matches!(extra.first(), Some(VersionPart::PreRelease(_))) {
            return if is_v1_longer {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }

        return if is_v1_longer {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }

    // Base versions are equal - compare revisions
    rev1.cmp(&rev2)
}

/// Split a version string into (base_version, revision)
///
/// Homebrew uses `_N` suffix for revisions (e.g., `1.24.4_1` = version 1.24.4, revision 1).
/// If no revision suffix, returns (version, 0).
fn split_revision(v: &str) -> (String, u64) {
    // Remove common prefixes
    let v = v.trim_start_matches('v').trim_start_matches('V');

    // Look for revision suffix: _N where N is purely numeric
    if let Some(underscore_pos) = v.rfind('_') {
        let base = &v[..underscore_pos];
        let suffix = &v[underscore_pos + 1..];
        if let Ok(rev) = suffix.parse::<u64>() {
            return (base.to_string(), rev);
        }
    }

    (v.to_string(), 0)
}

/// Parse a version string (without revision) into comparable parts
fn parse_version(v: &str) -> Vec<VersionPart> {
    let mut parts = Vec::new();

    // Split on common separators
    for segment in v.split(['.', '-', '_']) {
        if segment.is_empty() {
            continue;
        }

        // Try to parse as number first
        if let Ok(num) = segment.parse::<u64>() {
            parts.push(VersionPart::Number(num));
        } else {
            // Check for pre-release indicators
            let lower = segment.to_lowercase();
            if let Some((kind, num)) = parse_pre_release(&lower) {
                parts.push(VersionPart::PreRelease(kind));
                if let Some(num) = num {
                    parts.push(VersionPart::Number(num));
                }
            } else if lower == "dev" || lower == "snapshot" {
                parts.push(VersionPart::PreRelease(PreRelease::Dev));
            } else {
                parts.push(VersionPart::String(segment.to_string()));
            }
        }
    }

    parts
}

/// Recognise a pre-release segment such as `alpha`, `beta2`, `rc10` or `b1`.
///
/// Returns the pre-release kind and its number, if the segment has one.
/// The long forms (`alpha`, `beta`, `rc`, `pre`) match as a prefix, as before;
/// a number right after them is kept (`rc1 < rc2 < rc10`). The single-letter
/// forms (`a`, `b`) only match when the rest of the segment is empty or numeric,
/// so words like `build`, `armv7` or a git hash such as `a1b2c3` are not
/// mistaken for pre-releases.
fn parse_pre_release(lower: &str) -> Option<(PreRelease, Option<u64>)> {
    const LONG: [(&str, PreRelease); 4] = [
        ("alpha", PreRelease::Alpha),
        ("beta", PreRelease::Beta),
        ("rc", PreRelease::RC),
        ("pre", PreRelease::RC),
    ];
    const SHORT: [(&str, PreRelease); 2] = [("a", PreRelease::Alpha), ("b", PreRelease::Beta)];

    for (prefix, kind) in LONG {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return Some((kind, rest.parse::<u64>().ok()));
        }
    }

    for (prefix, kind) in SHORT {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.is_empty() {
                return Some((kind, None));
            }
            if rest.bytes().all(|b| b.is_ascii_digit()) {
                return Some((kind, rest.parse::<u64>().ok()));
            }
        }
    }

    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VersionPart {
    Number(u64),
    PreRelease(PreRelease),
    String(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PreRelease {
    Dev,   // dev, snapshot (lowest)
    Alpha, // alpha, a
    Beta,  // beta, b
    RC,    // rc, pre
}

impl PartialOrd for VersionPart {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for VersionPart {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        use VersionPart::*;

        match (self, other) {
            (Number(a), Number(b)) => a.cmp(b),
            (PreRelease(a), PreRelease(b)) => a.cmp(b),
            (String(a), String(b)) => a.cmp(b),

            // Numbers are greater than pre-releases
            (Number(_), PreRelease(_)) => Ordering::Greater,
            (PreRelease(_), Number(_)) => Ordering::Less,

            // Strings are compared with numbers lexicographically
            (Number(n), String(s)) => n.to_string().cmp(s),
            (String(s), Number(n)) => s.cmp(&n.to_string()),

            // Pre-releases are less than strings
            (PreRelease(_), String(_)) => Ordering::Less,
            (String(_), PreRelease(_)) => Ordering::Greater,
        }
    }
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
    fn test_compare_versions() {
        use std::cmp::Ordering::*;

        assert_eq!(compare_versions("1.0", "2.0"), Less);
        assert_eq!(compare_versions("2.0", "1.0"), Greater);
        assert_eq!(compare_versions("1.0", "1.0"), Equal);

        assert_eq!(compare_versions("1.0.0", "1.0.1"), Less);
        assert_eq!(compare_versions("1.0.10", "1.0.2"), Greater);
        // Trailing zero components are insignificant.
        assert_eq!(compare_versions("1.0", "1.0.0"), Equal);
        assert_eq!(compare_versions("1.0.0", "1.0"), Equal);
        assert_eq!(compare_versions("1.0.0.0", "1.0"), Equal);

        assert_eq!(compare_versions("1.0-alpha", "1.0"), Less);
        assert_eq!(compare_versions("1.0-beta", "1.0-alpha"), Greater);
        assert_eq!(compare_versions("1.0-rc1", "1.0-beta"), Greater);

        assert_eq!(compare_versions("v1.0", "1.0"), Equal);
    }

    #[test]
    fn test_pre_release_numbers() {
        use std::cmp::Ordering::*;

        assert_eq!(compare_versions("1.0-rc1", "1.0-rc2"), Less);
        assert_eq!(compare_versions("1.0-rc2", "1.0-rc10"), Less);
        assert_eq!(compare_versions("2.0-beta2", "2.0-beta10"), Less);
        assert_eq!(compare_versions("2.0-b1", "2.0-b2"), Less);
        assert_eq!(compare_versions("1.0-alpha1", "1.0-alpha2"), Less);
        assert_eq!(compare_versions("1.0-a1", "1.0-a2"), Less);
        assert_eq!(compare_versions("1.0-pre1", "1.0-pre2"), Less);
        assert_eq!(compare_versions("1.0-rc2", "1.0-rc2"), Equal);

        assert_eq!(compare_versions("1.0-alpha", "1.0-beta1"), Less);
        assert_eq!(compare_versions("1.0-beta10", "1.0-rc1"), Less);
        assert_eq!(compare_versions("1.0-rc10", "1.0"), Less);
    }

    #[test]
    fn test_words_are_not_pre_releases() {
        use std::cmp::Ordering::*;

        // "build5" is not "beta 5": it must not sort below the plain release.
        assert_eq!(compare_versions("1.0-build5", "1.0"), Greater);
        assert_eq!(compare_versions("1.0-build5", "1.0-beta1"), Greater);
        assert_eq!(compare_versions("1.0-armv7", "1.0"), Greater);
        // A git short hash starting with "a" is not an alpha.
        assert_eq!(compare_versions("1.0-a1b2c3", "1.0"), Greater);

        assert_eq!(parse_pre_release("build"), None);
        assert_eq!(parse_pre_release("a1b2c3"), None);
        assert_eq!(parse_pre_release("a"), Some((PreRelease::Alpha, None)));
        assert_eq!(parse_pre_release("b2"), Some((PreRelease::Beta, Some(2))));
        assert_eq!(parse_pre_release("rc10"), Some((PreRelease::RC, Some(10))));
    }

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

    #[test]
    fn test_homebrew_revisions() {
        use std::cmp::Ordering::*;

        // Same base version, different revisions
        assert_eq!(compare_versions("1.24.4_1", "1.24.4"), Greater);
        assert_eq!(compare_versions("1.24.4", "1.24.4_1"), Less);
        assert_eq!(compare_versions("1.24.4_0", "1.24.4"), Equal);
        assert_eq!(compare_versions("1.24.4", "1.24.4_0"), Equal);
        assert_eq!(compare_versions("1.24.4_2", "1.24.4_1"), Greater);
        assert_eq!(compare_versions("1.24.4_1", "1.24.4_2"), Less);
        assert_eq!(compare_versions("1.24.4_1", "1.24.4_1"), Equal);

        // Different base versions - revision doesn't override
        assert_eq!(compare_versions("1.24.5", "1.24.4_1"), Greater);
        assert_eq!(compare_versions("1.24.4_1", "1.24.5"), Less);
        assert_eq!(compare_versions("1.24.4_99", "1.24.5"), Less);

        // Complex version with revision
        assert_eq!(compare_versions("1.9.2_1", "1.9.2"), Greater);
        assert_eq!(compare_versions("1.20.1_5", "1.20.1"), Greater);
        assert_eq!(compare_versions("25.8.1_1", "25.8.2"), Less);
    }
}
