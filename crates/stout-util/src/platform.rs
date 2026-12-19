//! Platform detection for bottle selection.

/// Fallback codename used when the macOS version cannot be determined.
///
/// Homebrew only publishes bottles for the most recent macOS releases, so
/// falling back to an old codename makes every formula look like it has no
/// bottle. Default to the newest known stable release instead.
const DEFAULT_MACOS_CODENAME: &str = "tahoe";

/// CPU architecture, with accessors for the vocabularies stout speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Arch {
    Arm64,
    X86_64,
}

impl Arch {
    /// Architecture of the machine running stout.
    pub fn current() -> Self {
        if cfg!(target_arch = "aarch64") {
            Self::Arm64
        } else {
            Self::X86_64
        }
    }

    /// Key used by cask index `url_specs` (`arm64` / `intel`).
    pub fn as_index(self) -> &'static str {
        match self {
            Self::Arm64 => "arm64",
            Self::X86_64 => "intel",
        }
    }

    /// Token used by Ruby cask `on_arm`/`on_intel` blocks and `arch:` symbols
    /// (`arm` / `intel`).
    pub fn as_ruby(self) -> &'static str {
        match self {
            Self::Arm64 => "arm",
            Self::X86_64 => "intel",
        }
    }

    /// Default `#{arch}` substitution in cask URLs (`arm64` / `x64`).
    pub fn as_cask_url(self) -> &'static str {
        match self {
            Self::Arm64 => "arm64",
            Self::X86_64 => "x64",
        }
    }

    /// Homebrew bottle platform prefix (`arm64` / `x86_64`).
    pub fn as_bottle(self) -> &'static str {
        match self {
            Self::Arm64 => "arm64",
            Self::X86_64 => "x86_64",
        }
    }
}

/// Detect the current platform string used for bottle selection.
pub fn detect_platform() -> String {
    let arch = Arch::current().as_bottle();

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

#[cfg(test)]
mod arch_tests {
    use super::Arch;

    #[test]
    fn arch_vocabularies_stay_distinct() {
        assert_eq!(Arch::Arm64.as_index(), "arm64");
        assert_eq!(Arch::Arm64.as_ruby(), "arm");
        assert_eq!(Arch::Arm64.as_cask_url(), "arm64");
        assert_eq!(Arch::Arm64.as_bottle(), "arm64");

        assert_eq!(Arch::X86_64.as_index(), "intel");
        assert_eq!(Arch::X86_64.as_ruby(), "intel");
        assert_eq!(Arch::X86_64.as_cask_url(), "x64");
        assert_eq!(Arch::X86_64.as_bottle(), "x86_64");
    }
}
