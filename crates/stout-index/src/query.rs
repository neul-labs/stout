//! Query preparation for the index.
/// Prepare a user query for FTS5.
///
/// Each whitespace-separated token is wrapped in double quotes so that FTS5
/// operator/meta characters (`"`, `(`, `)`, `:`, `^`, `-`, `*`, `AND`, `OR`,
/// `NOT`, ...) are treated as literal text instead of query syntax. A trailing
/// `*` is appended outside the quotes to make the last token a prefix match.
///
/// Tokens that contain no tokenizer-visible characters (only punctuation /
/// separators) are dropped, since a quoted phrase with no tokens is an FTS5
/// syntax error.
pub(crate) fn prepare_fts_query(query: &str) -> String {
    let mut parts: Vec<String> = Vec::new();

    for token in query.split_whitespace() {
        if !token.chars().any(|c| c.is_alphanumeric()) {
            continue;
        }
        // Escape embedded double quotes by doubling them, per FTS5 string rules.
        let escaped = token.replace('"', "\"\"");
        parts.push(format!("\"{}\"", escaped));
    }

    if parts.is_empty() {
        return String::new();
    }

    // Prefix-match the final token.
    let last = parts.pop().unwrap();
    parts.push(format!("{}*", last));

    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prepare_fts_query() {
        assert_eq!(prepare_fts_query("json"), "\"json\"*");
        assert_eq!(prepare_fts_query("json parser"), "\"json\" \"parser\"*");
        assert_eq!(
            prepare_fts_query("command line tool"),
            "\"command\" \"line\" \"tool\"*"
        );
    }

    #[test]
    fn test_prepare_fts_query_escapes_meta_characters() {
        // Embedded quotes are doubled, not treated as syntax.
        assert_eq!(prepare_fts_query("foo\"bar"), "\"foo\"\"bar\"*");
        // Parentheses, colons, carets and hyphens are quoted literals.
        assert_eq!(prepare_fts_query("(foo)"), "\"(foo)\"*");
        assert_eq!(prepare_fts_query("a:b"), "\"a:b\"*");
        assert_eq!(prepare_fts_query("a^b"), "\"a^b\"*");
        assert_eq!(prepare_fts_query("open-source"), "\"open-source\"*");
        // Boolean operators are quoted so they cannot act as FTS5 operators.
        assert_eq!(prepare_fts_query("foo AND bar"), "\"foo\" \"AND\" \"bar\"*");
        assert_eq!(prepare_fts_query("NOT"), "\"NOT\"*");
        // Tokens with no tokenizer-visible characters are dropped.
        assert_eq!(prepare_fts_query("***"), "");
        assert_eq!(prepare_fts_query("-- -"), "");
        assert_eq!(prepare_fts_query(""), "");
        // A mix keeps only usable tokens.
        assert_eq!(prepare_fts_query("( * json"), "\"json\"*");
    }
}
