//! Bottle extraction

use crate::error::{Error, Result};
use flate2::read::GzDecoder;
use memchr::memmem;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use tar::{Archive, EntryType};
use tracing::{debug, info, warn};

/// Maximum total decompressed size of a bottle archive. Bounds gzip bombs so a
/// malicious (or corrupt) bottle cannot fill the disk.
const MAX_EXTRACTED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Maximum number of entries accepted from a bottle archive.
const MAX_ARCHIVE_ENTRIES: usize = 100_000;

/// Returns true if `s` is safe to use as a single path component beneath a
/// trusted root: non-empty, not `.`/`..`, no path separators, no NUL.
pub fn is_safe_component(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
        && !Path::new(s).is_absolute()
}

/// Reject archive entry paths that are absolute or contain `..`/prefix
/// components. Only normal components (plus `.`) are allowed.
fn validate_relative_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(Error::InvalidBottle("empty path in bottle".to_string()));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            _ => {
                return Err(Error::InvalidBottle(format!(
                    "unsafe path in bottle: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

/// Lexically normalize a path (resolve `.` and `..`) without touching the
/// filesystem. Symlinks are *not* followed.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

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

/// Resolve `path` lexically and through any *existing* symlinks, using `root`
/// as the base for relative paths.
///
/// This closes the classic "lexical check passes, OS follows a symlink" hole:
/// `bin/esc -> ../../..` followed by `bin/out -> esc/../../../etc/passwd` is
/// lexically inside the prefix but really resolves to `/etc/passwd`.
fn resolve_through_symlinks(root: &Path, path: &Path) -> Result<PathBuf> {
    use std::collections::VecDeque;
    use std::ffi::OsString;

    /// An owned path component (avoids borrowing a temporary symlink target).
    enum Pending {
        Root,
        Cur,
        Parent,
        Normal(OsString),
    }

    fn components(path: &Path) -> VecDeque<Pending> {
        path.components()
            .map(|c| match c {
                Component::RootDir => Pending::Root,
                Component::CurDir => Pending::Cur,
                Component::ParentDir => Pending::Parent,
                Component::Prefix(_) => Pending::Root,
                Component::Normal(name) => Pending::Normal(name.to_os_string()),
            })
            .collect()
    }

    let root_norm = normalize_lexical(root);
    let mut out = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        root_norm.clone()
    };
    let mut pending = components(path);
    let mut hops = 0usize;

    while let Some(component) = pending.pop_front() {
        match component {
            Pending::Root => out = PathBuf::from("/"),
            Pending::Cur => {}
            Pending::Parent => {
                out.pop();
            }
            Pending::Normal(name) => {
                out.push(name);
                let is_symlink = out
                    .symlink_metadata()
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if is_symlink {
                    hops += 1;
                    if hops > 32 {
                        return Err(Error::InvalidBottle(format!(
                            "too many symlink levels while resolving {}",
                            path.display()
                        )));
                    }
                    let target = std::fs::read_link(&out)?;
                    // Drop the link itself; resolve its target in its place.
                    out.pop();
                    if target.is_absolute() {
                        out = PathBuf::from("/");
                    }
                    let mut next = components(&target);
                    next.append(&mut pending);
                    pending = next;
                }
            }
        }
    }

    Ok(out)
}

/// Ensure `path` stays within `root` even after following existing symlinks.
fn ensure_within_root(root: &Path, path: &Path) -> Result<PathBuf> {
    // Canonicalize the root as well: on macOS `/var` is a symlink to
    // `/private/var`, so comparing a symlink-resolved child against an
    // unresolved root would reject every legitimate entry under a tempdir.
    let root_norm = if root.is_absolute() {
        resolve_through_symlinks(Path::new("/"), root).unwrap_or_else(|_| normalize_lexical(root))
    } else {
        normalize_lexical(root)
    };
    let resolved = resolve_through_symlinks(&root_norm, path)?;
    if !resolved.starts_with(&root_norm) {
        return Err(Error::InvalidBottle(format!(
            "path '{}' escapes '{}' (resolves to {})",
            path.display(),
            root.display(),
            resolved.display()
        )));
    }
    Ok(resolved)
}

/// Ensure a symlink target does not escape `allowed_root`.
///
/// `dest` is the symlink's own path; relative targets are resolved against its
/// parent directory exactly as the OS would at link-follow time.
fn validate_symlink_target(allowed_root: &Path, dest: &Path, link_name: &Path) -> Result<()> {
    if link_name.as_os_str().is_empty() {
        return Err(Error::InvalidBottle("empty symlink target".to_string()));
    }
    let target = if link_name.is_absolute() {
        link_name.to_path_buf()
    } else {
        let parent = dest.parent().unwrap_or(allowed_root);
        parent.join(link_name)
    };
    ensure_within_root(allowed_root, &target).map_err(|_| {
        Error::InvalidBottle(format!(
            "symlink target '{}' escapes the Homebrew prefix",
            link_name.display()
        ))
    })?;
    Ok(())
}

/// Ensure a hardlink target (a path relative to the archive root, i.e. relative
/// to `cellar`) stays within `root`.
fn validate_hardlink_target(root: &Path, link_name: &Path) -> Result<()> {
    validate_relative_path(link_name)?;
    ensure_within_root(root, &root.join(link_name)).map_err(|_| {
        Error::InvalidBottle(format!(
            "hardlink target '{}' escapes cellar",
            link_name.display()
        ))
    })?;
    Ok(())
}

/// Refuse to operate if `base`/`component[0]`/.../`component[n]` traverses a
/// symlink. This prevents pre-existing symlinks in the cellar from redirecting
/// an operation outside the trusted tree.
fn reject_symlinked_ancestor(base: &Path, components: &[&str]) -> Result<()> {
    let mut current = base.to_path_buf();
    for component in components {
        current.push(component);
        if current
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(Error::InvalidName(format!(
                "refusing to operate through symlinked path: {}",
                current.display()
            )));
        }
    }
    Ok(())
}

/// Remove an existing file/directory/symlink at `dest` if present.
///
/// Uses `symlink_metadata` so that symlinks are removed as links rather than
/// being followed (which could delete the link's target).
fn remove_existing(dest: &Path) -> Result<()> {
    if let Ok(meta) = dest.symlink_metadata() {
        if meta.file_type().is_dir() {
            std::fs::remove_dir_all(dest)?;
        } else {
            std::fs::remove_file(dest)?;
        }
    }
    Ok(())
}

/// Roll back a keg if extraction fails.
///
/// An existing keg is renamed aside before extraction and restored if anything
/// goes wrong, so a corrupt or hostile bottle cannot destroy a working install
/// or leave a half-populated keg that `scan_cellar` would report as installed.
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

/// Extract a bottle tarball to the Cellar
///
/// Bottles are tarballs with structure: `<name>/<version>/...`
/// We extract to: `<cellar>/<name>/<version>/...`
pub fn extract_bottle(bottle_path: impl AsRef<Path>, cellar: impl AsRef<Path>) -> Result<PathBuf> {
    let bottle_path = bottle_path.as_ref();
    let cellar = cellar.as_ref();

    debug!(
        "Extracting {} to {}",
        bottle_path.display(),
        cellar.display()
    );

    let file = File::open(bottle_path)?;
    let decoder = GzDecoder::new(file);
    // Cap the total decompressed stream so a gzip bomb cannot exhaust the disk.
    // A limit of `MAX + 1` lets us detect truncation after the archive is read.
    let mut archive = Archive::new(decoder.take(MAX_EXTRACTED_BYTES + 1));

    // Create cellar if it doesn't exist
    create_dir_all_force(cellar)?;

    // Symlinks may point outside the Cellar but must stay within the prefix.
    let symlink_root = allowed_symlink_root(cellar);

    let mut install_path: Option<PathBuf> = None;
    // Path of the keg root relative to the Cellar (`<name>/<version>`).
    let mut install_rel: Option<PathBuf> = None;
    let mut hardlinks: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut entry_count: usize = 0;
    let mut rollback = ExtractionRollback {
        dest: None,
        backup: None,
        committed: false,
    };

    // Single-pass extraction: regular entries are extracted immediately,
    // hardlinks are collected and resolved in a post-pass. This is required
    // because tar entries stream from a gzip decoder — storing entries for
    // a second pass would consume and invalidate their data.
    //
    // Security: every entry path is validated to stay within the cellar, and
    // extraction goes through `Entry::unpack_in(cellar)` which refuses `..`,
    // absolute paths, and symlinks that would escape the destination.
    for entry in archive.entries()? {
        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRIES {
            return Err(Error::InvalidBottle(format!(
                "bottle exceeds maximum entry count of {}",
                MAX_ARCHIVE_ENTRIES
            )));
        }
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();

        // Reject any path with `..`/root/prefix components up-front.
        validate_relative_path(&path)?;

        // Normalise away a leading `./` (common in tarballs) so it cannot
        // defeat the keg-root prefix check below.
        let rel: PathBuf = path
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s),
                _ => None,
            })
            .collect();

        // Determine install path from the first entry, which must establish
        // the keg root (`<name>/<version>`). Entries seen before the root is
        // known are otherwise unconstrained, and a bottle could use one (for
        // example a single-component `git` file) to make `remove_existing`
        // delete an unrelated installed package.
        if install_path.is_none() {
            let normals: Vec<&std::ffi::OsStr> = rel
                .components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s),
                    _ => None,
                })
                .collect();

            if normals.len() < 2 {
                return Err(Error::InvalidBottle(format!(
                    "bottle entry '{}' is not inside a <name>/<version> keg",
                    path.display()
                )));
            }

            {
                let pkg_name = normals[0].to_string_lossy();
                let version = normals[1].to_string_lossy();
                if !is_safe_component(&pkg_name) || !is_safe_component(&version) {
                    return Err(Error::InvalidBottle(format!(
                        "unsafe package name/version in bottle: {}/{}",
                        pkg_name, version
                    )));
                }

                // Never install through a symlinked `name`/`version` path.
                reject_symlinked_ancestor(cellar, &[&pkg_name, &version])?;

                let dest_path = cellar.join(&*pkg_name).join(&*version);

                // Move an existing keg aside (restored on failure) instead of
                // deleting it before the new archive has been validated.
                if dest_path.symlink_metadata().is_ok() {
                    let backup = dest_path.parent().unwrap_or(cellar).join(format!(
                        ".{}.stout-old-{}",
                        version,
                        std::process::id()
                    ));
                    remove_existing(&backup)?;
                    debug!(
                        "Moving existing keg aside: {} -> {}",
                        dest_path.display(),
                        backup.display()
                    );
                    std::fs::rename(&dest_path, &backup)?;
                    rollback.backup = Some(backup);
                }
                rollback.dest = Some(dest_path.clone());

                install_rel = Some(PathBuf::from(&*pkg_name).join(&*version));
                install_path = Some(dest_path);
            }
        }

        // Every entry must live inside the keg root established by the first
        // entry. Without this, a bottle could publish `wget/1.0/...` and then
        // smuggle `git/2.0/bin/git` into another installed package.
        if let Some(rel_root) = &install_rel {
            if !rel.starts_with(rel_root) {
                return Err(Error::InvalidBottle(format!(
                    "bottle entry '{}' is outside '{}'",
                    path.display(),
                    rel_root.display()
                )));
            }
        }

        let dest = cellar.join(&rel);

        // Reject writes that would traverse a symlink out of the keg. This is
        // checked at extraction time because later entries can create the
        // symlink that an earlier lexical check would have missed.
        if let Some(root) = &install_path {
            ensure_within_root(root, &dest)?;
        }

        match entry.header().entry_type() {
            EntryType::Link => {
                let link_target = entry.link_name()?.unwrap_or_default().into_owned();
                validate_hardlink_target(cellar, &link_target)?;
                hardlinks.push((rel, link_target));
            }
            EntryType::Directory => {
                create_dir_all_force(&dest)?;
            }
            EntryType::Symlink => {
                let link_target = entry.link_name()?.unwrap_or_default().into_owned();
                validate_symlink_target(&symlink_root, &dest, &link_target)?;
                if let Some(parent) = dest.parent() {
                    create_dir_all_force(parent)?;
                }
                remove_existing(&dest)?;
                entry.set_unpack_xattrs(false);
                if !entry.unpack_in(cellar)? {
                    return Err(Error::InvalidBottle(format!(
                        "refused to extract unsafe symlink entry: {}",
                        path.display()
                    )));
                }
            }
            ty if ty.is_file() => {
                // Create parent directories
                if let Some(parent) = dest.parent() {
                    create_dir_all_force(parent)?;
                }

                // Remove existing file/symlink/dir before unpacking.
                remove_existing(&dest)?;

                entry.set_unpack_xattrs(false);
                if !entry.unpack_in(cellar)? {
                    return Err(Error::InvalidBottle(format!(
                        "refused to extract unsafe entry: {}",
                        path.display()
                    )));
                }
            }
            other => {
                // FIFOs, block/char devices and unknown entry types must never
                // be materialised (especially when running as root).
                return Err(Error::InvalidBottle(format!(
                    "unsupported entry type {:?} for '{}'",
                    other,
                    path.display()
                )));
            }
        }
    }

    // If the decoder hit the decompression cap, the archive was truncated: the
    // `Take` reader is exhausted (limit == 0) rather than at real EOF.
    if archive.into_inner().limit() == 0 {
        return Err(Error::InvalidBottle(format!(
            "bottle exceeds maximum decompressed size of {} bytes",
            MAX_EXTRACTED_BYTES
        )));
    }

    // Post-pass: resolve hardlinks
    for (link_path, target_path) in hardlinks {
        let link_dest = cellar.join(&link_path);
        let target_dest = cellar.join(&target_path);

        if let Some(root) = &install_path {
            ensure_within_root(root, &link_dest)?;
            ensure_within_root(root, &target_dest)?;
        }

        // Hardlink targets must be regular files inside the same keg. Refuse
        // symlinks so the copy fallback cannot follow one out of the tree.
        match target_dest.symlink_metadata() {
            Ok(meta) if meta.file_type().is_file() => {}
            _ => {
                return Err(Error::InvalidBottle(format!(
                    "hardlink target '{}' is not a regular extracted file",
                    target_path.display()
                )));
            }
        }

        if let Some(parent) = link_dest.parent() {
            create_dir_all_force(parent)?;
        }

        remove_existing(&link_dest)?;

        debug!(
            "Creating hardlink: {} -> {}",
            link_dest.display(),
            target_dest.display()
        );

        if let Err(e) = std::fs::hard_link(&target_dest, &link_dest) {
            warn!(
                "Failed to create hardlink {} -> {}: {}. Falling back to copy.",
                link_dest.display(),
                target_dest.display(),
                e
            );
            std::fs::copy(&target_dest, &link_dest)?;
        }
    }

    let install_path = install_path.ok_or_else(|| {
        Error::InvalidBottle("Could not determine install path from bottle".to_string())
    })?;

    // Extraction succeeded: keep the new keg and discard the old one.
    rollback.committed = true;
    if let Some(backup) = rollback.backup.take() {
        if let Err(e) = remove_existing(&backup) {
            warn!(
                "Failed to remove old keg backup {}: {}",
                backup.display(),
                e
            );
        }
    }

    info!("Extracted to {}", install_path.display());
    Ok(install_path)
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
/// Resolve an external relocation tool to an absolute path.
///
/// Trusted system directories are searched first. `PATH` is only consulted as a
/// fallback and entries that look like they belong to a stout prefix / Cellar
/// are skipped, so an installed package cannot shadow a tool (for example by
/// dropping a fake `patchelf` into `<prefix>/bin`, which is commonly on `PATH`).
fn trusted_tool_path(name: &str) -> Option<PathBuf> {
    // Never include a package prefix/bin directory here: packages install
    // into it, so a malicious bottle could shadow `install_name_tool`,
    // `codesign`, etc. and get itself executed during a later install.
    const TRUSTED_DIRS: &[&str] = &["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
    for dir in TRUSTED_DIRS {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if is_untrusted_prefix_dir(&dir) {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Whether a `PATH` directory looks like a stout prefix/Cellar location, where a
/// malicious package could plant a tool shadowing a system binary.
fn is_untrusted_prefix_dir(dir: &Path) -> bool {
    if let Some(prefix) = std::env::var_os("STOUT_PREFIX") {
        let prefix = Path::new(&prefix);
        if !prefix.as_os_str().is_empty() && dir.starts_with(prefix) {
            return true;
        }
    }
    let s = dir.to_string_lossy();
    s.contains("/Cellar/")
        || s.ends_with("/Cellar")
        || s.contains("/.stout/")
        || s.contains("/stout/bin")
}

/// Build a `Command` for an external tool, preferring a trusted absolute path.
fn tool_command(name: &str) -> std::process::Command {
    match trusted_tool_path(name) {
        Some(path) => std::process::Command::new(path),
        // Fall back to an absolute system path rather than a bare name, which
        // would re-introduce an untrusted `PATH` lookup.
        None => std::process::Command::new(Path::new("/usr/bin").join(name)),
    }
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
/// Relocate Homebrew placeholders in the extracted bottle
///
/// Replaces @@HOMEBREW_PREFIX@@ and similar placeholders with actual paths
pub fn relocate_bottle(install_path: impl AsRef<Path>, prefix: impl AsRef<Path>) -> Result<usize> {
    let install_path = install_path.as_ref();
    let prefix = prefix.as_ref();
    let cellar = prefix.join("Cellar");

    let prefix_str = prefix.to_string_lossy();
    let cellar_str = cellar.to_string_lossy();

    // Walk all files, then process in parallel
    let files = walkdir(install_path)?;
    let relocated_count = AtomicUsize::new(0);

    // Clean up orphaned .stout-reloc temp files from interrupted runs
    for path in &files {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.ends_with(".stout-reloc") {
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

    groups.par_iter().for_each(|group| {
        let Some(primary) = group.first() else {
            return;
        };

        let modified = if is_elf_binary(primary) {
            relocate_elf_binary(primary, &prefix_str).unwrap_or(false)
        } else if is_macho_binary(primary) {
            #[cfg(target_os = "macos")]
            {
                relocate_macho_binary(primary, &prefix_str, &cellar_str).unwrap_or(false)
            }
            #[cfg(not(target_os = "macos"))]
            {
                false
            }
        } else {
            relocate_file(primary, &prefix_str, &cellar_str).unwrap_or(false)
        };

        if modified {
            relocated_count.fetch_add(1, Ordering::Relaxed);
        }

        // If the representative's inode changed (atomic write,
        // install_name_tool, codesign), the siblings still reference the old
        // bytes. Recreate them as hardlinks to the relocated file.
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
    });

    let count = relocated_count.load(Ordering::Relaxed);
    if count > 0 {
        debug!("Relocated {} files", count);
    }

    Ok(count)
}

/// Verify that no symlink in an extracted tree resolves outside `root`.
///
/// Prevents archive symlink-escape attacks for extractions that do not go
/// through the bottle path (`extract_bottle`). Symlinks are inspected with
/// `entry.file_type()`, which reports a link without following it, so the walk
/// never descends through a symlinked directory.
pub fn verify_extracted_tree(root: &Path) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }

    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                warn!(
                    "Could not read {} while verifying extraction: {}",
                    dir.display(),
                    e
                );
                continue;
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };

            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };

            if file_type.is_symlink() {
                let target = fs::read_link(&path)?;
                let resolved = if target.is_absolute() {
                    target.clone()
                } else {
                    path.parent().unwrap_or(root).join(&target)
                };
                // Follows existing symlink chains too, so `a -> ..` combined
                // with `b -> a/../../etc/passwd` cannot slip through.
                if ensure_within_root(root, &resolved).is_err() {
                    return Err(Error::Archive(format!(
                        "symlink escapes extraction directory: {} -> {}",
                        path.display(),
                        target.display()
                    )));
                }
            } else if file_type.is_dir() {
                stack.push(path);
            }
        }
    }

    Ok(())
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
    let mut pairs: Vec<(&[u8], &[u8])> = vec![
        (PH_PREFIX, prefix.as_bytes()),
        (PH_CELLAR, cellar.as_bytes()),
        (PH_LIBRARY, library.as_bytes()),
        (PH_REPOSITORY, prefix.as_bytes()),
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
/// Remove an installed package from the Cellar
pub fn remove_package(cellar: impl AsRef<Path>, name: &str, version: &str) -> Result<()> {
    if !is_safe_component(name) || !is_safe_component(version) {
        return Err(Error::InvalidName(format!("{}/{}", name, version)));
    }

    reject_symlinked_ancestor(cellar.as_ref(), &[name, version])?;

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
            let _ = fs::set_permissions(self.path, perms);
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

/// Write data to a file atomically: write to a temp file, then rename.
/// Preserves the original file's permissions.
fn atomic_write(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());

    // Unique temp file in the same directory avoids collisions between files
    // that share a stem (e.g. foo.txt / foo.md) and between parallel workers.
    let mut tmp = match parent {
        Some(dir) => tempfile::NamedTempFile::new_in(dir),
        None => tempfile::NamedTempFile::new(),
    }
    .map_err(Error::Io)?;

    tmp.write_all(contents).map_err(Error::Io)?;
    tmp.as_file().sync_all().map_err(Error::Io)?;

    if let Ok(meta) = fs::metadata(path) {
        let _ = fs::set_permissions(tmp.path(), meta.permissions());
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
        .replace("@@HOMEBREW_JAVA@@", &java_home_path())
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
    let pairs: &[(&[u8], &[u8])] = &[
        (PH_PREFIX, prefix.as_bytes()),
        (PH_CELLAR, cellar.as_bytes()),
        (PH_LIBRARY, library.as_bytes()),
        (PH_REPOSITORY, prefix.as_bytes()),
    ];

    let mut new_contents = post_contents;
    let mut embedded_modified = false;

    for &(needle, replacement) in pairs {
        if replacement.len() > needle.len() {
            // Longer replacements (CELLAR, LIBRARY on ARM Mac) are handled by
            // install_name_tool for load commands. For embedded strings, we
            // can't safely expand without parsing Mach-O structure.
            if memmem::find(&new_contents, needle).is_some() {
                debug!(
                    "Skipping longer placeholder {:?} in embedded strings of {} \
                     (expected to be handled by install_name_tool)",
                    std::str::from_utf8(needle).unwrap_or("???"),
                    path.display()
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

/// Scan a directory for files containing unresolved @@HOMEBREW_*@@ placeholders.
///
/// Scans all files including binaries and dylibs so they can be reported.
/// Both text files and Mach-O binaries are fixed via `relocate_bottle`.
pub fn scan_unrelocated_files(install_path: impl AsRef<Path>) -> Result<Vec<PathBuf>> {
    let install_path = install_path.as_ref();
    let mut unrelocated = Vec::new();

    let finder = memmem::Finder::new(HOMEBREW_MARKER);

    for entry in walkdir(install_path)? {
        let metadata = match fs::symlink_metadata(&entry) {
            Ok(m) => m,
            Err(_) => continue,
        };

        if !metadata.is_file() || should_skip_scan(&entry) {
            continue;
        }

        if let Ok(mut file) = File::open(&entry) {
            // Stream the file in chunks instead of loading it wholesale, so
            // scanning a Cellar does not read every executable into RAM.
            let mut chunk = vec![0u8; 64 * 1024];
            let mut carry: Vec<u8> = Vec::new();
            let keep = HOMEBREW_MARKER.len().saturating_sub(1);
            let mut found = false;

            loop {
                match file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut window = Vec::with_capacity(carry.len() + n);
                        window.extend_from_slice(&carry);
                        window.extend_from_slice(&chunk[..n]);

                        if finder.find(&window).is_some() {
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

/// Create directory and all parents, removing any conflicting files in the path
///
/// Unlike std::fs::create_dir_all, this will remove files that exist where
/// directories need to be created.
pub(crate) fn create_dir_all_force(path: &Path) -> std::io::Result<()> {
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
    // existing real directory. Any symlinked component encountered on the way
    // is rejected (unless it is above the first already-existing real dir, so
    // system symlinks such as `/var` are not falsely flagged).
    let mut to_create: Vec<&Path> = Vec::new();
    let mut current = path;

    loop {
        match current.symlink_metadata() {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(symlinked(current));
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
    fn refuses_path_entries_inside_a_stout_prefix() {
        assert!(is_untrusted_prefix_dir(Path::new(
            "/opt/homebrew/Cellar/jq/1.7/bin"
        )));
        assert!(is_untrusted_prefix_dir(Path::new(
            "/home/u/.stout/prefix/bin"
        )));
        assert!(is_untrusted_prefix_dir(Path::new("/x/stout/bin")));
        assert!(!is_untrusted_prefix_dir(Path::new("/usr/bin")));
        assert!(!is_untrusted_prefix_dir(Path::new("/opt/homebrew/bin")));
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
