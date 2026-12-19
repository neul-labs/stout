//! Parse Homebrew Ruby cask files to extract metadata for installation
//! from third-party taps. This mirrors the approach used for tap formulas
//! (`ruby_formula`) — a simple parser that handles the common subset of
//! Homebrew's Ruby DSL without fully evaluating it.

use crate::cask::{Cask, CaskArtifact, CaskDependsOn, CaskSha256, MacOsRequirement, UrlSpec};
use crate::error::{Error, Result};
use crate::ruby::{extract_quoted, quoted_after_key, quoted_list, quoted_strings};
use crate::ruby::{find_matching_end, strip_block_bodies};
use std::collections::{HashMap, HashSet};

/// Parse a Homebrew Ruby cask file and extract key fields into a `Cask`.
///
/// Handles the metadata fields needed for installation: version, sha256
/// (including `arm:`/`intel:` variants), URL (with `#{version}`/`#{arch}`
/// interpolation), app/binary/pkg artifacts, dependencies and auto_updates.
/// Architecture-specific values are resolved for the current machine arch.
/// `on_arm`/`on_intel` blocks override the top-level declarations.
pub fn parse_ruby_cask(content: &str, tap: &str, token: &str) -> Result<Cask> {
    let current_arch = stout_util::Arch::current().as_ruby();

    // Build url_specs for both architectures so callers that resolve per-arch
    // URLs directly get the right one.
    let mut url_specs: HashMap<String, UrlSpec> = HashMap::new();
    for arch in ["arm", "intel"] {
        let eff = effective(content, arch);
        let version = extract_version(&eff);
        let arch_value = arch_value_for(content, arch);
        if let Some(url) = extract_cask_url(&eff, &version, &arch_value, token) {
            let sha256 = extract_cask_sha256(&eff, arch)?;
            let key = if arch == stout_util::Arch::Arm64.as_ruby() {
                stout_util::Arch::Arm64.as_index()
            } else {
                stout_util::Arch::X86_64.as_index()
            };
            url_specs.insert(
                key.to_string(),
                UrlSpec {
                    url,
                    sha256: sha256.as_str().map(|s| s.to_string()),
                },
            );
        }
    }

    let eff = effective(content, current_arch);
    let version = extract_version(&eff);
    let arch_value = arch_value_for(content, current_arch);
    let url = extract_cask_url(&eff, &version, &arch_value, token);
    let sha256 = extract_cask_sha256(&eff, current_arch)?;

    let artifacts = extract_artifacts(&eff, &version, token)?;
    let depends_on = extract_depends_on(&eff);

    Ok(Cask {
        token: token.to_string(),
        name: extract_names(&eff),
        version,
        desc: extract_quoted(&eff, "desc"),
        homepage: extract_quoted(&eff, "homepage"),
        tap: tap.to_string(),
        url,
        sha256,
        artifacts,
        depends_on,
        caveats: None,
        auto_updates: extract_auto_updates(&eff),
        deprecated: false,
        disabled: false,
        container: None,
        url_specs,
    })
}

/// Combine the `on_arm`/`on_intel` block for the given arch with the stripped
/// top-level body. Arch block content is placed first so it takes precedence
/// when fields are extracted.
fn effective(content: &str, arch: &str) -> String {
    let body = extract_cask_body(content);
    let stripped = join_continuations(&strip_block_bodies(&body));
    let mut eff = String::new();
    if let Some(block) = extract_arch_block(&body, arch) {
        eff.push_str(&join_continuations(&block));
        eff.push('\n');
    }
    eff.push_str(&stripped);
    eff
}

/// Extract the inner body of `cask "token" do ... end`.
fn extract_cask_body(content: &str) -> String {
    let cask_pos = match content.find("cask ") {
        Some(p) => p,
        None => return content.to_string(),
    };
    let after_cask = &content[cask_pos + "cask ".len()..];
    let do_pos = match after_cask.find(" do") {
        Some(p) => p,
        None => return content.to_string(),
    };
    let body_start = cask_pos + "cask ".len() + do_pos + " do".len();
    let section = &content[body_start..];
    match find_matching_end(section) {
        Some(end_pos) => section[..end_pos].to_string(),
        None => section.to_string(),
    }
}

/// Extract the content of an `on_arm do ... end` / `on_intel do ... end` block.
fn extract_arch_block(content: &str, arch: &str) -> Option<String> {
    let marker = format!("on_{} do", arch);
    let pos = content.find(&marker)?;
    let section = &content[pos + marker.len()..];
    let end_pos = find_matching_end(section)?;
    Some(section[..end_pos].to_string())
}

/// Statements that begin a new top-level declaration in a cask body.
fn is_statement_start(trimmed: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "arch",
        "version",
        "sha256",
        "url",
        "name",
        "desc",
        "homepage",
        "auto_updates",
        "conflicts_with",
        "depends_on",
        "app",
        "binary",
        "pkg",
        "artifact",
        "suite",
        "font",
        "prefpane",
        "qlplugin",
        "mdimporter",
        "dictionary",
        "colorpicker",
        "input_method",
        "internet_plugin",
        "audio_unit_plugin",
        "vst_plugin",
        "vst3_plugin",
        "screen_saver",
        "service",
        "keyboard_layout",
        "installer",
        "uninstall",
        "zap",
        "appcast",
        "livecheck",
        "caveats",
        "on_arm",
        "on_intel",
        "preflight",
        "postflight",
    ];
    if trimmed.starts_with('#') || trimmed.starts_with("end") || trimmed.starts_with("cask ") {
        return true;
    }
    // Local variable assignments (e.g. `install_dir = "..."`) begin their own
    // statement so they aren't merged into the preceding declaration.
    if looks_like_assignment(trimmed) {
        return true;
    }
    KEYWORDS.iter().any(|k| starts_with_keyword(trimmed, k))
}

/// True when `line` starts with the cask DSL keyword `key` as a whole word.
///
/// Prefix matching alone merged value keys into the wrong statement: the
/// `pkgutil:` key of an `uninstall` hash starts with `pkg`, so the rest of the
/// stanza was treated as a new statement.
fn starts_with_keyword(line: &str, key: &str) -> bool {
    let Some(rest) = line.strip_prefix(key) else {
        return false;
    };
    match rest.chars().next() {
        None => true,
        Some(c) => c.is_whitespace() || matches!(c, ':' | '(' | '"' | '\''),
    }
}

/// Whether a line looks like `<identifier> = "value"` / `<identifier>='value'`.
fn looks_like_assignment(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    if i == 0 {
        return false;
    }
    while i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    if bytes.get(i) != Some(&b'=') {
        return false;
    }
    i += 1;
    while i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    matches!(bytes.get(i), Some(&b'"') | Some(&b'\''))
}

/// Join Ruby continuation lines (indented value continuations) so statements
/// like the multi-line `sha256 arm: "...",` / `intel: "..."` parse correctly.
fn join_continuations(content: &str) -> String {
    let mut result: Vec<String> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if result.is_empty() || is_statement_start(trimmed) {
            result.push(trimmed.to_string());
        } else {
            let last = result.last_mut().expect("result is non-empty");
            last.push(' ');
            last.push_str(trimmed);
        }
    }
    result.join("\n")
}

/// Extract the version, defaulting to "latest" for `version :latest`.
fn extract_version(content: &str) -> String {
    extract_quoted(content, "version").unwrap_or_else(|| {
        if content
            .lines()
            .any(|l| l.trim().starts_with("version :latest"))
        {
            "latest".to_string()
        } else {
            "unknown".to_string()
        }
    })
}

/// Resolve the `#{arch}` substitution value from `arch arm: "arm64", intel: "x64"`.
fn arch_value_for(content: &str, arch: &str) -> String {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || !trimmed.starts_with("arch ") {
            continue;
        }
        if let Some(value) = symbol_value(trimmed, arch) {
            return value;
        }
    }
    if arch == stout_util::Arch::Arm64.as_ruby() {
        stout_util::Arch::Arm64.as_cask_url().to_string()
    } else {
        stout_util::Arch::X86_64.as_cask_url().to_string()
    }
}

/// Extract the sha256 for the given arch, handling plain hashes, `:no_check`,
/// and `arm:`/`intel:` variants.
///
/// Returns an error when a `sha256` stanza is malformed or entirely absent: a
/// default of `NoCheck` would silently disable checksum verification for a
/// cask the parser failed to understand. An explicit `:no_check` is still
/// accepted.
fn extract_cask_sha256(content: &str, arch: &str) -> Result<CaskSha256> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || !trimmed.starts_with("sha256") {
            continue;
        }
        if trimmed.contains(":no_check") {
            return Ok(CaskSha256::NoCheck);
        }
        if let Some(value) = symbol_value(trimmed, arch) {
            if value.is_empty() {
                return Err(Error::InvalidInput(format!(
                    "empty sha256 stanza: {trimmed}"
                )));
            }
            return Ok(CaskSha256::Hash(value));
        }
        // If the stanza is arch-specific, never fall back to the bare quoted
        // hash: it belongs to the *other* architecture and would either fail
        // verification or, worse, be recorded as this arch's checksum.
        let arch_specific = trimmed.contains("arm:") || trimmed.contains("intel:");
        if !arch_specific {
            if let Some(value) = extract_quoted(trimmed, "sha256") {
                if value.is_empty() {
                    return Err(Error::InvalidInput(format!(
                        "empty sha256 stanza: {trimmed}"
                    )));
                }
                return Ok(CaskSha256::Hash(value));
            }
        }
        return Err(Error::InvalidInput(format!(
            "malformed sha256 stanza: {trimmed}"
        )));
    }
    Err(Error::InvalidInput(
        "missing sha256 stanza (expected a hash or :no_check)".to_string(),
    ))
}

/// Extract a quoted value for `key:` in a `key: "value", key2: "value2"` list.
fn symbol_value(line: &str, key: &str) -> Option<String> {
    quoted_after_key(line, key)
}

/// Extract the download URL, interpolating `#{version}`, `#{arch}`, `#{token}`
/// and `#{name}` placeholders.
fn extract_cask_url(content: &str, version: &str, arch_value: &str, token: &str) -> Option<String> {
    let url = extract_quoted(content, "url")?;
    Some(
        url.replace("#{version}", version)
            .replace("#{arch}", arch_value)
            .replace("#{token}", token)
            .replace("#{name}", token),
    )
}

/// Extract `name "..."` declarations (a cask may declare several).
fn extract_names(content: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with("name ") {
            if let Some(name) = extract_quoted(trimmed, "name") {
                names.push(name);
            }
        }
    }
    names
}

/// Extract installable artifacts: `app`, `binary`, `pkg`, `artifact`, ... and
/// the `uninstall` stanza.
fn extract_artifacts(content: &str, version: &str, token: &str) -> Result<Vec<CaskArtifact>> {
    let mut artifacts = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if starts_with_keyword(trimmed, "uninstall") {
            if let Some(artifact) = extract_uninstall_stanza(trimmed, version, token) {
                artifacts.push(artifact);
            }
        } else if trimmed.starts_with("app ") {
            if let Some(source) = extract_quoted(trimmed, "app") {
                artifacts.push(CaskArtifact {
                    artifact_type: "app".to_string(),
                    source: Some(source),
                    stanza: None,
                });
            }
        } else if trimmed.starts_with("binary ") {
            if let Some(source) = extract_quoted(trimmed, "binary") {
                // `binary "#{appdir}/..."` points into the app bundle; the path
                // is relative to the extracted archive, so drop the prefix.
                let source = source
                    .strip_prefix("#{appdir}/")
                    .or_else(|| source.strip_prefix("/Applications/"))
                    .or_else(|| source.strip_prefix("#{staged_path}/"))
                    .unwrap_or(&source)
                    .to_string();
                artifacts.push(CaskArtifact {
                    artifact_type: "binary".to_string(),
                    source: Some(source),
                    stanza: None,
                });
            }
        } else if trimmed.starts_with("pkg ") {
            if let Some(source) = extract_quoted(trimmed, "pkg") {
                artifacts.push(CaskArtifact {
                    artifact_type: "pkg".to_string(),
                    source: Some(source),
                    stanza: None,
                });
            }
        } else if trimmed.starts_with("artifact ") {
            if let Some(source) = extract_quoted(trimmed, "artifact") {
                let target = extract_artifact_target(trimmed, content)?;
                let stanza = target.map(|t| vec![serde_json::json!({"target": t})]);
                artifacts.push(CaskArtifact {
                    artifact_type: "artifact".to_string(),
                    source: Some(source),
                    stanza,
                });
            }
        } else if trimmed.starts_with("suite ") {
            if let Some(source) = extract_quoted(trimmed, "suite") {
                let target = extract_artifact_target(trimmed, content)?;
                let stanza = target.map(|t| vec![serde_json::json!({"target": t})]);
                artifacts.push(CaskArtifact {
                    artifact_type: "suite".to_string(),
                    source: Some(source),
                    stanza,
                });
            }
        } else if trimmed.starts_with("font ") {
            if let Some(source) = extract_quoted(trimmed, "font") {
                artifacts.push(CaskArtifact {
                    artifact_type: "font".to_string(),
                    source: Some(source),
                    stanza: None,
                });
            }
        } else if trimmed.starts_with("prefpane ") {
            if let Some(source) = extract_quoted(trimmed, "prefpane") {
                artifacts.push(CaskArtifact {
                    artifact_type: "prefpane".to_string(),
                    source: Some(source),
                    stanza: None,
                });
            }
        } else if trimmed.starts_with("qlplugin ")
            || trimmed.starts_with("mdimporter ")
            || trimmed.starts_with("dictionary ")
            || trimmed.starts_with("colorpicker ")
            || trimmed.starts_with("input_method ")
            || trimmed.starts_with("internet_plugin ")
            || trimmed.starts_with("audio_unit_plugin ")
            || trimmed.starts_with("vst_plugin ")
            || trimmed.starts_with("vst3_plugin ")
            || trimmed.starts_with("screen_saver ")
            || trimmed.starts_with("service ")
        {
            // Generic single-source artifacts - extract first quoted value
            let key = trimmed.split_whitespace().next().unwrap_or("artifact");
            if let Some(source) = extract_quoted(trimmed, key) {
                artifacts.push(CaskArtifact {
                    artifact_type: key.to_string(),
                    source: Some(source),
                    stanza: None,
                });
            }
        }
    }
    Ok(artifacts)
}

/// Keys a cask `uninstall` stanza can carry.
const UNINSTALL_DIRECTIVES: &[&str] = &[
    "delete",
    "trash",
    "rmdir",
    "pkgutil",
    "launchctl",
    "quit",
    "signal",
    "script",
];

/// Parse an `uninstall` statement into a normalized artifact.
///
/// The stanza is a Ruby hash spread over continuation lines, which
/// [`join_continuations`] collapses into one line first. Only the keys stout
/// can act on are kept; `script`/`signal` are passed through so uninstall can
/// report them rather than silently ignoring them.
fn extract_uninstall_stanza(line: &str, version: &str, token: &str) -> Option<CaskArtifact> {
    let rest = line.trim().strip_prefix("uninstall")?.trim();
    let mut object = serde_json::Map::new();

    for (key, value) in split_ruby_pairs(rest, UNINSTALL_DIRECTIVES) {
        let values: Vec<serde_json::Value> = quoted_strings(value)
            .into_iter()
            .map(|s| serde_json::Value::String(interpolate(&s, version, token)))
            .collect();
        match values.len() {
            0 => continue,
            1 => {
                object.insert(
                    key.to_string(),
                    values.into_iter().next().expect("one value"),
                );
            }
            _ => {
                object.insert(key.to_string(), serde_json::Value::Array(values));
            }
        }
    }

    if object.is_empty() {
        return None;
    }
    Some(CaskArtifact {
        artifact_type: "uninstall".to_string(),
        source: None,
        stanza: Some(vec![serde_json::Value::Object(object)]),
    })
}

/// Replace the interpolations the parser can resolve statically.
fn interpolate(value: &str, version: &str, token: &str) -> String {
    value
        .replace("#{version}", version)
        .replace("#{token}", token)
}

/// Split a Ruby hash literal into `(key, value text)` pairs.
///
/// Only the listed keys are recognized, and only at bracket depth zero outside
/// quotes, so a `delete:` inside a `script:` string is never mistaken for a
/// directive.
fn split_ruby_pairs<'a>(text: &'a str, keys: &[&'static str]) -> Vec<(&'static str, &'a str)> {
    let bytes = text.as_bytes();
    let mut starts: Vec<(usize, &'static str, usize)> = Vec::new();
    let mut i = 0;
    let mut depth = 0i32;
    let mut in_double = false;
    let mut in_single = false;

    while i < bytes.len() {
        let c = bytes[i];
        if in_double {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' => {
                in_double = true;
                i += 1;
            }
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'[' | b'{' | b'(' => {
                depth += 1;
                i += 1;
            }
            b']' | b'}' | b')' => {
                depth -= 1;
                i += 1;
            }
            _ => {
                let at_word_boundary = i == 0 || !is_word_byte(bytes[i - 1]);
                if depth == 0 && at_word_boundary {
                    if let Some(key) = keys.iter().find(|key| {
                        bytes[i..].starts_with(key.as_bytes())
                            && bytes
                                .get(i + key.len())
                                .map(|b| !is_word_byte(*b))
                                .unwrap_or(true)
                    }) {
                        let mut j = i + key.len();
                        while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                            j += 1;
                        }
                        if bytes.get(j) == Some(&b':') {
                            starts.push((i, *key, j + 1));
                            i = j + 1;
                            continue;
                        }
                    }
                }
                i += 1;
            }
        }
    }

    let mut pairs = Vec::new();
    for (index, (_start, key, value_start)) in starts.iter().enumerate() {
        let end = starts
            .get(index + 1)
            .map(|(next_start, _, _)| *next_start)
            .unwrap_or(text.len());
        let value = text[*value_start..end].trim_matches(|c: char| c.is_whitespace() || c == ',');
        pairs.push((*key, value));
    }
    pairs
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Extract `target:` value from an artifact line. Handles quoted strings and
/// simple variable references like `target: android_clt_dir` that are assigned
/// elsewhere in the cask (e.g. `android_clt_dir = "#{HOMEBREW_PREFIX}/share/…"`).
fn extract_artifact_target(line: &str, content: &str) -> Result<Option<String>> {
    // Try quoted target first: target: "/path" or target: "#{HOMEBREW_PREFIX}/..."
    // Cask syntax uses a colon (`target: "..."`), so `quoted_after_key` — not
    // `extract_quoted`, which looks for `target ` — is the right helper.
    if let Some(quoted) = quoted_after_key(line, "target") {
        return Ok(Some(quoted));
    }
    // Try variable reference: target: some_var
    if let Some(pos) = line.find("target:") {
        let after = line[pos + "target:".len()..].trim();
        // Take first token (variable name) up to comma/space/paren
        let var = after
            .split([',', ' ', ')', '}'])
            .next()
            .unwrap_or("")
            .trim()
            .trim_start_matches(':');
        if !var.is_empty() && !var.starts_with('"') && !var.starts_with('\'') {
            if let Some(resolved) = resolve_cask_variable(content, var)? {
                return Ok(Some(resolved));
            }
        }
    }
    Ok(None)
}

/// Maximum recursion depth when expanding cask variables. Untrusted cask files
/// must not be able to trigger unbounded recursion.
const MAX_CASK_VAR_DEPTH: usize = 32;

/// Maximum size (in bytes) of a string produced while expanding cask variables.
///
/// The recursion depth cap alone is not enough: a chain such as
/// `a = "#{b}#{b}"`, `b = "#{c}#{c}"`, … doubles the expanded value on every
/// level, so a shallow-but-exponential chain could otherwise allocate up to
/// `2^MAX_CASK_VAR_DEPTH` bytes of memory.
const MAX_CASK_VAR_VALUE_BYTES: usize = 1024 * 1024;

/// Maximum number of placeholder/value replacements allowed while resolving a
/// single variable. This bounds the total work done by the expansion loops
/// independently of the size of any individual value.
const MAX_CASK_VAR_REPLACEMENTS: usize = 100_000;

/// Fail if an expanded cask variable value grew past
/// [`MAX_CASK_VAR_VALUE_BYTES`].
fn check_cask_var_value_size(var: &str, len: usize) -> Result<()> {
    if len > MAX_CASK_VAR_VALUE_BYTES {
        return Err(Error::InvalidInput(format!(
            "cask variable '{}' expansion exceeded maximum size of {} bytes",
            var, MAX_CASK_VAR_VALUE_BYTES
        )));
    }
    Ok(())
}

/// Charge `count` replacements against the shared per-resolution budget,
/// failing once [`MAX_CASK_VAR_REPLACEMENTS`] is exceeded.
fn charge_cask_var_replacements(var: &str, budget: &mut usize, count: usize) -> Result<()> {
    *budget = budget.saturating_add(count);
    if *budget > MAX_CASK_VAR_REPLACEMENTS {
        return Err(Error::InvalidInput(format!(
            "cask variable '{}' expansion exceeded maximum of {} replacements",
            var, MAX_CASK_VAR_REPLACEMENTS
        )));
    }
    Ok(())
}

/// Estimate the length of `haystack` after replacing every occurrence of
/// `needle` with `replacement`, without allocating the result.
fn estimated_replaced_len(haystack: &str, needle: &str, replacement: &str) -> usize {
    if needle.is_empty() {
        return haystack.len();
    }
    let occurrences = haystack.matches(needle).count();
    haystack.len() - occurrences * needle.len() + occurrences * replacement.len()
}

/// Replace `needle` with `replacement` in `value`, charging the replacement
/// budget and enforcing the value size cap.
fn bounded_replace(
    var: &str,
    value: &str,
    needle: &str,
    replacement: &str,
    budget: &mut usize,
) -> Result<String> {
    if !value.contains(needle) {
        return Ok(value.to_string());
    }
    let occurrences = value.matches(needle).count();
    charge_cask_var_replacements(var, budget, occurrences)?;
    // Check the prospective size *before* allocating the result so a single
    // exponential step cannot balloon memory.
    check_cask_var_value_size(var, estimated_replaced_len(value, needle, replacement))?;
    let replaced = value.replace(needle, replacement);
    check_cask_var_value_size(var, replaced.len())?;
    Ok(replaced)
}

/// Extract the quoted value from a `var = "value"` / `var = 'value'`
/// assignment line.
fn extract_assignment_value(line: &str, var: &str) -> Option<String> {
    let rest = line.trim().strip_prefix(var)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &rest[quote.len_utf8()..];
    let end = rest.find(quote)?;
    Some(rest[..end].to_string())
}

/// Resolve a simple cask variable assignment like `var = "value"` or
/// `var = "#{other}/suffix"`. Recursively resolves nested `#{var}` references
/// with cycle detection and a depth cap.
fn resolve_cask_variable(content: &str, var: &str) -> Result<Option<String>> {
    let mut visiting = HashSet::new();
    // Shared across the whole resolution chain: bounds the total number of
    // replacements regardless of how the work is split between nested vars.
    let mut replacements = 0usize;
    resolve_cask_variable_inner(content, var, &mut visiting, &mut replacements, 0)
}

fn resolve_cask_variable_inner(
    content: &str,
    var: &str,
    visiting: &mut HashSet<String>,
    replacements: &mut usize,
    depth: usize,
) -> Result<Option<String>> {
    if depth > MAX_CASK_VAR_DEPTH {
        return Err(Error::InvalidInput(format!(
            "cask variable '{}' expansion exceeded maximum depth of {}",
            var, MAX_CASK_VAR_DEPTH
        )));
    }

    // `visiting` holds the chain of variables currently being expanded. If we
    // re-enter one, the cask contains a cyclic reference (e.g. a -> b -> a).
    if !visiting.insert(var.to_string()) {
        return Err(Error::InvalidInput(format!(
            "cyclic cask variable reference detected involving '{}'",
            var
        )));
    }

    // Run the expansion inside a closure so `visiting` is always cleaned up on
    // both success and early `?` returns.
    let outcome = (|| -> Result<Option<String>> {
        for line in content.lines() {
            let trimmed = line.trim();
            // Look for `var = "…"` or `var = '…'`
            let prefix = format!("{} =", var);
            if trimmed.starts_with(&prefix) || trimmed.starts_with(&format!("{}=", var)) {
                if let Some(q) = extract_assignment_value(trimmed, var) {
                    // Recursively expand #{var} references inside. The whole
                    // expansion is bounded in both value size and replacement
                    // count, so exponential chains fail fast instead of
                    // allocating huge strings.
                    check_cask_var_value_size(var, q.len())?;
                    let mut result = q;
                    for _ in 0..5 {
                        let mut changed = false;
                        for inner in ["HOMEBREW_PREFIX", "appdir", "staged_path"] {
                            let placeholder = format!("#{{{}}}", inner);
                            if !result.contains(&placeholder) {
                                continue;
                            }
                            let replacement = match inner {
                                "HOMEBREW_PREFIX" => "$HOMEBREW_PREFIX",
                                "appdir" => "/Applications",
                                "staged_path" => "",
                                _ => "",
                            };
                            result = bounded_replace(
                                var,
                                &result,
                                &placeholder,
                                replacement,
                                replacements,
                            )?;
                            changed = true;
                        }
                        // Resolve #{other_var} where other_var is a cask-local variable.
                        // Only scan the value being expanded: scanning every
                        // line in the file would recurse into unrelated
                        // variables (and report false cycles for valid chains
                        // such as a -> b -> c).
                        let mut new_result = result.clone();
                        let mut rest = result.as_str();
                        while let Some(start) = rest.find("#{") {
                            if let Some(end) = rest[start..].find('}') {
                                let inner_var = &rest[start + 2..start + end];
                                // Avoid self-reference and known prefixes
                                if inner_var != var
                                    && !["HOMEBREW_PREFIX", "appdir", "staged_path"]
                                        .contains(&inner_var)
                                {
                                    let ph = format!("#{{{}}}", inner_var);
                                    // `bounded_replace` substitutes every
                                    // occurrence, so skip re-resolving a variable
                                    // that is no longer referenced in the value.
                                    // Without this, `"#{v}#{v}"`-style values
                                    // would resolve each inner variable once per
                                    // occurrence, multiplying the work.
                                    if new_result.contains(&ph) {
                                        if let Some(inner_val) = resolve_cask_variable_inner(
                                            content,
                                            inner_var,
                                            visiting,
                                            replacements,
                                            depth + 1,
                                        )? {
                                            check_cask_var_value_size(inner_var, inner_val.len())?;
                                            new_result = bounded_replace(
                                                var,
                                                &new_result,
                                                &ph,
                                                &inner_val,
                                                replacements,
                                            )?;
                                            changed = true;
                                        }
                                    }
                                }
                                rest = &rest[start + end + 1..];
                            } else {
                                break;
                            }
                        }
                        check_cask_var_value_size(var, new_result.len())?;
                        result = new_result;
                        if !changed {
                            break;
                        }
                    }
                    // Clean up double slashes that can appear after staged_path expansion
                    result = result.replace("//", "/");
                    check_cask_var_value_size(var, result.len())?;
                    return Ok(Some(result));
                }
            }
        }
        Ok(None)
    })();

    visiting.remove(var);
    outcome
}

/// Extract `depends_on formula:` / `depends_on cask:` / `depends_on macos:`
/// dependencies.
fn extract_depends_on(content: &str) -> CaskDependsOn {
    let mut formula = Vec::new();
    let mut cask = Vec::new();
    let mut macos = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || !trimmed.starts_with("depends_on") {
            continue;
        }
        if trimmed.starts_with("depends_on formula") {
            formula.extend(quoted_list(trimmed));
        } else if trimmed.starts_with("depends_on cask") {
            cask.extend(quoted_list(trimmed));
        } else if trimmed.starts_with("depends_on macos") {
            let rest = trimmed.strip_prefix("depends_on macos").unwrap_or_default();
            macos = parse_macos_requirement(rest);
        }
    }
    CaskDependsOn {
        formula,
        cask,
        macos,
    }
}

/// Parse the value of a `depends_on macos:` stanza.
///
/// Accepts the forms Homebrew casks use: `:big_sur`, `[:catalina, :big_sur]`,
/// `">= :sonoma"`, and version numbers such as `">= 12"`.
fn parse_macos_requirement(rest: &str) -> Option<MacOsRequirement> {
    let rest = rest.trim();
    // `depends_on macos` without a value (or the bare `depends_on :macos`)
    // only asserts that the cask is macOS-only.
    let value = rest.strip_prefix(':')?.trim();
    parse_macos_value(value)
}

fn parse_macos_value(value: &str) -> Option<MacOsRequirement> {
    let value = value.trim();

    if let Some(inner) = value.strip_prefix('[') {
        let inner = inner.split(']').next().unwrap_or_default();
        let versions: Vec<String> = inner
            .split(',')
            .map(|v| v.trim().trim_start_matches(':').trim_matches('"').trim())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .collect();
        return (!versions.is_empty()).then_some(MacOsRequirement::Versions(versions));
    }

    // A quoted comparison such as ">= :sonoma".
    let value = if let Some(quoted) = value.strip_prefix('"') {
        quoted.split('"').next().unwrap_or_default().trim()
    } else {
        value
    };

    for op in [">=", "<=", "==", "!=", ">", "<"] {
        if let Some(version) = value.strip_prefix(op) {
            let version = version.trim().trim_start_matches(':').trim();
            if !version.is_empty() {
                return Some(MacOsRequirement::Comparison {
                    op: op.to_string(),
                    version: version.to_string(),
                });
            }
        }
    }

    let version = value.trim_start_matches(':').trim();
    (!version.is_empty()).then(|| MacOsRequirement::Version(version.to_string()))
}

/// Extract the `auto_updates` flag.
fn extract_auto_updates(content: &str) -> bool {
    content.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.starts_with("auto_updates") && trimmed.contains("true")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_simple_cask() {
        let content = r##"
cask "orca" do
  arch arm: "arm64", intel: "x64"

  version "1.4.179"
  sha256 arm:   "8d3d2d94b3e037e288e67879f5596f5050d39e9a735b677a9ca5d93512a0be83",
         intel: "bdb6d73614f984ecfc01f9a619662278b4e106efeb16f3168d4712710a16002b"

  url "https://github.com/stablyai/orca/releases/download/v#{version}/orca-macos-#{arch}.dmg",
      verified: "github.com/stablyai/orca/"
  name "Orca"
  desc "IDE for orchestrating AI coding agents"
  homepage "https://onorca.dev/"

  auto_updates true
  depends_on macos: :big_sur

  app "Orca.app"
  binary "#{appdir}/Orca.app/Contents/Resources/bin/orca"
end
"##;
        let cask = parse_ruby_cask(content, "stablyai/orca", "orca").unwrap();

        assert_eq!(cask.token, "orca");
        assert_eq!(cask.tap, "stablyai/orca");
        assert_eq!(cask.version, "1.4.179");
        assert!(cask.auto_updates);
        assert_eq!(
            cask.desc.as_deref(),
            Some("IDE for orchestrating AI coding agents")
        );
        assert_eq!(cask.homepage.as_deref(), Some("https://onorca.dev/"));
        assert_eq!(cask.name, vec!["Orca"]);

        // URL must be interpolated for the current arch.
        let url = cask.url.as_ref().expect("url");
        assert!(url.contains("/v1.4.179/"), "url: {}", url);
        assert!(url.contains(if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        }));
        assert!(url.ends_with(".dmg"));

        // sha256 must match the current arch.
        let expected = if cfg!(target_arch = "aarch64") {
            "8d3d2d94b3e037e288e67879f5596f5050d39e9a735b677a9ca5d93512a0be83"
        } else {
            "bdb6d73614f984ecfc01f9a619662278b4e106efeb16f3168d4712710a16002b"
        };
        assert_eq!(cask.sha256.as_str(), Some(expected));

        // url_specs must contain both architectures.
        assert_eq!(cask.url_specs.len(), 2);
        assert!(cask.url_specs.contains_key("arm64"));
        assert!(cask.url_specs.contains_key("intel"));

        // Artifacts: app + binary (binary appdir prefix stripped).
        let types: Vec<&str> = cask
            .artifacts
            .iter()
            .map(|a| a.artifact_type.as_str())
            .collect();
        assert_eq!(types, vec!["app", "binary"]);
        assert_eq!(cask.artifacts[0].source.as_deref(), Some("Orca.app"));
        assert_eq!(
            cask.artifacts[1].source.as_deref(),
            Some("Orca.app/Contents/Resources/bin/orca")
        );

        assert!(matches!(
            cask.depends_on.macos,
            Some(MacOsRequirement::Version(ref version)) if version == "big_sur"
        ));
    }

    #[test]
    fn test_parse_depends_on_macos_forms() {
        let list = r#"
cask "list" do
  version "1.0"
  sha256 :no_check
  url "https://example.com/app.dmg"
  depends_on macos: [:catalina, :big_sur]
  app "App.app"
end
"#;
        let cask = parse_ruby_cask(list, "user/tap", "list").unwrap();
        assert!(matches!(
            cask.depends_on.macos,
            Some(MacOsRequirement::Versions(ref versions))
                if versions.iter().map(String::as_str).collect::<Vec<_>>()
                    == ["catalina", "big_sur"]
        ));

        let comparison = r#"
cask "comparison" do
  version "1.0"
  sha256 :no_check
  url "https://example.com/app.dmg"
  depends_on macos: ">= :sonoma"
  app "App.app"
end
"#;
        let cask = parse_ruby_cask(comparison, "user/tap", "comparison").unwrap();
        assert!(matches!(
            cask.depends_on.macos,
            Some(MacOsRequirement::Comparison { ref op, ref version })
                if op == ">=" && version == "sonoma"
        ));
    }

    #[test]
    fn test_parse_on_arch_blocks() {
        let content = r#"
cask "tools" do
  name "Tools"
  homepage "https://example.com"

  on_arm do
    version "1.0-arm"
    url "https://example.com/tools-arm-#{version}.zip"
    sha256 "aaa11111111111111111111111111111111111111111111111111111111111111"
  end
  on_intel do
    version "1.0-intel"
    url "https://example.com/tools-intel-#{version}.zip"
    sha256 "bbb22222222222222222222222222222222222222222222222222222222222222"
  end

  app "Tools.app"
end
"#;
        let cask = parse_ruby_cask(content, "user/tools", "tools").unwrap();

        if cfg!(target_arch = "aarch64") {
            assert_eq!(cask.version, "1.0-arm");
            assert_eq!(
                cask.sha256.as_str().unwrap(),
                "aaa11111111111111111111111111111111111111111111111111111111111111"
            );
            assert_eq!(
                cask.url.as_deref(),
                Some("https://example.com/tools-arm-1.0-arm.zip")
            );
        } else {
            assert_eq!(cask.version, "1.0-intel");
            assert_eq!(
                cask.sha256.as_str().unwrap(),
                "bbb22222222222222222222222222222222222222222222222222222222222222"
            );
            assert_eq!(
                cask.url.as_deref(),
                Some("https://example.com/tools-intel-1.0-intel.zip")
            );
        }
    }

    #[test]
    fn test_parse_no_check() {
        let content = r#"
cask "nocheck" do
  version "1.0"
  sha256 :no_check
  url "https://example.com/app.dmg"
  app "App.app"
end
"#;
        let cask = parse_ruby_cask(content, "user/tap", "nocheck").unwrap();
        assert_eq!(cask.sha256.as_str(), None);
    }

    #[test]
    fn test_parse_plain_sha_and_deps() {
        let content = r#"
cask "plain" do
  version "2.0"
  sha256 "cccc33333333333333333333333333333333333333333333333333333333333333"
  url "https://example.com/plain-#{version}.dmg"
  depends_on formula: ["openssl"]
  depends_on cask: "java"
  app "Plain.app"
end
"#;
        let cask = parse_ruby_cask(content, "user/tap", "plain").unwrap();
        assert_eq!(cask.version, "2.0");
        assert_eq!(
            cask.sha256.as_str(),
            Some("cccc33333333333333333333333333333333333333333333333333333333333333")
        );
        assert_eq!(cask.depends_on.formula, vec!["openssl"]);
        assert_eq!(cask.depends_on.cask, vec!["java"]);
        assert_eq!(
            cask.url.as_deref(),
            Some("https://example.com/plain-2.0.dmg")
        );
    }

    #[test]
    fn test_resolve_cask_variable_chain() {
        // a -> b -> c must resolve without a false cycle: only the value of
        // each variable is scanned, not every line in the file.
        let content = r##"
a = "#{b}"
b = "#{c}"
c = "#{HOMEBREW_PREFIX}/thing"
"##;
        assert_eq!(
            resolve_cask_variable(content, "a").unwrap(),
            Some("$HOMEBREW_PREFIX/thing".to_string())
        );
    }

    #[test]
    fn test_resolve_cask_variable_detects_real_cycle() {
        let content = r##"
a = "#{b}"
b = "#{a}"
"##;
        assert!(resolve_cask_variable(content, "a").is_err());
    }

    #[test]
    fn test_resolve_cask_variable_exponential_expansion_is_bounded() {
        // a = "#{b}#{b}", b = "#{c}#{c}", ... doubles the expanded value on
        // every level. The depth cap alone would still allow ~2^32 bytes, so
        // the per-resolution work budget must trip long before that.
        const LEVELS: usize = 25;
        let mut content = String::new();
        for i in 0..LEVELS {
            content.push_str(&format!("v{} = \"#{{v{}}}#{{v{}}}\"\n", i, i + 1, i + 1));
        }
        content.push_str(&format!("v{} = \"hi\"\n", LEVELS));

        let err = resolve_cask_variable(&content, "v0").unwrap_err();
        match err {
            Error::InvalidInput(msg) => assert!(
                msg.contains("exceeded maximum size"),
                "unexpected message: {}",
                msg
            ),
            other => panic!("expected InvalidInput, got {:?}", other),
        }
    }

    #[test]
    fn test_resolve_cask_variable_moderately_nested_chain() {
        // A realistic multi-level chain must still resolve after the budget was
        // introduced.
        const LEVELS: usize = 10;
        let mut content = String::new();
        for i in 0..LEVELS {
            content.push_str(&format!("v{} = \"#{{v{}}}/seg{}\"\n", i, i + 1, i));
        }
        content.push_str(&format!("v{} = \"#{{appdir}}/base\"\n", LEVELS));

        let mut expected = String::from("/Applications/base");
        for i in (0..LEVELS).rev() {
            expected.push_str(&format!("/seg{}", i));
        }
        assert_eq!(
            resolve_cask_variable(&content, "v0").unwrap(),
            Some(expected)
        );
    }

    #[test]
    fn test_quoted_list() {
        assert_eq!(quoted_list(r#"formula: ["a", "b"]"#), vec!["a", "b"]);
        assert_eq!(quoted_list(r#"cask: "java""#), vec!["java"]);
    }

    #[test]
    fn test_symbol_value() {
        assert_eq!(
            symbol_value(r#"sha256 arm: "abc", intel: "def""#, "arm"),
            Some("abc".to_string())
        );
        assert_eq!(
            symbol_value(r#"sha256 arm: "abc", intel: "def""#, "intel"),
            Some("def".to_string())
        );
        assert_eq!(symbol_value("auto_updates true", "arm"), None);
    }
}
