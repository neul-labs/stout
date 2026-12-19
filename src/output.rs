//! Output formatting utilities
#![allow(dead_code)]

use console::{style, Style};
use std::sync::atomic::{AtomicU8, Ordering};

/// Verbosity level: 0 = quiet, 1 = normal, 2 = verbose.
static VERBOSITY: AtomicU8 = AtomicU8::new(1);

const QUIET: u8 = 0;
const NORMAL: u8 = 1;
const VERBOSE: u8 = 2;

/// Initialise the global verbosity from the CLI's `--quiet`/`--verbose` flags.
///
/// `--quiet` wins if both are supplied. Call this once at startup so that the
/// global flags declared on [`crate::cli::Cli`] actually take effect.
pub fn init(quiet: bool, verbose: bool) {
    let level = if quiet {
        QUIET
    } else if verbose {
        VERBOSE
    } else {
        NORMAL
    };
    VERBOSITY.store(level, Ordering::Relaxed);
}

/// Whether `--quiet` was requested.
pub fn is_quiet() -> bool {
    VERBOSITY.load(Ordering::Relaxed) == QUIET
}

/// Whether `--verbose` was requested (and `--quiet` was not).
pub fn is_verbose() -> bool {
    VERBOSITY.load(Ordering::Relaxed) >= VERBOSE
}

/// Print a normal informational line, suppressed by `--quiet`.
pub fn say(msg: impl std::fmt::Display) {
    if !is_quiet() {
        println!("{}", msg);
    }
}

/// Print an empty line, suppressed by `--quiet`.
pub fn newline() {
    if !is_quiet() {
        println!();
    }
}

/// Print a line only when `--verbose` is set.
pub fn detail(msg: impl std::fmt::Display) {
    if is_verbose() {
        println!("{}", msg);
    }
}

/// Print a warning to stderr, suppressed by `--quiet`.
pub fn warn(msg: impl std::fmt::Display) {
    if !is_quiet() {
        eprintln!("{} {}", style("warning:").yellow().bold(), msg);
    }
}

/// Print an error to stderr (never suppressed, matching `fatal`).
pub fn report_error(msg: impl std::fmt::Display) {
    eprintln!("{} {}", style("error:").red().bold(), msg);
}

/// Style for success messages
pub fn success() -> Style {
    Style::new().green()
}

/// Style for error messages
pub fn error() -> Style {
    Style::new().red().bold()
}

/// Style for warnings
pub fn warning() -> Style {
    Style::new().yellow()
}

/// Style for info/actions
pub fn info() -> Style {
    Style::new().cyan()
}

/// Style for muted/secondary text
pub fn muted() -> Style {
    Style::new().dim()
}

/// Format a package name
pub fn package(name: &str) -> String {
    style(name).green().to_string()
}

/// Format a version
pub fn version(ver: &str) -> String {
    style(ver).dim().to_string()
}

/// Print an error message and exit
pub fn fatal(msg: &str) -> ! {
    eprintln!("\n{} {}\n", style("error:").red().bold(), msg);
    std::process::exit(1)
}

/// Truncate `s` to at most `n` characters (not bytes), appending `...` when the
/// string is longer than `n`.
///
/// Slicing by characters keeps multi-byte UTF-8 sequences intact, so callers
/// never panic on a non-ASCII byte boundary.
pub fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let keep = n.saturating_sub(3);
    let mut out: String = s.chars().take(keep).collect();
    out.push_str("...");
    out
}

/// Check if stdin is a TTY (interactive terminal).
pub fn is_interactive() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_chars_handles_multibyte() {
        let s = "naïve café — ünicode description that is quite long indeed";
        // Must not panic and must stay on a char boundary.
        let out = truncate_chars(s, 10);
        assert_eq!(out.chars().count(), 10);
        assert!(out.ends_with("..."));
        assert!(s.starts_with(out.trim_end_matches("...")));
    }

    #[test]
    fn truncate_chars_leaves_short_strings_untouched() {
        assert_eq!(truncate_chars("ascii", 50), "ascii");
        assert_eq!(truncate_chars("héllo", 5), "héllo");
    }
}
