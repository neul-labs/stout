//! Tests for stout-install

use crate::error::Error;
use crate::extract::{
    extract_bottle, extract_bottle_pending_checked, relocate_bottle, relocate_bottle_with_manifest,
    remove_package, sweep_stale_extractions,
};
use crate::link::{link_package, unlink_package};
use crate::receipt::{read_receipt, write_receipt, InstallReceipt, RuntimeDependency};
use crate::RelocationReport;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

// ============================================================================
// Adversarial tar fixture helpers
// ============================================================================

/// Build a tar header with raw (unsanitized) name/linkname bytes, bypassing
/// `Header::set_path`'s `..`/absolute-path validation so we can craft
/// malicious archives.
fn raw_header(
    name: &[u8],
    linkname: Option<&[u8]>,
    entry_type: tar::EntryType,
    size: u64,
) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(entry_type);
    header.set_mode(0o644);
    header.set_size(size);
    {
        let old = header.as_old_mut();
        old.name[..name.len()].copy_from_slice(name);
        if let Some(link) = linkname {
            old.linkname[..link.len()].copy_from_slice(link);
        }
    }
    header.set_cksum();
    header
}

/// Write a gzipped tarball from pre-built (header, data) entries.
fn write_bottle(path: &Path, entries: &[(tar::Header, &[u8])]) {
    let file = std::fs::File::create(path).unwrap();
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (header, data) in entries {
        builder.append(header, *data).unwrap();
    }
    let encoder = builder.into_inner().unwrap();
    encoder.finish().unwrap();
}

fn file_header<'a>(name: &[u8], data: &'a [u8]) -> (tar::Header, &'a [u8]) {
    (
        raw_header(name, None, tar::EntryType::Regular, data.len() as u64),
        data,
    )
}

// ============================================================================
// InstallReceipt tests
// ============================================================================

#[test]
fn test_receipt_new_bottle() {
    let receipt = InstallReceipt::new_bottle(
        "homebrew/core",
        true,
        vec![RuntimeDependency {
            full_name: "openssl@3".to_string(),
            version: "3.1.0".to_string(),
            revision: Some(1),
        }],
    );

    assert_eq!(receipt.source.tap, "homebrew/core");
    assert!(receipt.installed_on_request);
    assert!(!receipt.installed_as_dependency);
    assert!(receipt.poured_from_bottle);
    assert!(receipt.install_time > 0);
    assert_eq!(receipt.runtime_dependencies.len(), 1);
    assert_eq!(receipt.runtime_dependencies[0].full_name, "openssl@3");
}

#[test]
fn test_receipt_as_dependency() {
    let receipt = InstallReceipt::new_bottle("homebrew/core", false, vec![]);

    assert!(!receipt.installed_on_request);
    assert!(receipt.installed_as_dependency);
}

#[test]
fn test_receipt_write_and_read() {
    let tmp = tempdir().unwrap();

    let original = InstallReceipt::new_bottle(
        "homebrew/core",
        true,
        vec![
            RuntimeDependency {
                full_name: "openssl@3".to_string(),
                version: "3.1.0".to_string(),
                revision: None,
            },
            RuntimeDependency {
                full_name: "ca-certificates".to_string(),
                version: "2024.01.01".to_string(),
                revision: Some(0),
            },
        ],
    );

    write_receipt(tmp.path(), &original).unwrap();

    let loaded = read_receipt(tmp.path()).unwrap();
    assert_eq!(loaded.source.tap, original.source.tap);
    assert_eq!(loaded.installed_on_request, original.installed_on_request);
    assert_eq!(loaded.runtime_dependencies.len(), 2);
    assert!(loaded.poured_from_bottle);
}

#[test]
fn test_receipt_compatibility_fields() {
    let mut receipt = InstallReceipt::new_bottle("homebrew/core", true, vec![]);
    receipt.set_source_version("1.2.3_1");
    receipt.set_relocation(&RelocationReport {
        changed_files: vec![PathBuf::from("lib/libfoo.dylib")],
        linkage_files: vec![PathBuf::from("lib/libfoo.dylib")],
    });

    let json = serde_json::to_value(&receipt).unwrap();
    assert_eq!(json["homebrew_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(json["arch"], stout_util::Arch::current().as_bottle());
    assert_eq!(json["source"]["versions"][0], "1.2.3_1");
    assert_eq!(json["changed_files"][0], "lib/libfoo.dylib");
    assert_eq!(json["linkage_files"][0], "lib/libfoo.dylib");
    assert_eq!(json["installed_on_request"], true);
    // Bottle-manifest prefixes are unknown until manifests are fetched.
    assert!(json.get("built_prefix").is_none());
    assert!(json.get("padded_prefix").is_none());
}

#[test]
fn test_receipt_deserializes_receipts_without_new_fields() {
    let json = r#"{
        "homebrew_version": "4.0.0",
        "installed_as_dependency": false,
        "installed_on_request": true,
        "install_time": 1700000000,
        "source": { "tap": "homebrew/core" },
        "poured_from_bottle": true,
        "built_as_bottle": true
    }"#;
    let receipt: InstallReceipt = serde_json::from_str(json).unwrap();
    assert_eq!(receipt.source.tap, "homebrew/core");
    assert!(receipt.changed_files.is_empty());
    assert!(receipt.linkage_files.is_empty());
    assert!(receipt.source.versions.is_empty());
    assert!(receipt.arch.is_empty());
}

#[test]
fn test_receipt_serialization_format() {
    let receipt = InstallReceipt::new_bottle("homebrew/core", true, vec![]);
    let json = serde_json::to_string_pretty(&receipt).unwrap();

    // Verify JSON contains expected fields
    assert!(json.contains("homebrew_version"));
    assert!(json.contains("installed_as_dependency"));
    assert!(json.contains("installed_on_request"));
    assert!(json.contains("install_time"));
    assert!(json.contains("poured_from_bottle"));
    assert!(json.contains("homebrew/core"));
}

#[test]
fn test_receipt_read_nonexistent() {
    let tmp = tempdir().unwrap();
    let result = read_receipt(tmp.path());
    assert!(matches!(result, Err(Error::Io(_))));
}

#[test]
fn test_receipt_read_invalid_json() {
    let tmp = tempdir().unwrap();
    let receipt_path = tmp.path().join("INSTALL_RECEIPT.json");
    std::fs::write(&receipt_path, "not valid json").unwrap();

    let result = read_receipt(tmp.path());
    assert!(matches!(result, Err(Error::Json(_))));
}

// ============================================================================
// RuntimeDependency tests
// ============================================================================

#[test]
fn test_runtime_dependency_serialization() {
    let dep = RuntimeDependency {
        full_name: "zlib".to_string(),
        version: "1.3".to_string(),
        revision: Some(2),
    };

    let json = serde_json::to_string(&dep).unwrap();
    assert!(json.contains("zlib"));
    assert!(json.contains("1.3"));
    assert!(json.contains("revision"));

    let parsed: RuntimeDependency = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.full_name, "zlib");
    assert_eq!(parsed.version, "1.3");
    assert_eq!(parsed.revision, Some(2));
}

#[test]
fn test_runtime_dependency_no_revision() {
    let dep = RuntimeDependency {
        full_name: "zlib".to_string(),
        version: "1.3".to_string(),
        revision: None,
    };

    let json = serde_json::to_string(&dep).unwrap();
    // revision should be skipped when None
    assert!(!json.contains("revision"));
}

// ============================================================================
// remove_package tests
// ============================================================================

#[test]
fn test_remove_package() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");

    // Create a fake installed package
    let pkg_path = cellar.join("wget").join("1.24.5");
    let bin_dir = pkg_path.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::write(bin_dir.join("wget"), "#!/bin/bash").unwrap();

    // Remove it
    remove_package(&cellar, "wget", "1.24.5").unwrap();

    // Verify it's gone
    assert!(!pkg_path.exists());
    // Parent should also be removed since it's empty
    assert!(!cellar.join("wget").exists());
}

#[test]
fn test_remove_package_not_found() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    std::fs::create_dir_all(&cellar).unwrap();

    let result = remove_package(&cellar, "nonexistent", "1.0.0");
    assert!(matches!(result, Err(Error::PackageNotFound(_))));
}

#[test]
fn test_remove_package_keeps_other_versions() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");

    // Create two versions
    let v1_path = cellar.join("wget").join("1.24.4");
    let v2_path = cellar.join("wget").join("1.24.5");
    std::fs::create_dir_all(&v1_path).unwrap();
    std::fs::create_dir_all(&v2_path).unwrap();

    // Remove one version
    remove_package(&cellar, "wget", "1.24.5").unwrap();

    // Other version should still exist
    assert!(v1_path.exists());
    assert!(!v2_path.exists());
    // Parent should still exist since v1 is there
    assert!(cellar.join("wget").exists());
}

// ============================================================================
// link_package / unlink_package tests
// ============================================================================

#[test]
fn test_link_package_creates_symlinks() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    // Create a fake installed package with bin
    let pkg_path = cellar.join("wget").join("1.24.5");
    let bin_dir = pkg_path.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::write(bin_dir.join("wget"), "#!/bin/bash\necho wget").unwrap();

    // Link it
    let result = link_package(&pkg_path, &prefix, false).unwrap();

    // Should have created symlinks
    assert!(!result.linked.is_empty());

    // bin/wget should exist and be a symlink
    let linked_binary = prefix.join("bin").join("wget");
    assert!(linked_binary.symlink_metadata().is_ok());
    assert!(linked_binary
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn test_link_package_creates_opt_link() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let pkg_path = cellar.join("wget").join("1.24.5");
    std::fs::create_dir_all(&pkg_path).unwrap();

    let result = link_package(&pkg_path, &prefix, false).unwrap();

    // opt/wget should exist and be a symlink
    let opt_link = prefix.join("opt").join("wget");
    assert!(opt_link.symlink_metadata().is_ok());
    assert!(opt_link
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());
    // Should include opt in linked list
    assert!(result
        .linked
        .iter()
        .any(|p| p.to_string_lossy().contains("opt")));
}

#[test]
fn test_link_multiple_dirs() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let pkg_path = cellar.join("mypackage").join("1.0.0");

    // Create bin, lib, and include directories
    std::fs::create_dir_all(pkg_path.join("bin")).unwrap();
    std::fs::create_dir_all(pkg_path.join("lib")).unwrap();
    std::fs::create_dir_all(pkg_path.join("include")).unwrap();
    std::fs::write(pkg_path.join("bin").join("mybin"), "binary").unwrap();
    std::fs::write(pkg_path.join("lib").join("libmy.so"), "library").unwrap();
    std::fs::write(pkg_path.join("include").join("my.h"), "header").unwrap();

    let result = link_package(&pkg_path, &prefix, false).unwrap();

    // Should have linked files from all directories (plus opt link)
    assert!(result.linked.len() >= 4);
    assert!(prefix.join("bin").join("mybin").exists());
    assert!(prefix.join("lib").join("libmy.so").exists());
    assert!(prefix.join("include").join("my.h").exists());
}

#[test]
fn test_unlink_package() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let pkg_path = cellar.join("wget").join("1.24.5");
    std::fs::create_dir_all(pkg_path.join("bin")).unwrap();
    std::fs::write(pkg_path.join("bin").join("wget"), "binary").unwrap();

    // Link then unlink
    link_package(&pkg_path, &prefix, false).unwrap();

    let bin_link = prefix.join("bin").join("wget");
    assert!(bin_link.symlink_metadata().is_ok());

    let unlinked = unlink_package(&pkg_path, &prefix).unwrap();
    assert!(!unlinked.is_empty());

    // Symlinks should be gone
    assert!(!bin_link.exists());
    assert!(bin_link.symlink_metadata().is_err());
}

#[test]
fn test_link_skips_existing_non_symlinks() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let pkg_path = cellar.join("wget").join("1.24.5");
    std::fs::create_dir_all(pkg_path.join("bin")).unwrap();
    std::fs::write(pkg_path.join("bin").join("wget"), "binary").unwrap();

    // Create a real file at the target location
    std::fs::create_dir_all(prefix.join("bin")).unwrap();
    std::fs::write(prefix.join("bin").join("wget"), "existing binary").unwrap();

    // Link should succeed but skip the existing file
    let result = link_package(&pkg_path, &prefix, false).unwrap();

    // bin/wget should not be in linked (was skipped) - check for the full path
    let bin_wget = prefix.join("bin").join("wget");
    assert!(!result.linked.contains(&bin_wget));

    // Original file should still have its content
    let content = std::fs::read_to_string(&bin_wget).unwrap();
    assert_eq!(content, "existing binary");
}

#[test]
fn test_link_empty_package() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let pkg_path = cellar.join("empty").join("1.0.0");
    std::fs::create_dir_all(&pkg_path).unwrap();

    // Should succeed but return opt link only
    let result = link_package(&pkg_path, &prefix, false).unwrap();
    assert!(result
        .linked
        .iter()
        .any(|p| p.to_string_lossy().contains("opt")));
}

#[test]
fn test_create_dir_all_force_traverses_existing_symlinked_ancestor() {
    use crate::extract::create_dir_all_force;

    let tmp = tempdir().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir_all(&real).unwrap();
    // Mirrors /var -> /private/var on macOS: a symlinked ancestor that already
    // exists and points at a real directory.
    let link = tmp.path().join("sys");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    create_dir_all_force(&link.join("a/b"), false).unwrap();
    assert!(real.join("a/b").is_dir());
}

#[test]
fn test_create_dir_all_force_rejects_dangling_symlink_ancestor() {
    use crate::extract::create_dir_all_force;

    let tmp = tempdir().unwrap();
    let link = tmp.path().join("dangling");
    std::os::unix::fs::symlink(tmp.path().join("missing"), &link).unwrap();

    assert!(create_dir_all_force(&link.join("a"), false).is_err());
    assert!(create_dir_all_force(&link, false).is_err());
}

#[test]
fn test_link_refuses_to_replace_regular_file_without_overwrite() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let keg = cellar.join("pkg/1.0.0");
    std::fs::create_dir_all(keg.join("etc")).unwrap();
    std::fs::write(keg.join("etc/pkg.conf"), "conf").unwrap();

    // A regular file occupies a path the linker needs as a directory.
    std::fs::create_dir_all(&prefix).unwrap();
    std::fs::write(prefix.join("etc"), "user data").unwrap();

    let err = link_package(&keg, &prefix, false).unwrap_err();
    assert!(
        matches!(err, Error::LinkFailed(_)),
        "unexpected error: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(prefix.join("etc")).unwrap(),
        "user data",
        "a non-forced link must not destroy a regular file"
    );

    // --force is allowed to replace it.
    link_package(&keg, &prefix, true).unwrap();
    assert!(prefix.join("etc").is_dir());
    assert_eq!(
        std::fs::read_to_string(prefix.join("etc/pkg.conf")).unwrap(),
        "conf"
    );
}

#[test]
fn test_link_replaces_stale_package_directory_symlink() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let old_cmake = cellar.join("zstd/1.5.7_1/lib/cmake/zstd");
    std::fs::create_dir_all(&old_cmake).unwrap();
    std::fs::write(old_cmake.join("zstdConfig.cmake"), "old").unwrap();

    let new_cmake = cellar.join("zstd/1.6.0/lib/cmake/zstd");
    std::fs::create_dir_all(&new_cmake).unwrap();
    std::fs::write(new_cmake.join("zstdConfig.cmake"), "new").unwrap();

    // Homebrew links keg directories as symlinks. Upgrading leaves this stale
    // link pointing at the old keg.
    std::fs::create_dir_all(prefix.join("lib/cmake")).unwrap();
    let dir_link = prefix.join("lib/cmake/zstd");
    std::os::unix::fs::symlink("../../../Cellar/zstd/1.5.7_1/lib/cmake/zstd", &dir_link).unwrap();

    let new_install = cellar.join("zstd/1.6.0");
    let result = link_package(&new_install, &prefix, true).unwrap();

    let nested = dir_link.join("zstdConfig.cmake");
    assert!(result.linked.contains(&nested));
    let meta = dir_link.symlink_metadata().unwrap();
    assert!(!meta.file_type().is_symlink());
    assert!(meta.is_dir());
    assert!(nested.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read_to_string(&nested).unwrap(), "new");

    // Linking through the old directory symlink would have written into the
    // old keg; make sure it was left untouched.
    assert_eq!(
        std::fs::read_to_string(old_cmake.join("zstdConfig.cmake")).unwrap(),
        "old"
    );
}

#[test]
fn test_unlink_removes_stale_package_directory_symlink() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let keg = cellar.join("zstd/1.5.7_1");
    let keg_cmake = keg.join("lib/cmake/zstd");
    std::fs::create_dir_all(&keg_cmake).unwrap();
    std::fs::write(keg_cmake.join("zstdConfig.cmake"), "config").unwrap();

    std::fs::create_dir_all(prefix.join("lib/cmake")).unwrap();
    let dir_link = prefix.join("lib/cmake/zstd");
    std::os::unix::fs::symlink("../../../Cellar/zstd/1.5.7_1/lib/cmake/zstd", &dir_link).unwrap();

    let unlinked = unlink_package(&keg, &prefix).unwrap();

    assert!(unlinked.contains(&dir_link));
    assert!(dir_link.symlink_metadata().is_err());
    assert!(keg_cmake.join("zstdConfig.cmake").exists());
}

#[test]
fn test_link_foreign_directory_symlink_requires_overwrite() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let pkg_path = cellar.join("zstd/1.6.0");
    std::fs::create_dir_all(pkg_path.join("lib/cmake/zstd")).unwrap();
    std::fs::write(pkg_path.join("lib/cmake/zstd/zstdConfig.cmake"), "config").unwrap();

    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep"), "keep").unwrap();

    std::fs::create_dir_all(prefix.join("lib/cmake")).unwrap();
    let dir_link = prefix.join("lib/cmake/zstd");
    std::os::unix::fs::symlink(&outside, &dir_link).unwrap();

    assert!(link_package(&pkg_path, &prefix, false).is_err());

    link_package(&pkg_path, &prefix, true).unwrap();
    let meta = dir_link.symlink_metadata().unwrap();
    assert!(!meta.file_type().is_symlink());
    assert!(meta.is_dir());
    assert!(outside.join("keep").exists());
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
fn test_error_display_package_not_found() {
    let err = Error::PackageNotFound("wget/1.0.0".to_string());
    assert_eq!(err.to_string(), "Package not found: wget/1.0.0");
}

#[test]
fn test_error_display_link_failed() {
    let err = Error::LinkFailed("Could not create symlink".to_string());
    assert!(err.to_string().contains("Link failed"));
}

#[test]
fn test_error_display_invalid_bottle() {
    let err = Error::InvalidBottle("Missing version directory".to_string());
    assert!(err.to_string().contains("Invalid bottle"));
}

#[test]
fn test_error_display_archive() {
    let err = Error::Archive("Corrupted tarball".to_string());
    assert!(err.to_string().contains("Archive error"));
}

// ============================================================================
// Adversarial extraction tests
// ============================================================================

#[test]
fn test_extract_rejects_parent_dir_traversal() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let bottle = tmp.path().join("evil.tar.gz");

    let valid = b"#!/bin/sh\n";
    write_bottle(
        &bottle,
        &[
            file_header(b"wget/1.0.0/bin/wget", valid),
            // `..` must never escape the cellar.
            file_header(b"../evil.txt", b"pwned"),
        ],
    );

    let result = extract_bottle(&bottle, &cellar);
    assert!(matches!(result, Err(Error::InvalidBottle(_))));

    // Nothing must be written outside the cellar.
    assert!(!tmp.path().join("evil.txt").exists());
    assert!(!cellar.join("../evil.txt").exists());
    assert!(!tmp.path().join("Cellar").join("evil.txt").exists());
}

#[test]
fn test_extract_rejects_absolute_path() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let bottle = tmp.path().join("abs.tar.gz");

    write_bottle(
        &bottle,
        &[
            file_header(b"wget/1.0.0/bin/wget", b"x"),
            file_header(b"/etc/evil.conf", b"pwned"),
        ],
    );

    let result = extract_bottle(&bottle, &cellar);
    assert!(matches!(result, Err(Error::InvalidBottle(_))));
    assert!(!tmp.path().join("etc").exists());
}

#[test]
fn test_extract_rejects_symlink_escape() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let bottle = tmp.path().join("symlink.tar.gz");

    let escape = raw_header(
        b"wget/1.0.0/escape",
        Some(b"../../../../etc/passwd"),
        tar::EntryType::Symlink,
        0,
    );

    write_bottle(
        &bottle,
        &[file_header(b"wget/1.0.0/bin/wget", b"x"), (escape, b"")],
    );

    let result = extract_bottle(&bottle, &cellar);
    assert!(matches!(result, Err(Error::InvalidBottle(_))));
    assert!(cellar.join("wget/1.0.0/escape").symlink_metadata().is_err());
}

#[test]
fn test_extract_allows_internal_symlink() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let bottle = tmp.path().join("ok.tar.gz");

    let link = raw_header(
        b"wget/1.0.0/lib/libfoo.dylib",
        Some(b"libfoo.1.dylib"),
        tar::EntryType::Symlink,
        0,
    );

    write_bottle(
        &bottle,
        &[
            file_header(b"wget/1.0.0/lib/libfoo.1.dylib", b"dylib"),
            (link, b""),
        ],
    );

    let install_path = extract_bottle(&bottle, &cellar).unwrap();
    let link_path = install_path.join("lib/libfoo.dylib");
    assert!(link_path.symlink_metadata().is_ok());
    assert_eq!(
        std::fs::read_link(&link_path).unwrap(),
        Path::new("libfoo.1.dylib")
    );
}

#[test]
fn test_extract_allows_prefix_symlink() {
    // Homebrew formulas such as `llvm` install "prefix symlinks": a keg symlink
    // that leaves the Cellar but stays inside the Homebrew prefix, e.g.
    // `etc/clang -> ../../../../etc/clang`. This must not be rejected.
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let bottle = tmp.path().join("prefix.tar.gz");

    let link = raw_header(
        b"llvm/1.0.0/etc/clang",
        Some(b"../../../../etc/clang"),
        tar::EntryType::Symlink,
        0,
    );

    write_bottle(
        &bottle,
        &[file_header(b"llvm/1.0.0/bin/clang", b"x"), (link, b"")],
    );

    let install_path = extract_bottle(&bottle, &cellar).unwrap();
    let link_path = install_path.join("etc/clang");
    assert_eq!(
        std::fs::read_link(&link_path).unwrap(),
        Path::new("../../../../etc/clang")
    );
}

#[test]
fn test_extract_rejects_symlinked_keg_root() {
    // The first entry establishes the keg root. If it is a symlink, later
    // entries resolve containment through the attacker's target and can
    // overwrite files in an unrelated installed keg.
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let victim = cellar.join("victim/1.0/bin");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("openssl"), b"REAL").unwrap();

    let bottle = tmp.path().join("evil.tar.gz");
    let root_link = raw_header(
        b"wget/1.0.0",
        Some(b"../../Cellar/victim/1.0"),
        tar::EntryType::Symlink,
        0,
    );
    write_bottle(
        &bottle,
        &[
            (root_link, b"" as &[u8]),
            file_header(b"wget/1.0.0/bin/openssl", b"EVIL"),
        ],
    );

    let result = extract_bottle(&bottle, &cellar);
    assert!(matches!(result, Err(Error::InvalidBottle(_))));
    assert_eq!(std::fs::read(victim.join("openssl")).unwrap(), b"REAL");
    assert!(cellar.join("wget/1.0.0").symlink_metadata().is_err());
}

#[test]
fn test_extract_checked_rejects_mismatched_keg_root() {
    // The archive declares its own keg path. When installing a bottle for
    // `curl`, an archive that publishes `wget/1.0.0` must be rejected rather
    // than replacing the installed wget keg.
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let existing = cellar.join("wget/1.0.0/bin");
    std::fs::create_dir_all(&existing).unwrap();
    std::fs::write(existing.join("wget"), b"OLD").unwrap();

    let bottle = tmp.path().join("curl.tar.gz");
    write_bottle(&bottle, &[file_header(b"wget/1.0.0/bin/wget", b"EVIL")]);

    let result = extract_bottle_pending_checked(&bottle, &cellar, "curl", "1.0.0");
    assert!(matches!(result, Err(Error::InvalidBottle(_))));
    assert_eq!(
        std::fs::read(existing.join("wget")).unwrap(),
        b"OLD",
        "the unrelated keg must not be replaced"
    );
}

#[test]
fn test_extract_checked_accepts_matching_keg_root() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let bottle = tmp.path().join("curl.tar.gz");
    write_bottle(&bottle, &[file_header(b"curl/8.0/bin/curl", b"NEW")]);

    let pending = extract_bottle_pending_checked(&bottle, &cellar, "curl", "8.0").unwrap();
    assert_eq!(
        std::fs::read(pending.path().join("bin/curl")).unwrap(),
        b"NEW"
    );
}

#[test]
fn test_extract_rejects_cross_package_entries() {
    // A bottle must not be able to write into another package's keg (which
    // would then be linked into the prefix).
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let bottle = tmp.path().join("crosstalk.tar.gz");

    write_bottle(
        &bottle,
        &[
            file_header(b"wget/1.0.0/bin/wget", b"x"),
            file_header(b"git/2.0.0/bin/git", b"evil"),
        ],
    );

    let result = extract_bottle(&bottle, &cellar);
    assert!(matches!(result, Err(Error::InvalidBottle(_))));
    assert!(!cellar.join("git/2.0.0/bin/git").exists());
}

#[test]
fn test_relocate_sweeps_orphaned_temp_files() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("prefix");
    let keg = prefix.join("Cellar/foo/1.0");
    let lib = keg.join("lib");
    std::fs::create_dir_all(&lib).unwrap();

    std::fs::write(lib.join("libfoo.so"), b"@@HOMEBREW_PREFIX@@/lib\n").unwrap();
    let orphan = lib.join(".stout-reloc-orphan");
    std::fs::write(&orphan, b"leftover").unwrap();

    relocate_bottle(&keg, &prefix).unwrap();

    assert!(
        !orphan.exists(),
        "orphaned relocation temp file was not removed"
    );
}

#[test]
fn test_relocate_preserves_hardlinks() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("prefix");
    let lib = prefix.join("Cellar/foo/1.0/lib");
    std::fs::create_dir_all(&lib).unwrap();

    let primary = lib.join("libfoo.so");
    std::fs::write(&primary, b"@@HOMEBREW_PREFIX@@/lib\n").unwrap();
    let sibling = lib.join("libfoo.so.1");
    std::fs::hard_link(&primary, &sibling).unwrap();

    let relocated = relocate_bottle(prefix.join("Cellar/foo/1.0"), &prefix).unwrap();
    assert_eq!(relocated.changed_count(), 2);
    assert_eq!(
        relocated.changed_files,
        vec![Path::new("lib/libfoo.so"), Path::new("lib/libfoo.so.1")]
    );
    assert!(relocated.linkage_files.is_empty());

    let expected = format!("{}/lib\n", prefix.display());
    assert_eq!(std::fs::read_to_string(&primary).unwrap(), expected);
    assert_eq!(std::fs::read_to_string(&sibling).unwrap(), expected);
    assert_eq!(
        std::fs::metadata(&primary).unwrap().ino(),
        std::fs::metadata(&sibling).unwrap().ino(),
        "hardlink was not restored"
    );
}

#[test]
fn test_relocate_preserves_executable_bit() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("prefix");
    let keg = prefix.join("Cellar/foo/1.0");
    let bin = keg.join("bin");
    std::fs::create_dir_all(&bin).unwrap();

    let script = bin.join("foo");
    std::fs::write(&script, b"#!/bin/sh\n@@HOMEBREW_PREFIX@@/bin/bar\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    relocate_bottle(&keg, &prefix).unwrap();

    let mode = std::fs::metadata(&script).unwrap().permissions().mode();
    assert_eq!(
        mode & 0o777,
        0o755,
        "atomic_write dropped the executable bit"
    );
}

#[test]
fn test_extract_success_replaces_existing_keg() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let existing = cellar.join("wget/1.0.0/bin");
    std::fs::create_dir_all(&existing).unwrap();
    std::fs::write(existing.join("old"), b"stale").unwrap();

    let bottle = tmp.path().join("new.tar.gz");
    write_bottle(&bottle, &[file_header(b"wget/1.0.0/bin/wget", b"new")]);

    let install_path = extract_bottle(&bottle, &cellar).unwrap();
    assert_eq!(
        std::fs::read(install_path.join("bin/wget")).unwrap(),
        b"new"
    );
    assert!(!install_path.join("bin/old").exists());
    let versions: Vec<_> = std::fs::read_dir(cellar.join("wget"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(versions, vec!["1.0.0".to_string()]);
}

#[test]
fn test_extract_failure_restores_existing_keg() {
    // A failed extraction must not destroy a working keg.
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let existing = cellar.join("wget/1.0.0/bin");
    std::fs::create_dir_all(&existing).unwrap();
    std::fs::write(existing.join("wget"), b"working").unwrap();

    let bottle = tmp.path().join("bad.tar.gz");
    write_bottle(
        &bottle,
        &[
            file_header(b"wget/1.0.0/bin/wget", b"partial"),
            file_header(b"../evil.txt", b"pwned"),
        ],
    );

    let result = extract_bottle(&bottle, &cellar);
    assert!(matches!(result, Err(Error::InvalidBottle(_))));
    assert_eq!(
        std::fs::read(cellar.join("wget/1.0.0/bin/wget")).unwrap(),
        b"working"
    );
    // The backup must not linger as a bogus version.
    let versions: Vec<_> = std::fs::read_dir(cellar.join("wget"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(versions, vec!["1.0.0".to_string()]);
}

#[test]
fn test_extract_accepts_dot_prefix() {
    // Tarballs created with `tar czf ... .` prefix entries with `./`; this
    // must not defeat the keg-root prefix check.
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let bottle = tmp.path().join("dot.tar.gz");

    write_bottle(
        &bottle,
        &[file_header(b"./wget/1.0.0/bin/wget", b"#!/bin/sh\n")],
    );

    let install_path = extract_bottle(&bottle, &cellar).unwrap();
    assert_eq!(install_path, cellar.join("wget/1.0.0"));
    assert!(install_path.join("bin/wget").is_file());
}

#[test]
fn test_extract_rejects_entry_before_keg_root() {
    // A single-component first entry must not be able to remove an unrelated
    // installed keg before the `<name>/<version>` root is established.
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let existing = cellar.join("git/2.0.0/bin");
    std::fs::create_dir_all(&existing).unwrap();
    std::fs::write(existing.join("git"), b"real git").unwrap();

    let bottle = tmp.path().join("unrooted.tar.gz");
    write_bottle(
        &bottle,
        &[
            file_header(b"git", b"evil"),
            file_header(b"wget/1.0.0/bin/wget", b"x"),
        ],
    );

    let result = extract_bottle(&bottle, &cellar);
    assert!(matches!(result, Err(Error::InvalidBottle(_))));
    assert_eq!(
        std::fs::read(cellar.join("git/2.0.0/bin/git")).unwrap(),
        b"real git"
    );
    assert!(!cellar.join("git").is_file());
}

#[test]
fn test_extract_rejects_symlink_chain_escape() {
    // Lexically `bin/out -> esc/../../../etc/passwd` looks like it stays in
    // the prefix, but `esc -> ../../..` makes the OS resolve it outside.
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let bottle = tmp.path().join("chain.tar.gz");

    let esc = raw_header(
        b"wget/1.0.0/bin/esc",
        Some(b"../../.."),
        tar::EntryType::Symlink,
        0,
    );
    let out = raw_header(
        b"wget/1.0.0/bin/out",
        Some(b"esc/../../../etc/passwd"),
        tar::EntryType::Symlink,
        0,
    );

    write_bottle(
        &bottle,
        &[
            file_header(b"wget/1.0.0/bin/wget", b"x"),
            (esc, b""),
            (out, b""),
        ],
    );

    let result = extract_bottle(&bottle, &cellar);
    assert!(matches!(result, Err(Error::InvalidBottle(_))));
    assert!(cellar
        .join("wget/1.0.0/bin/out")
        .symlink_metadata()
        .is_err());
}

#[test]
fn test_unlink_keeps_opt_link_pointing_at_newer_version() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    for version in ["1.0.0", "2.0.0"] {
        let bin = cellar.join("wget").join(version).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("wget"), version).unwrap();
    }

    let old = cellar.join("wget/1.0.0");
    let new = cellar.join("wget/2.0.0");
    link_package(&old, &prefix, true).unwrap();
    link_package(&new, &prefix, true).unwrap();

    // Unlinking the old keg must not remove the opt link that now points at
    // the new version.
    unlink_package(&old, &prefix).unwrap();
    let opt_link = prefix.join("opt/wget");
    let target = std::fs::read_link(&opt_link).unwrap();
    assert!(target.ends_with("Cellar/wget/2.0.0"));
}

#[test]
fn test_extract_rejects_hardlink_escape() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let bottle = tmp.path().join("hardlink.tar.gz");

    let abs = raw_header(
        b"wget/1.0.0/link",
        Some(b"/etc/passwd"),
        tar::EntryType::Link,
        0,
    );
    let parent = raw_header(
        b"wget/1.0.0/link2",
        Some(b"../../../../etc/passwd"),
        tar::EntryType::Link,
        0,
    );

    write_bottle(
        &bottle,
        &[
            file_header(b"wget/1.0.0/bin/wget", b"x"),
            (abs, b""),
            (parent, b""),
        ],
    );

    let result = extract_bottle(&bottle, &cellar);
    assert!(matches!(result, Err(Error::InvalidBottle(_))));
    assert!(cellar.join("wget/1.0.0/link").symlink_metadata().is_err());
}

#[test]
fn test_extract_rejects_symlinked_package_dir() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&cellar).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    // Pre-existing `Cellar/wget` symlink pointing outside the cellar.
    std::os::unix::fs::symlink(&outside, cellar.join("wget")).unwrap();

    let bottle = tmp.path().join("b.tar.gz");
    write_bottle(&bottle, &[file_header(b"wget/1.0.0/bin/wget", b"x")]);

    let result = extract_bottle(&bottle, &cellar);
    assert!(matches!(
        result,
        Err(Error::InvalidName(_) | Error::InvalidBottle(_))
    ));
    assert!(!outside.join("1.0.0").exists());
}

// ============================================================================
// Safe-name validation tests
// ============================================================================

#[test]
fn test_remove_package_rejects_unsafe_name() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    std::fs::create_dir_all(&cellar).unwrap();

    for (name, version) in [("..", "1.0.0"), ("a/b", "1.0.0"), ("wget", "../1.0")] {
        let result = remove_package(&cellar, name, version);
        assert!(
            matches!(result, Err(Error::InvalidName(_))),
            "expected InvalidName for {name}/{version}, got {result:?}"
        );
    }
}

#[test]
fn test_cask_registration_rejects_unsafe_token() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path();

    assert!(crate::cask_scan::register_cask_in_caskroom(prefix, "../evil", "1.0").is_err());
    assert!(crate::cask_scan::register_cask_in_caskroom(prefix, "ok", "../../etc").is_err());
    assert!(crate::cask_scan::unregister_cask_from_caskroom(prefix, "a/b", "1.0").is_err());
    assert!(!tmp.path().join("etc").exists());
}

// ============================================================================
// Per-directory link strategy tests
// ============================================================================

#[test]
fn test_link_copies_frameworks_as_whole_entries() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let keg = cellar.join("foo/1.0");
    std::fs::create_dir_all(keg.join("Frameworks/Foo.framework/Versions/A")).unwrap();
    std::fs::write(keg.join("Frameworks/Foo.framework/Versions/A/Foo"), "bin").unwrap();

    let result = link_package(&keg, &prefix, false).unwrap();

    let framework = prefix.join("Frameworks/Foo.framework");
    assert!(result.linked.contains(&framework));
    assert!(framework
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read_link(&framework).unwrap(),
        Path::new("../../Cellar/foo/1.0/Frameworks/Foo.framework")
    );
    // The framework's internals are reached through the one link, not linked
    // individually.
    assert!(
        !prefix.join("Frameworks/Foo.framework/Versions").exists()
            || framework.join("Versions/A/Foo").exists()
    );

    let unlinked = unlink_package(&keg, &prefix).unwrap();
    assert!(unlinked.contains(&framework));
    assert!(framework.symlink_metadata().is_err());
}

#[test]
fn test_link_skips_bundle_caches_and_info_dir() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let keg = cellar.join("foo/1.0");
    std::fs::create_dir_all(keg.join("share/App.app/Contents")).unwrap();
    std::fs::create_dir_all(keg.join("share/info")).unwrap();
    std::fs::create_dir_all(keg.join("lib")).unwrap();
    std::fs::write(keg.join("share/App.app/Contents/Info.plist"), "plist").unwrap();
    std::fs::write(keg.join("share/.DS_Store"), "junk").unwrap();
    std::fs::write(keg.join("share/info/dir"), "index").unwrap();
    std::fs::write(keg.join("lib/module.pyc"), "bytecode").unwrap();
    std::fs::write(keg.join("lib/libfoo.so"), "lib").unwrap();

    let result = link_package(&keg, &prefix, false).unwrap();

    assert!(!prefix.join("share/App.app").exists());
    assert!(prefix.join("share/.DS_Store").symlink_metadata().is_err());
    assert!(prefix.join("share/info/dir").symlink_metadata().is_err());
    assert!(prefix.join("lib/module.pyc").symlink_metadata().is_err());
    assert!(prefix.join("lib/libfoo.so").exists());
    assert!(!result
        .linked
        .iter()
        .any(|p| p.to_string_lossy().contains(".pyc")));
}

#[test]
fn test_link_skips_cross_keg_symlinks() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let bar = cellar.join("bar/2.0/lib");
    std::fs::create_dir_all(&bar).unwrap();
    std::fs::write(bar.join("libbar.dylib"), "bar").unwrap();

    let keg = cellar.join("foo/1.0/lib");
    std::fs::create_dir_all(&keg).unwrap();
    std::fs::write(keg.join("libfoo.1.dylib"), "foo").unwrap();
    // Within the keg: keep the relative link.
    std::os::unix::fs::symlink("libfoo.1.dylib", keg.join("libfoo.dylib")).unwrap();
    // Across kegs: do not leak another package's Cellar layout into the prefix.
    std::os::unix::fs::symlink(
        "../../../bar/2.0/lib/libbar.dylib",
        keg.join("libbar.dylib"),
    )
    .unwrap();

    link_package(cellar.join("foo/1.0"), &prefix, false).unwrap();

    assert!(prefix.join("lib/libfoo.dylib").symlink_metadata().is_ok());
    assert!(prefix.join("lib/libbar.dylib").symlink_metadata().is_err());
}

#[test]
fn test_link_materializes_shared_directory_symlink() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    // Package `a` was linked the legacy way: one symlink for the whole locale
    // directory.
    let a = cellar.join("a/1.0/share/locale");
    std::fs::create_dir_all(a.join("de/LC_MESSAGES")).unwrap();
    std::fs::write(a.join("de/LC_MESSAGES/a.mo"), "a").unwrap();
    std::fs::create_dir_all(prefix.join("share")).unwrap();
    std::os::unix::fs::symlink(
        "../../Cellar/a/1.0/share/locale",
        prefix.join("share/locale"),
    )
    .unwrap();

    // Package `b` contributes another locale.
    let b = cellar.join("b/1.0/share/locale");
    std::fs::create_dir_all(b.join("fr/LC_MESSAGES")).unwrap();
    std::fs::write(b.join("fr/LC_MESSAGES/b.mo"), "b").unwrap();

    link_package(cellar.join("b/1.0"), &prefix, false).unwrap();

    let locale = prefix.join("share/locale");
    assert!(!locale.symlink_metadata().unwrap().file_type().is_symlink());
    assert!(locale.is_dir());
    // Package `a`'s files survive as links into its keg.
    assert_eq!(
        std::fs::read_to_string(locale.join("de/LC_MESSAGES/a.mo")).unwrap(),
        "a"
    );
    assert_eq!(
        std::fs::read_to_string(locale.join("fr/LC_MESSAGES/b.mo")).unwrap(),
        "b"
    );

    // Removing `b` leaves `a` linked.
    unlink_package(cellar.join("b/1.0"), &prefix).unwrap();
    assert!(locale
        .join("fr/LC_MESSAGES/b.mo")
        .symlink_metadata()
        .is_err());
    assert_eq!(
        std::fs::read_to_string(locale.join("de/LC_MESSAGES/a.mo")).unwrap(),
        "a"
    );
}

#[test]
fn test_link_shared_directory_requires_overwrite_for_foreign_target() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let prefix = tmp.path().join("prefix");

    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep"), "keep").unwrap();

    std::fs::create_dir_all(prefix.join("share")).unwrap();
    std::os::unix::fs::symlink(&outside, prefix.join("share/locale")).unwrap();

    let keg = cellar.join("foo/1.0/share/locale/fr/LC_MESSAGES");
    std::fs::create_dir_all(&keg).unwrap();
    std::fs::write(keg.join("foo.mo"), "foo").unwrap();

    assert!(link_package(cellar.join("foo/1.0"), &prefix, false).is_err());
    assert!(outside.join("keep").exists());
}

// ============================================================================
// Manifest-driven selective relocation
// ============================================================================

#[test]
fn manifest_hints_relocate_only_listed_files() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("prefix");
    let keg = prefix.join("Cellar/foo/1.0");
    std::fs::create_dir_all(keg.join("bin")).unwrap();
    std::fs::create_dir_all(keg.join("lib")).unwrap();
    std::fs::write(keg.join("bin/listed"), b"@@HOMEBREW_PREFIX@@/bin\n").unwrap();
    std::fs::write(keg.join("lib/unlisted"), b"@@HOMEBREW_PREFIX@@/lib\n").unwrap();

    let manifest = stout_fetch::BottleManifest {
        changed_files: vec![PathBuf::from("bin/listed")],
        ..Default::default()
    };
    let report = relocate_bottle_with_manifest(&keg, &prefix, Some(&manifest)).unwrap();

    assert_eq!(report.changed_files, vec![PathBuf::from("bin/listed")]);
    assert!(report.linkage_files.is_empty());
    assert_eq!(
        std::fs::read_to_string(keg.join("bin/listed")).unwrap(),
        format!("{}/bin\n", prefix.display())
    );
    assert_eq!(
        std::fs::read_to_string(keg.join("lib/unlisted")).unwrap(),
        "@@HOMEBREW_PREFIX@@/lib\n",
        "unlisted file must not be read or rewritten"
    );
}

#[test]
fn manifest_skips_relocation_for_matching_prefix() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("prefix");
    let keg = prefix.join("Cellar/foo/1.0");
    std::fs::create_dir_all(&keg).unwrap();
    std::fs::write(keg.join("tool"), b"@@HOMEBREW_PREFIX@@/bin\n").unwrap();

    let manifest = stout_fetch::BottleManifest {
        changed_files: vec![PathBuf::from("tool")],
        built_prefix: Some(prefix.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let report = relocate_bottle_with_manifest(&keg, &prefix, Some(&manifest)).unwrap();

    assert!(report.is_empty());
    assert_eq!(
        std::fs::read_to_string(keg.join("tool")).unwrap(),
        "@@HOMEBREW_PREFIX@@/bin\n"
    );
}

#[test]
fn manifest_referencing_a_missing_file_falls_back_to_full_scan() {
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("prefix");
    let keg = prefix.join("Cellar/foo/1.0");
    std::fs::create_dir_all(keg.join("bin")).unwrap();
    std::fs::write(keg.join("bin/tool"), b"@@HOMEBREW_PREFIX@@/bin\n").unwrap();

    let manifest = stout_fetch::BottleManifest {
        changed_files: vec![PathBuf::from("bin/missing")],
        ..Default::default()
    };
    let report = relocate_bottle_with_manifest(&keg, &prefix, Some(&manifest)).unwrap();

    assert_eq!(report.changed_files, vec![PathBuf::from("bin/tool")]);
}

#[test]
fn manifest_selected_hardlinks_are_preserved() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("prefix");
    let keg = prefix.join("Cellar/foo/1.0");
    std::fs::create_dir_all(keg.join("lib")).unwrap();
    let primary = keg.join("lib/libfoo.so");
    let sibling = keg.join("lib/libfoo.so.1");
    std::fs::write(&primary, b"@@HOMEBREW_PREFIX@@/lib\n").unwrap();
    std::fs::hard_link(&primary, &sibling).unwrap();

    let manifest = stout_fetch::BottleManifest {
        changed_files: vec![
            PathBuf::from("lib/libfoo.so"),
            PathBuf::from("lib/libfoo.so.1"),
        ],
        ..Default::default()
    };
    let report = relocate_bottle_with_manifest(&keg, &prefix, Some(&manifest)).unwrap();
    assert_eq!(report.changed_count(), 2);
    assert_eq!(
        std::fs::metadata(&primary).unwrap().ino(),
        std::fs::metadata(&sibling).unwrap().ino()
    );
}

#[test]
fn receipt_records_manifest_prefixes() {
    let manifest = stout_fetch::BottleManifest {
        built_prefix: Some("/opt/homebrew".to_string()),
        padded_prefix: Some("/opt/homebrew".to_string()),
        ..Default::default()
    };
    let mut receipt = InstallReceipt::new_bottle("homebrew/core", true, vec![]);
    receipt.set_manifest(&manifest);
    let json = serde_json::to_value(&receipt).unwrap();
    assert_eq!(json["built_prefix"], "/opt/homebrew");
    assert_eq!(json["padded_prefix"], "/opt/homebrew");
}

// ============================================================================
// Crash-safe staging
// ============================================================================

#[test]
fn staging_partial_keg_is_not_scanned_as_installed() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let partial = cellar.join(".stout-stage-999999-0/wget/1.0.0/bin");
    std::fs::create_dir_all(&partial).unwrap();
    std::fs::write(partial.join("wget"), b"partial").unwrap();

    let packages = crate::cellar::scan_cellar(&cellar).unwrap();
    assert!(packages.is_empty(), "staging must not look installed");
}

#[test]
fn sweep_removes_foreign_staging_and_backups_but_keeps_current() {
    let current = std::process::id();
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");

    let stale_stage = cellar.join(".stout-stage-999999-0/wget/1.0.0");
    std::fs::create_dir_all(&stale_stage).unwrap();
    std::fs::write(stale_stage.join("partial"), b"x").unwrap();

    let stale_backup = cellar.join("wget/.1.0.0.stout-old-999999-0/bin");
    std::fs::create_dir_all(&stale_backup).unwrap();
    std::fs::write(stale_backup.join("old"), b"x").unwrap();

    let live_stage = cellar.join(format!(".stout-stage-{current}-0/wget/1.0.0"));
    std::fs::create_dir_all(&live_stage).unwrap();
    std::fs::write(live_stage.join("in-progress"), b"x").unwrap();

    sweep_stale_extractions(&cellar).unwrap();

    assert!(!cellar.join(".stout-stage-999999-0").exists());
    assert!(!cellar.join("wget/.1.0.0.stout-old-999999-0").exists());
    assert!(live_stage.exists(), "current process staging must survive");
}

#[test]
fn failed_extraction_leaves_no_staging_directory() {
    let tmp = tempdir().unwrap();
    let cellar = tmp.path().join("Cellar");
    let bottle = tmp.path().join("broken.tar.gz");
    std::fs::write(&bottle, b"not a gzip stream").unwrap();

    assert!(extract_bottle(&bottle, &cellar).is_err());

    let leftovers: Vec<_> = std::fs::read_dir(&cellar)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with(".stout-stage-"))
                .collect()
        })
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "staging directory was not cleaned up");
}
