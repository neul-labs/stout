//! One hardened tar extractor shared by bottles, cask archives and source
//! builds.
//!
//! Every call site used to carry its own partial implementation of the same
//! safety rules, with different limits and different gaps (xattrs, hardlink
//! re-validation, symlink targets). This module is the single implementation:
//!
//! - entry paths are normalised and rejected if absolute or containing `..`;
//! - directories are created one component at a time and never through a
//!   symlink;
//! - symlink targets are resolved against a configurable root (the keg/prefix
//!   for bottles, the extraction directory for casks/sources);
//! - hardlinks are deferred until all regular files exist, then re-validated
//!   and created with a copy fallback;
//! - FIFOs, devices and unknown entry types are refused;
//! - entry count and decompressed size are bounded, and the gzip stream is
//!   drained so truncation is detected.

use crate::path::{ensure_within_root, normalize_lexical};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use thiserror::Error;

/// Errors produced by [`extract_tar`].
#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid archive: {0}")]
    Invalid(String),

    #[error("unsafe archive path: {0}")]
    UnsafePath(String),

    #[error("archive exceeds maximum entry count of {0}")]
    TooManyEntries(usize),

    #[error("archive exceeds maximum decompressed size of {0} bytes")]
    TooLarge(u64),

    #[error("unsupported archive entry type {kind:?} for '{}'", path.display())]
    Unsupported { kind: tar::EntryType, path: PathBuf },
}

/// Caps applied while extracting an archive.
#[derive(Debug, Clone, Copy)]
pub struct ExtractLimits {
    /// Maximum number of tar entries.
    pub max_entries: usize,
    /// Maximum decompressed bytes consumed from the archive.
    pub max_bytes: u64,
}

impl ExtractLimits {
    /// Construct a set of limits.
    pub const fn new(max_entries: usize, max_bytes: u64) -> Self {
        Self {
            max_entries,
            max_bytes,
        }
    }
}

/// Policy knobs for [`extract_tar`].
#[derive(Debug, Clone, Copy)]
pub struct ExtractOptions<'a> {
    /// Entry count / size limits.
    pub limits: ExtractLimits,
    /// Root a symlink is allowed to resolve within. Defaults to the extraction
    /// directory. Bottles pass the Homebrew prefix so legitimate
    /// `etc/clang -> ../../../../etc/clang` links are accepted.
    pub symlink_root: Option<&'a Path>,
    /// Restore extended attributes from the archive (default: off).
    pub preserve_xattrs: bool,
}

impl<'a> ExtractOptions<'a> {
    /// Options with the given limits and the default (strict) security policy.
    pub fn new(limits: ExtractLimits) -> Self {
        Self {
            limits,
            symlink_root: None,
            preserve_xattrs: false,
        }
    }

    /// Override the root symlink targets may resolve within.
    pub fn with_symlink_root(mut self, root: &'a Path) -> Self {
        self.symlink_root = Some(root);
        self
    }

    /// Allow the archive to restore extended attributes.
    pub fn preserve_xattrs(mut self, preserve: bool) -> Self {
        self.preserve_xattrs = preserve;
        self
    }
}

/// Callbacks run by [`extract_tar`] for callers that need extra validation.
///
/// `on_entry` runs before each entry is extracted, with the normalised
/// archive-relative path. `on_hardlink` runs before a deferred hardlink is
/// materialised, with absolute paths inside the extraction directory.
pub trait ExtractHook {
    /// Validate (or record) an entry just before extraction.
    fn on_entry<R: Read>(
        &mut self,
        _entry: &mut tar::Entry<'_, R>,
        _rel: &Path,
    ) -> Result<(), ExtractError> {
        Ok(())
    }

    /// Validate a deferred hardlink before it is created.
    fn on_hardlink(&mut self, _link: &Path, _target: &Path) -> Result<(), ExtractError> {
        Ok(())
    }
}

/// A hook that performs no extra validation.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopHook;

impl ExtractHook for NoopHook {}

/// Extract a tar stream into `dest` using a single hardened implementation.
///
/// The reader is consumed to the end of the (possibly compressed) stream, so
/// callers may pass a `flate2` decoder directly. See the module docs for the
/// enforced rules.
pub fn extract_tar<R, H>(
    reader: R,
    dest: &Path,
    options: &ExtractOptions<'_>,
    hook: &mut H,
) -> Result<(), ExtractError>
where
    R: Read,
    H: ExtractHook,
{
    fs::create_dir_all(dest)?;
    let symlink_root = options.symlink_root.unwrap_or(dest);

    // Cap the decompressed stream so a gzip bomb cannot exhaust the disk. The
    // counter is shared so a cap hit is distinguishable from any other I/O
    // error even after the archive has consumed the error.
    let consumed = Arc::new(AtomicU64::new(0));
    let capped = CappedReader::new(reader, options.limits.max_bytes, Arc::clone(&consumed));
    let mut archive = tar::Archive::new(capped);
    let mut hardlinks: Vec<(PathBuf, PathBuf)> = Vec::new();

    let entries_result = extract_entries(
        &mut archive,
        dest,
        symlink_root,
        options,
        hook,
        &mut hardlinks,
    );

    // Drain the decoder so a truncated gzip stream fails its CRC check.
    let drain_result = if entries_result.is_ok() {
        std::io::copy(&mut archive.into_inner(), &mut io::sink()).map(|_| ())
    } else {
        // The archive is already failing; no need to drain it.
        drop(archive);
        Ok(())
    };

    if consumed.load(Ordering::Relaxed) > options.limits.max_bytes {
        return Err(ExtractError::TooLarge(options.limits.max_bytes));
    }
    entries_result?;
    drain_result?;

    // Resolve hardlinks only after every regular file has been extracted. A
    // tar stream can name the target before or after the link itself.
    for (rel, target_rel) in hardlinks {
        let link_dest = dest.join(&rel);
        let target_dest = dest.join(&target_rel);
        hook.on_hardlink(&link_dest, &target_dest)?;

        // The target must be a real file inside the tree, reached without
        // following a symlink planted by the archive (a wider `symlink_root`
        // can allow one to point outside `dest`).
        if let Some(parent) = target_rel.parent() {
            reject_symlinked_path(dest, parent)?;
        }
        match target_dest.symlink_metadata() {
            Ok(meta) if meta.file_type().is_file() => {}
            _ => {
                return Err(ExtractError::Invalid(format!(
                    "hardlink target '{}' is not a regular extracted file",
                    target_rel.display()
                )));
            }
        }

        if let Some(parent) = rel.parent() {
            create_dirs_under(dest, parent)?;
        }
        remove_existing(&link_dest)?;
        if std::fs::hard_link(&target_dest, &link_dest).is_err() {
            std::fs::copy(&target_dest, &link_dest)?;
        }
    }

    Ok(())
}

/// A reader that fails once more than `max` bytes have been consumed, tracking
/// the total in a shared counter so the caller can classify the failure.
struct CappedReader<R> {
    inner: R,
    read: Arc<AtomicU64>,
    max: u64,
}

impl<R> CappedReader<R> {
    fn new(inner: R, max: u64, read: Arc<AtomicU64>) -> Self {
        Self { inner, read, max }
    }
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let already = self.read.load(Ordering::Relaxed);
        let remaining = self.max.saturating_sub(already);
        if remaining == 0 {
            // Probe one byte so an archive that fits the limit exactly ends
            // normally, while anything larger is reported as oversized.
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe) {
                Ok(0) => Ok(0),
                Ok(n) => {
                    self.read.fetch_add(n as u64, Ordering::Relaxed);
                    Err(io::Error::other("archive size limit exceeded"))
                }
                Err(e) => Err(e),
            };
        }
        let allowed = std::cmp::min(buf.len() as u64, remaining) as usize;
        let n = self.inner.read(&mut buf[..allowed])?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Extract every entry of `archive`, collecting deferred hardlinks.
fn extract_entries<R, H>(
    archive: &mut tar::Archive<R>,
    dest: &Path,
    symlink_root: &Path,
    options: &ExtractOptions<'_>,
    hook: &mut H,
    hardlinks: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), ExtractError>
where
    R: Read,
    H: ExtractHook,
{
    let mut entry_count = 0usize;
    let mut declared_bytes = 0u64;

    for entry in archive.entries()? {
        entry_count += 1;
        if entry_count > options.limits.max_entries {
            return Err(ExtractError::TooManyEntries(options.limits.max_entries));
        }

        let mut entry = entry?;
        declared_bytes = declared_bytes.saturating_add(entry.size());
        if declared_bytes > options.limits.max_bytes {
            return Err(ExtractError::TooLarge(options.limits.max_bytes));
        }

        let raw = entry.path()?.into_owned();
        let rel = normalize_entry_path(&raw)?;
        hook.on_entry(&mut entry, &rel)?;
        let dest_path = dest.join(&rel);
        let entry_type = entry.header().entry_type();

        match entry_type {
            tar::EntryType::Directory => {
                create_dirs_under(dest, &rel)?;
            }
            tar::EntryType::Symlink => {
                if rel.as_os_str().is_empty() {
                    return Err(ExtractError::Invalid(format!(
                        "symlink entry has no path: {}",
                        raw.display()
                    )));
                }
                let target = entry.link_name()?.unwrap_or_default().into_owned();
                if let Some(parent) = rel.parent() {
                    create_dirs_under(dest, parent)?;
                }
                validate_symlink_target(symlink_root, &dest_path, &target)?;
                remove_existing(&dest_path)?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(&target, &dest_path)?;
                #[cfg(not(unix))]
                {
                    return Err(ExtractError::Unsupported {
                        kind: entry_type,
                        path: raw,
                    });
                }
            }
            tar::EntryType::Link => {
                let target = entry.link_name()?.unwrap_or_default().into_owned();
                let target_rel = normalize_entry_path(&target)?;
                hardlinks.push((rel, target_rel));
            }
            ty if ty.is_file() => {
                if rel.as_os_str().is_empty() {
                    return Err(ExtractError::Invalid(format!(
                        "file entry has no path: {}",
                        raw.display()
                    )));
                }
                if let Some(parent) = rel.parent() {
                    create_dirs_under(dest, parent)?;
                }
                remove_existing(&dest_path)?;
                entry.set_unpack_xattrs(options.preserve_xattrs);
                // `unpack_in` canonicalises the parent and refuses escapes.
                if !entry.unpack_in(dest)? {
                    return Err(ExtractError::UnsafePath(format!(
                        "refused to extract unsafe entry: {}",
                        raw.display()
                    )));
                }
            }
            other => {
                return Err(ExtractError::Unsupported {
                    kind: other,
                    path: raw,
                });
            }
        }
    }

    Ok(())
}

/// Normalise an archive path to a relative path made of normal components.
///
/// A leading `./` is dropped; absolute paths, prefixes and `..` are rejected.
/// The result may be empty for an entry that names the extraction root (`./`).
fn normalize_entry_path(path: &Path) -> Result<PathBuf, ExtractError> {
    if path.as_os_str().is_empty() {
        return Err(ExtractError::Invalid("empty path in archive".to_string()));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => out.push(name),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ExtractError::UnsafePath(format!(
                    "unsafe path in archive: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(out)
}

/// Create `base/rel` one component at a time, refusing to traverse or replace
/// symlinks planted by the archive.
fn create_dirs_under(base: &Path, rel: &Path) -> Result<(), ExtractError> {
    let mut cur = base.to_path_buf();
    for component in rel.components() {
        match component {
            Component::Normal(name) => {
                cur.push(name);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(ExtractError::UnsafePath(format!(
                            "refusing to extract through symlink: {}",
                            cur.display()
                        )));
                    }
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => {
                        return Err(ExtractError::Invalid(format!(
                            "archive entry conflicts with non-directory: {}",
                            cur.display()
                        )));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        fs::create_dir(&cur)?;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Component::CurDir => {}
            _ => {
                return Err(ExtractError::UnsafePath(format!(
                    "unsafe directory component in {}",
                    rel.display()
                )));
            }
        }
    }
    Ok(())
}

/// Reject `base/component...` when any component is a symlink.
///
/// Used by callers that are about to create a path (or remove beneath it) and
/// must not follow a symlink planted in the directory hierarchy. Missing
/// components are fine: the caller is about to create them.
pub fn reject_symlinked_ancestor(base: &Path, components: &[&str]) -> Result<(), ExtractError> {
    let mut rel = PathBuf::new();
    for component in components {
        rel.push(component);
    }
    reject_symlinked_path(base, &rel)
}

/// Path-based form of [`reject_symlinked_ancestor`].
fn reject_symlinked_path(base: &Path, rel: &Path) -> Result<(), ExtractError> {
    let mut current = base.to_path_buf();
    for component in rel.components() {
        match component {
            Component::Normal(name) => current.push(name),
            Component::CurDir => {}
            _ => {
                return Err(ExtractError::UnsafePath(format!(
                    "unsafe path component in {}",
                    rel.display()
                )));
            }
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(ExtractError::UnsafePath(format!(
                    "refusing to operate through symlinked path: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // Any other stat failure means we cannot prove the path is not a
            // symlink. Refuse rather than proceeding through an unknown path.
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Remove a file/directory/symlink without following links.
pub fn remove_existing(path: &Path) -> Result<(), ExtractError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => fs::remove_dir_all(path)?,
        Ok(_) => fs::remove_file(path)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// Validate that a symlink target resolves within `root`.
fn validate_symlink_target(
    root: &Path,
    link_path: &Path,
    target: &Path,
) -> Result<(), ExtractError> {
    if target.as_os_str().is_empty() {
        return Err(ExtractError::Invalid(
            "archive contains an empty symlink target".to_string(),
        ));
    }
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        link_path.parent().unwrap_or(root).join(target)
    };
    ensure_within_root(root, &joined).map_err(|e| {
        ExtractError::UnsafePath(format!(
            "symlink target '{}' escapes '{}': {}",
            target.display(),
            normalize_lexical(root).display(),
            e
        ))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn tar_gz(entries: &[(&str, tar::EntryType, Option<&str>, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, kind, link, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_entry_type(*kind);
            if let Some(target) = link {
                let mut link_header = header.clone();
                link_header
                    .set_link_name(*target)
                    .expect("valid link target");
                builder
                    .append_data(&mut link_header, name, *data)
                    .expect("append link");
            } else {
                builder
                    .append_data(&mut header, name, *data)
                    .expect("append entry");
            }
        }
        let raw = builder.into_inner().expect("finish tar");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&raw).unwrap();
        encoder.finish().unwrap()
    }

    fn inflate(bytes: &[u8]) -> impl Read + '_ {
        flate2::read::GzDecoder::new(bytes)
    }

    fn options() -> ExtractOptions<'static> {
        ExtractOptions::new(ExtractLimits::new(10_000, 8 * 1024 * 1024))
    }

    #[test]
    fn extracts_files_dirs_and_in_tree_symlinks() {
        let bytes = tar_gz(&[
            ("pkg/", tar::EntryType::Directory, None, b""),
            ("pkg/file", tar::EntryType::Regular, None, b"hi"),
            ("pkg/link", tar::EntryType::Symlink, Some("file"), b""),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        extract_tar(inflate(&bytes), &dest, &options(), &mut NoopHook).unwrap();
        assert_eq!(std::fs::read(dest.join("pkg/file")).unwrap(), b"hi");
        assert_eq!(std::fs::read(dest.join("pkg/link")).unwrap(), b"hi");
    }

    #[test]
    fn rejects_escaping_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("outside"), b"secret").unwrap();
        let bytes = tar_gz(&[
            ("evil", tar::EntryType::Symlink, Some("../outside"), b""),
            ("evil/pwn", tar::EntryType::Regular, None, b"pwn"),
        ]);
        let dest = tmp.path().join("dest");
        let err = extract_tar(inflate(&bytes), &dest, &options(), &mut NoopHook).unwrap_err();
        assert!(matches!(err, ExtractError::UnsafePath(_)), "{err}");
        assert_eq!(
            std::fs::read(tmp.path().join("outside")).unwrap(),
            b"secret"
        );
    }

    #[test]
    fn rejects_parent_traversal_and_absolute_paths() {
        // Exercise the normaliser directly: `tar::Builder` refuses to write
        // such names, but a hostile archive can still contain them.
        for bad in ["../escape", "/etc/passwd", "pkg/../../escape"] {
            let err = normalize_entry_path(Path::new(bad)).unwrap_err();
            assert!(matches!(err, ExtractError::UnsafePath(_)), "{bad}: {err}");
        }
        assert_eq!(
            normalize_entry_path(Path::new("./pkg/file")).unwrap(),
            PathBuf::from("pkg/file")
        );
    }

    #[test]
    fn deferred_hardlink_resolves_forward_reference() {
        let bytes = tar_gz(&[
            // Link first, target later: only deferred resolution can succeed.
            ("pkg/link", tar::EntryType::Link, Some("pkg/target"), b""),
            ("pkg/target", tar::EntryType::Regular, None, b"data"),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        extract_tar(inflate(&bytes), &dest, &options(), &mut NoopHook).unwrap();
        assert_eq!(std::fs::read(dest.join("pkg/link")).unwrap(), b"data");
    }

    #[test]
    fn rejects_hardlink_through_symlinked_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"secret").unwrap();
        let bytes = tar_gz(&[
            ("pkg", tar::EntryType::Symlink, Some("../outside"), b""),
            ("hard", tar::EntryType::Link, Some("pkg/secret"), b""),
        ]);
        let dest = tmp.path().join("dest");
        // A wider symlink root (the bottle case) permits the symlink itself;
        // the deferred hardlink must still not resolve through it.
        let opts = options().with_symlink_root(tmp.path());
        let err = extract_tar(inflate(&bytes), &dest, &opts, &mut NoopHook).unwrap_err();
        assert!(matches!(err, ExtractError::UnsafePath(_)), "{err}");
        assert!(!dest.join("hard").exists());
    }

    #[test]
    fn rejects_hardlink_to_symlink() {
        let bytes = tar_gz(&[
            ("pkg/real", tar::EntryType::Regular, None, b"data"),
            ("pkg/link", tar::EntryType::Symlink, Some("real"), b""),
            ("pkg/hard", tar::EntryType::Link, Some("pkg/link"), b""),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        let err = extract_tar(inflate(&bytes), &dest, &options(), &mut NoopHook).unwrap_err();
        assert!(matches!(err, ExtractError::Invalid(_)), "{err}");
    }

    #[test]
    fn enforces_entry_and_size_limits() {
        let bytes = tar_gz(&[("pkg/a", tar::EntryType::Regular, None, b"abc")]);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");

        let entry_limited = ExtractOptions::new(ExtractLimits::new(0, 1024));
        assert!(matches!(
            extract_tar(inflate(&bytes), &dest, &entry_limited, &mut NoopHook),
            Err(ExtractError::TooManyEntries(0))
        ));

        let size_limited = ExtractOptions::new(ExtractLimits::new(10, 2));
        assert!(matches!(
            extract_tar(inflate(&bytes), &dest, &size_limited, &mut NoopHook),
            Err(ExtractError::TooLarge(2))
        ));
    }

    #[test]
    fn refuses_device_entries() {
        let bytes = tar_gz(&[("pkg/fifo", tar::EntryType::Fifo, None, b"")]);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        let err = extract_tar(inflate(&bytes), &dest, &options(), &mut NoopHook).unwrap_err();
        assert!(matches!(err, ExtractError::Unsupported { .. }), "{err}");
    }
}
