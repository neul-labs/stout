//! Query interface for the index

use crate::db::Database;
use crate::error::{Error, Result};
use crate::formula::FormulaInfo;

/// High-level query interface
pub struct Query<'a> {
    db: &'a Database,
}

impl<'a> Query<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Get a formula by exact name
    pub fn get(&self, name: &str) -> Result<FormulaInfo> {
        self.db
            .get_formula(name)?
            .ok_or_else(|| Error::FormulaNotFound(name.to_string()))
    }

    /// Get a formula, returning None if not found
    pub fn get_opt(&self, name: &str) -> Result<Option<FormulaInfo>> {
        self.db.get_formula(name)
    }

    /// Search formulas by query string
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<FormulaInfo>> {
        // Prepare query for FTS5
        let fts_query = prepare_fts_query(query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }
        self.db.search_fts(&fts_query, limit)
    }

    /// List all formulas
    pub fn list(&self, offset: usize, limit: usize) -> Result<Vec<FormulaInfo>> {
        self.db.list_formulas(offset, limit)
    }

    /// Get suggestions for a misspelled name
    pub fn suggest(&self, name: &str, limit: usize) -> Result<Vec<String>> {
        self.db.find_similar(name, limit)
    }

    /// Check if a formula exists
    pub fn exists(&self, name: &str) -> Result<bool> {
        Ok(self.db.get_formula(name)?.is_some())
    }

    /// Get formula count
    pub fn count(&self) -> Result<u32> {
        self.db.formula_count()
    }
}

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
