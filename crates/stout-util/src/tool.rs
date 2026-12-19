//! Safe resolution of external system tools.
//!
//! `Command::new("tool")` resolves through the caller's `PATH`, which commonly
//! contains the package prefix (`<prefix>/bin`). A malicious package could drop
//! a fake `patchelf`/`unzip`/`sudo` there and have it executed during a later
//! install. Prefer absolute system directories and reject PATH entries that
//! belong to a stout prefix.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Resolve an external tool to an absolute path.
///
/// Trusted system directories are searched first. `PATH` is only consulted as a
/// fallback and entries that look like they belong to a stout prefix / Cellar
/// are skipped.
pub fn trusted_tool_path(name: &str) -> Option<PathBuf> {
    const TRUSTED_DIRS: &[&str] = &["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
    for dir in TRUSTED_DIRS {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        // Ignore empty/relative PATH entries: `dir.join(name)` on an empty or
        // relative entry would resolve against the current directory.
        if !dir.is_absolute() || is_untrusted_prefix_dir(&dir) {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Build a `Command` for an external tool, preferring a trusted absolute path.
pub fn tool_command(name: &str) -> Command {
    match trusted_tool_path(name) {
        Some(path) => Command::new(path),
        // Never fall back to a bare name, which would re-introduce an
        // untrusted PATH lookup. `/usr/bin` is the conventional location.
        None => Command::new(Path::new("/usr/bin").join(name)),
    }
}

/// Whether a `PATH` directory looks like a stout prefix/Cellar location, where
/// a malicious package could plant a tool shadowing a system binary.
pub fn is_untrusted_prefix_dir(dir: &Path) -> bool {
    if let Some(prefix) = std::env::var_os("STOUT_PREFIX") {
        let prefix = Path::new(&prefix);
        if !prefix.as_os_str().is_empty() && dir.starts_with(prefix) {
            return true;
        }
    }
    let s = dir.to_string_lossy();
    s.contains("/Cellar/")
        || s.ends_with("/Cellar")
        || s.contains("/.stout/")
        || s.contains("/stout/bin")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_path_entries_inside_a_stout_prefix() {
        assert!(is_untrusted_prefix_dir(Path::new(
            "/opt/homebrew/Cellar/jq/1.7/bin"
        )));
        assert!(is_untrusted_prefix_dir(Path::new(
            "/home/u/.stout/prefix/bin"
        )));
        assert!(is_untrusted_prefix_dir(Path::new("/x/stout/bin")));
        assert!(!is_untrusted_prefix_dir(Path::new("/usr/bin")));
        assert!(!is_untrusted_prefix_dir(Path::new("/opt/homebrew/bin")));
    }

    #[test]
    fn trusted_tool_returns_absolute_path_when_found() {
        if cfg!(target_os = "macos") {
            let path = trusted_tool_path("otool").expect("otool should be found");
            assert!(path.is_absolute());
        }
    }
}
