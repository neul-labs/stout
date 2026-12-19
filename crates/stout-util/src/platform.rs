//! Platform detection for bottle selection.

/// Fallback codename used when the macOS version cannot be determined.
///
/// Homebrew only publishes bottles for the most recent macOS releases, so
/// falling back to an old codename makes every formula look like it has no
/// bottle. Default to the newest known stable release instead.
const DEFAULT_MACOS_CODENAME: &str = "tahoe";

/// Detect the current platform string used for bottle selection.
pub fn detect_platform() -> String {
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };

    if cfg!(target_os = "macos") {
        let codename = detect_macos_codename().unwrap_or(DEFAULT_MACOS_CODENAME);
        format!("{}_{}", arch, codename)
    } else {
        format!("{}_linux", arch)
    }
}

/// Map a macOS major version to its Homebrew bottle codename.
pub fn macos_codename_for_major(major: u32) -> Option<&'static str> {
    Some(match major {
        27 => "golden_gate",
        26 => "tahoe",
        15 => "sequoia",
        14 => "sonoma",
        13 => "ventura",
        12 => "monterey",
        11 => "big_sur",
        _ => return None,
    })
}

#[cfg(target_os = "macos")]
fn detect_macos_codename() -> Option<&'static str> {
    let output = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()?;

    let version = String::from_utf8_lossy(&output.stdout);
    let major: u32 = version.trim().split('.').next()?.parse().ok()?;

    macos_codename_for_major(major)
}

#[cfg(not(target_os = "macos"))]
fn detect_macos_codename() -> Option<&'static str> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_known_macos_majors() {
        assert_eq!(macos_codename_for_major(11), Some("big_sur"));
        assert_eq!(macos_codename_for_major(15), Some("sequoia"));
        assert_eq!(macos_codename_for_major(26), Some("tahoe"));
        assert_eq!(macos_codename_for_major(27), Some("golden_gate"));
    }

    #[test]
    fn unknown_macos_majors_return_none() {
        assert_eq!(macos_codename_for_major(10), None);
        assert_eq!(macos_codename_for_major(999), None);
    }
}
