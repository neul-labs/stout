//! Cache housekeeping for the `[cache]` settings.
//!
//! `max_size`, `formula_ttl` and `download_ttl` are enforced here: entries older
//! than their TTL are removed, then the download cache is trimmed to `max_size`,
//! oldest files first. The caller passes the directories stout writes to
//! (`<stout_dir>/downloads` and `<stout_dir>/formulas`).

use crate::config::CacheConfig;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// What one `enforce_cache_limits` call removed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CacheTrim {
    /// Cache files removed (expired, or evicted to fit `max_size`).
    pub removed_files: usize,
    /// Bytes those files took.
    pub freed_bytes: u64,
}

/// Parse a size such as `2GB`, `500 MB` or `64kb` into bytes.
///
/// Units are binary (1 KB = 1024 B) and case-insensitive; `B` is optional
/// (`2G` is `2GB`). Anything else, including a missing number, returns `None`.
pub fn parse_size(input: &str) -> Option<u64> {
    let s = input.trim();
    let num_end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (digits, unit) = s.split_at(num_end);
    if digits.is_empty() {
        return None;
    }
    let value: u64 = digits.parse().ok()?;
    let factor = match unit.trim().to_ascii_uppercase().as_str() {
        "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1u64 << 40,
        _ => return None,
    };
    value.checked_mul(factor)
}

/// Seconds since the Unix epoch, for `enforce_cache_limits`.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Enforce the `[cache]` settings against a downloads directory and a formula
/// cache directory.
///
/// 1. Files in `formulas_dir` older than `formula_ttl` seconds are removed.
/// 2. Files in `downloads_dir` older than `download_ttl` seconds are removed.
/// 3. If `downloads_dir` is still larger than `max_size`, the oldest files are
///    removed until it fits. An unparseable `max_size` skips this step.
///
/// Missing directories are treated as empty.
pub fn enforce_cache_limits(
    downloads_dir: &Path,
    formulas_dir: &Path,
    cache: &CacheConfig,
    now_secs: u64,
) -> io::Result<CacheTrim> {
    let mut trim = CacheTrim::default();
    expire_older_than(formulas_dir, cache.formula_ttl, now_secs, &mut trim)?;
    expire_older_than(downloads_dir, cache.download_ttl, now_secs, &mut trim)?;
    if let Some(max_bytes) = parse_size(&cache.max_size) {
        trim_to_size(downloads_dir, max_bytes, &mut trim)?;
    }
    Ok(trim)
}

struct CacheFile {
    path: PathBuf,
    modified: u64,
    len: u64,
}

fn cache_files(dir: &Path) -> io::Result<Vec<CacheFile>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let meta = entry.metadata()?;
        if !meta.is_file() {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        files.push(CacheFile {
            path: entry.path(),
            modified,
            len: meta.len(),
        });
    }
    Ok(files)
}

fn remove(file: &CacheFile, trim: &mut CacheTrim) -> io::Result<()> {
    match fs::remove_file(&file.path) {
        Ok(()) => {
            trim.removed_files += 1;
            trim.freed_bytes += file.len;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn expire_older_than(
    dir: &Path,
    ttl_secs: u64,
    now_secs: u64,
    trim: &mut CacheTrim,
) -> io::Result<()> {
    for file in cache_files(dir)? {
        if now_secs.saturating_sub(file.modified) > ttl_secs {
            remove(&file, trim)?;
        }
    }
    Ok(())
}

fn trim_to_size(dir: &Path, max_bytes: u64, trim: &mut CacheTrim) -> io::Result<()> {
    let mut files = cache_files(dir)?;
    let mut total: u64 = files.iter().map(|f| f.len).sum();
    if total <= max_bytes {
        return Ok(());
    }
    // Oldest first: the least recently written download goes first.
    files.sort_by_key(|f| f.modified);
    for file in files {
        if total <= max_bytes {
            break;
        }
        total = total.saturating_sub(file.len);
        remove(&file, trim)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::time::Duration;
    use tempfile::tempdir;

    fn write_file(path: &Path, bytes: usize, age_secs: u64) {
        fs::write(path, vec![b'x'; bytes]).unwrap();
        if age_secs > 0 {
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(age_secs))
                .unwrap();
        }
    }

    /// The two cache directories, created under `dir`.
    fn cache_dirs(dir: &Path) -> (PathBuf, PathBuf) {
        let downloads = dir.join("downloads");
        let formulas = dir.join("formulas");
        fs::create_dir_all(&downloads).unwrap();
        fs::create_dir_all(&formulas).unwrap();
        (downloads, formulas)
    }

    fn cache_config(max_size: &str, formula_ttl: u64, download_ttl: u64) -> CacheConfig {
        CacheConfig {
            max_size: max_size.to_string(),
            formula_ttl,
            download_ttl,
        }
    }

    #[test]
    fn parse_size_accepts_binary_units() {
        assert_eq!(parse_size("2GB"), Some(2 << 30));
        assert_eq!(parse_size("500 MB"), Some(500 << 20));
        assert_eq!(parse_size("1tb"), Some(1 << 40));
        assert_eq!(parse_size("64kb"), Some(64 << 10));
        assert_eq!(parse_size("1024B"), Some(1024));
        assert_eq!(parse_size("abc"), None);
        assert_eq!(parse_size("10XB"), None);
        assert_eq!(parse_size("GB"), None);
    }

    #[test]
    fn expired_entries_are_removed_by_ttl() {
        let tmp = tempdir().unwrap();
        let (downloads, formulas) = cache_dirs(tmp.path());
        write_file(&formulas.join("old.json"), 10, 2 * 86_400);
        write_file(&formulas.join("new.json"), 10, 60);
        write_file(&downloads.join("old.tar.gz"), 20, 8 * 86_400);
        write_file(&downloads.join("new.tar.gz"), 20, 60);

        let trim = enforce_cache_limits(
            &downloads,
            &formulas,
            &cache_config("2GB", 86_400, 604_800),
            now_secs(),
        )
        .unwrap();

        assert_eq!(trim.removed_files, 2);
        assert_eq!(trim.freed_bytes, 30);
        assert!(!formulas.join("old.json").exists());
        assert!(formulas.join("new.json").exists());
        assert!(!downloads.join("old.tar.gz").exists());
        assert!(downloads.join("new.tar.gz").exists());
    }

    #[test]
    fn downloads_are_trimmed_to_max_size_oldest_first() {
        let tmp = tempdir().unwrap();
        let (downloads, formulas) = cache_dirs(tmp.path());
        write_file(&downloads.join("oldest.bin"), 60, 3 * 60);
        write_file(&downloads.join("middle.bin"), 60, 2 * 60);
        write_file(&downloads.join("newest.bin"), 60, 60);

        // 180 bytes over a 100-byte budget: the two oldest files go.
        let trim = enforce_cache_limits(
            &downloads,
            &formulas,
            &cache_config("100B", 86_400, 604_800),
            now_secs(),
        )
        .unwrap();

        assert_eq!(trim.removed_files, 2);
        assert_eq!(trim.freed_bytes, 120);
        assert!(!downloads.join("oldest.bin").exists());
        assert!(!downloads.join("middle.bin").exists());
        assert!(downloads.join("newest.bin").exists());
    }

    #[test]
    fn cache_within_limits_and_missing_directories_are_left_alone() {
        let tmp = tempdir().unwrap();
        let missing_downloads = tmp.path().join("downloads");
        let missing_formulas = tmp.path().join("formulas");

        // Neither cache directory exists yet.
        let trim = enforce_cache_limits(
            &missing_downloads,
            &missing_formulas,
            &cache_config("2GB", 86_400, 604_800),
            now_secs(),
        )
        .unwrap();
        assert_eq!(trim, CacheTrim::default());

        let (downloads, formulas) = cache_dirs(tmp.path());
        write_file(&downloads.join("fresh.bin"), 10, 0);
        let trim = enforce_cache_limits(
            &downloads,
            &formulas,
            &cache_config("2GB", 86_400, 604_800),
            now_secs(),
        )
        .unwrap();
        assert_eq!(trim, CacheTrim::default());
        assert!(downloads.join("fresh.bin").exists());
    }
}
