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
        if !base.is_empty() && !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
            return base;
        }
    }
    version
}

/// Split a possibly revision-suffixed version into `(bare_version, revision)`.
pub fn split_version_revision(version: &str) -> (String, u32) {
    let bare = bare_version(version);
    if bare == version {
        (version.to_string(), 0)
    } else {
        let revision = version[bare.len() + 1..].parse().unwrap_or(0);
        (bare.to_string(), revision)
    }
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
    fn split_recovers_revision() {
        assert_eq!(split_version_revision("1.2.3_2"), ("1.2.3".into(), 2));
        assert_eq!(split_version_revision("HEAD-abc"), ("HEAD-abc".into(), 0));
    }
}
