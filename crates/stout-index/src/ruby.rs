//! Small helpers shared by the formula and cask Ruby parsers.
//!
//! These handle the quoted-string forms that both parsers need; they are
//! deliberately lexical (no regex, no Ruby evaluation).

/// Extract a double-quoted string value for `key ` (with a trailing space),
/// e.g. `url "https://..."`. Matches outside comments only.
///
/// Used for top-level declarations where the key is followed by a space
/// rather than a colon.
pub(crate) fn extract_quoted(content: &str, key: &str) -> Option<String> {
    let pattern = format!(r#"{} "#, key);
    let mut search_start = 0;
    loop {
        let pos = content[search_start..].find(&pattern)? + search_start;
        let after_key = pos + pattern.len();
        let remaining = &content[after_key..];

        // Only match outside comments
        let line_before = &content[..pos];
        let last_newline = line_before.rfind('\n').unwrap_or(0);
        let line_prefix = &line_before[last_newline..].trim();
        if line_prefix.starts_with('#') {
            search_start = pos + 1;
            continue;
        }

        if let Some(stripped) = remaining.strip_prefix('"') {
            let end = closing_quote_index(stripped)?;
            return Some(stripped[..end].to_string());
        }
        search_start = pos + 1;
    }
}

/// Return the index of the first unescaped `"` in `s`.
///
/// A naive `find('"')` truncates values such as `desc "Use \"x\" now"` at
/// the escaped quote.
fn closing_quote_index(s: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, ch) in s.char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(i);
        }
    }
    None
}

/// Return the first double-quoted string in `text`.
pub(crate) fn first_quoted(text: &str) -> Option<String> {
    let start = text.find('"')?;
    let rest = &text[start + 1..];
    let end = closing_quote_index(rest)?;
    Some(rest[..end].to_string())
}

/// Extract the double-quoted value immediately following `key:`.
///
/// Requires a word boundary before the key so a search for `tel` does not
/// match `intel:`. If the value is not a string literal (for example a
/// variable reference), later occurrences of the key are considered.
pub(crate) fn quoted_after_key(line: &str, key: &str) -> Option<String> {
    let needle = format!("{}:", key);
    let mut rest = line;
    while let Some(pos) = rest.find(&needle) {
        let before = rest[..pos].chars().next_back();
        if before
            .map(|c| c.is_alphanumeric() || c == '_')
            .unwrap_or(false)
        {
            rest = &rest[pos + needle.len()..];
            continue;
        }
        let after = rest[pos + needle.len()..].trim_start();
        if let Some(stripped) = after.strip_prefix('"') {
            if let Some(end) = closing_quote_index(stripped) {
                return Some(stripped[..end].to_string());
            }
        }
        rest = &rest[pos + needle.len()..];
    }
    None
}

/// Extract all double-quoted strings after the first colon, e.g.
/// `formula: ["a", "b"]`.
pub(crate) fn quoted_list(line: &str) -> Vec<String> {
    let after_colon = line.split_once(':').map(|(_, rest)| rest).unwrap_or(line);
    let mut result = Vec::new();
    let mut rest = after_colon;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        match closing_quote_index(after) {
            Some(end) => {
                result.push(after[..end].to_string());
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_helpers_honor_escaped_quotes() {
        let line = r#"desc "Use \"x\" now""#;
        assert_eq!(
            extract_quoted(line, "desc").as_deref(),
            Some(r#"Use \"x\" now"#)
        );
        assert_eq!(
            first_quoted(line).as_deref(),
            Some(r#"Use \"x\" now"#)
        );
        assert_eq!(
            quoted_after_key(r#"head "u", branch: "a\"b""#, "branch").as_deref(),
            Some(r#"a\"b"#)
        );
    }

    #[test]
    fn quoted_helpers_honor_escaped_backslashes() {
        // `\\` is an escaped backslash, so the following quote closes.
        assert_eq!(
            first_quoted(r#""a\\""#).as_deref(),
            Some("a\\\\")
        );
    }
}
