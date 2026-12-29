//! Tests for stout-state

use crate::config::{unknown_keys, Config, IndexConfig, InstallConfig};
use crate::error::Error;
use crate::installed::InstalledPackages;
use crate::paths::Paths;
use std::path::PathBuf;
use tempfile::tempdir;

// ============================================================================
// Config tests
// ============================================================================

#[test]
fn test_config_default() {
    let config = Config::default();

    // Check default values
    assert!(config.index.base_url.contains("neul-labs/stout-index"));

    // Download concurrency is auto-tuned from the CPU count within a bounded
    // range; cask installs keep the measured-safe fixed default.
    assert!((4..=16).contains(&config.install.parallel_downloads));
    assert_eq!(config.install.parallel_installs, 4);

    assert!(config.sync.sync_on_update);
}

#[test]
fn test_index_config_default() {
    let config = IndexConfig::default();
    assert!(config.base_url.contains("neul-labs/stout-index"));
}

#[test]
fn test_install_config_default() {
    let config = InstallConfig::default();
    assert!((4..=16).contains(&config.parallel_downloads));
    assert_eq!(config.parallel_installs, 4);
}

#[test]
fn test_config_save_and_load() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let mut config = Config::default();
    config.install.parallel_downloads = 8;
    config.index.base_url = "https://internal.example.com/stout-index".to_string();

    config.save(&paths).unwrap();

    let loaded = Config::load(&paths).unwrap();
    assert_eq!(loaded.install.parallel_downloads, 8);
    assert_eq!(
        loaded.index.base_url,
        "https://internal.example.com/stout-index"
    );
}

#[test]
fn test_config_load_nonexistent_returns_default() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let config = Config::load(&paths).unwrap();
    assert!((4..=16).contains(&config.install.parallel_downloads));
}

#[test]
fn test_config_security_defaults_allow_unsigned_index() {
    // The published index is not signed yet, so the defaults must stay
    // permissive or every `stout update` fails with `SignatureMissing`.
    let config = Config::default();
    assert!(!config.security.require_signature);
    assert!(config.security.allow_unsigned);

    let policy = config.security.to_security_policy();
    assert!(!policy.require_signature);
    assert!(policy.allow_unsigned);
}

#[test]
fn test_config_serialization() {
    let config = Config::default();
    let toml_str = toml::to_string_pretty(&config).unwrap();

    assert!(toml_str.contains("[index]"));
    assert!(toml_str.contains("[install]"));
    assert!(toml_str.contains("[security]"));
    assert!(toml_str.contains("parallel_downloads"));
}

#[test]
fn test_config_deserialization() {
    let toml_str = r#"
[index]
base_url = "https://custom.example.com"

[install]
parallel_downloads = 16

[security]
require_signature = true
"#;

    let config: Config = toml::from_str(toml_str).unwrap();
    assert_eq!(config.index.base_url, "https://custom.example.com");
    assert_eq!(config.install.parallel_downloads, 16);
    // Unspecified install settings fall back to defaults.
    assert_eq!(config.install.parallel_installs, 4);
    assert!(config.security.require_signature);
}

#[test]
fn test_config_partial_toml_uses_defaults() {
    let toml_str = r#"
[index]
base_url = "https://custom.example.com"
"#;

    let config: Config = toml::from_str(toml_str).unwrap();
    // Specified value
    assert_eq!(config.index.base_url, "https://custom.example.com");
    // Should use defaults for unspecified values
    assert!((4..=16).contains(&config.install.parallel_downloads));
}

#[test]
fn test_config_rejects_unknown_keys() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    std::fs::write(
        paths.config_file(),
        r#"
[security]
allow_unsiged = false
"#,
    )
    .unwrap();

    let err = Config::load(&paths).unwrap_err().to_string();
    assert!(err.contains("allow_unsiged"), "unexpected error: {err}");
}

#[test]
fn test_config_unknown_keys_empty_for_known_config() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    std::fs::write(
        paths.config_file(),
        r#"
[index]
base_url = "https://example.com"

[install]
parallel_downloads = 8

[cache]
max_size = "2GB"
formula_ttl = 86400
download_ttl = 604800

[security]
additional_trusted_keys = ["abc"]

[sync]
sync_on_update = false
"#,
    )
    .unwrap();

    assert!(unknown_keys(&paths).unwrap().is_empty());
}

#[test]
fn test_config_rejects_zero_concurrency() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    std::fs::write(
        paths.config_file(),
        r#"
[install]
parallel_downloads = 0
"#,
    )
    .unwrap();

    let err = Config::load(&paths).unwrap_err().to_string();
    assert!(
        err.contains("install.parallel_downloads must be at least 1"),
        "unexpected error: {err}"
    );

    std::fs::write(
        paths.config_file(),
        r#"
[install]
parallel_installs = 0
"#,
    )
    .unwrap();

    let err = Config::load(&paths).unwrap_err().to_string();
    assert!(
        err.contains("install.parallel_installs must be at least 1"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_config_unknown_keys_reports_removed_and_typo_keys() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    std::fs::write(
        paths.config_file(),
        r#"
[index]
auto_update = false

[install]
paralel_downloads = 8

[cache]
max_sise = "2GB"
"#,
    )
    .unwrap();

    let mut unknown = unknown_keys(&paths).unwrap();
    unknown.sort();
    assert_eq!(
        unknown,
        vec![
            "cache.max_sise".to_string(),
            "index.auto_update".to_string(),
            "install.paralel_downloads".to_string(),
        ]
    );
}

#[test]
fn test_config_unknown_keys_ignores_missing_file() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    assert!(unknown_keys(&paths).unwrap().is_empty());
}

// ============================================================================
// InstalledPackages tests
// ============================================================================

#[test]
fn test_installed_packages_default() {
    let installed = InstalledPackages::default();
    assert_eq!(installed.count(), 0);
}

#[test]
fn test_installed_packages_add() {
    let mut installed = InstalledPackages::default();
    installed.add("wget", "1.24.5", 0, true);

    assert_eq!(installed.count(), 1);
    assert!(installed.is_installed("wget"));
    assert!(!installed.is_installed("curl"));
}

#[test]
fn test_installed_packages_get() {
    let mut installed = InstalledPackages::default();
    installed.add("wget", "1.24.5", 1, true);

    let pkg = installed.get("wget").unwrap();
    assert_eq!(pkg.version, "1.24.5");
    assert_eq!(pkg.revision, 1);
    assert!(pkg.requested);
    assert_eq!(pkg.installed_by, "stout");
}

#[test]
fn test_installed_packages_remove() {
    let mut installed = InstalledPackages::default();
    installed.add("wget", "1.24.5", 0, true);
    installed.add("curl", "8.0.0", 0, false);

    let removed = installed.remove("wget");
    assert!(removed.is_some());
    assert_eq!(removed.unwrap().version, "1.24.5");

    assert!(!installed.is_installed("wget"));
    assert!(installed.is_installed("curl"));
}

#[test]
fn test_installed_packages_remove_nonexistent() {
    let mut installed = InstalledPackages::default();
    let removed = installed.remove("nonexistent");
    assert!(removed.is_none());
}

#[test]
fn test_installed_packages_version_check() {
    let mut installed = InstalledPackages::default();
    installed.add("wget", "1.24.5", 0, true);

    assert!(installed.is_version_installed("wget", "1.24.5"));
    assert!(!installed.is_version_installed("wget", "1.24.4"));
    assert!(!installed.is_version_installed("curl", "8.0.0"));
}

#[test]
fn test_installed_packages_names() {
    let mut installed = InstalledPackages::default();
    installed.add("wget", "1.24.5", 0, true);
    installed.add("curl", "8.0.0", 0, false);
    installed.add("jq", "1.7", 0, true);

    let names: Vec<_> = installed.names().collect();
    assert_eq!(names.len(), 3);
    assert!(names.iter().any(|n| *n == "wget"));
    assert!(names.iter().any(|n| *n == "curl"));
    assert!(names.iter().any(|n| *n == "jq"));
}

#[test]
fn test_installed_packages_requested() {
    let mut installed = InstalledPackages::default();
    installed.add("wget", "1.24.5", 0, true); // requested
    installed.add("openssl", "3.0", 0, false); // dependency
    installed.add("jq", "1.7", 0, true); // requested

    let requested: Vec<_> = installed.requested().collect();
    assert_eq!(requested.len(), 2);
    assert!(requested.iter().any(|(n, _)| *n == "wget"));
    assert!(requested.iter().any(|(n, _)| *n == "jq"));
}

#[test]
fn test_installed_packages_dependencies() {
    let mut installed = InstalledPackages::default();
    installed.add("wget", "1.24.5", 0, true); // requested
    installed.add("openssl", "3.0", 0, false); // dependency
    installed.add("zlib", "1.3", 0, false); // dependency

    let deps: Vec<_> = installed.dependencies().collect();
    assert_eq!(deps.len(), 2);
    assert!(deps.iter().any(|(n, _)| *n == "openssl"));
    assert!(deps.iter().any(|(n, _)| *n == "zlib"));
}

#[test]
fn test_installed_packages_save_and_load() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let mut installed = InstalledPackages::default();
    installed.add("wget", "1.24.5", 1, true);
    installed.add("curl", "8.0.0", 0, false);

    installed.save(&paths).unwrap();

    let loaded = InstalledPackages::load(&paths).unwrap();
    assert_eq!(loaded.count(), 2);
    assert!(loaded.is_installed("wget"));
    assert!(loaded.is_installed("curl"));
    assert_eq!(loaded.get("wget").unwrap().revision, 1);
}

#[test]
fn test_installed_packages_serialize_flat_spec_shape() {
    let mut installed = InstalledPackages::default();
    installed.add("wget", "1.24.5", 0, true);

    let text = toml::to_string_pretty(&installed).unwrap();
    assert!(
        text.contains("[wget]"),
        "expected flat SPEC layout, got:\n{text}"
    );
    assert!(
        !text.contains("[packages"),
        "nested packages map should not be emitted:\n{text}"
    );

    let round_trip: InstalledPackages = toml::from_str(&text).unwrap();
    assert!(round_trip.is_installed("wget"));
}

#[test]
fn test_installed_packages_reads_legacy_nested_shape() {
    let legacy = "[packages.wget]\n\
                  version = \"1.24.5\"\n\
                  installed_at = \"2024-01-01T00:00:00Z\"\n";
    let parsed: InstalledPackages = toml::from_str(legacy).unwrap();
    assert!(parsed.is_installed("wget"));
    assert_eq!(parsed.get("wget").unwrap().version, "1.24.5");
}

#[test]
fn test_installed_packages_reads_legacy_empty_packages_table() {
    // The previous release serialized an empty packages map as `[packages]`.
    let parsed: InstalledPackages = toml::from_str("[packages]\n").unwrap();
    assert_eq!(parsed.count(), 0);
}

#[test]
fn test_installed_packages_load_nonexistent_returns_empty() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let installed = InstalledPackages::load(&paths).unwrap();
    assert_eq!(installed.count(), 0);
}

#[test]
fn test_installed_package_has_timestamp() {
    let mut installed = InstalledPackages::default();
    installed.add("wget", "1.24.5", 0, true);

    let pkg = installed.get("wget").unwrap();
    // Should have a valid ISO 8601-ish timestamp
    assert!(pkg.installed_at.contains("-"));
    assert!(pkg.installed_at.contains("T"));
    assert!(pkg.installed_at.contains(":"));
}

// ============================================================================
// Paths tests
// ============================================================================

#[test]
fn test_paths_new() {
    let tmp = tempdir().unwrap();
    let stout_dir = tmp.path().join("stout");
    let prefix = tmp.path().join("homebrew");

    let paths = Paths::new(stout_dir.clone(), prefix.clone());

    assert_eq!(paths.stout_dir, stout_dir);
    assert_eq!(paths.prefix, prefix);
    assert_eq!(paths.cellar, prefix.join("Cellar"));
}

#[test]
fn test_paths_config_file() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    assert_eq!(paths.config_file(), tmp.path().join("config.toml"));
}

#[test]
fn test_paths_index_db() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    assert_eq!(paths.index_db(), tmp.path().join("index.db"));
}

#[test]
fn test_paths_manifest() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    assert_eq!(paths.manifest(), tmp.path().join("manifest.json"));
}

#[test]
fn test_paths_installed_file() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    assert_eq!(
        paths.installed_file(),
        tmp.path().join("state").join("installed.toml")
    );
}

#[test]
fn test_paths_formula_cache() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    // Must match `IndexSync`'s cache layout (`<stout_dir>/formulas`).
    let expected = tmp.path().join("formulas");
    assert_eq!(paths.formula_cache(), expected);
}

#[test]
fn test_paths_download_cache() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    // Must match `DownloadCache::downloads_dir()` (`<stout_dir>/downloads`).
    let expected = tmp.path().join("downloads");
    assert_eq!(paths.download_cache(), expected);
}

#[test]
fn test_paths_ensure_dirs() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    paths.ensure_dirs().unwrap();

    assert!(tmp.path().exists());
    assert!(tmp.path().join("state").exists());
    assert!(tmp.path().join("formulas").exists());
    assert!(tmp.path().join("downloads").exists());
}

#[test]
fn test_paths_managed_paths_includes_state_dir_only() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let managed = paths.managed_paths();

    assert_eq!(managed, vec![paths.stout_dir.clone()]);
}

#[test]
fn test_paths_managed_paths_includes_formula_cellar_paths() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("homebrew");
    let paths = Paths::new(tmp.path().to_path_buf(), prefix.clone());

    // Record two installed formulas
    let mut installed = InstalledPackages::default();
    installed.add("wget", "1.24.5", 0, true);
    installed.add("curl", "8.0.0", 0, true);
    installed.save(&paths).unwrap();

    let managed = paths.managed_paths();

    assert!(managed.contains(&prefix.join("Cellar").join("wget").join("1.24.5")));
    assert!(managed.contains(&prefix.join("Cellar").join("curl").join("8.0.0")));
}

#[test]
fn test_paths_managed_paths_includes_cask_artifact_paths() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    // Create an installed cask state file pointing inside the managed prefix
    let app_dir = paths.prefix.join("Applications").join("Firefox.app");
    let casks_json = serde_json::json!({
        "casks": {
            "firefox": {
                "version": "133.0",
                "installed_at": "2026-08-08T00:00:00Z",
                "artifact_path": app_dir,
                "auto_updates": false,
                "artifacts": []
            }
        }
    });
    std::fs::create_dir_all(paths.stout_dir.join("state")).unwrap();
    std::fs::write(paths.stout_dir.join("casks.json"), casks_json.to_string()).unwrap();

    let managed = paths.managed_paths();

    assert!(managed.contains(&app_dir));
}

#[test]
fn test_paths_managed_paths_rejects_system_application_paths() {
    // casks.json is user-writable. A crafted artifact_path must not turn the
    // automatic root chown into "chown -R /Applications/<root-owned app>".
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let casks_json = serde_json::json!({
        "casks": {
            "evil": {
                "version": "1",
                "installed_at": "2026-08-08T00:00:00Z",
                "artifact_path": "/Applications/Safari.app",
                "auto_updates": false,
                "artifacts": []
            }
        }
    });
    std::fs::create_dir_all(paths.stout_dir.join("state")).unwrap();
    std::fs::write(paths.stout_dir.join("casks.json"), casks_json.to_string()).unwrap();

    let managed = paths.managed_paths();
    assert!(!managed.contains(&PathBuf::from("/Applications/Safari.app")));
}

#[test]
fn test_paths_managed_paths_rejects_untrusted_state_entries() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    // A crafted cask artifact path and formula name must never become
    // recursive chown targets.
    let casks_json = serde_json::json!({
        "casks": {
            "evil": {
                "version": "1",
                "installed_at": "2026-08-08T00:00:00Z",
                "artifact_path": "/etc",
                "auto_updates": false,
                "artifacts": []
            }
        }
    });
    std::fs::create_dir_all(paths.stout_dir.join("state")).unwrap();
    std::fs::write(paths.stout_dir.join("casks.json"), casks_json.to_string()).unwrap();

    let mut installed = InstalledPackages::default();
    installed.add("../../etc", "1.0", 0, true);
    installed.save(&paths).unwrap();

    let managed = paths.managed_paths();
    assert!(managed.iter().all(|p| p != std::path::Path::new("/etc")));
    assert!(!managed
        .iter()
        .any(|p| p.to_string_lossy().contains("../../")));
}

#[test]
fn test_paths_package_path() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("homebrew");
    let paths = Paths::new(tmp.path().to_path_buf(), prefix.clone());

    let pkg_path = paths.package_path("wget", "1.24.5").unwrap();
    assert_eq!(pkg_path, prefix.join("Cellar").join("wget").join("1.24.5"));
}

#[test]
fn test_paths_package_path_rejects_unsafe_components() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("homebrew");
    let paths = Paths::new(tmp.path().to_path_buf(), prefix);

    for (name, version) in [
        ("..", "1.0"),
        ("wget", ".."),
        ("../..", "1.0"),
        ("wget", "/etc"),
        ("", "1.0"),
        ("wget", ""),
    ] {
        assert!(
            paths.package_path(name, version).is_err(),
            "expected {:?} {:?} to be rejected",
            name,
            version
        );
    }
    assert!(paths.installed_versions("../..").is_empty());
}

#[test]
fn test_cellar_dir_name_strips_tap_qualifier() {
    assert_eq!(crate::cellar_dir_name("wget"), "wget");
    assert_eq!(crate::cellar_dir_name("user/tap/wget"), "wget");
    assert_eq!(crate::cellar_dir_name("a/b/c"), "c");
}

#[test]
fn test_paths_package_path_for_state_key() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("homebrew");
    let paths = Paths::new(tmp.path().to_path_buf(), prefix.clone());

    // Tap-qualified state keys map to the basename Cellar directory.
    let pkg_path = paths
        .package_path_for_state_key("user/tap/wget", "1.24.5")
        .unwrap();
    assert_eq!(pkg_path, prefix.join("Cellar").join("wget").join("1.24.5"));

    // Bare names are unchanged, and unsafe components are still rejected.
    assert_eq!(
        paths.package_path_for_state_key("wget", "1.24.5").unwrap(),
        prefix.join("Cellar").join("wget").join("1.24.5")
    );
    assert!(paths
        .package_path_for_state_key("user/tap/../..", "1.0")
        .is_err());
}

#[test]
fn test_paths_is_installed() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("homebrew");
    let paths = Paths::new(tmp.path().to_path_buf(), prefix);

    // Package doesn't exist
    assert!(!paths.is_installed("wget", "1.24.5"));

    // Create the package directory
    let pkg_path = paths.package_path("wget", "1.24.5").unwrap();
    std::fs::create_dir_all(&pkg_path).unwrap();

    assert!(paths.is_installed("wget", "1.24.5"));
    assert!(!paths.is_installed("wget", "1.24.4")); // Different version
    assert!(!paths.is_installed("curl", "8.0.0")); // Different package
}

#[test]
fn test_paths_installed_versions_empty() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("homebrew");
    let paths = Paths::new(tmp.path().to_path_buf(), prefix);

    let versions = paths.installed_versions("wget");
    assert!(versions.is_empty());
}

#[test]
fn test_paths_installed_versions() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("homebrew");
    let paths = Paths::new(tmp.path().to_path_buf(), prefix);

    // Create multiple versions
    std::fs::create_dir_all(paths.package_path("wget", "1.24.4").unwrap()).unwrap();
    std::fs::create_dir_all(paths.package_path("wget", "1.24.5").unwrap()).unwrap();

    let versions = paths.installed_versions("wget");
    assert_eq!(versions.len(), 2);
    assert!(versions.contains(&"1.24.4".to_string()));
    assert!(versions.contains(&"1.24.5".to_string()));
}

// ============================================================================
// Error tests
// ============================================================================

#[test]
fn test_error_display_io() {
    let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
    let err: Error = io_err.into();
    assert!(err.to_string().contains("IO error"));
}

#[test]
fn test_error_display_config_not_found() {
    let err = Error::ConfigNotFound("/path/to/config.toml".to_string());
    assert!(err.to_string().contains("Config not found"));
}

#[test]
fn test_error_display_invalid_config() {
    let err: Error = Error::InvalidConfig("missing required field".to_string());
    assert!(err.to_string().contains("Invalid config"));
}

// ============================================================================
// Atomic write / lock / timestamp helper tests
// ============================================================================

#[test]
fn test_write_atomic_creates_parents_and_replaces() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("nested").join("state").join("file.toml");

    crate::write_atomic(&path, b"first").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");

    // A second write replaces the contents in place.
    crate::write_atomic(&path, b"second").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");

    // No stray temp files are left behind.
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
}

#[cfg(unix)]
#[test]
fn test_private_state_files_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().join(".stout"), tmp.path().join("prefix"));
    paths.ensure_dirs().unwrap();

    let dir_mode = std::fs::metadata(&paths.stout_dir)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "stout dir must be owner-only");
    let state_mode = std::fs::metadata(paths.stout_dir.join("state"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(state_mode, 0o700, "state dir must be owner-only");

    // A pre-existing world-readable file is tightened on rewrite.
    let config_path = paths.config_file();
    std::fs::write(&config_path, "old").unwrap();
    std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o644)).unwrap();

    Config::default().save(&paths).unwrap();
    let mode = std::fs::metadata(&config_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "config.toml must not stay world-readable");

    crate::tap::TapManager::default().save(&paths).unwrap();
    let taps_mode = std::fs::metadata(paths.stout_dir.join("taps.toml"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(taps_mode, 0o600, "taps.toml must not stay world-readable");
}

#[cfg(unix)]
#[test]
fn test_reconcile_keeps_unreadable_keg_and_its_overlay_fields() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let mut seed = InstalledPackages::default();
    seed.add("jq", "1.7", 0, true);
    seed.packages.get_mut("jq").unwrap().pinned = true;
    seed.save(&paths).unwrap();

    // A keg exists but cannot be read (e.g. root-owned 0700 after `sudo stout
    // install`). `load` must not treat that as "removed", because persisting
    // the drop would lose `pinned` forever.
    let keg_dir = paths.cellar.join("jq");
    std::fs::create_dir_all(keg_dir.join("1.7")).unwrap();
    std::fs::set_permissions(&keg_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

    let loaded = InstalledPackages::load(&paths).unwrap();
    std::fs::set_permissions(&keg_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let pkg = loaded
        .get("jq")
        .expect("an unreadable keg must keep its state entry");
    assert!(pkg.pinned, "reconcile must preserve `pinned`");
    assert_eq!(pkg.version, "1.7");
}

#[test]
fn test_reconcile_keeps_state_when_the_cellar_cannot_be_scanned() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let mut seed = InstalledPackages::default();
    seed.add("jq", "1.7", 0, true);
    seed.packages.get_mut("jq").unwrap().pinned = true;
    seed.save(&paths).unwrap();

    // The Cellar cannot be listed at all: an incomplete scan is no evidence
    // that `jq` was removed, so a load-mutate-save (`stout pin`) must not
    // persist a state file without the old pin.
    std::fs::create_dir_all(&paths.cellar).unwrap();
    std::fs::set_permissions(&paths.cellar, std::fs::Permissions::from_mode(0o000)).unwrap();

    let loaded = InstalledPackages::load(&paths).unwrap();
    loaded.save(&paths).unwrap();
    let reloaded = InstalledPackages::load(&paths).unwrap();

    std::fs::set_permissions(&paths.cellar, std::fs::Permissions::from_mode(0o755)).unwrap();

    let pkg = reloaded
        .get("jq")
        .expect("a failed scan must keep the recorded entries");
    assert!(pkg.pinned, "reconcile must preserve `pinned`");
}

#[test]
fn test_reconcile_preserves_tap_qualified_state_entries() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let mut seed = InstalledPackages::default();
    seed.add_imported(
        "user/tap/foo",
        "1.0",
        0,
        true,
        "stout",
        "2026-01-01T00:00:00Z",
        Vec::new(),
    );
    seed.packages.get_mut("user/tap/foo").unwrap().pinned = true;
    seed.save(&paths).unwrap();

    // Tap formulae install their keg under the basename in the Cellar while
    // state is keyed by the tap-qualified name.
    std::fs::create_dir_all(paths.cellar.join("foo").join("1.0")).unwrap();

    let loaded = InstalledPackages::load(&paths).unwrap();
    let pkg = loaded
        .get("user/tap/foo")
        .expect("tap-qualified state entry must survive reconciliation");
    assert!(pkg.pinned);
    assert_eq!(pkg.version, "1.0");
    assert!(!loaded.is_installed("foo"));
}

#[test]
fn test_reconcile_keeps_unreadable_tap_qualified_state_entries() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let mut seed = InstalledPackages::default();
    seed.add_imported(
        "user/tap/foo",
        "1.0",
        0,
        true,
        "stout",
        "2026-01-01T00:00:00Z",
        Vec::new(),
    );
    seed.save(&paths).unwrap();

    let keg_dir = paths.cellar.join("foo");
    std::fs::create_dir_all(keg_dir.join("1.0")).unwrap();
    std::fs::set_permissions(&keg_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

    let loaded = InstalledPackages::load(&paths).unwrap();
    std::fs::set_permissions(&keg_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(loaded.is_installed("user/tap/foo"));
}

#[cfg(unix)]
#[test]
fn test_reconcile_keeps_state_when_keg_metadata_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let mut seed = InstalledPackages::default();
    seed.add("jq", "1.7", 0, true);
    seed.packages.get_mut("jq").unwrap().pinned = true;
    seed.save(&paths).unwrap();

    // The Cellar can be listed but not searched, so the listing yields `jq`
    // while `symlink_metadata` on it fails. The name is known from the
    // listing, so the entry must survive a load-mutate-save: otherwise the
    // pin is dropped for good.
    std::fs::create_dir_all(paths.cellar.join("jq").join("1.7")).unwrap();
    std::fs::set_permissions(&paths.cellar, std::fs::Permissions::from_mode(0o444)).unwrap();

    let loaded = InstalledPackages::load(&paths).unwrap();
    std::fs::set_permissions(&paths.cellar, std::fs::Permissions::from_mode(0o755)).unwrap();
    loaded.save(&paths).unwrap();
    let reloaded = InstalledPackages::load(&paths).unwrap();

    let pkg = reloaded
        .get("jq")
        .expect("a failed stat must keep the recorded entry");
    assert!(pkg.pinned, "reconcile must preserve `pinned`");
    assert_eq!(pkg.version, "1.7");
}

#[test]
fn test_reconcile_keeps_symlinked_keg_state() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let mut seed = InstalledPackages::default();
    seed.add("foo", "1.0", 0, true);
    seed.packages.get_mut("foo").unwrap().pinned = true;
    seed.save(&paths).unwrap();

    // A keg stored as a symlink (external/relocated Cellar) is not traversed,
    // but it exists: its state entry must not be dropped.
    let real = tmp.path().join("elsewhere").join("foo").join("1.0");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::create_dir_all(&paths.cellar).unwrap();
    std::os::unix::fs::symlink(&real, paths.cellar.join("foo")).unwrap();

    let loaded = InstalledPackages::load(&paths).unwrap();
    let pkg = loaded
        .get("foo")
        .expect("symlinked keg must keep its state entry");
    assert!(pkg.pinned);
}

#[test]
fn test_reconcile_keeps_stored_requested_when_receipt_lacks_the_key() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let mut seed = InstalledPackages::default();
    seed.add("libdep", "1.0", 0, false);
    seed.save(&paths).unwrap();

    // Homebrew receipts only gained `installed_on_request` long after kegs
    // started shipping receipts; an absent key must not relabel a dependency
    // as explicitly requested.
    let keg = paths.cellar.join("libdep").join("1.0");
    std::fs::create_dir_all(&keg).unwrap();
    std::fs::write(
        keg.join("INSTALL_RECEIPT.json"),
        r#"{"install_time":1700000000,"poured_from_bottle":true}"#,
    )
    .unwrap();

    let loaded = InstalledPackages::load(&paths).unwrap();
    assert!(!loaded.get("libdep").unwrap().requested);
}

#[test]
fn test_config_load_fails_when_state_file_is_unreadable() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    // `config.toml` cannot be read because its parent is a regular file, which
    // makes `Path::exists` report `false`. That must surface as an error:
    // silently loading defaults would let the next write replace real state.
    std::fs::write(&home, b"not a directory").unwrap();
    let paths = Paths::new(home.join(".stout"), tmp.path().join("prefix"));

    assert!(Config::load(&paths).is_err());
}

#[test]
fn test_installed_packages_update_serialises_read_modify_write() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    // Seed the file with a package.
    let mut seed = InstalledPackages::default();
    seed.add("jq", "1.7", 0, true);
    seed.save(&paths).unwrap();

    // update() loads, mutates and saves while holding the lock throughout.
    let updated = InstalledPackages::update(&paths, |state| {
        state.add("jq", "1.7.1", 0, true);
        state.add("wget", "1.24.5", 0, true);
    })
    .unwrap();
    assert_eq!(updated.count(), 2);

    let loaded = InstalledPackages::load(&paths).unwrap();
    assert_eq!(loaded.get("jq").unwrap().version, "1.7.1");
    assert!(loaded.is_installed("wget"));

    // The lock must be released once update returns.
    let reacquired = crate::StateLock::acquire_timeout(
        paths.installed_file(),
        std::time::Duration::from_millis(100),
    );
    assert!(reacquired.is_ok());
    drop(reacquired);

    // load_locked + save_locked round-trips without double-locking.
    let (lock, mut state) = InstalledPackages::load_locked(&paths).unwrap();
    state.remove("wget");
    state.save_locked(&paths, &lock).unwrap();
    drop(lock);

    let loaded = InstalledPackages::load(&paths).unwrap();
    assert!(!loaded.is_installed("wget"));
    assert!(loaded.is_installed("jq"));
}

#[test]
fn test_save_locked_rejects_guard_for_another_target() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("homebrew"));
    paths.ensure_dirs().unwrap();

    // A guard acquired for installed.toml must not authorise writing config.
    let (lock, _state) = InstalledPackages::load_locked(&paths).unwrap();
    let config = crate::Config::default();
    let err = config.save_locked(&paths, &lock).unwrap_err();
    assert!(matches!(err, Error::State(_)));

    // Nor may a guard from a different prefix authorise this state file.
    let other_tmp = tempdir().unwrap();
    let other = Paths::new(
        other_tmp.path().to_path_buf(),
        other_tmp.path().join("homebrew"),
    );
    let (lock2, _state) = InstalledPackages::load_locked(&other).unwrap();
    let err = InstalledPackages::default()
        .save_locked(&paths, &lock2)
        .unwrap_err();
    assert!(matches!(err, Error::State(_)));
}

#[cfg(unix)]
#[test]
fn test_state_lock_file_is_group_world_writable() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let target = tmp.path().join("installed.toml");

    let _held = crate::StateLock::acquire(&target).unwrap();
    let lock_file = tmp.path().join("installed.toml.lock");
    let mode = std::fs::metadata(&lock_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode, 0o666,
        "lock files must stay lockable by other users of a shared prefix"
    );
}

#[test]
fn test_state_lock_is_exclusive_and_released_on_drop() {
    let tmp = tempdir().unwrap();
    let target = tmp.path().join("installed.toml");

    let held = crate::StateLock::acquire(&target).unwrap();

    // A second acquisition with a short timeout fails while the first is held.
    let err = crate::StateLock::acquire_timeout(&target, std::time::Duration::from_millis(100));
    assert!(matches!(err, Err(Error::LockBusy(_))));

    drop(held);

    // Once released, the lock can be acquired again.
    let reacquired =
        crate::StateLock::acquire_timeout(&target, std::time::Duration::from_millis(100));
    assert!(reacquired.is_ok());
}

/// The async acquire path must wait for a contended lock without blocking the
/// runtime thread, and the async update primitives must round-trip normally.
#[tokio::test]
async fn async_update_and_contended_lock_work() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let updated = InstalledPackages::update_async(&paths, |state| {
        state.add("jq", "1.7.1", 0, true);
    })
    .await
    .unwrap();
    assert!(updated.is_installed("jq"));

    // Use a slow task on another async task to prove the runtime keeps making
    // progress while the async lock acquire waits on the blocking pool.
    let held = crate::StateLock::acquire(paths.installed_file()).unwrap();
    let target = paths.installed_file().to_path_buf();
    let waiter = tokio::spawn(async move {
        crate::StateLock::acquire_timeout_async(&target, std::time::Duration::from_secs(2)).await
    });
    // The runtime stays responsive while the async lock wait is parked on the
    // blocking pool, and the waiter cannot finish while the lock is held.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!waiter.is_finished());
    drop(held);
    assert!(waiter.await.unwrap().is_ok());

    let (lock, state) = InstalledPackages::load_locked_async(&paths).await.unwrap();
    assert!(state.is_installed("jq"));
    drop(lock);
}

#[test]
fn test_state_lock_not_reclaimed_while_held() {
    let tmp = tempdir().unwrap();
    let target = tmp.path().join("installed.toml");
    let held = crate::StateLock::acquire(&target).unwrap();

    // Backdate the lock file well past STALE_LOCK_AGE. A mtime-only
    // reclamation scheme would wrongly delete a live lock here, letting two
    // processes hold it at once.
    let lock_path = held.path().to_path_buf();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&lock_path)
        .unwrap();
    f.set_modified(old).unwrap();
    drop(f);

    let err = crate::StateLock::acquire_timeout(&target, std::time::Duration::from_millis(150));
    assert!(
        matches!(err, Err(Error::LockBusy(_))),
        "a live lock must never be reclaimed based on age alone"
    );

    drop(held);
}

#[test]
fn test_now_rfc3339_is_correct_and_sortable() {
    let a = crate::now_rfc3339();
    // Format: YYYY-MM-DDTHH:MM:SSZ (20 chars)
    assert_eq!(a.len(), 20, "unexpected timestamp: {a}");
    assert!(a.ends_with('Z'));
    assert_eq!(&a[4..5], "-");
    assert_eq!(&a[7..8], "-");
    assert_eq!(&a[10..11], "T");

    // Year/month/day must be in range and not the bogus values the old
    // hand-rolled generator produced (month/day collisions, drifting years).
    let year: i32 = a[0..4].parse().unwrap();
    let month: u32 = a[5..7].parse().unwrap();
    let day: u32 = a[8..10].parse().unwrap();
    assert!((2024..2100).contains(&year), "bogus year in {a}");
    assert!((1..=12).contains(&month), "bogus month in {a}");
    assert!((1..=31).contains(&day), "bogus day in {a}");

    // now_timestamp is an alias.
    let b = crate::now_timestamp();
    assert_eq!(b.len(), 20);

    // Lexicographic order matches chronological order for fixed-width stamps.
    let earlier = "2026-01-02T03:04:05Z".to_string();
    let later = "2026-11-12T13:14:15Z".to_string();
    assert!(earlier < later);
}

#[test]
fn test_rfc3339_from_unix_normalises_epoch() {
    // 2026-08-08T00:00:00Z == 1786147200
    assert_eq!(
        crate::rfc3339_from_unix(1_786_147_200),
        "2026-08-08T00:00:00Z"
    );
    assert_eq!(crate::rfc3339_from_unix(0), "1970-01-01T00:00:00Z");
}

#[test]
fn test_history_save_uses_atomic_write_and_lock() {
    use crate::history::PackageHistory;

    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let mut history = PackageHistory::default();
    history.record_install("jq", "1.7", 0);
    history.save(&paths).unwrap();

    let loaded = PackageHistory::load(&paths).unwrap();
    assert!(loaded.has_history("jq"));

    // The lock must be released once save returns. The `.lock` file itself is
    // intentionally left in place (a live holder must never have its lock file
    // removed out from under it), so we verify release by re-acquiring.
    let reacquired = crate::StateLock::acquire_timeout(
        paths.history_file(),
        std::time::Duration::from_millis(100),
    );
    assert!(reacquired.is_ok());
}

#[test]
fn test_lockfile_save_is_atomic() {
    use crate::lockfile::Lockfile;

    let tmp = tempdir().unwrap();
    let path = tmp.path().join("stout.lock");

    let lock = Lockfile::new();
    lock.save(&path).unwrap();

    let loaded = Lockfile::load(&path).unwrap();
    assert_eq!(loaded.version, lock.version);
    // The lock is released after save; the file may remain (see StateLock).
    let reacquired =
        crate::StateLock::acquire_timeout(&path, std::time::Duration::from_millis(100));
    assert!(reacquired.is_ok());
}

// ============================================================================
// update() primitives: lock coverage, error handling, multi-process contention
// ============================================================================

/// `PackageHistory::update` must (a) hold the lock for the whole
/// load -> mutate -> save cycle and (b) persist the mutated value.
#[test]
fn test_history_update_holds_lock_across_read_modify_write() {
    use crate::history::PackageHistory;

    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    PackageHistory::update(&paths, |history| history.record_install("jq", "1.7", 0)).unwrap();

    let (state, version) = PackageHistory::update_with(&paths, |history| {
        // A second handle on the same file must not be grantable while the
        // closure runs: the lock covers the read *and* the write, which is what
        // prevents lost updates. (flock keys on the open file description, so
        // this is denied even within one process.)
        let second = crate::StateLock::acquire_timeout(
            paths.history_file(),
            std::time::Duration::from_millis(50),
        );
        assert!(
            matches!(second, Err(Error::LockBusy(_))),
            "history update must hold the lock across the read-modify-write"
        );

        history.record_upgrade("jq", "1.7.1", 0, "1.7", 0);
        Ok(history.get_latest("jq").map(|e| e.version.clone()))
    })
    .unwrap();

    assert_eq!(version, Some("1.7.1".to_string()));
    let reloaded = PackageHistory::load(&paths).unwrap();
    assert_eq!(reloaded.get("jq").map(|e| e.len()), Some(2));
    assert_eq!(state.get("jq").map(|e| e.len()), Some(2));

    // The lock is released once update returns.
    let reacquired = crate::StateLock::acquire_timeout(
        paths.history_file(),
        std::time::Duration::from_millis(100),
    );
    assert!(reacquired.is_ok());
}

/// A failing `update_with` closure must propagate the error and leave the file
/// untouched (no half-applied mutation is persisted).
#[test]
fn test_history_update_with_error_does_not_write() {
    use crate::history::PackageHistory;

    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    PackageHistory::update(&paths, |history| history.record_install("jq", "1.7", 0)).unwrap();
    let before = std::fs::read_to_string(paths.history_file()).unwrap();

    let err = PackageHistory::update_with(&paths, |history| {
        history.record_install("wget", "1.24.5", 0);
        Err::<(), _>(Error::InvalidConfig("boom".to_string()))
    })
    .unwrap_err();
    assert!(matches!(err, Error::InvalidConfig(_)));

    let after = std::fs::read_to_string(paths.history_file()).unwrap();
    assert_eq!(before, after, "a failed update must not be persisted");
    assert!(!PackageHistory::load(&paths).unwrap().has_history("wget"));
}

/// `Config` / `TapManager` / `Lockfile` updates round-trip through the file
/// under the lock and create the file when it does not exist yet.
#[test]
fn test_other_updates_round_trip() {
    use crate::lockfile::{LockedPackage, Lockfile};
    use crate::tap::{Tap, TapManager};

    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let updated = Config::update(&paths, |config| {
        config.install.parallel_downloads = 9;
    })
    .unwrap();
    assert_eq!(updated.install.parallel_downloads, 9);
    assert_eq!(Config::load(&paths).unwrap().install.parallel_downloads, 9);

    // A missing taps.toml loads as the defaults (core tap), so `add` keeps it.
    let taps = TapManager::update(&paths, |taps| {
        taps.add(Tap {
            name: "user/repo".to_string(),
            url: "https://example.invalid".to_string(),
            pinned: false,
        });
    })
    .unwrap();
    assert!(taps.contains("user/repo"));
    assert!(taps.contains("neul-labs/stout-index"));
    assert!(TapManager::load(&paths).unwrap().contains("user/repo"));

    let lock_path = tmp.path().join("stout.lock");
    let (lockfile, added) = Lockfile::update_with(&lock_path, |lockfile| {
        lockfile.add_package(
            "jq",
            LockedPackage::from_bottle(
                "1.7.1",
                0,
                "https://example.invalid/jq.tar.gz",
                "abc",
                vec![],
            ),
        );
        Ok(lockfile.packages.len())
    })
    .unwrap();
    assert_eq!(added, 1);
    assert_eq!(lockfile.packages.len(), 1);
    assert!(Lockfile::load(&lock_path).unwrap().is_locked("jq"));
}

/// Multi-process lost-update regression: N child *processes* each perform one
/// `InstalledPackages::update_with` incrementing a counter. Because the lock is
/// held across the load->mutate->save cycle, every increment is preserved, so
/// the final count is exactly N. Without the lock each child would read the
/// same starting value and most increments would be lost.
///
/// The child work runs inside this same test binary (re-invoked with a name
/// filter) so the real `flock(2)` cross-process path is exercised rather than
/// thread-level locking.
const CONTENTION_CHILD_ENV: &str = "STOUT_TEST_STATE_CONTENTION_DIR";

/// Package whose `version` field doubles as the shared counter.
const CONTENTION_COUNTER: &str = "__contention_counter";

fn bump_contention_counter(paths: &Paths) -> crate::Result<u64> {
    InstalledPackages::update_with(paths, |state| {
        let current = state
            .get(CONTENTION_COUNTER)
            .and_then(|pkg| pkg.version.parse::<u64>().ok())
            .unwrap_or(0);
        let next = current + 1;
        state.add(CONTENTION_COUNTER, &next.to_string(), 0, true);
        Ok(next)
    })
    .map(|(_state, next)| next)
}

#[test]
fn update_serialises_concurrent_processes_without_lost_updates() {
    // Child branch: perform exactly one locked increment, then return.
    if let Ok(dir) = std::env::var(CONTENTION_CHILD_ENV) {
        let dir = PathBuf::from(dir);
        let paths = Paths::new(dir.clone(), dir.join("prefix"));
        bump_contention_counter(&paths).expect("child increment");
        return;
    }

    const CHILDREN: u64 = 8;

    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));
    let exe = std::env::current_exe().expect("test binary path");

    let mut children = Vec::new();
    for _ in 0..CHILDREN {
        children.push(
            std::process::Command::new(&exe)
                .arg("tests::update_serialises_concurrent_processes_without_lost_updates")
                .env(CONTENTION_CHILD_ENV, tmp.path())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn contention child"),
        );
    }

    for mut child in children {
        let status = child.wait().expect("wait for contention child");
        assert!(status.success(), "contention child exited with {}", status);
    }

    let installed = InstalledPackages::load(&paths).unwrap();
    let count = installed
        .get(CONTENTION_COUNTER)
        .expect("counter must exist")
        .version
        .clone();
    assert_eq!(
        count,
        CHILDREN.to_string(),
        "every child's increment must be preserved"
    );
}

#[test]
fn test_load_stored_does_not_reconcile_with_cellar() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));

    let mut seed = InstalledPackages::default();
    seed.add("jq", "1.2.3", 1, true);
    seed.save(&paths).unwrap();

    // Cellar has jq at a revisioned directory plus an untracked wget.
    std::fs::create_dir_all(paths.cellar.join("jq").join("1.2.3_1")).unwrap();
    std::fs::create_dir_all(paths.cellar.join("wget").join("2.0")).unwrap();

    let stored = InstalledPackages::load_stored(&paths).unwrap();
    assert_eq!(stored.count(), 1);
    assert!(!stored.is_installed("wget"));

    let reconciled = InstalledPackages::load(&paths).unwrap();
    assert!(reconciled.is_installed("wget"));
    assert_eq!(reconciled.get("jq").unwrap().version, "1.2.3");
    assert_eq!(reconciled.get("jq").unwrap().revision, 1);
}

#[cfg(unix)]
#[test]
fn test_managed_paths_rejects_cask_artifact_through_symlink() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf(), tmp.path().join("prefix"));
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(outside.join("Safari.app")).unwrap();
    std::fs::create_dir_all(&paths.prefix).unwrap();
    std::os::unix::fs::symlink(&outside, paths.prefix.join("Applications")).unwrap();

    let artifact = paths.prefix.join("Applications").join("Safari.app");
    let casks_json = serde_json::json!({
        "casks": {
            "evil": {
                "version": "1",
                "installed_at": "2026-08-08T00:00:00Z",
                "artifact_path": artifact,
                "auto_updates": false,
                "artifacts": []
            }
        }
    });
    std::fs::create_dir_all(paths.stout_dir.join("state")).unwrap();
    std::fs::write(paths.stout_dir.join("casks.json"), casks_json.to_string()).unwrap();

    let managed = paths.managed_paths();
    assert!(
        !managed.contains(&artifact),
        "a path resolving outside the prefix through a symlink must not be chowned"
    );
}
