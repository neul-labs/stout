//! Bottle extraction

use crate::error::{Error, Result};
use flate2::read::GzDecoder;
use memchr::memmem;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use stout_util::extract::{
    extract_tar, reject_symlinked_ancestor, remove_existing, ExtractError, ExtractHook,
    ExtractLimits, ExtractOptions,
};
use stout_util::path::ensure_within_root;
#[cfg(target_os = "macos")]
use stout_util::tool_command;
use stout_util::trusted_tool_path;
use tracing::{debug, info, warn};

pub use stout_state::is_safe_component;

/// Maximum total decompressed size of a bottle archive. Bounds gzip bombs so a
/// malicious (or corrupt) bottle cannot fill the disk.
const MAX_EXTRACTED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Maximum number of entries accepted from a bottle archive.
const MAX_ARCHIVE_ENTRIES: usize = 100_000;

/// Largest file rewritten in memory while relocating placeholders.
///
/// Relocation reads the whole file and `replace_bytes` makes a second copy.
/// A marker planted in an otherwise huge file would otherwise let a bottle
/// force multi-gigabyte allocations per rayon worker.
const MAX_RELOCATE_IN_MEMORY_BYTES: u64 = 64 * 1024 * 1024;

/// The directory a bottle symlink is allowed to resolve within.
///
/// Homebrew bottles legitimately contain symlinks that leave the Cellar but stay
/// inside the Homebrew prefix — for example the `llvm` formula runs
/// `(prefix/"etc").install_symlink etc/"clang"`, producing a keg symlink
/// `etc/clang -> ../../../../etc/clang` that resolves to `<prefix>/etc/clang`.
/// Homebrew itself accepts these "prefix symlinks", so a bottle must not be
/// rejected just because the target is not under the Cellar.
///
/// The Cellar is always `<prefix>/Cellar`, so the prefix is its parent. Fall
/// back to the Cellar when there is no usable parent (e.g. a relative path), so
/// the check stays strict rather than silently widening.
fn allowed_symlink_root(cellar: &Path) -> PathBuf {
    match cellar.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => cellar.to_path_buf(),
    }
}

/// Roll back a keg if extraction fails.
///
/// An existing keg is renamed aside before extraction and restored if anything
/// goes wrong, so a corrupt or hostile bottle cannot destroy a working install
/// or leave a half-populated keg that `scan_cellar` would report as installed.
#[derive(Debug)]
struct ExtractionRollback {
    dest: Option<PathBuf>,
    backup: Option<PathBuf>,
    committed: bool,
}

impl Drop for ExtractionRollback {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let Some(dest) = &self.dest else {
            return;
        };
        if let Err(e) = remove_existing(dest) {
            warn!("Failed to remove partial keg {}: {}", dest.display(), e);
        }
        if let Some(backup) = &self.backup {
            if let Err(e) = std::fs::rename(backup, dest) {
                warn!(
                    "Failed to restore previous keg {} -> {}: {}",
                    backup.display(),
                    dest.display(),
                    e
                );
            }
        }
    }
}

/// An extracted bottle whose commit has not been finalised.
///
/// Dropping this without calling [`PendingBottle::commit`] removes the new keg
/// and restores the previous keg that extraction replaced. This lets a batch
/// installer roll back an entire set of extractions (including upgrades) if a
/// later step, such as linking, fails.
#[derive(Debug)]
pub struct PendingBottle {
    path: PathBuf,
    rollback: ExtractionRollback,
    relocation: RelocationReport,
}

impl PendingBottle {
    /// Path to the extracted keg (`<cellar>/<name>/<version>`).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Relocation report for this keg (empty until [`relocate_bottle`] runs).
    pub fn relocation(&self) -> &RelocationReport {
        &self.relocation
    }

    /// Record the relocation report for this keg.
    pub fn set_relocation(&mut self, relocation: RelocationReport) {
        self.relocation = relocation;
    }

    /// Keep the new keg and discard the previous version's backup.
    pub fn commit(mut self) {
        self.rollback.committed = true;
        if let Some(backup) = self.rollback.backup.take() {
            if let Err(e) = remove_existing(&backup) {
                warn!(
                    "Failed to remove old keg backup {}: {}",
                    backup.display(),
                    e
                );
            }
        }
    }
}

/// Extract a bottle tarball to the Cellar
///
/// Bottles are tarballs with structure: `<name>/<version>/...`
/// We extract to: `<cellar>/<name>/<version>/...`
pub fn extract_bottle(bottle_path: impl AsRef<Path>, cellar: impl AsRef<Path>) -> Result<PathBuf> {
    let pending = extract_bottle_pending(bottle_path, cellar)?;
    let path = pending.path.clone();
    pending.commit();
    Ok(path)
}

/// Extract a bottle and return a [`PendingBottle`] that rolls back the keg
/// (and restores any replaced version) unless committed.
pub fn extract_bottle_pending(
    bottle_path: impl AsRef<Path>,
    cellar: impl AsRef<Path>,
) -> Result<PendingBottle> {
    extract_bottle_pending_impl(bottle_path.as_ref(), cellar.as_ref(), None)
}

/// Like [`extract_bottle_pending`], but require the bottle's keg root to be
/// `<expected_name>/<expected_version>`.
///
/// The archive itself declares the keg path, so without this check an archive
/// served for one package can replace an unrelated installed keg. Callers that
/// know which package they requested should use this variant.
pub fn extract_bottle_pending_checked(
    bottle_path: impl AsRef<Path>,
    cellar: impl AsRef<Path>,
    expected_name: &str,
    expected_version: &str,
) -> Result<PendingBottle> {
    extract_bottle_pending_impl(
        bottle_path.as_ref(),
        cellar.as_ref(),
        Some((expected_name, expected_version)),
    )
}

fn extract_bottle_pending_impl(
    bottle_path: &Path,
    cellar: &Path,
    expected: Option<(&str, &str)>,
) -> Result<PendingBottle> {
    debug!(
        "Extracting {} to {}",
        bottle_path.display(),
        cellar.display()
    );

    // Remove leftovers from an interrupted previous run before staging a new
    // extraction. Entries owned by this process are skipped so parallel
    // extractions in the same invocation never delete each other's work.
    sweep_stale_extractions(cellar)?;

    let staging = StagingDir::create(cellar)?;
    let file = File::open(bottle_path)?;
    let decoder = GzDecoder::new(file);
    // Symlinks may point outside the Cellar but must stay within the prefix.
    let symlink_root = allowed_symlink_root(cellar);
    let options = ExtractOptions::new(ExtractLimits::new(MAX_ARCHIVE_ENTRIES, MAX_EXTRACTED_BYTES))
        .with_symlink_root(&symlink_root);

    let mut hook = BottleHook {
        root: staging.path(),
        cellar,
        expected,
        install_path: None,
        install_rel: None,
    };

    extract_tar(decoder, staging.path(), &options, &mut hook)?;

    let staged_keg = hook.install_path.take().ok_or_else(|| {
        Error::InvalidBottle("Could not determine install path from bottle".to_string())
    })?;
    let install_rel = hook.install_rel.take().ok_or_else(|| {
        Error::InvalidBottle("Could not determine keg path from bottle".to_string())
    })?;

    // Belt and braces: whatever the archive did, the keg root we are about to
    // commit must be a real directory inside the staging area, never a symlink.
    match staged_keg.symlink_metadata() {
        Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {}
        _ => {
            return Err(Error::InvalidBottle(format!(
                "bottle did not produce a real keg directory at {}",
                staged_keg.display()
            )))
        }
    }

    // A completion marker proves the extraction finished before the keg is
    // moved into the Cellar. A crash before this point leaves only a staging
    // directory, which the next run sweeps.
    write_completion_marker(staging.path(), &install_rel)?;

    let dest = cellar.join(&install_rel);
    let pkg_name = install_rel
        .components()
        .next()
        .and_then(|c| match c {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .ok_or_else(|| Error::InvalidBottle("invalid keg path".to_string()))?;
    let version = install_rel
        .components()
        .nth(1)
        .and_then(|c| match c {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .ok_or_else(|| Error::InvalidBottle("invalid keg version".to_string()))?;

    // Re-check the final location: the staging tree had no symlinked
    // ancestors, but the Cellar is shared with previous installs.
    reject_symlinked_ancestor(cellar, &[&pkg_name, &version])
        .map_err(|e| Error::InvalidBottle(e.to_string()))?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut rollback = ExtractionRollback {
        dest: None,
        backup: None,
        committed: false,
    };

    // Move an existing keg aside (restored on failure) instead of deleting it
    // before the new keg is in place.
    if dest.symlink_metadata().is_ok() {
        let backup = dest.parent().unwrap_or(cellar).join(format!(
            ".{}.stout-old-{}-{}",
            version,
            std::process::id(),
            next_extraction_id()
        ));
        remove_existing(&backup)?;
        debug!(
            "Moving existing keg aside: {} -> {}",
            dest.display(),
            backup.display()
        );
        fs::rename(&dest, &backup)?;
        rollback.backup = Some(backup);
    }
    rollback.dest = Some(dest.clone());

    // Staging lives inside the Cellar, so this rename is atomic and cannot
    // cross a filesystem boundary.
    fs::rename(&staged_keg, &dest).map_err(|e| {
        Error::Other(format!(
            "failed to move completed keg {} into {}: {}",
            staged_keg.display(),
            dest.display(),
            e
        ))
    })?;

    // The staging directory (completion marker and now-empty name directory)
    // is removed when `staging` drops.
    info!("Extracted to {}", dest.display());
    Ok(PendingBottle {
        path: dest,
        rollback,
        relocation: RelocationReport::default(),
    })
}

/// Prefix for in-Cellar extraction staging directories.
const STAGING_PREFIX: &str = ".stout-stage-";
/// Marker written into a staging directory once extraction has completed.
const STAGING_MARKER: &str = ".stout-complete";
/// Infix of a previous keg moved aside while a new one is staged.
const OLD_KEG_MARKER: &str = ".stout-old-";

static EXTRACTION_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_extraction_id() -> u64 {
    EXTRACTION_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// A staging directory that is removed on drop unless disarmed.
struct StagingDir {
    path: PathBuf,
}

impl StagingDir {
    fn create(cellar: &Path) -> Result<Self> {
        fs::create_dir_all(cellar)?;
        let path = cellar.join(format!(
            "{STAGING_PREFIX}{}-{}",
            std::process::id(),
            next_extraction_id()
        ));
        fs::create_dir(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        match fs::remove_dir_all(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(
                "Failed to remove staging directory {}: {}",
                self.path.display(),
                e
            ),
        }
    }
}

fn write_completion_marker(staging: &Path, install_rel: &Path) -> Result<()> {
    let marker = staging.join(STAGING_MARKER);
    let expected = install_rel.to_string_lossy();
    let mut file = File::create(&marker)?;
    file.write_all(expected.as_bytes())?;
    file.sync_all()?;
    let recorded = fs::read_to_string(&marker)?;
    if recorded != expected {
        return Err(Error::InvalidBottle(
            "completion marker did not match the extracted keg".to_string(),
        ));
    }
    Ok(())
}

fn pid_from_artifact(name: &str, marker: &str) -> Option<u32> {
    let (_, suffix) = name.split_once(marker)?;
    suffix.split('-').next()?.parse().ok()
}

/// Remove staging directories and moved-aside kegs left by an interrupted run.
///
/// Artifacts owned by the current process are kept: during a parallel install
/// this process legitimately has several staging directories and backups open.
/// A crash leaves a fresh process, so its pid never matches the stale names.
pub fn sweep_stale_extractions(cellar: &Path) -> Result<()> {
    let current_pid = std::process::id();
    let entries = match fs::read_dir(cellar) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                warn!("Skipping unreadable Cellar entry: {}", e);
                continue;
            }
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();

        if name.starts_with(STAGING_PREFIX) {
            if pid_from_artifact(&name, STAGING_PREFIX) == Some(current_pid) {
                continue;
            }
            debug!("Removing stale extraction staging {}", path.display());
            remove_existing(&path)?;
            continue;
        }

        if name.starts_with('.') || !path.is_dir() {
            continue;
        }

        // Backups live beside the keg inside the package directory.
        let children = match fs::read_dir(&path) {
            Ok(children) => children,
            Err(e) => {
                warn!(
                    "Skipping unreadable package directory {}: {}",
                    path.display(),
                    e
                );
                continue;
            }
        };
        for child in children {
            let child = match child {
                Ok(child) => child,
                Err(e) => {
                    warn!("Skipping unreadable Cellar entry: {}", e);
                    continue;
                }
            };
            let child_name = child.file_name().to_string_lossy().into_owned();
            if !child_name.contains(OLD_KEG_MARKER) {
                continue;
            }
            if pid_from_artifact(&child_name, OLD_KEG_MARKER) == Some(current_pid) {
                continue;
            }
            debug!("Removing stale keg backup {}", child.path().display());
            remove_existing(&child.path())?;
        }
    }
    Ok(())
}

/// Bottle-specific validation: establishes the `<name>/<version>` keg root and
/// rejects entries outside it. The keg is built in a staging directory, so an
/// interrupted extraction never produces something `scan_cellar` would treat
/// as an installed package.
struct BottleHook<'a> {
    root: &'a Path,
    cellar: &'a Path,
    expected: Option<(&'a str, &'a str)>,
    install_path: Option<PathBuf>,
    install_rel: Option<PathBuf>,
}

impl ExtractHook for BottleHook<'_> {
    fn on_entry<R: Read>(
        &mut self,
        entry: &mut tar::Entry<'_, R>,
        rel: &Path,
    ) -> std::result::Result<(), ExtractError> {
        if self.install_path.is_none() {
            let normals: Vec<&std::ffi::OsStr> = rel
                .components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s),
                    _ => None,
                })
                .collect();

            if normals.len() < 2 {
                return Err(ExtractError::Invalid(format!(
                    "bottle entry '{}' is not inside a <name>/<version> keg",
                    rel.display()
                )));
            }

            let pkg_name = normals[0].to_string_lossy();
            let version = normals[1].to_string_lossy();
            if !is_safe_component(&pkg_name) || !is_safe_component(&version) {
                return Err(ExtractError::Invalid(format!(
                    "unsafe package name/version in bottle: {}/{}",
                    pkg_name, version
                )));
            }

            if let Some((expected_name, expected_version)) = self.expected {
                if pkg_name.as_ref() != expected_name || version.as_ref() != expected_version {
                    return Err(ExtractError::Invalid(format!(
                        "bottle keg is {}/{}, expected {}/{}",
                        pkg_name, version, expected_name, expected_version
                    )));
                }
            }

            let rel_root = PathBuf::from(&*pkg_name).join(&*version);
            // Never extract through a symlinked `name`/`version` path.
            reject_symlinked_ancestor(self.root, &[&pkg_name, &version])?;

            self.install_rel = Some(rel_root.clone());
            self.install_path = Some(self.root.join(rel_root));
        }

        // Every entry must live inside the keg root established by the first
        // entry. Without this, a bottle could publish `wget/1.0/...` and then
        // smuggle `git/2.0/bin/git` into another installed package.
        let rel_root = self.install_rel.as_ref().expect("keg root set above");
        if !rel.starts_with(rel_root) {
            return Err(ExtractError::Invalid(format!(
                "bottle entry '{}' is outside '{}'",
                rel.display(),
                rel_root.display()
            )));
        }

        let dest = self.root.join(rel);
        let root = self.install_path.as_ref().expect("keg root set above");

        // Reject writes that would traverse a symlink out of the keg. This is
        // checked at extraction time because later entries can create the
        // symlink that an earlier lexical check would have missed.
        ensure_within_root(root, &dest).map_err(|e| ExtractError::UnsafePath(e.to_string()))?;

        // The keg root itself must be a real directory. If it is a symlink,
        // every later containment check resolves through it and the
        // attacker-chosen target becomes the trusted root.
        if rel_root.as_path() == rel && entry.header().entry_type() == tar::EntryType::Symlink {
            return Err(ExtractError::Invalid(
                "bottle keg root must not be a symlink".to_string(),
            ));
        }

        // Relative symlink targets are validated by the shared extractor
        // against the staging tree, which sits one level deeper than the final
        // keg. Re-validate against the final Cellar location so a link that is
        // safe in staging cannot escape after the atomic move.
        if entry.header().entry_type() == tar::EntryType::Symlink {
            let target = entry.link_name()?.unwrap_or_default().into_owned();
            let final_dest = self.cellar.join(rel);
            let resolved = if target.is_absolute() {
                target
            } else {
                final_dest.parent().unwrap_or(self.cellar).join(&target)
            };
            ensure_within_root(allowed_symlink_root(self.cellar).as_path(), &resolved)
                .map_err(|e| ExtractError::UnsafePath(e.to_string()))?;
        }

        Ok(())
    }

    fn on_hardlink(&mut self, link: &Path, target: &Path) -> std::result::Result<(), ExtractError> {
        if let Some(root) = &self.install_path {
            ensure_within_root(root, link).map_err(|e| ExtractError::UnsafePath(e.to_string()))?;
            ensure_within_root(root, target)
                .map_err(|e| ExtractError::UnsafePath(e.to_string()))?;
        }
        Ok(())
    }
}

/// Homebrew placeholder byte patterns used in bottle binaries and text files.
const HOMEBREW_MARKER: &[u8] = b"@@HOMEBREW_";
/// Check if a file is an ELF binary
fn is_elf_binary(path: &Path) -> bool {
    if let Ok(mut file) = File::open(path) {
        let mut magic = [0u8; 4];
        if file.read_exact(&mut magic).is_ok() {
            // ELF magic number: 0x7f 'E' 'L' 'F'
            return magic == [0x7f, b'E', b'L', b'F'];
        }
    }
    false
}

/// Check if a file is a Mach-O binary (macOS executable, dylib, or bundle)
fn is_macho_binary(path: &Path) -> bool {
    if let Ok(mut file) = File::open(path) {
        let mut magic = [0u8; 4];
        if file.read_exact(&mut magic).is_ok() {
            // Mach-O magic numbers (both endianness variants):
            // 0xfeedface / 0xcefaedfe — Mach-O 32-bit
            // 0xfeedfacf / 0xcffaedfe — Mach-O 64-bit
            // 0xcafebabe / 0xbebafeca — FAT / universal binary
            return matches!(
                magic,
                [0xfe, 0xed, 0xfa, 0xce]
                    | [0xce, 0xfa, 0xed, 0xfe]
                    | [0xfe, 0xed, 0xfa, 0xcf]
                    | [0xcf, 0xfa, 0xed, 0xfe]
                    | [0xca, 0xfe, 0xba, 0xbe]
                    | [0xbe, 0xba, 0xfe, 0xca]
            );
        }
    }
    false
}
/// Relocate ELF binary using patchelf
fn relocate_elf_binary(path: &Path, prefix: &str) -> Result<bool> {
    // Resolve patchelf from trusted locations only; refuse to fall back to a
    // PATH-discovered binary inside a stout prefix.
    let Some(patchelf) = trusted_tool_path("patchelf") else {
        warn!(
            "patchelf not found - ELF binaries may not work correctly. \
             Install patchelf for proper binary relocation."
        );
        return Ok(false);
    };

    // Read current interpreter
    let output = std::process::Command::new(&patchelf)
        .arg("--print-interpreter")
        .arg(path)
        .output();

    let interp = match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => return Ok(false), // Not a dynamically linked executable
    };

    // Check if interpreter contains a placeholder
    if !interp.contains("@@HOMEBREW") && !interp.contains("linuxbrew") {
        return Ok(false);
    }

    // Compute new interpreter path
    let new_interp = if interp.contains("@@HOMEBREW_PREFIX@@") {
        interp.replace("@@HOMEBREW_PREFIX@@", prefix)
    } else if interp.contains("/home/linuxbrew/.linuxbrew") {
        interp.replace("/home/linuxbrew/.linuxbrew", prefix)
    } else {
        return Ok(false);
    };

    // Check if the new interpreter exists, if not use system ld
    let final_interp = if Path::new(&new_interp).exists() {
        new_interp
    } else {
        // Fall back to system dynamic linker
        let system_ld = find_system_ld();
        if let Some(ld) = system_ld {
            debug!("Using system linker {} instead of {}", ld, new_interp);
            ld
        } else {
            warn!("Cannot find suitable dynamic linker for {}", path.display());
            return Ok(false);
        }
    };

    // Set the new interpreter
    let result = std::process::Command::new(&patchelf)
        .arg("--set-interpreter")
        .arg(&final_interp)
        .arg(path)
        .output();

    match result {
        Ok(o) if o.status.success() => {
            debug!(
                "Patched ELF interpreter: {} -> {}",
                path.display(),
                final_interp
            );
            Ok(true)
        }
        Ok(o) => {
            warn!(
                "patchelf failed for {}: {}",
                path.display(),
                String::from_utf8_lossy(&o.stderr)
            );
            Ok(false)
        }
        Err(e) => {
            warn!("patchelf error for {}: {}", path.display(), e);
            Ok(false)
        }
    }
}

/// Find the system dynamic linker
fn find_system_ld() -> Option<String> {
    let candidates = [
        "/lib64/ld-linux-x86-64.so.2",
        "/lib/ld-linux-x86-64.so.2",
        "/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
        "/lib/ld-linux-aarch64.so.1",
        "/lib/aarch64-linux-gnu/ld-linux-aarch64.so.1",
    ];

    for candidate in candidates {
        if Path::new(candidate).exists() {
            return Some(candidate.to_string());
        }
    }
    None
}

/// File extensions that are compressed or non-textual archives — these never
/// contain Homebrew placeholders and can be safely skipped during scanning.
const SCAN_SKIP_EXTENSIONS: &[&str] = &[
    "gz", "bz2", "xz", "zst", "zip", "tar", "png", "jpg", "jpeg", "gif", "ico", "bmp", "tiff",
    "webp", "ttf", "otf", "woff", "woff2", "pyc", "pyo", "class", "jar", "db", "sqlite", "wasm",
];
/// Files touched by [`relocate_bottle`].
///
/// Paths are relative to the keg root, so they can be written into
/// `INSTALL_RECEIPT.json` (and compared across machines) directly.
#[derive(Debug, Default, Clone)]
pub struct RelocationReport {
    /// Files whose contents were rewritten (text placeholders and ELF/Mach-O
    /// embedded strings).
    pub changed_files: Vec<PathBuf>,
    /// Mach-O files whose load commands were rewritten.
    pub linkage_files: Vec<PathBuf>,
}

impl RelocationReport {
    /// Number of files whose contents changed.
    pub fn changed_count(&self) -> usize {
        self.changed_files.len()
    }

    /// Whether relocation touched anything at all.
    pub fn is_empty(&self) -> bool {
        self.changed_files.is_empty() && self.linkage_files.is_empty()
    }
}

/// Relocate Homebrew placeholders in the extracted bottle.
///
/// Replaces @@HOMEBREW_PREFIX@@ and similar placeholders with actual paths.
/// Returns the relative paths that were changed so the caller can record them
/// in the install receipt.
pub fn relocate_bottle(
    install_path: impl AsRef<Path>,
    prefix: impl AsRef<Path>,
) -> Result<RelocationReport> {
    relocate_bottle_with_manifest(install_path, prefix, None)
}

/// Relocate a bottle using optional manifest hints.
///
/// When the manifest records that the bottle was built for `prefix` (or marks
/// relocation as unnecessary), no file is read. When it lists the files that
/// embed the build prefix, only those files are relocated; anything unexpected
/// falls back to the full-keg scan so correctness never depends on the hint.
pub fn relocate_bottle_with_manifest(
    install_path: impl AsRef<Path>,
    prefix: impl AsRef<Path>,
    manifest: Option<&stout_fetch::BottleManifest>,
) -> Result<RelocationReport> {
    let install_path = install_path.as_ref();
    let prefix = prefix.as_ref();
    let prefix_str = prefix.to_string_lossy();

    if let Some(manifest) = manifest {
        if manifest.relocation_unnecessary(&prefix_str) {
            debug!(
                "Skipping relocation for {}: bottle was built for {}",
                install_path.display(),
                prefix_str
            );
            return Ok(RelocationReport::default());
        }
        if manifest.has_relocation_hints() {
            return relocate_selected(install_path, prefix, manifest);
        }
    }

    relocate_full(install_path, prefix)
}

/// Full-keg relocation used when no usable manifest is available.
fn relocate_full(install_path: &Path, prefix: &Path) -> Result<RelocationReport> {
    let cellar = prefix.join("Cellar");

    let prefix_str = prefix.to_string_lossy();
    let cellar_str = cellar.to_string_lossy();

    // Walk all files, then process in parallel
    let files = walkdir(install_path)?;

    // Clean up orphaned relocation temp files from interrupted runs. Keep the
    // old suffix check too: earlier releases never produced it, but a stale
    // file from a future/manual tool should still be swept up.
    for path in &files {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.starts_with(RELOC_TEMP_PREFIX) || name.ends_with(".stout-reloc") {
                let _ = fs::remove_file(path);
            }
        }
    }

    // Group files by inode. Bottles may contain hardlinks (e.g.
    // `libfoo.so` + `libfoo.so.1`); rewriting each name independently races on
    // the shared inode, and an atomic rename would leave the sibling pointing
    // at the old, still-placeholder bytes. Process one representative per
    // inode, then restore sibling links if the inode changed.
    let mut groups: HashMap<(u64, u64), Vec<PathBuf>> = HashMap::new();
    for path in files {
        if let Ok(metadata) = fs::symlink_metadata(&path) {
            if metadata.is_file() {
                groups
                    .entry((metadata.dev(), metadata.ino()))
                    .or_default()
                    .push(path);
            }
        }
    }
    let groups: Vec<Vec<PathBuf>> = groups.into_values().collect();

    // Each entry is the set of names sharing an inode that changed, and whether
    // the change came from Mach-O load-command rewriting.
    let reports = groups
        .par_iter()
        .map(|group| -> Result<Option<(Vec<PathBuf>, bool)>> {
            let Some(primary) = group.first() else {
                return Ok(None);
            };

            // Relocation failures must abort the install: a partially-relocated
            // keg cannot be committed as a success.
            let is_macho = is_macho_binary(primary);
            let modified = if is_elf_binary(primary) {
                relocate_elf_binary(primary, &prefix_str)?
            } else if is_macho {
                #[cfg(target_os = "macos")]
                {
                    relocate_macho_binary(primary, &prefix_str, &cellar_str)?
                }
                #[cfg(not(target_os = "macos"))]
                {
                    false
                }
            } else {
                relocate_file(primary, &prefix_str, &cellar_str)?
            };

            // If the representative's inode changed (atomic write,
            // install_name_tool, codesign), the siblings still reference the
            // old bytes. Recreate them as hardlinks to the relocated file.
            for sibling in &group[1..] {
                let same_inode = match (fs::metadata(primary), fs::metadata(sibling)) {
                    (Ok(a), Ok(b)) => a.ino() == b.ino(),
                    _ => false,
                };
                if same_inode {
                    continue;
                }
                match fs::remove_file(sibling).and_then(|_| fs::hard_link(primary, sibling)) {
                    Ok(()) => debug!(
                        "Restored hardlink {} -> {}",
                        sibling.display(),
                        primary.display()
                    ),
                    Err(e) => warn!(
                        "Failed to restore hardlink {} -> {}: {}",
                        sibling.display(),
                        primary.display(),
                        e
                    ),
                }
            }

            Ok(modified.then(|| (group.clone(), is_macho)))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut report = RelocationReport::default();
    for (paths, is_macho) in reports.into_iter().flatten() {
        for path in paths {
            let relative = path
                .strip_prefix(install_path)
                .unwrap_or(path.as_path())
                .to_path_buf();
            report.changed_files.push(relative.clone());
            if is_macho {
                report.linkage_files.push(relative);
            }
        }
    }
    report.changed_files.sort();
    report.changed_files.dedup();
    report.linkage_files.sort();
    report.linkage_files.dedup();

    if !report.changed_files.is_empty() {
        debug!("Relocated {} files", report.changed_files.len());
    }

    Ok(report)
}

/// Relocate only the files named by a bottle manifest.
///
/// A referenced file that is missing from the keg means the manifest does not
/// describe this archive; the caller falls back to the full scan instead of
/// leaving files unrelocated.
fn relocate_selected(
    install_path: &Path,
    prefix: &Path,
    manifest: &stout_fetch::BottleManifest,
) -> Result<RelocationReport> {
    let cellar = prefix.join("Cellar");
    let prefix_str = prefix.to_string_lossy();
    let cellar_str = cellar.to_string_lossy();

    struct SelectedFile {
        full: PathBuf,
        rel: PathBuf,
        linkage: bool,
        dev: u64,
        ino: u64,
    }

    let linkage: HashSet<&Path> = manifest
        .linkage_files
        .iter()
        .map(PathBuf::as_path)
        .collect();
    let mut seen: HashSet<&Path> = HashSet::new();
    let mut files: Vec<SelectedFile> = Vec::new();
    let mut missing = false;

    for (rel, listed_as_linkage) in manifest
        .changed_files
        .iter()
        .map(|path| (path, false))
        .chain(manifest.linkage_files.iter().map(|path| (path, true)))
    {
        if !seen.insert(rel.as_path()) {
            continue;
        }
        // A file listed in both collections needs load-command relocation.
        let is_linkage = listed_as_linkage || linkage.contains(rel.as_path());
        let requested = install_path.join(rel);
        let full = ensure_within_root(install_path, &requested).map_err(|e| {
            Error::InvalidBottle(format!(
                "bottle manifest path '{}' escapes the keg: {}",
                rel.display(),
                e
            ))
        })?;
        let metadata = match fs::symlink_metadata(&full) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => {
                debug!(
                    "Skipping bottle manifest path that is not a regular file: {}",
                    requested.display()
                );
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing = true;
                continue;
            }
            Err(e) => return Err(Error::Io(e)),
        };
        files.push(SelectedFile {
            full,
            rel: rel.clone(),
            linkage: is_linkage,
            dev: metadata.dev(),
            ino: metadata.ino(),
        });
    }

    if missing {
        debug!(
            "Bottle manifest references files missing from {}; falling back to full relocation",
            install_path.display()
        );
        return relocate_full(install_path, prefix);
    }
    if files.is_empty() {
        return relocate_full(install_path, prefix);
    }

    // Hardlinked names share an inode; relocate one representative and restore
    // the other selected names as links to the rewritten file.
    let mut groups: HashMap<(u64, u64), Vec<SelectedFile>> = HashMap::new();
    for file in files {
        groups.entry((file.dev, file.ino)).or_default().push(file);
    }
    let groups: Vec<Vec<SelectedFile>> = groups.into_values().collect();

    let reports = groups
        .par_iter()
        .map(|group| -> Result<Option<(Vec<PathBuf>, bool)>> {
            let Some(primary) = group.first() else {
                return Ok(None);
            };
            let is_linkage = group.iter().any(|file| file.linkage);
            let modified = if is_linkage {
                relocate_linkage(&primary.full, &prefix_str, &cellar_str)?
            } else {
                relocate_changed(&primary.full, &prefix_str, &cellar_str)?
            };

            for sibling in &group[1..] {
                let same_inode = match (fs::metadata(&primary.full), fs::metadata(&sibling.full)) {
                    (Ok(a), Ok(b)) => a.ino() == b.ino(),
                    _ => false,
                };
                if same_inode {
                    continue;
                }
                match fs::remove_file(&sibling.full)
                    .and_then(|_| fs::hard_link(&primary.full, &sibling.full))
                {
                    Ok(()) => debug!(
                        "Restored hardlink {} -> {}",
                        sibling.full.display(),
                        primary.full.display()
                    ),
                    Err(e) => warn!(
                        "Failed to restore hardlink {} -> {}: {}",
                        sibling.full.display(),
                        primary.full.display(),
                        e
                    ),
                }
            }

            Ok(modified.then(|| {
                (
                    group.iter().map(|file| file.rel.clone()).collect(),
                    is_linkage,
                )
            }))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut report = RelocationReport::default();
    for (paths, is_linkage) in reports.into_iter().flatten() {
        for path in paths {
            report.changed_files.push(path.clone());
            if is_linkage {
                report.linkage_files.push(path);
            }
        }
    }
    report.changed_files.sort();
    report.changed_files.dedup();
    report.linkage_files.sort();
    report.linkage_files.dedup();

    if !report.changed_files.is_empty() {
        debug!(
            "Relocated {} manifest-selected file(s)",
            report.changed_files.len()
        );
    }
    Ok(report)
}

/// Relocate a manifest `changed_files` entry (text, ELF, or Mach-O).
fn relocate_changed(path: &Path, prefix: &str, cellar: &str) -> Result<bool> {
    if is_elf_binary(path) {
        relocate_elf_binary(path, prefix)
    } else if is_macho_binary(path) {
        #[cfg(target_os = "macos")]
        {
            relocate_macho_binary(path, prefix, cellar)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(false)
        }
    } else {
        relocate_file(path, prefix, cellar)
    }
}

/// Relocate a manifest `linkage_files` entry (Mach-O load commands).
fn relocate_linkage(path: &Path, prefix: &str, cellar: &str) -> Result<bool> {
    if is_macho_binary(path) {
        #[cfg(target_os = "macos")]
        {
            relocate_macho_binary(path, prefix, cellar)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(false)
        }
    } else if is_elf_binary(path) {
        relocate_elf_binary(path, prefix)
    } else {
        relocate_file(path, prefix, cellar)
    }
}

/// Verify that no symlink in an extracted tree resolves outside `root`.
///
/// Prevents archive symlink-escape attacks for extractions that do not go
/// through the bottle path (`extract_bottle`). Symlinks are inspected with
/// `entry.file_type()`, which reports a link without following it, so the walk
/// never descends through a symlinked directory.
pub fn verify_extracted_tree(root: &Path) -> Result<()> {
    stout_util::path::verify_symlink_tree(root, &[]).map_err(Error::Archive)
}

/// Recursively walk a directory and return all file paths
fn walkdir(dir: impl AsRef<Path>) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    walkdir_recursive(dir.as_ref(), &mut files)?;
    Ok(files)
}

fn walkdir_recursive(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    if dir.is_dir() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let ft = match fs::symlink_metadata(&path) {
                Ok(meta) => meta.file_type(),
                Err(e) => {
                    warn!("Skipping unreadable entry {}: {}", path.display(), e);
                    continue;
                }
            };
            if ft.is_dir() {
                walkdir_recursive(&path, files)?;
            } else {
                files.push(path);
            }
        }
    }
    Ok(())
}

/// Stream a file looking for the Homebrew marker without buffering it whole.
///
/// Most files in a bottle (large assets, archives, libraries) contain no
/// placeholders. Reading them fully into memory — in parallel across all CPUs
/// — can exhaust RAM, so callers use this to skip them cheaply.
fn file_contains_marker(path: &Path) -> std::io::Result<bool> {
    let mut file = File::open(path)?;
    let mut buf = [0u8; 64 * 1024];
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(false);
        }
        let mut window = Vec::with_capacity(carry.len() + n);
        window.extend_from_slice(&carry);
        window.extend_from_slice(&buf[..n]);
        if memmem::find(&window, HOMEBREW_MARKER).is_some() {
            return Ok(true);
        }
        let keep = HOMEBREW_MARKER.len().saturating_sub(1);
        let start = window.len().saturating_sub(keep);
        carry.clear();
        carry.extend_from_slice(&window[start..]);
    }
}

/// Whether `path` is too large to rewrite in memory during relocation.
///
/// Metadata failures are treated as too large (skip) so a file we cannot size
/// is never read blindly into memory.
fn too_large_to_relocate(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.len() > MAX_RELOCATE_IN_MEMORY_BYTES)
        .unwrap_or(true)
}

/// Relocate a single file, replacing Homebrew placeholders
fn relocate_file(path: &Path, prefix: &str, cellar: &str) -> Result<bool> {
    let _guard = match WriteGuard::acquire(path) {
        Ok(g) => g,
        Err(e) => {
            warn!("Could not make file writable: {}: {}", path.display(), e);
            return Ok(false);
        }
    };

    // Cheap streaming pre-check: avoid loading large placeholder-free files
    // into memory (relocation runs in parallel across every file in the keg).
    match file_contains_marker(path) {
        Ok(false) => return Ok(false),
        Ok(true) => {}
        Err(e) => {
            warn!(
                "Could not scan file for relocation: {}: {}",
                path.display(),
                e
            );
            return Ok(false);
        }
    }

    if too_large_to_relocate(path) {
        warn!(
            "Skipping relocation of {}: larger than the {} byte in-memory limit",
            path.display(),
            MAX_RELOCATE_IN_MEMORY_BYTES
        );
        return Ok(false);
    }

    // Read the file
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            warn!(
                "Could not open file for relocation: {}: {}",
                path.display(),
                e
            );
            return Ok(false);
        }
    };

    let mut contents = Vec::new();
    if let Err(e) = file.read_to_end(&mut contents) {
        warn!(
            "Could not read file for relocation: {}: {}",
            path.display(),
            e
        );
        return Ok(false);
    }
    drop(file);

    // Check if file contains any placeholders
    if memmem::find(&contents, HOMEBREW_MARKER).is_none() {
        return Ok(false);
    }

    // Perform replacements
    let library = format!("{}/Library", prefix);
    let perl = perl_path(prefix);
    let mut pairs: Vec<(&[u8], &[u8])> = vec![
        (PH_PREFIX, prefix.as_bytes()),
        (PH_CELLAR, cellar.as_bytes()),
        (PH_LIBRARY, library.as_bytes()),
        (PH_REPOSITORY, prefix.as_bytes()),
        (PH_PERL, perl.as_bytes()),
    ];
    // Only spawn `/usr/libexec/java_home` when the java placeholder is actually
    // present, and resolve it at most once per process.
    if memmem::find(&contents, PH_JAVA).is_some() {
        pairs.push((PH_JAVA, java_home().as_bytes()));
    }

    let mut new_contents = contents;
    let mut modified = false;

    for &(needle, replacement) in &pairs {
        let after = replace_bytes(&new_contents, needle, replacement);
        if after != new_contents {
            modified = true;
            new_contents = after;
        }
    }

    if modified {
        atomic_write(path, &new_contents)?;
        debug!("Relocated: {}", path.display());
    }

    Ok(modified)
}

/// Replace all occurrences of a byte pattern in a byte vector
///
/// Note: This does NOT pad with nulls, so the file size may change.
/// This works for both text files and binaries where the placeholder
/// is part of a longer path (e.g., @@HOMEBREW_PREFIX@@/lib/ld.so).
fn replace_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        return haystack.to_vec();
    }

    let finder = memmem::Finder::new(needle);
    let mut result = Vec::with_capacity(haystack.len());
    let mut start = 0;

    while let Some(pos) = finder.find(&haystack[start..]) {
        result.extend_from_slice(&haystack[start..start + pos]);
        result.extend_from_slice(replacement);
        start += pos + needle.len();
    }

    result.extend_from_slice(&haystack[start..]);
    result
}

#[cfg(target_os = "macos")]
fn replace_bytes_padded(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Option<Vec<u8>> {
    if needle.is_empty() {
        return Some(haystack.to_vec());
    }
    if replacement.len() > needle.len() {
        return None;
    }

    let finder = memmem::Finder::new(needle);
    let mut result = Vec::with_capacity(haystack.len());
    let mut start = 0;

    while let Some(pos) = finder.find(&haystack[start..]) {
        result.extend_from_slice(&haystack[start..start + pos]);
        result.extend_from_slice(replacement);
        // Null-pad to preserve the original needle length
        let pad_len = needle.len() - replacement.len();
        result.extend(std::iter::repeat_n(0, pad_len));
        start += pos + needle.len();
    }

    result.extend_from_slice(&haystack[start..]);
    Some(result)
}

/// Replace occurrences of `needle` inside NUL-terminated C strings, allowing the
/// replacement to be longer than the needle.
///
/// Mach-O binaries keep embedded paths as C strings in `__TEXT`/`__DATA`.
/// Sections cannot move, but compilers and linkers usually leave NUL padding
/// after string literals. A replacement may therefore grow into that padding as
/// long as the result plus its terminator still fits the slot. This is how a
/// 20-byte `/opt/homebrew/Cellar` replaces the 19-byte `@@HOMEBREW_CELLAR@@` on
/// Apple Silicon without rewriting the Mach-O layout.
///
/// Occurrences that are not NUL-terminated or that do not have enough padding
/// are left untouched; the caller can detect them and warn.
#[cfg(target_os = "macos")]
fn replace_bytes_in_cstrings(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        return haystack.to_vec();
    }

    let finder = memmem::Finder::new(needle);
    let mut out = haystack.to_vec();
    let mut search_from = 0usize;

    while search_from < out.len() {
        let Some(rel) = finder.find(&out[search_from..]) else {
            break;
        };
        let pos = search_from + rel;

        // The string body starts just after the previous NUL (or at the start of
        // the file) and ends at the next NUL.
        let start = out[..pos]
            .iter()
            .rposition(|&b| b == 0)
            .map_or(0, |i| i + 1);
        let Some(body_len) = out[pos..].iter().position(|&b| b == 0) else {
            // Not NUL-terminated: cannot grow it safely.
            search_from = pos + 1;
            continue;
        };
        let body_end = pos + body_len;

        // Absorb the run of NULs after the body. One NUL must remain as the
        // terminator, so the usable slot ends at the last NUL.
        let mut slot_end = body_end;
        while slot_end < out.len() && out[slot_end] == 0 {
            slot_end += 1;
        }

        let body = &out[start..body_end];
        let new_body = replace_bytes(body, needle, replacement);
        if new_body.len() < slot_end - start {
            out[start..start + new_body.len()].copy_from_slice(&new_body);
            out[start + new_body.len()..slot_end].fill(0);
            search_from = slot_end;
        } else {
            // This slot cannot hold the grown string; leave it for the caller
            // to report and keep scanning after this occurrence.
            search_from = pos + 1;
        }
    }

    out
}

/// Remove an installed package from the Cellar
pub fn remove_package(cellar: impl AsRef<Path>, name: &str, version: &str) -> Result<()> {
    if !is_safe_component(name) || !is_safe_component(version) {
        return Err(Error::InvalidName(format!("{}/{}", name, version)));
    }

    reject_symlinked_ancestor(cellar.as_ref(), &[name, version])
        .map_err(|e| Error::InvalidName(e.to_string()))?;

    let package_path = cellar.as_ref().join(name).join(version);

    if !package_path.exists() {
        return Err(Error::PackageNotFound(format!("{}/{}", name, version)));
    }

    debug!("Removing {}", package_path.display());
    std::fs::remove_dir_all(&package_path)?;

    // Remove parent directory if empty
    let parent = cellar.as_ref().join(name);
    if parent.read_dir()?.next().is_none() {
        std::fs::remove_dir(&parent)?;
    }

    info!("Removed {}-{}", name, version);
    Ok(())
}

const PH_REPOSITORY: &[u8] = b"@@HOMEBREW_REPOSITORY@@";
const PH_PERL: &[u8] = b"@@HOMEBREW_PERL@@";
const PH_JAVA: &[u8] = b"@@HOMEBREW_JAVA@@";

/// RAII guard that restores file permissions on drop.
struct WriteGuard<'a> {
    path: &'a Path,
    perms: Option<std::fs::Permissions>,
}

/// Check if a file should be skipped during scanning.
fn should_skip_scan(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| SCAN_SKIP_EXTENSIONS.contains(&e))
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn parse_macho_load_commands(path: &Path) -> Result<Vec<MachLoadCommand>> {
    let output = tool_command("otool")
        .arg("-l")
        .arg(path)
        .output()
        .map_err(Error::Io)?;

    if !output.status.success() {
        return Err(Error::Other(format!(
            "otool failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut commands = Vec::new();

    let mut current_cmd = None;

    for line in stdout.lines() {
        let trimmed = line.trim();

        if let Some(rest) = trimmed.strip_prefix("cmd ") {
            current_cmd = Some(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("name ") {
            if let Some(cmd) = &current_cmd {
                let name = rest.split('(').next().unwrap_or("").trim().to_string();
                match cmd.as_str() {
                    "LC_ID_DYLIB" => commands.push(MachLoadCommand::DylibId(name)),
                    "LC_LOAD_DYLIB" | "LC_LOAD_WEAK_DYLIB" => {
                        commands.push(MachLoadCommand::LoadDylib(name))
                    }
                    _ => {}
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("path ") {
            if let Some(cmd) = &current_cmd {
                if cmd == "LC_RPATH" {
                    let rpath = rest.split('(').next().unwrap_or("").trim().to_string();
                    commands.push(MachLoadCommand::Rpath(rpath));
                }
            }
        }
    }

    Ok(commands)
}

impl<'a> WriteGuard<'a> {
    /// Make a file writable, returning a guard that restores permissions on drop.
    fn acquire(path: &'a Path) -> Result<Self> {
        let metadata = fs::metadata(path).map_err(Error::Io)?;
        let perms = metadata.permissions();
        let was_readonly = perms.mode() & 0o200 == 0;
        if was_readonly {
            let mut writable = perms.clone();
            writable.set_mode(perms.mode() | 0o200);
            fs::set_permissions(path, writable)?;
        }
        Ok(Self {
            path,
            perms: if was_readonly { Some(perms) } else { None },
        })
    }
}

const PH_PREFIX: &[u8] = b"@@HOMEBREW_PREFIX@@";

const PH_LIBRARY: &[u8] = b"@@HOMEBREW_LIBRARY@@";

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        if let Some(perms) = self.perms.take() {
            if let Err(e) = fs::set_permissions(self.path, perms) {
                // Drop cannot propagate, but never silently leave a file in a
                // state the caller did not ask for.
                warn!(
                    "Failed to restore permissions on {}: {}",
                    self.path.display(),
                    e
                );
            }
        }
    }
}

const PH_CELLAR: &[u8] = b"@@HOMEBREW_CELLAR@@";

#[cfg(target_os = "macos")]
enum MachLoadCommand {
    /// LC_ID_DYLIB — the dylib's own identifier
    DylibId(String),
    /// LC_LOAD_DYLIB / LC_LOAD_WEAK_DYLIB — linked library
    LoadDylib(String),
    /// LC_RPATH — runtime search path
    Rpath(String),
}

/// Prefix for relocation temp files, so an interrupted run's leftovers can be
/// identified and removed by the next [`relocate_bottle`] call.
const RELOC_TEMP_PREFIX: &str = ".stout-reloc-";

/// Write data to a file atomically: write to a temp file, then rename.
/// Preserves the original file's permissions.
fn atomic_write(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());

    // Unique temp file in the same directory avoids collisions between files
    // that share a stem (e.g. foo.txt / foo.md) and between parallel workers.
    let mut tmp = match parent {
        Some(dir) => tempfile::Builder::new()
            .prefix(RELOC_TEMP_PREFIX)
            .tempfile_in(dir),
        None => tempfile::Builder::new()
            .prefix(RELOC_TEMP_PREFIX)
            .tempfile(),
    }
    .map_err(Error::Io)?;

    tmp.write_all(contents).map_err(Error::Io)?;
    tmp.as_file().sync_all().map_err(Error::Io)?;

    // Preserve the original mode before the rename. If the metadata cannot be
    // read (other than the file not existing), fail instead of persisting a
    // temp file with mode 0600 and losing exec bits.
    match fs::metadata(path) {
        Ok(meta) => {
            fs::set_permissions(tmp.path(), meta.permissions()).map_err(Error::Io)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::Io(e)),
    }

    tmp.persist(path).map_err(|e| Error::Io(e.error))?;

    Ok(())
}

#[cfg(target_os = "macos")]
fn replace_homebrew_placeholders(s: &str, prefix: &str, cellar: &str) -> String {
    let library = format!("{}/Library", prefix);
    s.replace("@@HOMEBREW_PREFIX@@", prefix)
        .replace("@@HOMEBREW_CELLAR@@", cellar)
        .replace("@@HOMEBREW_LIBRARY@@", &library)
        .replace("@@HOMEBREW_REPOSITORY@@", prefix)
        .replace("@@HOMEBREW_PERL@@", &perl_path(prefix))
        .replace("@@HOMEBREW_JAVA@@", &java_home_path())
}

/// Resolve Homebrew's `@@HOMEBREW_PERL@@` placeholder: the system perl on
/// macOS, matching Homebrew, or the brewed perl dependency on Linux.
fn perl_path(prefix: &str) -> String {
    if cfg!(target_os = "macos") {
        "/usr/bin/perl".to_string()
    } else {
        format!("{}/opt/perl/bin/perl", prefix)
    }
}

#[cfg(target_os = "macos")]
fn java_home_path() -> String {
    java_home().to_string()
}

/// Resolve the Java home once per process, lazily. Callers only invoke this
/// when a file actually contains the `@@HOMEBREW_JAVA@@` placeholder.
fn java_home() -> &'static str {
    static JAVA_HOME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    JAVA_HOME.get_or_init(|| {
        std::process::Command::new("/usr/libexec/java_home")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "/Library/Java/JavaVirtualMachines".to_string())
    })
}

#[cfg(target_os = "macos")]
fn relocate_macho_binary(path: &Path, prefix: &str, cellar: &str) -> Result<bool> {
    let _guard = match WriteGuard::acquire(path) {
        Ok(g) => g,
        Err(e) => {
            warn!(
                "Could not make Mach-O binary writable: {}: {}",
                path.display(),
                e
            );
            return Ok(false);
        }
    };

    // Cheap streaming pre-check before buffering the whole binary.
    match file_contains_marker(path) {
        Ok(false) => return Ok(false),
        Ok(true) => {}
        Err(e) => {
            warn!(
                "Could not scan Mach-O binary for relocation: {}: {}",
                path.display(),
                e
            );
            return Ok(false);
        }
    }

    if too_large_to_relocate(path) {
        warn!(
            "Skipping relocation of {}: larger than the {} byte in-memory limit",
            path.display(),
            MAX_RELOCATE_IN_MEMORY_BYTES
        );
        return Ok(false);
    }

    // Read file and check for any Homebrew placeholders
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            warn!("Could not open Mach-O binary: {}: {}", path.display(), e);
            return Ok(false);
        }
    };
    let mut contents = Vec::new();
    if let Err(e) = file.read_to_end(&mut contents) {
        warn!("Could not read Mach-O binary: {}: {}", path.display(), e);
        return Ok(false);
    }
    drop(file);

    if memmem::find(&contents, HOMEBREW_MARKER).is_none() {
        return Ok(false);
    }

    let mut modified = false;

    // Step 1: Fix load commands using install_name_tool.
    // Must run before byte replacement so otool can parse the original paths.
    match parse_macho_load_commands(path) {
        Ok(load_commands) => {
            for lc in &load_commands {
                let old_path = match lc {
                    MachLoadCommand::DylibId(p)
                    | MachLoadCommand::LoadDylib(p)
                    | MachLoadCommand::Rpath(p) => p.as_str(),
                };

                if !old_path.contains("@@HOMEBREW_") {
                    continue;
                }

                let new_path = replace_homebrew_placeholders(old_path, prefix, cellar);

                let result = match lc {
                    MachLoadCommand::DylibId(_) => tool_command("install_name_tool")
                        .args(["-id", &new_path])
                        .arg(path)
                        .output(),
                    MachLoadCommand::LoadDylib(_) => tool_command("install_name_tool")
                        .args(["-change", old_path, &new_path])
                        .arg(path)
                        .output(),
                    MachLoadCommand::Rpath(_) => {
                        // Rpath needs delete + add (no in-place replace)
                        let del = tool_command("install_name_tool")
                            .args(["-delete_rpath", old_path])
                            .arg(path)
                            .output();
                        if del.as_ref().is_ok_and(|o| o.status.success()) {
                            tool_command("install_name_tool")
                                .args(["-add_rpath", &new_path])
                                .arg(path)
                                .output()
                        } else {
                            del
                        }
                    }
                };

                match result {
                    Ok(o) if o.status.success() => {
                        debug!("install_name_tool: {} → {}", old_path, new_path);
                        modified = true;
                    }
                    Ok(o) => {
                        warn!(
                            "install_name_tool failed for {}: {}",
                            path.display(),
                            String::from_utf8_lossy(&o.stderr)
                        );
                    }
                    Err(e) => {
                        warn!("Could not run install_name_tool: {}", e);
                    }
                }
            }
        }
        Err(e) => {
            warn!(
                "Could not parse load commands for {}: {}",
                path.display(),
                e
            );
        }
    }

    // Step 2: Re-read the file if install_name_tool modified it on disk.
    let post_contents = if modified {
        let mut file = File::open(path)?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        buf
    } else {
        contents
    };

    // Step 3: Fix remaining embedded strings with null-padded replacement.
    // install_name_tool handles structured load commands, but some binaries
    // (Python, Ruby) embed the prefix in their __TEXT segment for sys.prefix.
    // LC_DYLD_ENVIRONMENT entries are also handled here.
    let library = format!("{}/Library", prefix);
    let perl = perl_path(prefix);
    let pairs: &[(&[u8], &[u8])] = &[
        (PH_PREFIX, prefix.as_bytes()),
        (PH_CELLAR, cellar.as_bytes()),
        (PH_LIBRARY, library.as_bytes()),
        (PH_REPOSITORY, prefix.as_bytes()),
        (PH_PERL, perl.as_bytes()),
    ];

    let mut new_contents = post_contents;
    let mut embedded_modified = false;

    for &(needle, replacement) in pairs {
        if replacement.len() > needle.len() {
            // Longer replacements (CELLAR/LIBRARY on ARM Mac, or PREFIX under a
            // long custom prefix) cannot replace bytes in place unless the
            // surrounding C string has trailing NUL padding to absorb the
            // growth. Load commands were already handled by install_name_tool.
            let next = replace_bytes_in_cstrings(&new_contents, needle, replacement);
            if next != new_contents {
                new_contents = next;
                embedded_modified = true;
            }
            if memmem::find(&new_contents, needle).is_some() {
                warn!(
                    "Could not relocate placeholder {} in embedded strings of {}: \
                     replacement '{}' is longer than the placeholder and no C \
                     string has enough padding. The installed binary may still \
                     reference the original path.",
                    std::str::from_utf8(needle).unwrap_or("???"),
                    path.display(),
                    String::from_utf8_lossy(replacement)
                );
            }
            continue;
        }

        let Some(next) = replace_bytes_padded(&new_contents, needle, replacement) else {
            continue;
        };

        if next != new_contents {
            new_contents = next;
            embedded_modified = true;
        }
    }

    if embedded_modified {
        atomic_write(path, &new_contents)?;
        debug!(
            "Relocated embedded strings in Mach-O binary: {}",
            path.display()
        );
        modified = true;
    }

    // Step 4: Ad-hoc re-sign to fix invalidated code signature.
    // install_name_tool also invalidates signatures, so this covers both steps.
    if modified {
        match tool_command("codesign")
            .args(["--force", "--sign", "-"])
            .arg(path)
            .output()
        {
            Ok(o) if o.status.success() => {
                debug!("Ad-hoc re-signed: {}", path.display());
            }
            Ok(o) => {
                warn!(
                    "codesign failed for {}: {}",
                    path.display(),
                    String::from_utf8_lossy(&o.stderr)
                );
            }
            Err(e) => {
                warn!("Could not run codesign for {}: {}", path.display(), e);
            }
        }
    }

    Ok(modified)
}

/// Longest Homebrew placeholder we recognize. The scan carry buffer keeps this
/// many trailing bytes so a placeholder split across chunk boundaries can still
/// be matched.
const MAX_PLACEHOLDER_LEN: usize = 64;

/// Placeholders that may legitimately remain in a Mach-O binary. Some tools
/// embed Homebrew's relocation table as data rather than as a path, and the
/// Java path can be longer than any C-string slot available to grow into.
/// Text files still get this placeholder replaced by `relocate_file`.
const INFORMATIONAL_MACHO_PLACEHOLDERS: &[&[u8]] = &[PH_JAVA];

/// Whether `haystack` contains a placeholder that relocation should resolve.
///
/// Incomplete placeholders at the end of the buffer are ignored here; the
/// caller's carry buffer will include them in the next chunk.
fn contains_actionable_placeholder(haystack: &[u8], is_macho: bool) -> bool {
    let finder = memmem::Finder::new(HOMEBREW_MARKER);
    let mut rest = haystack;

    while let Some(pos) = finder.find(rest) {
        let candidate = &rest[pos..];
        let Some(after_marker) = candidate.get(HOMEBREW_MARKER.len()..) else {
            return false;
        };
        let Some(rel) = after_marker.windows(2).position(|w| w == b"@@") else {
            return false;
        };
        let end = HOMEBREW_MARKER.len() + rel + 2;
        let placeholder = &candidate[..end];
        let informational = is_macho && INFORMATIONAL_MACHO_PLACEHOLDERS.contains(&placeholder);
        if !informational {
            return true;
        }
        rest = &candidate[end..];
    }

    false
}

/// Scan a directory for files containing unresolved @@HOMEBREW_*@@ placeholders.
///
/// Scans all files including binaries and dylibs so they can be reported.
/// Both text files and Mach-O binaries are fixed via `relocate_bottle`.
pub fn scan_unrelocated_files(install_path: impl AsRef<Path>) -> Result<Vec<PathBuf>> {
    let install_path = install_path.as_ref();
    let mut unrelocated = Vec::new();

    for entry in walkdir(install_path)? {
        let metadata = match fs::symlink_metadata(&entry) {
            Ok(m) => m,
            Err(_) => continue,
        };

        if !metadata.is_file() || should_skip_scan(&entry) {
            continue;
        }

        let is_macho = is_macho_binary(&entry);

        if let Ok(mut file) = File::open(&entry) {
            // Stream the file in chunks instead of loading it wholesale, so
            // scanning a Cellar does not read every executable into RAM.
            let mut chunk = vec![0u8; 64 * 1024];
            let mut carry: Vec<u8> = Vec::new();
            let keep = MAX_PLACEHOLDER_LEN;
            let mut found = false;

            loop {
                match file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut window = Vec::with_capacity(carry.len() + n);
                        window.extend_from_slice(&carry);
                        window.extend_from_slice(&chunk[..n]);

                        if contains_actionable_placeholder(&window, is_macho) {
                            found = true;
                            break;
                        }

                        let start = window.len().saturating_sub(keep);
                        carry = window[start..].to_vec();
                    }
                    Err(_) => break,
                }
            }

            if found {
                unrelocated.push(entry);
            }
        }
    }

    Ok(unrelocated)
}

/// Scan all packages in a cellar directory for unresolved placeholders in parallel.
///
/// Returns a vec of (package_name, package_path, affected_file_count) tuples.
pub fn scan_cellar_unrelocated(
    cellar_packages: &[crate::cellar::CellarPackage],
) -> Vec<(String, PathBuf, usize)> {
    cellar_packages
        .par_iter()
        .filter_map(|pkg| {
            scan_unrelocated_files(&pkg.path)
                .ok()
                .filter(|files| !files.is_empty())
                .map(|files| (pkg.name.clone(), pkg.path.clone(), files.len()))
        })
        .collect()
}

/// Create a directory and all parents, optionally replacing conflicting files.
///
/// Unlike `std::fs::create_dir_all`, this reports existing regular files in the
/// path. With `overwrite` they are removed; otherwise the call fails rather
/// than silently destroying a file the user put there.
pub(crate) fn create_dir_all_force(path: &Path, overwrite: bool) -> std::io::Result<()> {
    fn symlinked(path: &Path) -> std::io::Error {
        std::io::Error::other(format!(
            "refusing to create directory through symlink: {}",
            path.display()
        ))
    }

    // Fast path: already a real directory. Use `symlink_metadata` so a planted
    // symlink-to-directory is rejected instead of being followed.
    if let Ok(meta) = path.symlink_metadata() {
        if meta.file_type().is_symlink() {
            return Err(symlinked(path));
        }
        if meta.is_dir() {
            return Ok(());
        }
    }

    // Collect all ancestors that need to be created, stopping at the first
    // existing directory. Symlinked ancestors above that point are part of the
    // existing filesystem layout (for example `/var` -> `/private/var` on
    // macOS) and are traversed just like `std::fs::create_dir_all` would: they
    // are not being created, so there is nothing for this function to protect.
    // A link that does not resolve to a directory is one we would be creating
    // through, so that is still refused.
    let mut to_create: Vec<&Path> = Vec::new();
    let mut current = path;

    loop {
        let is_leaf = current == path;
        match current.symlink_metadata() {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    // The path being created (or a link that does not point at
                    // a directory) must never be traversed.
                    if is_leaf || !current.is_dir() {
                        return Err(symlinked(current));
                    }
                    break;
                }
                if meta.is_dir() {
                    break;
                }
                // Existing non-directory: remove it below, then continue up.
                to_create.push(current);
            }
            Err(_) => to_create.push(current),
        }

        match current.parent() {
            Some(p) if !p.as_os_str().is_empty() => current = p,
            _ => break,
        }
    }
    to_create.reverse();

    // Check each ancestor - if any is a file, remove it. Symlinked components
    // are never removed or traversed.
    for dir_path in &to_create {
        if let Ok(meta) = dir_path.symlink_metadata() {
            if meta.file_type().is_symlink() {
                return Err(symlinked(dir_path));
            }
            if !meta.is_dir() {
                if !overwrite {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!(
                            "refusing to replace non-directory {} with a directory (use --force to overwrite)",
                            dir_path.display()
                        ),
                    ));
                }
                debug!(
                    "Removing conflicting file at {}: need directory",
                    dir_path.display()
                );
                std::fs::remove_file(dir_path)?;
            }
        }
    }

    // Now create directories
    std::fs::create_dir_all(path)
}

#[cfg(test)]
mod tool_resolution_tests {
    use super::*;

    #[test]
    fn oversized_files_are_not_buffered_for_relocation() {
        let tmp = tempfile::tempdir().unwrap();
        let small = tmp.path().join("small");
        std::fs::write(&small, b"x").unwrap();
        assert!(!too_large_to_relocate(&small));

        let large = tmp.path().join("large");
        let file = File::create(&large).unwrap();
        file.set_len(MAX_RELOCATE_IN_MEMORY_BYTES + 1).unwrap();
        assert!(too_large_to_relocate(&large));

        // An unreadable/missing path must fail safe (skip).
        assert!(too_large_to_relocate(&tmp.path().join("missing")));
    }

    #[test]
    fn trusted_tool_returns_absolute_path_when_found() {
        // System relocation tools live in /usr/bin on macOS; on other platforms
        // they may be absent, in which case the resolver returns None.
        if cfg!(target_os = "macos") {
            let path = trusted_tool_path("otool").expect("otool should be found");
            assert!(path.is_absolute());
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod cstring_relocation_tests {
    use super::*;

    #[test]
    fn longer_replacement_grows_into_nul_padding() {
        let mut data = Vec::new();
        data.extend_from_slice(b"\0@@HOMEBREW_CELLAR@@/opt/homebrew");
        data.extend_from_slice(&[0u8; 10]);
        data.extend_from_slice(b"tail");

        let out = replace_bytes_in_cstrings(&data, PH_CELLAR, b"/opt/homebrew/Cellar");

        assert_eq!(out.len(), data.len());
        assert_eq!(&out[..35], b"\0/opt/homebrew/Cellar/opt/homebrew\0");
        assert!(out.ends_with(b"tail"));
    }

    #[test]
    fn longer_replacement_without_padding_is_left_alone() {
        let data = b"\0@@HOMEBREW_CELLAR@@\0next";
        let out = replace_bytes_in_cstrings(data, PH_CELLAR, b"/opt/homebrew/Cellar");
        assert_eq!(out, data);
    }

    #[test]
    fn replacement_spans_multiple_occurrences_in_one_string() {
        let mut data = Vec::new();
        data.extend_from_slice(b"\0@@HOMEBREW_LIBRARY@@/x@@HOMEBREW_LIBRARY@@");
        data.extend_from_slice(&[0u8; 4]);
        data.extend_from_slice(b"z");

        let out = replace_bytes_in_cstrings(&data, PH_LIBRARY, b"/opt/homebrew/Library");
        assert_eq!(out.len(), data.len());
        assert_eq!(
            &out[..46],
            b"\0/opt/homebrew/Library/x/opt/homebrew/Library\0"
        );
        assert!(out.ends_with(b"z"));
    }

    #[test]
    fn lone_java_placeholder_is_informational_in_macho() {
        assert!(!contains_actionable_placeholder(
            b"\0@@HOMEBREW_JAVA@@window size\0",
            true
        ));
        // In a text file the Java placeholder is relocatable, so it stays
        // actionable.
        assert!(contains_actionable_placeholder(b"@@HOMEBREW_JAVA@@", false));
        assert!(contains_actionable_placeholder(b"@@HOMEBREW_PERL@@", true));
        assert!(contains_actionable_placeholder(
            b"@@HOMEBREW_JAVA@@@@HOMEBREW_CELLAR@@",
            true
        ));
    }
}
