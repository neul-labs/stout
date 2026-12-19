//! Persistent per-keg Mach-O linkage cache used by `stout doctor`.
//!
//! A keg is immutable after install, so the `otool -L` output for its Mach-O
//! files can be reused across doctor runs. Entries are keyed by keg path and
//! invalidated by a fingerprint over the keg's Mach-O files (paths, sizes and
//! mtimes), so a reinstalled or repaired keg is rescanned automatically.

use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// File name inside the stout state directory.
pub const CACHE_FILE: &str = "linkage-cache.json";

const CACHE_VERSION: u32 = 1;

/// Linkage data for one Cellar keg.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KegLinkage {
    /// Fingerprint of the Mach-O files the entry was computed from.
    pub fingerprint: String,
    /// Keg-relative Mach-O path -> install names from `otool -L`.
    #[serde(default)]
    pub files: BTreeMap<String, Vec<String>>,
}

/// On-disk cache of per-keg linkage data.
#[derive(Debug, Serialize, Deserialize)]
pub struct LinkageCache {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    kegs: BTreeMap<String, KegLinkage>,
}

impl Default for LinkageCache {
    fn default() -> Self {
        Self::new()
    }
}

impl LinkageCache {
    pub fn new() -> Self {
        Self {
            version: CACHE_VERSION,
            kegs: BTreeMap::new(),
        }
    }

    /// Load the cache, returning an empty cache when it is missing, corrupt or
    /// written by a different format version. A damaged cache must never break
    /// doctor: it only means the next scan is slower.
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::new();
        };
        let Ok(cache) = serde_json::from_str::<Self>(&text) else {
            return Self::new();
        };
        if cache.version != CACHE_VERSION {
            return Self::new();
        }
        cache
    }

    /// Persist the cache atomically so an interrupted doctor run cannot leave a
    /// truncated file behind.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        stout_state::write_atomic(path, json).map_err(std::io::Error::other)
    }

    pub fn get(&self, keg: &Path) -> Option<&KegLinkage> {
        self.kegs.get(&keg_key(keg))
    }

    pub fn insert(&mut self, keg: &Path, entry: KegLinkage) {
        self.kegs.insert(keg_key(keg), entry);
    }

    /// Drop entries whose keg no longer exists (uninstalled or upgraded).
    /// Returns whether anything was removed.
    pub fn prune_missing(&mut self) -> bool {
        let before = self.kegs.len();
        self.kegs.retain(|keg, _| Path::new(keg).is_dir());
        self.kegs.len() != before
    }

    /// Iterate over the cached entries, keyed by keg path (tests only).
    #[cfg(test)]
    pub fn entries(&self) -> impl Iterator<Item = (&String, &KegLinkage)> {
        self.kegs.iter()
    }
}

fn keg_key(keg: &Path) -> String {
    keg.to_string_lossy().into_owned()
}

/// Fingerprint a keg's Mach-O files.
///
/// `machos` must be a stable (sorted) list of absolute paths. The fingerprint
/// changes when a file is added, removed, resized or rewritten, which is what
/// an upgrade or a doctor repair does.
pub fn fingerprint(machos: &[PathBuf]) -> String {
    let mut hasher = DefaultHasher::new();
    for path in machos {
        path.hash(&mut hasher);
        match std::fs::metadata(path) {
            Ok(meta) => {
                meta.len().hash(&mut hasher);
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0);
                mtime.hash(&mut hasher);
            }
            Err(_) => {
                // A vanished file still changes the fingerprint.
                u64::MAX.hash(&mut hasher);
            }
        }
    }
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_file(path: &Path, contents: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn cache_round_trips() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("linkage-cache.json");
        let keg = tmp.path().join("Cellar/foo/1.0");
        std::fs::create_dir_all(&keg).unwrap();

        let mut cache = LinkageCache::new();
        cache.insert(
            &keg,
            KegLinkage {
                fingerprint: "abc".into(),
                files: BTreeMap::from([(
                    "lib/libfoo.dylib".to_string(),
                    vec!["/opt/homebrew/opt/bar/lib/libbar.dylib".to_string()],
                )]),
            },
        );
        cache.save(&path).unwrap();

        let loaded = LinkageCache::load(&path);
        assert_eq!(loaded.entries().count(), 1);
        assert_eq!(
            loaded.get(&keg).unwrap().files["lib/libfoo.dylib"],
            vec!["/opt/homebrew/opt/bar/lib/libbar.dylib"]
        );
    }

    #[test]
    fn corrupt_or_version_mismatched_cache_is_ignored() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("linkage-cache.json");

        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(LinkageCache::load(&path).entries().count(), 0);

        std::fs::write(
            &path,
            br#"{"version": 999, "kegs": {"x": {"fingerprint": "y"}}}"#,
        )
        .unwrap();
        assert_eq!(LinkageCache::load(&path).entries().count(), 0);
    }

    #[test]
    fn prune_removes_missing_kegs_only() {
        let tmp = tempdir().unwrap();
        let present = tmp.path().join("Cellar/foo/1.0");
        let missing = tmp.path().join("Cellar/bar/1.0");
        std::fs::create_dir_all(&present).unwrap();

        let mut cache = LinkageCache::new();
        cache.insert(&present, KegLinkage::default());
        cache.insert(&missing, KegLinkage::default());

        assert!(cache.prune_missing());
        assert_eq!(cache.entries().count(), 1);
        assert!(cache.get(&present).is_some());
        assert!(!cache.prune_missing());
    }

    #[test]
    fn fingerprint_changes_with_file_contents_and_mtime() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("lib/libfoo.dylib");
        write_file(&file, b"one");
        let first = fingerprint(std::slice::from_ref(&file));

        // Same size, same path, but rewritten: mtime must still change the
        // fingerprint. Sleep long enough for filesystems with coarse mtimes.
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_file(&file, b"two");
        let second = fingerprint(std::slice::from_ref(&file));
        assert_ne!(first, second);

        std::fs::remove_file(&file).unwrap();
        let removed = fingerprint(std::slice::from_ref(&file));
        assert_ne!(second, removed);
    }

    #[test]
    fn fingerprint_is_stable_for_unchanged_files() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("lib/libfoo.dylib");
        write_file(&file, b"same");
        assert_eq!(
            fingerprint(std::slice::from_ref(&file)),
            fingerprint(std::slice::from_ref(&file))
        );
    }
}
