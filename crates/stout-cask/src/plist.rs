//! Minimal helpers for reading values out of `hdiutil`'s XML plist output.
//!
//! Only used by the macOS DMG code, but the parsing is plain string handling,
//! so the module is also compiled under `cfg(test)` to keep its tests running
//! on the Linux CI job.

/// Read a boolean value for `key` out of `hdiutil`'s XML plist output.
///
/// Only this one key is needed, so a full plist parser would be overkill.
pub(crate) fn plist_bool(xml: &str, key: &str) -> Option<bool> {
    let needle = format!("<key>{}</key>", key);
    let rest = xml.split_once(&needle)?.1.trim_start();
    if rest.starts_with("<true/>") {
        Some(true)
    } else if rest.starts_with("<false/>") {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_bool_reads_license_agreement_value() {
        // `hdiutil imageinfo -plist` always includes the key; only the value
        // distinguishes an SLA-licensed image from an ordinary one.
        let without = "<dict>\n\t<key>Software License Agreement</key>\n\t<false/>\n</dict>";
        assert_eq!(
            plist_bool(without, "Software License Agreement"),
            Some(false)
        );

        let with = "<dict>\n\t<key>Software License Agreement</key>\n\t<true/>\n</dict>";
        assert_eq!(plist_bool(with, "Software License Agreement"), Some(true));

        assert_eq!(
            plist_bool("<dict></dict>", "Software License Agreement"),
            None
        );
        assert_eq!(
            plist_bool("<key>Other</key><true/>", "Software License Agreement"),
            None
        );
    }
}
