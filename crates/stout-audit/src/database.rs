//! Vulnerability database management

use crate::error::{Error, Result};
use crate::report::{AuditReport, Finding, Severity};
use crate::version::version_affected;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

/// SQLite database file magic header.
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";

/// Maximum compressed and decompressed vulnerability database size. The real
/// database is far smaller; these caps stop a hostile mirror or a zstd bomb
/// from exhausting memory or disk.
const MAX_VULN_DB_COMPRESSED: u64 = 512 * 1024 * 1024;
const MAX_VULN_DB_DECOMPRESSED: u64 = 2 * 1024 * 1024 * 1024;

/// Decompress a zstd file, rejecting output larger than
/// [`MAX_VULN_DB_DECOMPRESSED`].
fn decode_zstd_capped(path: &Path) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let decoder = zstd::Decoder::new(file).map_err(|e| Error::Decompress(e.to_string()))?;
    let mut out = Vec::new();
    decoder
        .take(MAX_VULN_DB_DECOMPRESSED + 1)
        .read_to_end(&mut out)?;
    if out.len() as u64 > MAX_VULN_DB_DECOMPRESSED {
        return Err(Error::Decompress(format!(
            "database exceeds the {} byte decompressed limit",
            MAX_VULN_DB_DECOMPRESSED
        )));
    }
    Ok(out)
}

/// Compute the hex-encoded SHA-256 of a byte slice.
#[cfg(test)]
fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Reject data that is not a SQLite database, so we fail with a clear error
/// instead of handing corrupt bytes to rusqlite.
fn verify_sqlite_bytes(data: &[u8]) -> Result<()> {
    if data.len() < SQLITE_MAGIC.len() || &data[..SQLITE_MAGIC.len()] != SQLITE_MAGIC {
        return Err(Error::CorruptDatabase);
    }
    Ok(())
}

/// Write `data` to `path` atomically (temp file in the same directory then
/// rename) so a crash or interruption never leaves a half-written database.
///
/// Delegates to [`stout_state::write_atomic`] so every crate shares a single
/// crash-safe writer (temp file + fsync + rename + parent-directory fsync).
fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    stout_state::write_atomic(path, data).map_err(Error::from)
}

/// Download the published SHA-256 for a database URL, if available.
///
/// The caller compares the returned hash against the *compressed* response
/// bytes, so only the checksum of the exact downloaded artifact is
/// meaningful: for a `.zst` URL that is `<db>.zst.sha256`. A checksum
/// published for the decompressed database cannot be validated against the
/// compressed bytes, so it is deliberately not consulted (doing so made every
/// download fail with a spurious `ChecksumMismatch`). Returns `None` when
/// nothing suitable is published.
async fn fetch_expected_sha256(client: &reqwest::Client, db_url: &str) -> Option<String> {
    let url = format!("{}.sha256", db_url);

    let resp = client.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    // Accept both "<hash>" and "<hash>  <filename>" formats.
    let token = text.split_whitespace().next()?.trim().to_ascii_lowercase();
    if token.len() == 64 && token.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(token);
    }
    None
}

/// Configuration for the vulnerability database
#[derive(Debug, Clone)]
pub struct VulnDatabaseConfig {
    /// Base URL for downloading the vulnerability index
    pub base_url: String,

    /// Path to the local cache directory
    pub cache_dir: PathBuf,

    /// Whether to auto-update the index
    pub auto_update: bool,
}

impl Default for VulnDatabaseConfig {
    fn default() -> Self {
        let cache_dir = dirs::cache_dir()
            .unwrap_or_else(|| PathBuf::from(".cache"))
            .join("stout")
            .join("vuln");

        Self {
            base_url:
                "https://raw.githubusercontent.com/neul-labs/stout-index/main/vulnerabilities"
                    .to_string(),
            cache_dir,
            auto_update: true,
        }
    }
}

/// Vulnerability database for querying package vulnerabilities
pub struct VulnDatabase {
    conn: Connection,
    #[allow(dead_code)]
    config: VulnDatabaseConfig,
}

/// Vulnerability record from the database
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vulnerability {
    pub id: String,
    pub summary: Option<String>,
    pub details: Option<String>,
    pub severity: Option<Severity>,
    pub published: Option<String>,
    pub modified: Option<String>,
    pub references: Vec<String>,
}

/// Affected package mapping
#[derive(Debug, Clone)]
pub struct AffectedPackage {
    pub vuln_id: String,
    pub formula: String,
    pub ecosystem: Option<String>,
    pub package: Option<String>,
    pub affected_versions: Option<String>,
    pub fixed_version: Option<String>,
}

impl VulnDatabase {
    /// Open the vulnerability database from the default cache location
    pub fn open(config: VulnDatabaseConfig) -> Result<Self> {
        let db_path = config.cache_dir.join("vulnerabilities.db");

        if !db_path.exists() {
            return Err(Error::DatabaseNotFound(db_path));
        }

        Self::open_path(&db_path, config)
    }

    /// Open the vulnerability database from a specific path
    pub fn open_path(path: &Path, config: VulnDatabaseConfig) -> Result<Self> {
        debug!("Opening vulnerability database at {:?}", path);

        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;

        // Enable query optimization
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA mmap_size = 268435456;",
        )?;

        Ok(Self { conn, config })
    }

    /// Open from a compressed database file
    pub async fn open_compressed(
        compressed_path: &Path,
        config: VulnDatabaseConfig,
    ) -> Result<Self> {
        let db_path = config.cache_dir.join("vulnerabilities.db");

        // Ensure cache directory exists
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Decompress the database (size-capped against bomb inputs)
        let decompressed = decode_zstd_capped(compressed_path)?;
        verify_sqlite_bytes(&decompressed)?;

        atomic_write(&db_path, &decompressed)?;

        Self::open_path(&db_path, config)
    }

    /// Download and open the latest vulnerability database
    pub async fn download_and_open(config: VulnDatabaseConfig) -> Result<Self> {
        let db_url = format!("{}/vulnerabilities.db.zst", config.base_url);
        let db_path = config.cache_dir.join("vulnerabilities.db");

        info!("Downloading vulnerability database from {}", db_url);

        // Ensure cache directory exists
        std::fs::create_dir_all(&config.cache_dir)?;

        // Download the compressed database, streaming to a temporary file in the
        // cache directory while hashing it. This avoids buffering the whole
        // (potentially multi-GiB) artifact in memory.
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(120))
            .user_agent(concat!("stout-audit/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let mut response = client.get(&db_url).send().await?;
        if !response.status().is_success() {
            return Err(Error::Network(response.error_for_status().unwrap_err()));
        }

        if response.content_length().unwrap_or(0) > MAX_VULN_DB_COMPRESSED {
            return Err(Error::Decompress(format!(
                "database download declares more than the {} byte limit",
                MAX_VULN_DB_COMPRESSED
            )));
        }

        let tmp = tempfile::NamedTempFile::new_in(&config.cache_dir)?;
        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;
        {
            let mut file = tmp.as_file();
            while let Some(chunk) = response.chunk().await? {
                downloaded += chunk.len() as u64;
                if downloaded > MAX_VULN_DB_COMPRESSED {
                    return Err(Error::Decompress(format!(
                        "database download exceeds the {} byte limit",
                        MAX_VULN_DB_COMPRESSED
                    )));
                }
                hasher.update(&chunk);
                file.write_all(&chunk)?;
            }
            file.sync_all()?;
        }
        let actual = hex::encode(hasher.finalize());

        // Verify integrity/authenticity against the published SHA-256 before
        // using the data. If no checksum is published we cannot prove
        // integrity, so we warn loudly but still allow the (TLS-protected)
        // download for backwards compatibility.
        match fetch_expected_sha256(&client, &db_url).await {
            Some(expected) => {
                if actual != expected {
                    return Err(Error::ChecksumMismatch { expected, actual });
                }
                debug!("Vulnerability database checksum verified: {}", actual);
            }
            None => {
                warn!(
                    "No published SHA-256 checksum for {} - database integrity cannot be verified",
                    db_url
                );
            }
        }

        // Decompress from the downloaded file (size-capped).
        let decompressed = decode_zstd_capped(tmp.path())?;
        verify_sqlite_bytes(&decompressed)?;

        // Write the database atomically so a crash never leaves a partial file.
        atomic_write(&db_path, &decompressed)?;

        Self::open_path(&db_path, config)
    }

    /// Check if the database exists
    pub fn exists(config: &VulnDatabaseConfig) -> bool {
        config.cache_dir.join("vulnerabilities.db").exists()
    }

    /// Get database version
    pub fn version(&self) -> Result<String> {
        let version: String =
            self.conn
                .query_row("SELECT value FROM meta WHERE key = 'version'", [], |row| {
                    row.get(0)
                })?;
        Ok(version)
    }

    /// Get database statistics
    pub fn stats(&self) -> Result<DatabaseStats> {
        let vuln_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM vulnerabilities", [], |row| row.get(0))?;

        let affected_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM affected_packages", [], |row| {
                    row.get(0)
                })?;

        let formula_count: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT formula) FROM affected_packages",
            [],
            |row| row.get(0),
        )?;

        Ok(DatabaseStats {
            vulnerability_count: vuln_count as usize,
            affected_mapping_count: affected_count as usize,
            formula_count: formula_count as usize,
        })
    }

    /// Get all formulas that have vulnerability data
    pub fn covered_formulas(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT formula FROM affected_packages ORDER BY formula")?;

        let formulas = stmt
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;

        Ok(formulas)
    }

    /// Check if a formula has vulnerability data
    pub fn has_formula(&self, formula: &str) -> Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM affected_packages WHERE formula = ?",
            [formula],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Get vulnerabilities for a specific formula
    pub fn get_vulnerabilities(
        &self,
        formula: &str,
    ) -> Result<Vec<(Vulnerability, AffectedPackage)>> {
        let mut stmt = self.conn.prepare(
            "SELECT v.id, v.summary, v.details, v.severity, v.published, v.modified, v.references_json,
                    a.formula, a.ecosystem, a.package, a.affected_versions, a.fixed_version
             FROM vulnerabilities v
             JOIN affected_packages a ON v.id = a.vuln_id
             WHERE a.formula = ?",
        )?;

        let results = stmt
            .query_map([formula], |row| {
                let refs_json: Option<String> = row.get(6)?;
                let references: Vec<String> = refs_json
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();

                let severity_str: Option<String> = row.get(3)?;
                let severity = severity_str.as_deref().and_then(Severity::parse_severity);

                let vuln = Vulnerability {
                    id: row.get(0)?,
                    summary: row.get(1)?,
                    details: row.get(2)?,
                    severity,
                    published: row.get(4)?,
                    modified: row.get(5)?,
                    references,
                };

                let affected = AffectedPackage {
                    vuln_id: row.get(0)?,
                    formula: row.get(7)?,
                    ecosystem: row.get(8)?,
                    package: row.get(9)?,
                    affected_versions: row.get(10)?,
                    fixed_version: row.get(11)?,
                };

                Ok((vuln, affected))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(results)
    }

    /// Audit a single formula with its installed version
    pub fn audit_formula(&self, formula: &str, installed_version: &str) -> Result<Vec<Finding>> {
        let vulns = self.get_vulnerabilities(formula)?;
        let mut findings = Vec::new();

        for (vuln, affected) in vulns {
            // Check if installed version is affected
            let is_affected = version_affected(
                installed_version,
                affected.affected_versions.as_deref(),
                affected.fixed_version.as_deref(),
            );

            if is_affected {
                findings.push(Finding {
                    id: vuln.id,
                    formula: formula.to_string(),
                    installed_version: installed_version.to_string(),
                    summary: vuln.summary,
                    severity: vuln.severity,
                    fixed_version: affected.fixed_version,
                    affected_versions: affected.affected_versions,
                    references: vuln.references,
                });
            }
        }

        Ok(findings)
    }

    /// Audit multiple formulas with their versions
    pub fn audit_packages(
        &self,
        packages: &[(String, String)], // (formula, version)
    ) -> Result<AuditReport> {
        let mut report = AuditReport::new();

        // Look up the set of formulas that have vulnerability data once, rather
        // than issuing a COUNT query for every package (N+1).
        let covered: std::collections::HashSet<String> =
            self.covered_formulas()?.into_iter().collect();

        for (formula, version) in packages {
            report.scanned_formulas.push(formula.clone());

            if !covered.contains(formula) {
                report.unmapped_formulas.push(formula.clone());
                continue;
            }

            let findings = self.audit_formula(formula, version)?;
            for finding in findings {
                report.add_finding(finding);
            }
        }

        Ok(report)
    }
}

/// Database statistics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseStats {
    pub vulnerability_count: usize,
    pub affected_mapping_count: usize,
    pub formula_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_matches_known_vector() {
        // SHA-256 of the empty string.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn verify_sqlite_rejects_non_sqlite() {
        assert!(verify_sqlite_bytes(b"SQLite format 3\0rest").is_ok());
        assert!(verify_sqlite_bytes(b"not a database").is_err());
        assert!(verify_sqlite_bytes(b"short").is_err());
    }

    #[test]
    fn atomic_write_replaces_and_stays_in_dir() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("vulnerabilities.db");

        atomic_write(&target, b"SQLite format 3\0v1").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"SQLite format 3\0v1");

        // Overwrite atomically and ensure no stray temp files remain.
        atomic_write(&target, b"SQLite format 3\0v2").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"SQLite format 3\0v2");

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != "vulnerabilities.db")
            .collect();
        assert!(
            leftovers.is_empty(),
            "unexpected temp files: {:?}",
            leftovers
        );
    }
}
