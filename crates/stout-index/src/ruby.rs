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

/// Extract every double-quoted string in `text` (escape-aware).
pub(crate) fn quoted_strings(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut rest = text;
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

/// Remove content inside `do ... end` blocks and `def ... end` methods
/// to avoid matching fields inside install/test/etc. methods.
pub(crate) fn strip_block_bodies(content: &str) -> String {
    let mut result = String::new();
    let mut depth = 0i32;
    let mut i = 0;
    let bytes = content.as_bytes();
    // Ruby keywords inside strings or comments are not block openers. Without
    // tracking them, `desc "tool to do things"` would open a phantom `do`
    // block and discard every later top-level declaration.
    let mut in_string: Option<u8> = None;
    let mut escaped = false;

    while i < bytes.len() {
        if let Some(quote) = in_string {
            let ch = content[i..].chars().next().unwrap_or('\u{fffd}');
            let byte = bytes[i];
            if depth == 0 {
                result.push(ch);
            }
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == quote {
                in_string = None;
            }
            i += ch.len_utf8();
            continue;
        }

        // Comments run to the end of the line.
        if bytes[i] == b'#' {
            let end = content[i..]
                .find('\n')
                .map(|n| i + n + 1)
                .unwrap_or(bytes.len());
            if depth == 0 {
                result.push_str(&content[i..end]);
            }
            i = end;
            continue;
        }

        if matches!(bytes[i], b'"' | b'\'' | b'`') {
            in_string = Some(bytes[i]);
            if depth == 0 {
                result.push(bytes[i] as char);
            }
            i += 1;
            continue;
        }

        if let Some(len) = block_opener(bytes, i) {
            depth += 1;
            i += len;
            continue;
        }

        if depth > 0 {
            // Check for matching `end`
            if i + 2 < bytes.len() && &bytes[i..i + 3] == b"end" {
                let before = if i > 0 { bytes[i - 1] } else { b' ' };
                let after = if i + 3 < bytes.len() {
                    bytes[i + 3]
                } else {
                    b' '
                };
                if is_word_boundary(before) && is_word_boundary(after) {
                    depth -= 1;
                    i += 3;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        // Copy the full UTF-8 character, not a single byte reinterpreted as
        // Latin-1, so non-ASCII desc/homepage/license text survives.
        let ch = content[i..].chars().next().unwrap_or('\u{fffd}');
        result.push(ch);
        i += ch.len_utf8();
    }

    result
}

fn is_word_boundary(c: u8) -> bool {
    !c.is_ascii_alphanumeric() && c != b'_'
}

/// Whether `word` occurs at `i` delimited by word boundaries.
fn keyword_at(bytes: &[u8], i: usize, word: &[u8]) -> bool {
    let end = i + word.len();
    if end > bytes.len() || &bytes[i..end] != word {
        return false;
    }
    let before = if i > 0 { bytes[i - 1] } else { b' ' };
    let after = if end < bytes.len() { bytes[end] } else { b' ' };
    is_word_boundary(before) && is_word_boundary(after)
}

/// Whether `i` is the first non-whitespace position on its line.
fn at_line_start(bytes: &[u8], i: usize) -> bool {
    let mut j = i;
    while j > 0 {
        match bytes[j - 1] {
            b'\n' => return true,
            b' ' | b'\t' | b'\r' => j -= 1,
            _ => return false,
        }
    }
    true
}

/// Return the length of a Ruby block-opening keyword at `i`, if any.
///
/// `def`/`do` open blocks anywhere, as do `case`/`begin` (which have no
/// postfix modifier form). The conditional/loop keywords (`if`, `unless`,
/// `while`, `until`) are only counted at the start of a line so postfix
/// modifier forms such as `foo if bar` don't inflate the depth.
fn block_opener(bytes: &[u8], i: usize) -> Option<usize> {
    for word in [
        b"def".as_slice(),
        b"do".as_slice(),
        b"case".as_slice(),
        b"begin".as_slice(),
    ] {
        if keyword_at(bytes, i, word) {
            return Some(word.len());
        }
    }
    if at_line_start(bytes, i) {
        for word in [
            b"if".as_slice(),
            b"unless".as_slice(),
            b"while".as_slice(),
            b"until".as_slice(),
        ] {
            if keyword_at(bytes, i, word) {
                return Some(word.len());
            }
        }
    }
    None
}

/// Find the position just past the `end` that closes the block opened
/// before `content`, counting `do`/`end` tokens while skipping string
/// literals and `#` comments.
///
/// String-awareness matters: a cask with `desc "Front-end toolkit"` would
/// otherwise close its block at the `end` inside `"Front-end"`, silently
/// discarding every stanza after it.
pub(crate) fn find_matching_end(content: &str) -> Option<usize> {
    let mut depth = 1i32; // start at 1 since we're inside the block
    let mut i = 0;
    let bytes = content.as_bytes();
    let mut in_string: Option<u8> = None;
    let mut escaped = false;

    while i < bytes.len() {
        if let Some(quote) = in_string {
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == quote {
                in_string = None;
            }
            let ch = content[i..].chars().next().unwrap_or('\u{fffd}');
            i += ch.len_utf8();
            continue;
        }

        if bytes[i] == b'#' {
            i = content[i..]
                .find('\n')
                .map(|n| i + n + 1)
                .unwrap_or(bytes.len());
            continue;
        }

        if matches!(bytes[i], b'"' | b'\'' | b'`') {
            in_string = Some(bytes[i]);
            i += 1;
            continue;
        }

        if keyword_at(bytes, i, b"do") {
            depth += 1;
            i += 2;
            continue;
        }

        if keyword_at(bytes, i, b"end") {
            depth -= 1;
            if depth == 0 {
                return Some(i + 3);
            }
            i += 3;
            continue;
        }

        let ch = content[i..].chars().next().unwrap_or('\u{fffd}');
        i += ch.len_utf8();
    }

    None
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
        assert_eq!(first_quoted(line).as_deref(), Some(r#"Use \"x\" now"#));
        assert_eq!(
            quoted_after_key(r#"head "u", branch: "a\"b""#, "branch").as_deref(),
            Some(r#"a\"b"#)
        );
    }

    #[test]
    fn quoted_helpers_honor_escaped_backslashes() {
        // `\\` is an escaped backslash, so the following quote closes.
        assert_eq!(first_quoted(r#""a\\""#).as_deref(), Some("a\\\\"));
    }
}
