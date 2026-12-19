//! Database operations

use crate::cask::CaskInfo;
use crate::error::Result;
use crate::formula::{Dependency, DependencyType, Dependent, FormulaInfo};
use crate::schema::{meta_keys, CREATE_SCHEMA};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tracing::debug;

/// SQLite database for formula index
pub struct Database {
    conn: Connection,
    path: PathBuf,
}

impl Database {
    /// Open or create a database at the given path
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        debug!("Opening database at {}", path.display());

        let conn = Connection::open(&path)?;

        // Enable WAL mode for better concurrent access and enforce FK
        // constraints (off by default in SQLite).
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;",
        )?;

        let db = Self { conn, path };
        db.init_schema()?;

        Ok(db)
    }

    /// Open an existing database without initializing or migrating its schema.
    ///
    /// Use this when reading a database file produced by an external builder
    /// (e.g. the published cask index CDN) whose schema may differ from the
    /// current local schema. Running [`Self::open`] on such a file would
    /// execute `CREATE INDEX` statements against columns that may not exist.
    /// The connection is opened in read-only mode as a safety measure.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        debug!(
            "Opening existing database at {} (read-only, no schema init)",
            path.display()
        );
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(Self { conn, path })
    }

    /// Open an existing database read-write without initializing its schema.
    ///
    /// Use this to annotate a database produced by an external builder (for
    /// example to record the signed manifest metadata) without running
    /// `CREATE INDEX`/`CREATE TABLE` statements against a possibly different
    /// schema.
    pub fn open_rw_existing(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let conn = Connection::open(&path)?;
        Ok(Self { conn, path })
    }

    /// Open an in-memory database (for testing)
    pub fn open_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        let db = Self {
            conn,
            path: PathBuf::from(":memory:"),
        };
        db.init_schema()?;
        Ok(db)
    }

    /// Initialize the database schema
    fn init_schema(&self) -> Result<()> {
        self.conn.execute_batch(CREATE_SCHEMA)?;
        self.ensure_formula_columns()?;
        Ok(())
    }

    /// Add columns introduced after an index database was first published.
    /// `CREATE TABLE IF NOT EXISTS` leaves existing tables untouched, so an
    /// older local index would otherwise miss them.
    fn ensure_formula_columns(&self) -> Result<()> {
        let has_version_scheme: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('formulas') WHERE name = 'version_scheme')",
            [],
            |row| row.get(0),
        )?;
        if !has_version_scheme {
            self.conn.execute_batch(
                "ALTER TABLE formulas ADD COLUMN version_scheme INTEGER DEFAULT 0;",
            )?;
        }
        Ok(())
    }

    /// Get the database path
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Get a metadata value
    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let value = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?", [key], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(value)
    }

    /// Set a metadata value
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![key, value],
        )?;
        Ok(())
    }

    /// Make the database safe to publish as a single file.
    ///
    /// Folds the write-ahead log into the main file and switches to rollback
    /// journal mode, so the published file is complete and does not depend on
    /// `-wal`/`-shm` sidecars that would be left behind by a rename.
    pub fn prepare_for_publish(&self) -> Result<()> {
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")?;
        Ok(())
    }

    /// Get the index version
    pub fn version(&self) -> Result<Option<String>> {
        self.get_meta(meta_keys::VERSION)
    }

    /// Get the formula count
    pub fn formula_count(&self) -> Result<u32> {
        let count: u32 = self
            .conn
            .query_row("SELECT COUNT(*) FROM formulas", [], |row| row.get(0))?;
        Ok(count)
    }

    /// Check if the database is initialized
    pub fn is_initialized(&self) -> Result<bool> {
        Ok(self.version()?.is_some())
    }

    /// Look up a formula by name
    pub fn get_formula(&self, name: &str) -> Result<Option<FormulaInfo>> {
        let formula = self
            .conn
            .query_row(
                r#"
                SELECT name, version, revision, version_scheme, desc, homepage, license, tap,
                       deprecated, disabled, has_bottle, json_hash
                FROM formulas
                WHERE name = ?
                "#,
                [name],
                |row| {
                    Ok(FormulaInfo {
                        name: row.get(0)?,
                        version: row.get(1)?,
                        revision: row.get(2)?,
                        version_scheme: row.get(3)?,
                        desc: row.get(4)?,
                        homepage: row.get(5)?,
                        license: row.get(6)?,
                        tap: row.get(7)?,
                        deprecated: row.get(8)?,
                        disabled: row.get(9)?,
                        has_bottle: row.get(10)?,
                        json_hash: row.get(11)?,
                    })
                },
            )
            .optional()?;
        Ok(formula)
    }

    /// Search formulas using FTS
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<FormulaInfo>> {
        // Quote/escape user input so FTS5 operators and metacharacters are
        // treated literally instead of causing syntax errors or boolean queries.
        let fts_query = crate::query::prepare_fts_query(query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }
        self.search_fts(&fts_query, limit)
    }

    /// Run an FTS query that has already been prepared/escaped.
    pub(crate) fn search_fts(&self, fts_query: &str, limit: usize) -> Result<Vec<FormulaInfo>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT f.name, f.version, f.revision, f.version_scheme, f.desc, f.homepage, f.license, f.tap,
                   f.deprecated, f.disabled, f.has_bottle, f.json_hash
            FROM formulas f
            JOIN formulas_fts fts ON f.rowid = fts.rowid
            WHERE formulas_fts MATCH ?
            ORDER BY rank
            LIMIT ?
            "#,
        )?;

        let formulas = stmt
            .query_map(params![fts_query, limit as i64], |row| {
                Ok(FormulaInfo {
                    name: row.get(0)?,
                    version: row.get(1)?,
                    revision: row.get(2)?,
                    version_scheme: row.get(3)?,
                    desc: row.get(4)?,
                    homepage: row.get(5)?,
                    license: row.get(6)?,
                    tap: row.get(7)?,
                    deprecated: row.get(8)?,
                    disabled: row.get(9)?,
                    has_bottle: row.get(10)?,
                    json_hash: row.get(11)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(formulas)
    }

    /// List all formulas (paginated)
    pub fn list_formulas(&self, offset: usize, limit: usize) -> Result<Vec<FormulaInfo>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT name, version, revision, version_scheme, desc, homepage, license, tap,
                   deprecated, disabled, has_bottle, json_hash
            FROM formulas
            ORDER BY name
            LIMIT ? OFFSET ?
            "#,
        )?;

        let formulas = stmt
            .query_map(params![limit as i64, offset as i64], |row| {
                Ok(FormulaInfo {
                    name: row.get(0)?,
                    version: row.get(1)?,
                    revision: row.get(2)?,
                    version_scheme: row.get(3)?,
                    desc: row.get(4)?,
                    homepage: row.get(5)?,
                    license: row.get(6)?,
                    tap: row.get(7)?,
                    deprecated: row.get(8)?,
                    disabled: row.get(9)?,
                    has_bottle: row.get(10)?,
                    json_hash: row.get(11)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(formulas)
    }

    /// Get dependencies for a formula
    pub fn get_dependencies(&self, formula: &str) -> Result<Vec<Dependency>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT dep_name, dep_type FROM dependencies WHERE formula = ? \
                 ORDER BY dep_name",
        )?;

        let deps = stmt
            .query_map([formula], |row| {
                let name: String = row.get(0)?;
                let dep_type_str: String = row.get(1)?;
                let dep_type: DependencyType =
                    dep_type_str.parse().unwrap_or(DependencyType::Runtime);
                Ok(Dependency { name, dep_type })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(deps)
    }

    /// Get formulas that depend on the given package (reverse dependencies)
    pub fn get_dependents(
        &self,
        dep_name: &str,
        dep_types: &[DependencyType],
    ) -> Result<Vec<Dependent>> {
        let sql = if dep_types.is_empty() {
            "SELECT formula, dep_type FROM dependencies WHERE dep_name = ?".to_string()
        } else {
            let placeholders: Vec<&str> = dep_types.iter().map(|_| "?").collect();
            format!(
                "SELECT formula, dep_type FROM dependencies WHERE dep_name = ? AND dep_type IN ({})",
                placeholders.join(", ")
            )
        };

        let mut stmt = self.conn.prepare(&sql)?;
        let rows: Vec<Dependent> = if dep_types.is_empty() {
            stmt.query_map([dep_name], row_to_dependent)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let params: Vec<Box<dyn rusqlite::types::ToSql>> =
                std::iter::once(Box::new(dep_name.to_string()) as Box<dyn rusqlite::types::ToSql>)
                    .chain(dep_types.iter().map(|dt| {
                        Box::new(dt.as_str().to_string()) as Box<dyn rusqlite::types::ToSql>
                    }))
                    .collect();
            let param_refs: Vec<&dyn rusqlite::types::ToSql> =
                params.iter().map(|p| p.as_ref()).collect();
            stmt.query_map(param_refs.as_slice(), row_to_dependent)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        Ok(rows)
    }

    /// Get casks that depend on the given formula
    pub fn get_cask_dependents(&self, dep_name: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT cask FROM cask_dependencies WHERE dep_name = ?")?;
        let rows = stmt.query_map([dep_name], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Get available platforms for a formula
    pub fn get_platforms(&self, formula: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT platform FROM bottles WHERE formula = ?")?;

        let platforms = stmt
            .query_map([formula], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(platforms)
    }

    /// Find similar formula names (for "did you mean?" suggestions)
    pub fn find_similar(&self, name: &str, limit: usize) -> Result<Vec<String>> {
        // Simple prefix/contains search for suggestions
        let mut stmt = self.conn.prepare(
            r#"
            SELECT name FROM formulas
            WHERE name LIKE ? ESCAPE '\' OR name LIKE ? ESCAPE '\'
            ORDER BY
                CASE
                    WHEN name LIKE ? ESCAPE '\' THEN 0
                    ELSE 1
                END,
                length(name)
            LIMIT ?
            "#,
        )?;

        let escaped = escape_like(name);
        let pattern_prefix = format!("{}%", escaped);
        let pattern_contains = format!("%{}%", escaped);

        let names = stmt
            .query_map(
                params![
                    pattern_prefix,
                    pattern_contains,
                    pattern_prefix,
                    limit as i64
                ],
                |row| row.get(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(names)
    }

    // ==================== Cask methods ====================

    /// Get the cask count
    pub fn cask_count(&self) -> Result<u32> {
        let count: u32 = self
            .conn
            .query_row("SELECT COUNT(*) FROM casks", [], |row| row.get(0))?;
        Ok(count)
    }

    /// Look up a cask by token
    pub fn get_cask(&self, token: &str) -> Result<Option<CaskInfo>> {
        let cask = self
            .conn
            .query_row(
                r#"
                SELECT token, name, version, desc, homepage, tap,
                       deprecated, disabled, artifact_type, json_hash
                FROM casks
                WHERE token = ?
                "#,
                [token],
                |row| {
                    Ok(CaskInfo {
                        token: row.get(0)?,
                        name: row.get(1)?,
                        version: row.get(2)?,
                        desc: row.get(3)?,
                        homepage: row.get(4)?,
                        tap: row.get(5)?,
                        deprecated: row.get(6)?,
                        disabled: row.get(7)?,
                        artifact_type: row.get(8)?,
                        json_hash: row.get(9)?,
                    })
                },
            )
            .optional()?;
        Ok(cask)
    }

    /// Search casks using FTS
    pub fn search_casks(&self, query: &str, limit: usize) -> Result<Vec<CaskInfo>> {
        let fts_query = crate::query::prepare_fts_query(query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            r#"
            SELECT c.token, c.name, c.version, c.desc, c.homepage, c.tap,
                   c.deprecated, c.disabled, c.artifact_type, c.json_hash
            FROM casks c
            JOIN casks_fts fts ON c.rowid = fts.rowid
            WHERE casks_fts MATCH ?
            ORDER BY rank
            LIMIT ?
            "#,
        )?;

        let casks = stmt
            .query_map(params![fts_query, limit as i64], |row| {
                Ok(CaskInfo {
                    token: row.get(0)?,
                    name: row.get(1)?,
                    version: row.get(2)?,
                    desc: row.get(3)?,
                    homepage: row.get(4)?,
                    tap: row.get(5)?,
                    deprecated: row.get(6)?,
                    disabled: row.get(7)?,
                    artifact_type: row.get(8)?,
                    json_hash: row.get(9)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(casks)
    }

    /// List all casks (paginated)
    pub fn list_casks(&self, offset: usize, limit: usize) -> Result<Vec<CaskInfo>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT token, name, version, desc, homepage, tap,
                   deprecated, disabled, artifact_type, json_hash
            FROM casks
            ORDER BY token
            LIMIT ? OFFSET ?
            "#,
        )?;

        let casks = stmt
            .query_map(params![limit as i64, offset as i64], |row| {
                Ok(CaskInfo {
                    token: row.get(0)?,
                    name: row.get(1)?,
                    version: row.get(2)?,
                    desc: row.get(3)?,
                    homepage: row.get(4)?,
                    tap: row.get(5)?,
                    deprecated: row.get(6)?,
                    disabled: row.get(7)?,
                    artifact_type: row.get(8)?,
                    json_hash: row.get(9)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(casks)
    }

    /// Find similar cask tokens (for "did you mean?" suggestions)
    pub fn find_similar_casks(&self, token: &str, limit: usize) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT token FROM casks
            WHERE token LIKE ? ESCAPE '\' OR token LIKE ? ESCAPE '\' OR name LIKE ? ESCAPE '\'
            ORDER BY
                CASE
                    WHEN token LIKE ? ESCAPE '\' THEN 0
                    ELSE 1
                END,
                length(token)
            LIMIT ?
            "#,
        )?;

        let escaped = escape_like(token);
        let pattern_prefix = format!("{}%", escaped);
        let pattern_contains = format!("%{}%", escaped);

        let tokens = stmt
            .query_map(
                params![
                    pattern_prefix,
                    pattern_contains,
                    pattern_contains,
                    pattern_prefix,
                    limit as i64
                ],
                |row| row.get(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(tokens)
    }

    /// Search both formulas and casks
    pub fn search_all(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<(Vec<FormulaInfo>, Vec<CaskInfo>)> {
        let formulas = self.search(query, limit)?;
        let casks = self.search_casks(query, limit)?;
        Ok((formulas, casks))
    }

    /// Begin a transaction for bulk operations
    pub fn transaction(&mut self) -> Result<Transaction<'_>> {
        Ok(Transaction {
            tx: self.conn.transaction()?,
        })
    }

    /// Import casks (and their dependencies) from another database, replacing
    /// all existing casks in a single transaction.
    ///
    /// This handles schema differences between the source database and the
    /// local schema. The delete of existing casks/dependencies and the inserts
    /// are wrapped in one transaction so a failure leaves the local index
    /// untouched.
    pub fn import_casks_from(&mut self, source: &Database) -> Result<u32> {
        // Query the source database schema to detect available columns
        let source_columns: HashSet<String> = source
            .conn
            .prepare("PRAGMA table_info(casks)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<std::result::Result<_, _>>()?;

        // The source may not have a cask_dependencies table (older indexes).
        let has_cask_deps: bool = source.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='cask_dependencies')",
            [],
            |row| row.get::<_, i64>(0),
        )? != 0;

        const BATCH_SIZE: usize = 1000;

        // Build the SELECT from the columns the source actually has. Older or
        // third-party index builders may omit `json_hash` and other columns;
        // hard-selecting them made the whole cask sync fail silently.
        for required in ["token", "version"] {
            if !source_columns.contains(required) {
                return Err(crate::error::Error::InvalidIndex(format!(
                    "cask index is missing required column '{required}'"
                )));
            }
        }
        let col = |name: &str, fallback: &str| {
            if source_columns.contains(name) {
                name.to_string()
            } else {
                fallback.to_string()
            }
        };
        let query = format!(
            "SELECT {}, {}, {}, {}, {}, {}, {}, {}, {}, {} \
             FROM casks ORDER BY token LIMIT ? OFFSET ?",
            col("token", "NULL AS token"),
            col("name", "NULL AS name"),
            col("version", "NULL AS version"),
            col("desc", "NULL AS desc"),
            col("homepage", "NULL AS homepage"),
            col("tap", "'' AS tap"),
            col("deprecated", "0 AS deprecated"),
            col("disabled", "0 AS disabled"),
            col("artifact_type", "NULL AS artifact_type"),
            col("json_hash", "NULL AS json_hash"),
        );

        // Single transaction: clear + re-import atomically.
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM cask_dependencies", [])?;
        tx.execute("DELETE FROM casks", [])?;

        // Prepare the SELECT once; re-preparing it on every batch was wasted
        // work. The INSERT is likewise prepared once below.
        let mut select_stmt = source.conn.prepare(&query)?;

        let mut offset = 0;
        let mut count = 0u32;
        {
            let mut insert_stmt = tx.prepare(
                r#"
                INSERT INTO casks
                (token, name, version, desc, homepage, tap, deprecated, disabled, artifact_type, json_hash)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                "#,
            )?;

            loop {
                let casks: Vec<CaskInfo> = select_stmt
                    .query_map(params![BATCH_SIZE as i64, offset as i64], |row| {
                        Ok(CaskInfo {
                            token: row.get(0)?,
                            name: row.get(1)?,
                            version: row.get(2)?,
                            desc: row.get(3)?,
                            homepage: row.get(4)?,
                            tap: row.get(5)?,
                            deprecated: row.get(6)?,
                            disabled: row.get(7)?,
                            artifact_type: row.get(8)?,
                            json_hash: row.get(9)?,
                        })
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;

                if casks.is_empty() {
                    break;
                }

                for cask in &casks {
                    insert_stmt.execute(params![
                        cask.token,
                        cask.name,
                        cask.version,
                        cask.desc,
                        cask.homepage,
                        cask.tap,
                        cask.deprecated,
                        cask.disabled,
                        cask.artifact_type,
                        cask.json_hash,
                    ])?;
                    count += 1;
                }

                offset += BATCH_SIZE;
                if casks.len() < BATCH_SIZE {
                    break;
                }
            }
        }

        // Import cask -> formula dependencies, if the source has them.
        if has_cask_deps {
            let dep_columns: HashSet<String> = source
                .conn
                .prepare("PRAGMA table_info(cask_dependencies)")?
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<std::result::Result<_, _>>()?;

            // Some sources may name the cask column `token` instead of `cask`,
            // and the published cask index stores the dependency in
            // `dep_value` rather than `dep_name`.
            let cask_col = if dep_columns.contains("cask") {
                "cask"
            } else if dep_columns.contains("token") {
                "token"
            } else {
                return Err(crate::error::Error::InvalidIndex(
                    "cask index is missing required column 'cask' or 'token' in cask_dependencies"
                        .to_string(),
                ));
            };
            let dep_name_col = if dep_columns.contains("dep_name") {
                "dep_name"
            } else if dep_columns.contains("dep_value") {
                "dep_value"
            } else {
                return Err(crate::error::Error::InvalidIndex(
                    "cask index is missing required column 'dep_name' or 'dep_value' in cask_dependencies"
                        .to_string(),
                ));
            };
            if !dep_columns.contains("dep_type") {
                return Err(crate::error::Error::InvalidIndex(
                    "cask index is missing required column 'dep_type' in cask_dependencies"
                        .to_string(),
                ));
            }

            let dep_query = format!(
                "SELECT {cask_col} AS cask, {dep_name_col} AS dep_name, dep_type FROM cask_dependencies"
            );
            // Stream the dependency rows instead of collecting them: the
            // source database is downloaded, so a hostile mirror could ship
            // millions of rows and OOM the client.
            let mut stmt = source.conn.prepare(&dep_query)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let cask: String = row.get(0)?;
                let dep_name: String = row.get(1)?;
                let dep_type: String = row.get(2)?;
                tx.execute(
                    "INSERT OR IGNORE INTO cask_dependencies (cask, dep_name, dep_type) VALUES (?, ?, ?)",
                    params![cask, dep_name, dep_type],
                )?;
            }
        }

        tx.commit()?;

        Ok(count)
    }
}

/// Escape LIKE metacharacters (`\`, `%`, `_`) so user input is matched
/// literally. Intended for use together with `ESCAPE '\'`.
fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn row_to_dependent(row: &rusqlite::Row<'_>) -> rusqlite::Result<Dependent> {
    let formula: String = row.get(0)?;
    let dep_type_str: String = row.get(1)?;
    let dep_type: DependencyType = dep_type_str.parse().unwrap_or(DependencyType::Runtime);
    Ok(Dependent { formula, dep_type })
}

/// A database transaction for bulk operations
pub struct Transaction<'a> {
    tx: rusqlite::Transaction<'a>,
}

impl<'a> Transaction<'a> {
    /// Insert or update a formula
    pub fn upsert_formula(&self, formula: &FormulaInfo) -> Result<()> {
        // Use ON CONFLICT DO UPDATE rather than INSERT OR REPLACE: REPLACE
        // deletes the conflicting row without firing the FTS AFTER DELETE
        // trigger (recursive_triggers is off by default), leaving orphaned
        // rows in the external-content FTS index. An UPDATE fires the
        // AFTER UPDATE trigger that re-syncs FTS.
        self.tx.execute(
            r#"
            INSERT INTO formulas
            (name, version, revision, version_scheme, desc, homepage, license, tap, deprecated, disabled, has_bottle, json_hash)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(name) DO UPDATE SET
                version = excluded.version,
                revision = excluded.revision,
                version_scheme = excluded.version_scheme,
                desc = excluded.desc,
                homepage = excluded.homepage,
                license = excluded.license,
                tap = excluded.tap,
                deprecated = excluded.deprecated,
                disabled = excluded.disabled,
                has_bottle = excluded.has_bottle,
                json_hash = excluded.json_hash
            "#,
            params![
                formula.name,
                formula.version,
                formula.revision,
                formula.version_scheme,
                formula.desc,
                formula.homepage,
                formula.license,
                formula.tap,
                formula.deprecated,
                formula.disabled,
                formula.has_bottle,
                formula.json_hash,
            ],
        )?;
        Ok(())
    }

    /// Insert a dependency
    pub fn insert_dependency(
        &self,
        formula: &str,
        dep_name: &str,
        dep_type: DependencyType,
    ) -> Result<()> {
        self.tx.execute(
            "INSERT OR IGNORE INTO dependencies (formula, dep_name, dep_type) VALUES (?, ?, ?)",
            params![formula, dep_name, dep_type.as_str()],
        )?;
        Ok(())
    }

    /// Insert a bottle platform
    pub fn insert_bottle(&self, formula: &str, platform: &str) -> Result<()> {
        self.tx.execute(
            "INSERT OR IGNORE INTO bottles (formula, platform) VALUES (?, ?)",
            params![formula, platform],
        )?;
        Ok(())
    }

    /// Set metadata
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![key, value],
        )?;
        Ok(())
    }

    /// Clear all formula data (for full rebuild)
    pub fn clear_all(&self) -> Result<()> {
        self.tx.execute_batch(
            r#"
            DELETE FROM dependencies;
            DELETE FROM bottles;
            DELETE FROM formulas;
            DELETE FROM cask_dependencies;
            DELETE FROM casks;
            "#,
        )?;
        Ok(())
    }

    // ==================== Cask transaction methods ====================

    /// Insert or update a cask
    pub fn upsert_cask(&self, cask: &CaskInfo) -> Result<()> {
        // See `upsert_formula`: ON CONFLICT DO UPDATE keeps the external-content
        // FTS index in sync, unlike INSERT OR REPLACE.
        self.tx.execute(
            r#"
            INSERT INTO casks
            (token, name, version, desc, homepage, tap, deprecated, disabled, artifact_type, json_hash)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(token) DO UPDATE SET
                name = excluded.name,
                version = excluded.version,
                desc = excluded.desc,
                homepage = excluded.homepage,
                tap = excluded.tap,
                deprecated = excluded.deprecated,
                disabled = excluded.disabled,
                artifact_type = excluded.artifact_type,
                json_hash = excluded.json_hash
            "#,
            params![
                cask.token,
                cask.name,
                cask.version,
                cask.desc,
                cask.homepage,
                cask.tap,
                cask.deprecated,
                cask.disabled,
                cask.artifact_type,
                cask.json_hash,
            ],
        )?;
        Ok(())
    }

    /// Insert a cask dependency
    pub fn insert_cask_dependency(&self, cask: &str, dep_name: &str, dep_type: &str) -> Result<()> {
        self.tx.execute(
            "INSERT OR IGNORE INTO cask_dependencies (cask, dep_name, dep_type) VALUES (?, ?, ?)",
            params![cask, dep_name, dep_type],
        )?;
        Ok(())
    }

    /// Commit the transaction
    pub fn commit(self) -> Result<()> {
        self.tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod import_tests {
    use super::*;

    fn database_with(conn: Connection) -> Database {
        Database {
            conn,
            path: PathBuf::from(":memory:"),
        }
    }

    #[test]
    fn imports_from_a_minimal_cask_schema() {
        let source_conn = Connection::open_in_memory().unwrap();
        source_conn
            .execute_batch(
                "CREATE TABLE casks (token TEXT PRIMARY KEY, version TEXT NOT NULL);
                 INSERT INTO casks (token, version) VALUES ('legacy', '1.2.3');",
            )
            .unwrap();
        let source = database_with(source_conn);

        let mut db = Database::open_memory().unwrap();
        assert_eq!(db.import_casks_from(&source).unwrap(), 1);

        let cask = db.get_cask("legacy").unwrap().unwrap();
        assert_eq!(cask.version, "1.2.3");
        assert_eq!(cask.tap, "");
        assert_eq!(cask.artifact_type, None);
        assert_eq!(cask.json_hash, None);
        assert!(!cask.deprecated);
        assert!(!cask.disabled);
    }

    #[test]
    fn imports_cask_dependencies_from_dep_value_schema() {
        let source_conn = Connection::open_in_memory().unwrap();
        source_conn
            .execute_batch(
                "CREATE TABLE casks (token TEXT PRIMARY KEY, version TEXT NOT NULL);
                 CREATE TABLE cask_dependencies (
                     cask TEXT NOT NULL,
                     dep_type TEXT NOT NULL,
                     dep_value TEXT NOT NULL
                 );
                 INSERT INTO casks (token, version) VALUES ('docker', '1.0');
                 INSERT INTO cask_dependencies (cask, dep_type, dep_value)
                     VALUES ('docker', 'formula', 'docker-cli');",
            )
            .unwrap();
        let source = database_with(source_conn);

        let mut db = Database::open_memory().unwrap();
        assert_eq!(db.import_casks_from(&source).unwrap(), 1);
        assert_eq!(
            db.get_cask_dependents("docker-cli").unwrap(),
            vec!["docker".to_string()]
        );
    }

    #[test]
    fn imports_cask_dependencies_from_dep_name_schema() {
        let source_conn = Connection::open_in_memory().unwrap();
        source_conn
            .execute_batch(
                "CREATE TABLE casks (token TEXT PRIMARY KEY, version TEXT NOT NULL);
                 CREATE TABLE cask_dependencies (
                     cask TEXT NOT NULL,
                     dep_name TEXT NOT NULL,
                     dep_type TEXT NOT NULL
                 );
                 INSERT INTO casks (token, version) VALUES ('docker', '1.0');
                 INSERT INTO cask_dependencies (cask, dep_name, dep_type)
                     VALUES ('docker', 'docker-cli', 'formula');",
            )
            .unwrap();
        let source = database_with(source_conn);

        let mut db = Database::open_memory().unwrap();
        assert_eq!(db.import_casks_from(&source).unwrap(), 1);
        assert_eq!(
            db.get_cask_dependents("docker-cli").unwrap(),
            vec!["docker".to_string()]
        );
    }

    #[test]
    fn rejects_a_cask_schema_without_required_columns() {
        let source_conn = Connection::open_in_memory().unwrap();
        source_conn
            .execute_batch("CREATE TABLE casks (token TEXT PRIMARY KEY);")
            .unwrap();
        let source = database_with(source_conn);

        let mut db = Database::open_memory().unwrap();
        let err = db.import_casks_from(&source).unwrap_err();
        assert!(err.to_string().contains("required column 'version'"));
    }
}
