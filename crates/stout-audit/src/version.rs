//! Version comparison utilities for vulnerability matching

pub use stout_state::{compare_bare_versions, compare_versions};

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
    let constraints = split_constraints(range);

    if constraints.is_empty() {
        return true; // No constraints means affected
    }

    let has_operators = constraints.iter().any(|c| {
        c.starts_with(">=")
            || c.starts_with("<=")
            || c.starts_with('>')
            || c.starts_with('<')
            || c.starts_with('=')
            || c.starts_with("~>")
            || c.starts_with('^')
            || c.starts_with("!=")
            || c.contains('*')
            || c.contains('!')
            || c.contains('~')
            || c.contains('^')
    });

    // A bare list of versions (`"1.0, 1.1, 1.2"`) means "any of these".
    if !has_operators {
        return constraints
            .iter()
            .any(|c| compare_bare_versions(version, c) == std::cmp::Ordering::Equal);
    }

    for constraint in &constraints {
        let c = constraint.as_str();

        let satisfied = if let Some(v) = c.strip_prefix(">=") {
            compare_versions(version, v.trim()) != std::cmp::Ordering::Less
        } else if let Some(v) = c.strip_prefix("<=") {
            compare_versions(version, v.trim()) != std::cmp::Ordering::Greater
        } else if let Some(v) = c.strip_prefix('>') {
            compare_versions(version, v.trim()) == std::cmp::Ordering::Greater
        } else if let Some(v) = c.strip_prefix('<') {
            compare_versions(version, v.trim()) == std::cmp::Ordering::Less
        } else if let Some(v) = c.strip_prefix("~>") {
            version_satisfies_pessimistic(version, v.trim())
        } else if let Some(v) = c.strip_prefix('^') {
            version_satisfies_caret(version, v.trim())
        } else if let Some(v) = c.strip_prefix('=') {
            compare_bare_versions(version, v.trim()) == std::cmp::Ordering::Equal
        } else if c.contains('*') || c.contains('!') || c.contains('~') || c.contains('^') {
            // Unrecognised operator or glob: fail closed by reporting the
            // version as affected rather than risk hiding a vulnerability.
            return true;
        } else {
            // A bare version is an exact match, including rebuilds of it.
            compare_bare_versions(version, c) == std::cmp::Ordering::Equal
        };

        if !satisfied {
            return false;
        }
    }

    true
}

/// Split a range expression into individual constraints.
///
/// Constraints may be separated by commas, semicolons, or whitespace
/// (`">=1.0 <2.0"`). When an operator is separated from its version by
/// whitespace (`">= 1.0"`), the two tokens are rejoined.
fn split_constraints(range: &str) -> Vec<String> {
    fn is_operator(word: &str) -> bool {
        matches!(word, ">=" | "<=" | ">" | "<" | "=" | "~>" | "^" | "!=")
    }

    let mut constraints = Vec::new();
    for chunk in range.split([',', ';']) {
        let mut pending_op: Option<&str> = None;
        for word in chunk.split_whitespace() {
            if is_operator(word) {
                if let Some(op) = pending_op.replace(word) {
                    // Two operators in a row: keep the dangling one so the
                    // evaluator treats it as unrecognised and fails closed.
                    constraints.push(op.to_string());
                }
            } else if let Some(op) = pending_op.take() {
                constraints.push(format!("{op}{word}"));
            } else {
                constraints.push(word.to_string());
            }
        }
        if let Some(op) = pending_op {
            constraints.push(op.to_string());
        }
    }
    constraints
}

/// Parse the numeric components of a version, ignoring any suffix such as
/// `-alpha` or `_1`. Returns `None` if the version does not start numerically.
fn numeric_components(version: &str) -> Option<Vec<u64>> {
    let mut components = Vec::new();
    for part in version.split('.') {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            if components.is_empty() {
                return None;
            }
            break;
        }
        components.push(digits.parse().ok()?);
    }
    if components.is_empty() {
        None
    } else {
        Some(components)
    }
}

/// Upper bound for a pessimistic (`~>`) constraint, following RubyGems
/// semantics: increment the second-to-last numeric component and drop the
/// rest. `~> 1.2.3` means `>= 1.2.3, < 1.3`; `~> 1.2` means `>= 1.2, < 2`.
fn pessimistic_upper(version: &str) -> Option<String> {
    let mut nums = numeric_components(version)?;
    let index = if nums.len() == 1 { 0 } else { nums.len() - 2 };
    nums[index] = nums[index].checked_add(1)?;
    nums.truncate(index + 1);
    Some(
        nums.iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join("."),
    )
}

/// Upper bound for a caret (`^`) constraint: the next major release.
fn caret_upper(version: &str) -> Option<String> {
    let mut nums = numeric_components(version)?;
    nums[0] = nums[0].checked_add(1)?;
    Some(nums[0].to_string())
}

fn version_satisfies_pessimistic(version: &str, spec: &str) -> bool {
    let lower_ok = compare_versions(version, spec) != std::cmp::Ordering::Less;
    match pessimistic_upper(spec) {
        Some(upper) => lower_ok && compare_versions(version, &upper) == std::cmp::Ordering::Less,
        None => true,
    }
}

fn version_satisfies_caret(version: &str, spec: &str) -> bool {
    let lower_ok = compare_versions(version, spec) != std::cmp::Ordering::Less;
    match caret_upper(spec) {
        Some(upper) => lower_ok && compare_versions(version, &upper) == std::cmp::Ordering::Less,
        None => true,
    }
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
    fn test_version_in_range_matches_revision_suffixed_installs() {
        // A rebuild of the affected release is still the affected release.
        assert!(version_in_range("1.2.3_1", "1.2.3"));
        assert!(version_in_range("1.2.3_1", "=1.2.3"));
        assert!(version_in_range("1.2.3_2", "1.0, 1.2.3"));
        assert!(version_affected("1.2.3_1", Some("1.2.3"), None));
        // Different bases still do not match.
        assert!(!version_in_range("1.2.4_1", "1.2.3"));
    }

    #[test]
    fn test_version_in_range_fails_closed_on_unknown_operators() {
        // Unrecognised constraint syntax must not report "not affected".
        assert!(version_in_range("2.5", "!=2.5"));
        assert!(version_in_range("1.0", "*"));
        assert!(version_in_range("1.0", ">=1.0, !2.0"));
    }

    #[test]
    fn test_version_in_range_space_separated() {
        assert!(version_in_range("1.5", ">=1.0 <2.0"));
        assert!(!version_in_range("0.5", ">=1.0 <2.0"));
        assert!(!version_in_range("2.5", ">=1.0 <2.0"));
        assert!(version_in_range("1.5", ">= 1.0, < 2.0"));
        assert!(!version_in_range("2.5", ">= 1.0 < 2.0"));
    }

    #[test]
    fn test_version_in_range_exact_operator() {
        assert!(version_in_range("1.2.3", "=1.2.3"));
        assert!(!version_in_range("1.2.4", "=1.2.3"));
        assert!(version_in_range("1.2", "= 1.2.0"));
    }

    #[test]
    fn test_version_in_range_pessimistic() {
        assert!(version_in_range("1.2.3", "~> 1.2.3"));
        assert!(version_in_range("1.2.9", "~> 1.2.3"));
        assert!(!version_in_range("1.3.0", "~> 1.2.3"));
        assert!(!version_in_range("1.2.2", "~> 1.2.3"));

        assert!(version_in_range("1.2", "~> 1.2"));
        assert!(version_in_range("1.9", "~> 1.2"));
        assert!(!version_in_range("2.0", "~> 1.2"));
    }

    #[test]
    fn test_version_in_range_caret() {
        assert!(version_in_range("1.2.3", "^1.2.3"));
        assert!(version_in_range("1.9.0", "^1.2.3"));
        assert!(!version_in_range("2.0.0", "^1.2.3"));
        assert!(!version_in_range("1.2.2", "^1.2.3"));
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
