//! Canonical version/revision handling.
//!
//! Homebrew encodes a formula rebuild as a `_N` suffix on the version (e.g.
//! `1.2.3_1`). stout stores the *bare* version in `InstalledPackage::version`
//! and the revision separately in `InstalledPackage::revision`. These helpers
//! are the single source of truth for normalising between the two forms so a
//! value like `1.2.3_1` never becomes `1.2.3_1_1`.

/// Strip a single trailing Homebrew revision suffix (`_N`) from a version.
pub fn bare_version(version: &str) -> &str {
    if let Some((base, suffix)) = version.rsplit_once('_') {
        // Only strip a revision that fits the `u32` field callers store it in.
        // A larger suffix is not a revision we can represent, so keep it as
        // part of the version instead of silently truncating it.
        if !base.is_empty()
            && !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u32>().is_ok()
        {
            return base;
        }
    }
    version
}

/// Split a possibly revision-suffixed version into `(bare_version, revision)`.
pub fn split_version_revision(version: &str) -> (String, u32) {
    let bare = bare_version(version);
    if let Some(suffix) = version[bare.len()..].strip_prefix('_') {
        // `bare_version` only strips a suffix that fits in `u32`, so this
        // cannot fall back to 0 and lose an out-of-range revision.
        if let Ok(revision) = suffix.parse() {
            return (bare.to_string(), revision);
        }
    }
    (version.to_string(), 0)
}

/// Canonical Homebrew version string (bare version plus `_N` revision suffix).
///
/// Idempotent: composing an already-suffixed value yields the same string.
pub fn version_string(version: &str, revision: u32) -> String {
    let bare = bare_version(version);
    if revision > 0 {
        format!("{}_{}", bare, revision)
    } else {
        bare.to_string()
    }
}

/// Canonical full version string for an installed package.
///
/// Unlike [`version_string`], this also understands legacy state that stored
/// the `_N` revision suffix inside `version` while leaving `revision` at 0, so
/// `1.2.3_1` is not collapsed to `1.2.3`. Prefer this whenever reading
/// persisted state; use [`version_string`] when composing an explicitly known
/// bare version and revision.
pub fn installed_version_string(version: &str, revision: u32) -> String {
    let (bare, rev) = normalize_version_revision(version, revision);
    version_string(&bare, rev)
}

/// Canonicalize a `(version, revision)` pair before storing or comparing it.
///
/// Same rule as [`installed_version_string`], but returns the pair instead of
/// the composed string. Use it on any value that may have come from persisted
/// state, so a revision is never recorded twice (`1.2.3_1` plus revision 1).
pub fn normalize_version_revision(version: &str, revision: u32) -> (String, u32) {
    let (bare, embedded) = split_version_revision(version);
    let rev = if revision > 0 { revision } else { embedded };
    (bare, rev)
}

/// Compare two package versions, honoring Homebrew's `version_scheme`.
///
/// Upstream bumps the scheme when it renumbers releases, so a higher scheme is
/// always newer regardless of the version string. Equal schemes fall back to
/// [`compare_versions`], which ranks a revision above its base version.
pub fn compare_package_versions(
    scheme1: u32,
    version1: &str,
    revision1: u32,
    scheme2: u32,
    version2: &str,
    revision2: u32,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    match scheme1.cmp(&scheme2) {
        Ordering::Equal => compare_versions(
            // Normalise first: a legacy entry can still carry the `_N` suffix
            // inside `version`, and composing blindly would drop it.
            &installed_version_string(version1, revision1),
            &installed_version_string(version2, revision2),
        ),
        other => other,
    }
}

/// Compare two versions ignoring their Homebrew revision suffix.
///
/// Homebrew encodes a rebuild as a `_N` suffix. An advisory that names the
/// bare version (`1.2.3`) covers every rebuild of it (`1.2.3_1`), so equality
/// checks against advisory ranges must use this ordering rather than
/// `compare_versions`, which ranks revisions above their base.
pub fn compare_bare_versions(v1: &str, v2: &str) -> std::cmp::Ordering {
    compare_versions(bare_version(v1), bare_version(v2))
}

/// Compare two version strings.
///
/// Returns `Ordering::Less` if `v1 < v2`, `Equal` if they are equivalent, and
/// `Greater` if `v1 > v2`.
///
/// Handles Homebrew revision syntax (`1.24.4_1` means version `1.24.4`,
/// revision 1) as well as common pre-release suffixes (`alpha`, `beta`, `rc`,
/// ...). Trailing zero components are insignificant, so `1.0 == 1.0.0`.
pub fn compare_versions(v1: &str, v2: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    // Extract revisions first.
    let (base1, rev1) = split_comparison_revision(v1);
    let (base2, rev2) = split_comparison_revision(v2);

    let parts1 = parse_version(base1);
    let parts2 = parse_version(base2);

    // Versions that do not start with a number (`a1`, `HEAD-abc`, ...) use
    // plain element-wise comparison; the numeric-prefix normalisation below
    // assumes a numeric core.
    if !matches!(parts1.first(), Some(VersionPart::Number(_)))
        || !matches!(parts2.first(), Some(VersionPart::Number(_)))
    {
        return compare_parts_lexicographic(&parts1, &parts2, rev1, rev2);
    }

    // Split each version into its numeric prefix and any pre-release/string
    // suffix. Trailing zero components in the numeric prefix are insignificant
    // (`1.0 == 1.0.0`), and they must be normalised *before* comparing the
    // suffix so that `1.0-alpha == 1.0.0-alpha`.
    let (nums1, suffix1) = split_numeric_prefix(parts1);
    let (nums2, suffix2) = split_numeric_prefix(parts2);

    let width = nums1.len().max(nums2.len());
    for i in 0..width {
        let a = nums1.get(i).copied().unwrap_or(0);
        let b = nums2.get(i).copied().unwrap_or(0);
        if a != b {
            return a.cmp(&b);
        }
    }

    // Compare the suffix element-wise.
    for (p1, p2) in suffix1.iter().zip(suffix2.iter()) {
        match p1.cmp(p2) {
            Ordering::Equal => continue,
            other => return other,
        }
    }

    // A version with no suffix is a release: greater than any pre-release
    // suffix (`1.0 > 1.0-alpha`) but less than an arbitrary identifier suffix
    // (`1.0 < 1.0-amd64`).
    if suffix1.len() != suffix2.len() {
        let shorter_len = suffix1.len().min(suffix2.len());
        let (longer, is_longer_v1) = if suffix1.len() > suffix2.len() {
            (suffix1, true)
        } else {
            (suffix2, false)
        };
        let extra = &longer[shorter_len..];
        let first = &extra[0];
        return match (first, is_longer_v1) {
            // A pre-release suffix sorts below the plain release.
            (VersionPart::PreRelease(_), true) => Ordering::Less,
            (VersionPart::PreRelease(_), false) => Ordering::Greater,
            // Release vs plain identifier.
            (_, true) => Ordering::Greater,
            (_, false) => Ordering::Less,
        };
    }

    // Base versions are equal - compare revisions.
    rev1.cmp(&rev2)
}

/// Element-wise comparison used for versions without a numeric core.
fn compare_parts_lexicographic(
    parts1: &[VersionPart],
    parts2: &[VersionPart],
    rev1: u64,
    rev2: u64,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    for (p1, p2) in parts1.iter().zip(parts2.iter()) {
        match p1.cmp(p2) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    match parts1.len().cmp(&parts2.len()) {
        Ordering::Equal => rev1.cmp(&rev2),
        other => other,
    }
}

/// Split parsed version parts into `(numeric_prefix, non_numeric_suffix)`.
///
/// Trailing zero components are removed from the numeric prefix, since they are
/// insignificant (`1.0.0 == 1.0`).
fn split_numeric_prefix(parts: Vec<VersionPart>) -> (Vec<u64>, Vec<VersionPart>) {
    let split = parts
        .iter()
        .position(|p| !matches!(p, VersionPart::Number(_)))
        .unwrap_or(parts.len());
    let mut nums: Vec<u64> = parts[..split]
        .iter()
        .filter_map(|p| match p {
            VersionPart::Number(n) => Some(*n),
            _ => None,
        })
        .collect();
    while nums.last() == Some(&0) {
        nums.pop();
    }
    (nums, parts[split..].to_vec())
}

/// Split a version string into `(base_version, revision)` for comparison.
///
/// Unlike [`split_version_revision`], this also strips a leading `v`/`V` so
/// `v1.0` compares equal to `1.0`.
fn split_comparison_revision(v: &str) -> (&str, u64) {
    let v = v.trim_start_matches('v').trim_start_matches('V');

    if let Some((base, suffix)) = v.rsplit_once('_') {
        if let Ok(revision) = suffix.parse::<u64>() {
            return (base, revision);
        }
    }

    (v, 0)
}

/// Parse a version string (without revision) into comparable parts.
fn parse_version(v: &str) -> Vec<VersionPart> {
    let mut parts = Vec::new();

    // Split on common separators.
    for segment in v.split(['.', '-', '_']) {
        if segment.is_empty() {
            continue;
        }

        // Try to parse as number first.
        if let Ok(num) = segment.parse::<u64>() {
            parts.push(VersionPart::Number(num));
            continue;
        }

        // Non-numeric segment. Split into digit and alphabetic runs so that
        // mixed segments like `alpha1`, `0a1` or `rc2` keep their numeric
        // suffix (which must be compared, not dropped).
        let mut run = String::new();
        let mut run_is_digit: Option<bool> = None;
        for ch in segment.chars() {
            let is_digit = ch.is_ascii_digit();
            match run_is_digit {
                Some(kind) if kind == is_digit => run.push(ch),
                Some(kind) => {
                    push_run(&run, kind, &mut parts);
                    run.clear();
                    run.push(ch);
                    run_is_digit = Some(is_digit);
                }
                None => {
                    run.push(ch);
                    run_is_digit = Some(is_digit);
                }
            }
        }
        if let Some(kind) = run_is_digit {
            push_run(&run, kind, &mut parts);
        }
    }

    parts
}

/// Push a single digit/alphabetic run onto the parsed parts.
fn push_run(run: &str, is_digit: bool, parts: &mut Vec<VersionPart>) {
    if run.is_empty() {
        return;
    }
    if is_digit {
        if let Ok(num) = run.parse::<u64>() {
            parts.push(VersionPart::Number(num));
        } else {
            // Preserve an overlong numeric component instead of dropping it;
            // otherwise `1.<huge>` would compare equal to `1`.
            let trimmed = run.trim_start_matches('0');
            if trimmed.is_empty() {
                parts.push(VersionPart::Number(0));
            } else {
                parts.push(VersionPart::BigNumber(trimmed.to_string()));
            }
        }
        return;
    }
    let lower = run.to_ascii_lowercase();
    if let Some(kind) = classify_prerelease(&lower, parts) {
        parts.push(VersionPart::PreRelease(kind));
    } else {
        parts.push(VersionPart::String(run.to_string()));
    }
}

/// Classify an alphabetic run as a pre-release marker.
///
/// Only the spelled-out markers `alpha`/`beta`/`rc`/`pre`/`dev`/`snapshot`
/// match on their own. The single-letter shorthands `a`/`b` only match when
/// they directly follow a numeric component (a digit boundary), so arbitrary
/// identifiers such as `amd64` or `build` are not misclassified as alpha/beta
/// releases.
fn classify_prerelease(run: &str, parts: &[VersionPart]) -> Option<PreRelease> {
    match run {
        "alpha" => return Some(PreRelease::Alpha),
        "beta" => return Some(PreRelease::Beta),
        "rc" | "pre" => return Some(PreRelease::RC),
        "dev" | "snapshot" => return Some(PreRelease::Dev),
        _ => {}
    }

    // Single-letter forms are only recognised after a digit boundary.
    let prev_is_number = matches!(parts.last(), Some(VersionPart::Number(_)));
    if prev_is_number {
        match run {
            "a" => return Some(PreRelease::Alpha),
            "b" => return Some(PreRelease::Beta),
            _ => {}
        }
    }

    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VersionPart {
    Number(u64),
    PreRelease(PreRelease),
    String(String),
    /// A numeric run too large for `u64`. Stored as digits (leading zeros
    /// stripped) so it still compares by magnitude instead of disappearing.
    BigNumber(String),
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
            (BigNumber(a), BigNumber(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),

            // A `BigNumber` is larger than any `u64`, so it outranks `Number`.
            (BigNumber(_), Number(_)) => Ordering::Greater,
            (Number(_), BigNumber(_)) => Ordering::Less,

            // Big numbers compare like their decimal spelling against strings.
            (BigNumber(a), String(s)) => a.as_str().cmp(s.as_str()),
            (String(s), BigNumber(a)) => s.as_str().cmp(a.as_str()),
            (BigNumber(_), PreRelease(_)) => Ordering::Greater,
            (PreRelease(_), BigNumber(_)) => Ordering::Less,

            // Numbers are greater than pre-releases.
            (Number(_), PreRelease(_)) => Ordering::Greater,
            (PreRelease(_), Number(_)) => Ordering::Less,

            // Strings are compared with numbers lexicographically.
            (Number(n), String(s)) => n.to_string().cmp(s),
            (String(s), Number(n)) => s.cmp(&n.to_string()),

            // Pre-releases are less than strings.
            (PreRelease(_), String(_)) => Ordering::Less,
            (String(_), PreRelease(_)) => Ordering::Greater,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_and_compose_are_idempotent() {
        assert_eq!(bare_version("1.2.3_1"), "1.2.3");
        assert_eq!(bare_version("1.2.3"), "1.2.3");
        assert_eq!(version_string("1.2.3", 1), "1.2.3_1");
        assert_eq!(version_string("1.2.3_1", 1), "1.2.3_1");
        assert_eq!(version_string("1.2.3_1", 0), "1.2.3");
    }

    #[test]
    fn installed_version_string_handles_legacy_suffixed_versions() {
        assert_eq!(installed_version_string("1.2.3", 0), "1.2.3");
        assert_eq!(installed_version_string("1.2.3", 1), "1.2.3_1");
        assert_eq!(installed_version_string("1.2.3_1", 0), "1.2.3_1");
        assert_eq!(installed_version_string("1.2.3_1", 1), "1.2.3_1");
        assert_eq!(installed_version_string("1.2.3_1", 2), "1.2.3_2");
    }

    #[test]
    fn higher_version_scheme_wins_regardless_of_version_string() {
        use std::cmp::Ordering::*;

        assert_eq!(
            compare_package_versions(1, "1.0.0", 0, 0, "9.9.9", 0),
            Greater
        );
        assert_eq!(compare_package_versions(0, "9.9.9", 0, 1, "1.0.0", 0), Less);
        assert_eq!(compare_package_versions(2, "1.0.0", 0, 2, "1.0.1", 0), Less);
        assert_eq!(
            compare_package_versions(2, "1.0.0", 1, 2, "1.0.0", 0),
            Greater
        );
        assert_eq!(
            compare_package_versions(0, "1.0.0", 0, 0, "1.0.0", 0),
            Equal
        );
    }

    #[test]
    fn compare_bare_versions_ignores_revision() {
        assert_eq!(
            compare_bare_versions("1.2.3_1", "1.2.3"),
            std::cmp::Ordering::Equal
        );
        assert_eq!(
            compare_bare_versions("1.2.3_2", "1.2.3_1"),
            std::cmp::Ordering::Equal
        );
        // The revision still ranks when compared normally.
        assert_eq!(
            compare_versions("1.2.3_1", "1.2.3"),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn split_recovers_revision() {
        assert_eq!(split_version_revision("1.2.3_2"), ("1.2.3".into(), 2));
        assert_eq!(split_version_revision("HEAD-abc"), ("HEAD-abc".into(), 0));
    }

    #[test]
    fn out_of_range_revision_is_not_dropped() {
        // `u32::MAX + 2`: cannot be represented, so the whole string stays.
        let version = "1.2.3_4294967298";
        assert_eq!(bare_version(version), version);
        assert_eq!(split_version_revision(version), (version.into(), 0));
        assert_eq!(version_string(version, 0), version);
    }

    #[test]
    fn oversized_numeric_component_is_preserved() {
        use std::cmp::Ordering::*;

        let huge = "18446744073709551616"; // u64::MAX + 1
        assert_eq!(compare_versions(&format!("1.{}", huge), "1"), Greater);
        assert_eq!(compare_versions("1", &format!("1.{}", huge)), Less);
        assert_ne!(compare_versions(&format!("1.{}", huge), "1.0"), Equal);
        assert_eq!(
            compare_versions(&format!("1.{}", huge), &format!("1.{}1", huge)),
            Less
        );
        assert_eq!(
            compare_versions(&format!("1.0{}", huge), &format!("1.{}", huge)),
            Equal
        );
    }

    #[test]
    fn compare_versions_handles_numbers_and_revisions() {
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

        // Trailing zeros are insignificant even before a pre-release marker.
        assert_eq!(compare_versions("1.0-alpha", "1.0.0-alpha"), Equal);
        assert_eq!(compare_versions("1.0.0-rc1", "1.0-rc1"), Equal);
    }

    #[test]
    fn compare_versions_handles_homebrew_revisions() {
        use std::cmp::Ordering::*;

        // Same base version, different revisions.
        assert_eq!(compare_versions("1.24.4_1", "1.24.4"), Greater);
        assert_eq!(compare_versions("1.24.4", "1.24.4_1"), Less);
        assert_eq!(compare_versions("1.24.4_0", "1.24.4"), Equal);
        assert_eq!(compare_versions("1.24.4", "1.24.4_0"), Equal);
        assert_eq!(compare_versions("1.24.4_2", "1.24.4_1"), Greater);
        assert_eq!(compare_versions("1.24.4_1", "1.24.4_2"), Less);
        assert_eq!(compare_versions("1.24.4_1", "1.24.4_1"), Equal);

        // Different base versions - revision doesn't override.
        assert_eq!(compare_versions("1.24.5", "1.24.4_1"), Greater);
        assert_eq!(compare_versions("1.24.4_1", "1.24.5"), Less);
        assert_eq!(compare_versions("1.24.4_99", "1.24.5"), Less);

        // Complex version with revision.
        assert_eq!(compare_versions("1.9.2_1", "1.9.2"), Greater);
        assert_eq!(compare_versions("1.20.1_5", "1.20.1"), Greater);
        assert_eq!(compare_versions("25.8.1_1", "25.8.2"), Less);
    }

    #[test]
    fn compare_versions_preserves_prerelease_numeric_suffixes() {
        use std::cmp::Ordering::*;

        // Regression: alpha1 must not compare equal to alpha2.
        assert_eq!(compare_versions("1.0-alpha1", "1.0-alpha2"), Less);
        assert_eq!(compare_versions("1.0-alpha2", "1.0-alpha1"), Greater);
        assert_eq!(compare_versions("1.0-alpha1", "1.0-alpha1"), Equal);
        assert_eq!(compare_versions("1.0-rc1", "1.0-rc2"), Less);
        assert_eq!(compare_versions("1.0-beta1", "1.0-beta10"), Less);
    }

    #[test]
    fn compare_versions_does_not_misclassify_identifiers() {
        use std::cmp::Ordering::*;

        // Identifiers beginning with 'a'/'b' must not be treated as
        // alpha/beta pre-releases.
        assert_ne!(compare_versions("1.0-amd64", "1.0"), Less);
        assert_ne!(compare_versions("1.0-build5", "1.0"), Less);
        // Non-numeric junk is a plain string, so a release is not "less".
        assert_eq!(compare_versions("1.0-amd64", "1.0"), Greater);
        assert_eq!(compare_versions("1.0-build5", "1.0"), Greater);
    }

    #[test]
    fn compare_versions_single_letter_prerelease_needs_digit_boundary() {
        use std::cmp::Ordering::*;

        // `a1` after a numeric boundary is an alpha pre-release.
        assert_eq!(compare_versions("1.0a1", "1.0"), Less);
        assert_eq!(compare_versions("1.0a1", "1.0a2"), Less);
        assert_eq!(compare_versions("1.0b2", "1.0b1"), Greater);
        assert_eq!(compare_versions("1.0-a1", "1.0-a2"), Less);

        // No digit boundary => not a pre-release.
        assert_ne!(compare_versions("a1", "1.0"), Less);
    }
}
