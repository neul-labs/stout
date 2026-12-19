//! Brewfile parser
//!
//! Parses the Homebrew Brewfile format with two strategies:
//! 1. Static Rust parser (default) - handles common cases without executing
//!    the file. `Brewfile::parse` always uses this.
//! 2. Ruby parser (opt-in via `Brewfile::parse_trusted`) - full DSL
//!    compatibility, but evaluates the Brewfile as Ruby code.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;
use tracing::{debug, warn};

/// Parsed Brewfile contents
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Brewfile {
    #[serde(default)]
    pub taps: Vec<TapEntry>,

    #[serde(default)]
    pub brews: Vec<BrewEntry>,

    #[serde(default)]
    pub casks: Vec<CaskEntry>,

    #[serde(default)]
    pub mas: Vec<MasEntry>,

    #[serde(default)]
    pub whalebrew: Vec<WhalebrewEntry>,

    #[serde(default)]
    pub vscode: Vec<VscodeEntry>,
}

/// Tap entry (custom repository)
///
/// Brewfile DSL options stout does not implement (for example
/// `force_auto_update`) are accepted by the parsers and ignored rather than
/// stored, so `bundle list --json` does not advertise support that does not
/// exist.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct TapEntry {
    pub name: String,
    #[serde(default)]
    pub url: Option<String>,
}

/// Brew entry (formula)
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct BrewEntry {
    pub name: String,
}

/// Cask entry (application)
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct CaskEntry {
    pub name: String,
}

/// Mac App Store entry
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct MasEntry {
    pub name: String,
    pub id: u64,
}

/// Whalebrew entry (Docker-based CLI tools)
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct WhalebrewEntry {
    pub name: String,
}

/// VS Code extension entry
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct VscodeEntry {
    pub name: String,
}

impl Brewfile {
    /// Parse a Brewfile from the given path using the safe, static parser.
    ///
    /// This never executes the Brewfile. Options that the static parser does
    /// not understand are ignored (with a warning); if you need full Homebrew
    /// DSL compatibility and trust the file's origin, use [`Self::parse_trusted`].
    pub fn parse(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(Error::BrewfileNotFound(path.display().to_string()));
        }

        debug!("Parsing Brewfile with static parser (Ruby evaluation disabled)");
        Self::parse_with_rust(path)
    }

    /// Parse a Brewfile by evaluating it as Ruby for full DSL compatibility.
    ///
    /// # Safety / trust
    ///
    /// A Brewfile can contain arbitrary Ruby, so this **executes untrusted
    /// code** as the current user. Only call this for files whose origin you
    /// trust, and gate it behind an explicit user opt-in. If Ruby is
    /// unavailable or the file fails to evaluate, this falls back to the safe
    /// static parser.
    pub fn parse_trusted(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(Error::BrewfileNotFound(path.display().to_string()));
        }

        match Self::parse_with_ruby(path) {
            Ok(bf) => {
                debug!("Parsed Brewfile with Ruby parser");
                Ok(bf)
            }
            Err(e) => {
                debug!("Ruby parser failed: {}", e);
                warn!(
                    "Ruby parser unavailable or failed; using static parser \
                     (some options may be ignored)"
                );
                Self::parse_with_rust(path)
            }
        }
    }

    /// Parse Brewfile using Ruby for full DSL compatibility
    fn parse_with_ruby(path: &Path) -> Result<Self> {
        const RUBY_SCRIPT: &str = r#"
require 'json'

$e = {
  taps: [],
  brews: [],
  casks: [],
  mas: [],
  whalebrew: [],
  vscode: []
}

def tap(name, url: nil, **_)
  entry = { name: name }
  entry[:url] = url if url
  $e[:taps] << entry
end

def brew(name, **_)
  $e[:brews] << { name: name }
end

def cask(name, **_)
  $e[:casks] << { name: name }
end

def mas(name, id:)
  $e[:mas] << { name: name, id: id }
end

def whalebrew(name)
  $e[:whalebrew] << { name: name }
end

def vscode(name)
  $e[:vscode] << { name: name }
end

# Ignore cask_args (global cask settings)
def cask_args(args = {})
end

begin
  eval(File.read(ARGV[0]))
  puts JSON.generate($e)
rescue => e
  STDERR.puts "Error: #{e.message}"
  exit 1
end
"#;

        let output = Command::new("ruby")
            .arg("-e")
            .arg(RUBY_SCRIPT)
            .arg(path)
            .output()
            .map_err(|e| Error::RubyError(format!("Failed to execute Ruby: {}", e)))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(Error::RubyError(stderr.to_string()));
        }

        let json_str = String::from_utf8_lossy(&output.stdout);
        let brewfile: Brewfile = serde_json::from_str(&json_str)
            .map_err(|e| Error::ParseError(format!("Failed to parse Ruby output: {}", e)))?;

        Ok(brewfile)
    }

    /// Parse a Brewfile using Rust (handles common cases).
    ///
    /// Unparseable lines and unsupported options are reported with `warn!`
    /// rather than silently dropped, so a restore cannot quietly omit
    /// packages.
    fn parse_with_rust(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)?;
        let mut brewfile = Brewfile::default();

        for (index, raw_line) in content.lines().enumerate() {
            let line = strip_line_comment(raw_line).trim();

            if line.is_empty() {
                continue;
            }

            // Split the directive from its arguments on any whitespace
            // (tabs included), not just a single space.
            let (verb, rest) = match line.find(char::is_whitespace) {
                Some(pos) => (&line[..pos], line[pos..].trim_start()),
                None => (line, ""),
            };

            match verb {
                "tap" => match parse_tap_entry(rest) {
                    Some(entry) => brewfile.taps.push(entry),
                    None => warn_skipped(index, line),
                },
                "brew" => match extract_quoted_string(rest) {
                    Some(name) => {
                        warn_ignored_params("brew", &name, quoted_tail(rest));
                        brewfile.brews.push(BrewEntry { name });
                    }
                    None => warn_skipped(index, line),
                },
                "cask" => match extract_quoted_string(rest) {
                    Some(name) => {
                        warn_ignored_params("cask", &name, quoted_tail(rest));
                        brewfile.casks.push(CaskEntry { name });
                    }
                    None => warn_skipped(index, line),
                },
                "mas" => match parse_mas_entry(rest) {
                    Some((name, id)) => brewfile.mas.push(MasEntry { name, id }),
                    None => warn_skipped(index, line),
                },
                "whalebrew" => match extract_quoted_string(rest) {
                    Some(name) => brewfile.whalebrew.push(WhalebrewEntry { name }),
                    None => warn_skipped(index, line),
                },
                "vscode" => match extract_quoted_string(rest) {
                    Some(name) => brewfile.vscode.push(VscodeEntry { name }),
                    None => warn_skipped(index, line),
                },
                // Global cask settings do not describe packages.
                "cask_args" => debug!("Ignoring cask_args directive in Brewfile"),
                _ => warn_skipped(index, line),
            }
        }

        Ok(brewfile)
    }

    /// Escape a value interpolated into a double-quoted Brewfile string.
    fn escape_brewfile(value: &str) -> String {
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\r', "\\r")
            .replace('\n', "\\n")
    }

    /// Generate a Brewfile from the current state
    pub fn generate(
        taps: &[String],
        formulas: &[(String, bool)], // (name, requested)
        casks: &[String],
    ) -> String {
        let mut output = String::new();

        // Taps
        if !taps.is_empty() {
            output.push_str("# Taps\n");
            for tap in taps {
                output.push_str(&format!("tap \"{}\"\n", Self::escape_brewfile(tap)));
            }
            output.push('\n');
        }

        // Formulas (only requested ones by default)
        let requested: Vec<_> = formulas.iter().filter(|(_, r)| *r).collect();
        if !requested.is_empty() {
            output.push_str("# Formulas\n");
            for (name, _) in requested {
                output.push_str(&format!("brew \"{}\"\n", Self::escape_brewfile(name)));
            }
            output.push('\n');
        }

        // Casks
        if !casks.is_empty() {
            output.push_str("# Casks\n");
            for cask in casks {
                output.push_str(&format!("cask \"{}\"\n", Self::escape_brewfile(cask)));
            }
            output.push('\n');
        }

        output
    }

    /// Check if Brewfile is empty
    pub fn is_empty(&self) -> bool {
        self.taps.is_empty()
            && self.brews.is_empty()
            && self.casks.is_empty()
            && self.mas.is_empty()
            && self.whalebrew.is_empty()
            && self.vscode.is_empty()
    }

    /// Get total entry count
    pub fn entry_count(&self) -> usize {
        self.taps.len()
            + self.brews.len()
            + self.casks.len()
            + self.mas.len()
            + self.whalebrew.len()
            + self.vscode.len()
    }
}

/// Extract a quoted string from the start of a line
fn extract_quoted_string(s: &str) -> Option<String> {
    let s = s.trim();

    // Handle double-quoted strings
    if let Some(rest) = s.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return Some(rest[..end].to_string());
        }
    }

    // Handle single-quoted strings
    if let Some(rest) = s.strip_prefix('\'') {
        if let Some(end) = rest.find('\'') {
            return Some(rest[..end].to_string());
        }
    }

    None
}

/// Return the part of a line after its first quoted string.
fn quoted_tail(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let quote = s.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let rest = &s[1..];
    let end = rest.find(quote)?;
    Some(&rest[end + 1..])
}

/// Remove a Ruby-style `#` comment that occurs outside a quoted string.
fn strip_line_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    for (index, ch) in line.char_indices() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '#' => return &line[..index],
                '"' | '\'' => quote = Some(ch),
                _ => {}
            },
        }
    }
    line
}

fn warn_skipped(index: usize, line: &str) {
    warn!(
        "Skipping unrecognized Brewfile line {}: {}",
        index + 1,
        line
    );
}

/// Warn when a parsed entry carries options the static parser does not model.
fn warn_ignored_params(kind: &str, name: &str, tail: Option<&str>) {
    let params = tail.unwrap_or("").trim().trim_start_matches(',').trim();
    if !params.is_empty() {
        warn!("Ignoring unsupported {kind} options for {name:?} in Brewfile: {params}");
    }
}

/// Parse a tap entry, capturing an optional `url:` option.
fn parse_tap_entry(s: &str) -> Option<TapEntry> {
    let name = extract_quoted_string(s)?;
    let rest = quoted_tail(s).unwrap_or("");
    let url = rest
        .find("url:")
        .and_then(|pos| extract_quoted_string(&rest[pos + 4..]));

    if url.is_none() {
        warn_ignored_params("tap", &name, Some(rest));
    }

    Some(TapEntry { name, url })
}

/// Parse a mas entry: mas "Name", id: 123456
fn parse_mas_entry(s: &str) -> Option<(String, u64)> {
    let name = extract_quoted_string(s)?;

    // Only look for `id:` after the closing quote. Searching the whole line
    // picked up an "id:" inside the display name, so `mas "id: 999 text", id:
    // 123` resolved the wrong app.
    let rest = quoted_tail(s)?;
    let id_pos = rest.find("id:")?;
    let id_str = rest[id_pos + 3..].trim();
    // Extract digits
    let id_digits: String = id_str.chars().take_while(|c| c.is_ascii_digit()).collect();
    id_digits.parse().ok().map(|id| (name, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_quoted_string() {
        assert_eq!(extract_quoted_string("\"jq\""), Some("jq".to_string()));
        assert_eq!(extract_quoted_string("'jq'"), Some("jq".to_string()));
        assert_eq!(
            extract_quoted_string("\"homebrew/cask\""),
            Some("homebrew/cask".to_string())
        );
    }

    #[test]
    fn test_parse_mas_entry() {
        assert_eq!(
            parse_mas_entry("\"Xcode\", id: 497799835"),
            Some(("Xcode".to_string(), 497799835))
        );
        assert_eq!(
            parse_mas_entry("'Xcode', id: 497799835"),
            Some(("Xcode".to_string(), 497799835))
        );
    }

    #[test]
    fn test_parse_mas_entry_ignores_id_inside_name() {
        assert_eq!(
            parse_mas_entry("\"id: 999 text\", id: 123"),
            Some(("id: 999 text".to_string(), 123))
        );
        assert_eq!(parse_mas_entry("\"id: 999 text\""), None);
    }

    #[test]
    fn test_static_parse_does_not_execute_brewfile() {
        let dir = std::env::temp_dir().join(format!("stout-bundle-rce-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("pwned");
        let brewfile = dir.join("Brewfile");
        std::fs::write(
            &brewfile,
            format!("brew \"jq\"\nFile.write({:?}, \"x\")\n", marker),
        )
        .unwrap();

        let parsed = Brewfile::parse(&brewfile).unwrap();
        assert!(parsed.brews.iter().any(|b| b.name == "jq"));
        assert!(
            !marker.exists(),
            "the default parser must never execute the Brewfile"
        );

        let _ = std::fs::remove_file(&brewfile);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn test_static_parse_handles_tabs_and_inline_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Brewfile");
        std::fs::write(
            &path,
            "brew\t\"jq\"\ncask\t\"firefox\" # browser\ntap 'homebrew/cask'\n",
        )
        .unwrap();

        let parsed = Brewfile::parse(&path).unwrap();
        assert!(parsed.brews.iter().any(|b| b.name == "jq"));
        assert!(parsed.casks.iter().any(|c| c.name == "firefox"));
        assert!(parsed.taps.iter().any(|t| t.name == "homebrew/cask"));
    }

    #[test]
    fn test_static_parse_captures_tap_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Brewfile");
        std::fs::write(
            &path,
            "tap \"user/repo\", url: \"https://example.com/repo.git\"\n",
        )
        .unwrap();

        let parsed = Brewfile::parse(&path).unwrap();
        assert_eq!(parsed.taps.len(), 1);
        assert_eq!(parsed.taps[0].name, "user/repo");
        assert_eq!(
            parsed.taps[0].url.as_deref(),
            Some("https://example.com/repo.git")
        );
    }

    #[test]
    fn test_static_parse_keeps_known_entries_and_skips_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Brewfile");
        std::fs::write(
            &path,
            "brew \"jq\", link: false\nnpx \"prettier\"\nbrew \"not closed\n",
        )
        .unwrap();

        let parsed = Brewfile::parse(&path).unwrap();
        // Known directives are still parsed even when they carry options, and
        // unknown/unparseable lines are reported rather than aborting.
        assert_eq!(parsed.brews.len(), 1);
        assert_eq!(parsed.brews[0].name, "jq");
    }

    #[test]
    fn test_generate_brewfile() {
        let taps = vec!["homebrew/cask".to_string()];
        let formulas = vec![
            ("jq".to_string(), true),
            ("oniguruma".to_string(), false), // dependency
        ];
        let casks = vec!["firefox".to_string()];

        let output = Brewfile::generate(&taps, &formulas, &casks);

        assert!(output.contains("tap \"homebrew/cask\""));
        assert!(output.contains("brew \"jq\""));
        assert!(!output.contains("brew \"oniguruma\"")); // dependency excluded
        assert!(output.contains("cask \"firefox\""));
    }
}
