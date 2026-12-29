//! Atomic file writes and advisory state locks.
//!
//! All state files managed by stout (`installed.toml`, `history.json`,
//! `config.toml`, `taps.toml`, `stout.lock`, cask state, ...) are written
//! through [`write_atomic`] so that a crash or a concurrent run can never leave
//! a half-written file behind, and the write itself is serialised with a
//! [`StateLock`].
//!
//! A bare `save` only serialises the *write*: a caller that does
//! `load(); mutate; save();` can still lose a concurrent update, because the
//! other process may write between its own load and save. State types in this
//! crate therefore expose an `update` primitive (built on [`with_state_lock`])
//! that holds the lock across the whole load -> mutate -> save sequence. Use it
//! for every mutation; reach for `load_locked`/`save_locked` only when the
//! mutating logic cannot be expressed as a closure.
//!
//! Never nest two locks: commands that must update several state files do so
//! one file at a time, in sequence, rather than holding one lock while taking
//! another.

use crate::error::{Error, Result};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

/// Default time to wait for a contended state lock before giving up.
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// On non-Unix platforms (where a `create_new` lock file is used instead of
/// `flock`), a lock file older than this is assumed to be from a crashed
/// process and is broken automatically. Unix uses `flock`, which the kernel
/// releases on process exit, so it never needs staleness breaking.
///
/// Deliberately generous: the lock is held for a whole install or source
/// build, which can take tens of minutes, and stealing a live lock (two
/// processes mutating the Cellar at once) is far worse than waiting for a
/// crashed one to expire.
pub const STALE_LOCK_AGE: Duration = Duration::from_secs(30 * 60);

/// Write `contents` to `path` atomically.
///
/// The bytes are first written to a temporary file in the *same* directory as
/// `path` (so the final rename cannot cross a filesystem boundary), flushed to
/// disk, and then atomically renamed over the destination. Any missing parent
/// directories are created first.
///
/// On success readers either observe the old file or the complete new file,
/// never a partial write.
pub fn write_atomic(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> Result<()> {
    write_atomic_impl(path.as_ref(), contents.as_ref(), true, Visibility::Shared)
}

/// Write `contents` to `path` atomically, keeping the file private (mode 0600).
///
/// Use this for state that may embed secrets: tap URLs commonly carry access
/// tokens (`https://x-access-token:...@github.com/org/tap`), and
/// `config.toml` holds trusted signing keys. An existing, more permissive mode
/// is tightened rather than preserved, so files created before this default
/// are not left world-readable.
pub fn write_atomic_private(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> Result<()> {
    write_atomic_impl(path.as_ref(), contents.as_ref(), true, Visibility::Private)
}

/// Like [`write_atomic`] but skips the `fsync` of the file and its directory.
///
/// The rename is still atomic with respect to concurrent readers, but a power
/// loss can lose the new contents. Use this only for bulk, regenerable output
/// (for example mirror metadata) where the caller syncs directories in one
/// batch afterwards via [`sync_dir`].
pub fn write_atomic_unsynced(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> Result<()> {
    write_atomic_impl(path.as_ref(), contents.as_ref(), false, Visibility::Shared)
}

/// Intended visibility of a state file written by [`write_atomic_impl`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Visibility {
    /// World-readable unless the destination already exists (then unchanged).
    Shared,
    /// Owner-only, clamping an existing mode down to 0600.
    Private,
}

fn write_atomic_impl(
    path: &Path,
    contents: &[u8],
    sync: bool,
    visibility: Visibility,
) -> Result<()> {
    // Users keep state files such as `~/.stout/config.toml` as symlinks into a
    // dotfiles repo. Renaming over the link would replace it with a regular
    // file and silently detach it from the repo, so write to the link target.
    let resolved = resolve_symlink_target(path)?;
    let path = resolved.as_path();

    // Persist requires the temp file to live on the same filesystem as the
    // destination, so always create it next to the target. A bare filename has
    // no parent, in which case the current directory is used.
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&parent)?;

    let mut tmp = NamedTempFile::new_in(&parent)?;
    // `NamedTempFile` creates the file with mode 0600. Shared files preserve
    // the destination's existing mode (important for mirror files served to
    // other users) and default to 0644 rather than leaking 0600 onto every
    // state/manifest/index file. Private files are always 0600, clamping a
    // mode inherited from a pre-existing file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let existing = std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o777)
            .ok();
        let mode = match visibility {
            Visibility::Private => 0o600,
            Visibility::Shared => existing.unwrap_or(0o644),
        };
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    tmp.write_all(contents)?;
    if sync {
        tmp.as_file_mut().sync_all()?;
    }
    tmp.persist(path).map_err(|e| e.error)?;

    // Persist the rename itself: fsync the containing directory so the new
    // directory entry survives a power loss.
    if sync {
        sync_dir(&parent);
    }

    Ok(())
}

/// Follow a chain of symlinks and return the path that should be written.
///
/// Returns the original path when it is not a symlink (including when it does
/// not exist yet). Dangling links are resolved lexically relative to the link's
/// parent, so writing through a link to a not-yet-created dotfiles file works.
fn resolve_symlink_target(path: &Path) -> Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..32 {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&current)?;
                current = if target.is_absolute() {
                    target
                } else {
                    current
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(Path::new)
                        .unwrap_or_else(|| Path::new("."))
                        .join(target)
                };
            }
            _ => return Ok(current),
        }
    }
    Err(Error::State(format!(
        "too many levels of symbolic links: {}",
        path.display()
    )))
}

/// Best-effort `fsync` of a directory so a preceding rename is durable.
///
/// Directory fsync is not supported on every platform/filesystem, so failures
/// are ignored rather than turned into hard errors.
pub fn sync_dir(dir: &Path) {
    if let Ok(file) = std::fs::File::open(dir) {
        let _ = file.sync_all();
    }
}

/// Run `f` while holding the exclusive state lock for `target`.
///
/// This is the shared building block behind the `update` primitives on the
/// state types ([`InstalledPackages::update`](crate::InstalledPackages::update)
/// and friends). The lock is acquired once, handed to `f` — which is expected
/// to do the load, the mutation and a *lock-free* save — and released when `f`
/// returns, so the whole read-modify-write cycle is serialised.
///
/// `f` must not call a locking `save` for the same file: doing so would
/// double-lock the file from the same process and time out with
/// [`Error::LockBusy`]. Different state files may be locked in sequence, but
/// never nested (see the module docs).
pub fn with_state_lock<T, F>(target: impl AsRef<Path>, f: F) -> Result<T>
where
    F: FnOnce(&StateLock) -> Result<T>,
{
    let lock = StateLock::acquire(target)?;
    f(&lock)
}

/// Async counterpart of [`with_state_lock`].
///
/// The (potentially long) wait for a contended lock happens on the blocking
/// pool via [`StateLock::acquire_async`], so an async caller never parks a
/// tokio worker thread polling `flock`. The closure itself runs on the calling
/// task once the lock is held.
pub async fn with_state_lock_async<T, F>(target: impl AsRef<Path>, f: F) -> Result<T>
where
    F: FnOnce(&StateLock) -> Result<T>,
{
    let lock = StateLock::acquire_async(target).await?;
    f(&lock)
}

/// An advisory, exclusive lock guarding a single state file.
///
/// On Unix the lock is taken with `flock(2)` on a sibling `.lock` file. The
/// kernel releases `flock` locks automatically when the holding process exits,
/// so a crashed process can never leave the lock stuck, and two processes can
/// never hold the lock simultaneously. The lock file is intentionally never
/// deleted, so a stale-looking file can never be removed out from under a live
/// holder.
///
/// On non-Unix platforms a `create_new` lock file is used instead, with a
/// timeout-based staleness fallback.
#[derive(Debug)]
pub struct StateLock {
    path: PathBuf,
    /// PID recorded in the lock file, so the non-Unix `Drop` can avoid
    /// deleting a lock another process has taken over.
    pid: u32,
    #[cfg(unix)]
    _file: std::fs::File,
}

impl StateLock {
    /// Acquire the lock for `target`, waiting up to [`DEFAULT_LOCK_TIMEOUT`].
    pub fn acquire(target: impl AsRef<Path>) -> Result<Self> {
        Self::acquire_timeout(target, DEFAULT_LOCK_TIMEOUT)
    }

    /// Async counterpart of [`acquire`](Self::acquire).
    ///
    /// The blocking `flock` retry loop is dispatched to
    /// [`tokio::task::spawn_blocking`], so waiting for a lock held by another
    /// process does not occupy a runtime worker thread.
    pub async fn acquire_async(target: impl AsRef<Path>) -> Result<Self> {
        Self::acquire_timeout_async(target, DEFAULT_LOCK_TIMEOUT).await
    }

    /// Async counterpart of [`acquire_timeout`](Self::acquire_timeout).
    pub async fn acquire_timeout_async(
        target: impl AsRef<Path>,
        timeout: Duration,
    ) -> Result<Self> {
        let target = target.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || Self::acquire_timeout(target, timeout))
            .await
            .map_err(|e| Error::State(format!("state lock task failed: {e}")))?
    }

    /// Acquire the lock for `target`, waiting at most `timeout`.
    ///
    /// Returns [`Error::LockBusy`] if the lock is still held when the timeout
    /// elapses.
    pub fn acquire_timeout(target: impl AsRef<Path>, timeout: Duration) -> Result<Self> {
        let lock_path = lock_path_for(target.as_ref());

        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        #[cfg(unix)]
        {
            Self::acquire_unix(lock_path, timeout)
        }

        #[cfg(not(unix))]
        {
            Self::acquire_create_new(lock_path, timeout)
        }
    }

    /// Unix implementation backed by `flock(2)`.
    #[cfg(unix)]
    fn acquire_unix(lock_path: PathBuf, timeout: Duration) -> Result<Self> {
        // A lock file that is a symlink is refused rather than followed: the
        // prefix-wide operation lock lives in a directory other users may be
        // able to write (a shared `/usr/local` or `/opt/homebrew`), so a
        // pre-created symlink would otherwise make stout chmod and write the
        // link target (with whatever privileges it runs with).
        if std::fs::symlink_metadata(&lock_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(Error::State(format!(
                "refusing to use symlinked lock file: {}",
                lock_path.display()
            )));
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;

        // Re-check on the open descriptor: the path could have been replaced
        // between the check above and the open. Only operate on the inode we
        // actually opened from here on.
        let meta = file.metadata()?;
        if !meta.is_file() || !same_file(&file, &lock_path) {
            return Err(Error::State(format!(
                "refusing to use non-regular lock file: {}",
                lock_path.display()
            )));
        }

        // Make the lock file group/world writable (best effort). Lock files
        // under the state directory sit inside 0700 directories where the
        // mode is irrelevant, but the prefix-wide operation lock must stay
        // lockable by every user of a shared prefix: a file left behind by a
        // `sudo` run with a restrictive umask would otherwise permanently
        // exclude other users (who would then silently fall back to a
        // per-user lock and lose mutual exclusion on the shared Cellar).
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o666));
        }

        let start = Instant::now();
        loop {
            if try_lock_exclusive(&file)? {
                // Best-effort owner pid for debugging; not required for locking.
                let _ = file.set_len(0);
                let _ = (&file).write_all(format!("{}\n", std::process::id()).as_bytes());
                return Ok(Self {
                    path: lock_path,
                    pid: std::process::id(),
                    _file: file,
                });
            }
            if start.elapsed() >= timeout {
                return Err(Error::LockBusy(lock_path.display().to_string()));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Portable fallback used on non-Unix platforms.
    #[cfg(not(unix))]
    fn acquire_create_new(lock_path: PathBuf, timeout: Duration) -> Result<Self> {
        let start = Instant::now();
        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut file) => {
                    let pid = std::process::id();
                    let _ = writeln!(file, "{pid}");
                    return Ok(Self {
                        path: lock_path,
                        pid,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if is_stale(&lock_path) {
                        // Crashed holder: break the lock and retry immediately.
                        let _ = std::fs::remove_file(&lock_path);
                        continue;
                    }
                    if start.elapsed() >= timeout {
                        return Err(Error::LockBusy(lock_path.display().to_string()));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Path of the underlying lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// PID recorded in the lock file when the lock was taken.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether this guard was acquired for the lock file of `target`.
    ///
    /// Used by the `save_locked` methods to reject a guard that belongs to a
    /// different state file (or to a different `Paths`/prefix). The comparison
    /// is fail-closed: a guard whose target is spelled differently is refused
    /// rather than risking an unlocked read-modify-write.
    pub fn guards(&self, target: impl AsRef<Path>) -> bool {
        self.path == lock_path_for(target.as_ref())
    }

    /// Error unless this guard was acquired for `target`'s lock file.
    pub fn ensure_guards(&self, target: impl AsRef<Path>) -> Result<()> {
        if self.guards(&target) {
            Ok(())
        } else {
            Err(Error::State(format!(
                "state lock {} does not guard {}",
                self.path.display(),
                target.as_ref().display()
            )))
        }
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        // On Unix the lock is released when the backing file descriptor is
        // closed (which happens here as `_file` drops). The lock file is left
        // in place on purpose — see the type-level documentation.
        #[cfg(not(unix))]
        {
            // Only remove a lock file we still own: once another process has
            // broken it as stale and re-created it, deleting it would hand the
            // lock to a third process while the second one runs.
            let ours = std::fs::read_to_string(&self.path)
                .map(|contents| contents.trim() == self.pid.to_string())
                .unwrap_or(false);
            if ours {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// Whether the open `file` is the same inode as `path` (and not a symlink).
#[cfg(unix)]
fn same_file(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    match (file.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(open), Ok(on_disk)) => {
            !on_disk.file_type().is_symlink()
                && open.dev() == on_disk.dev()
                && open.ino() == on_disk.ino()
        }
        _ => false,
    }
}

/// Try to take an exclusive non-blocking `flock` on `file`.
///
/// Returns `Ok(false)` when the lock is held by another process (or another
/// open file description), and `Ok(true)` when acquired.
#[cfg(unix)]
fn try_lock_exclusive(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::raw::c_int;
    use std::os::unix::io::AsRawFd;

    extern "C" {
        fn flock(fd: c_int, operation: c_int) -> c_int;
    }

    const LOCK_EX: c_int = 2;
    const LOCK_NB: c_int = 4;

    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    // Retry a bounded number of times on EINTR (a signal delivered during the
    // non-blocking call). Bailing out to the caller lets it honour its own
    // timeout instead of spinning here under a signal storm.
    const EINTR_RETRIES: usize = 8;
    for _ in 0..EINTR_RETRIES {
        let err = std::io::Error::last_os_error();
        match err.kind() {
            std::io::ErrorKind::Interrupted => {
                let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
                if rc == 0 {
                    return Ok(true);
                }
            }
            // EAGAIN/EWOULDBLOCK: held by another process.
            std::io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(err),
        }
    }
    Ok(false)
}

/// Compute the lock file path for a state file (`foo.toml` -> `foo.toml.lock`).
fn lock_path_for(target: &Path) -> PathBuf {
    match target.file_name() {
        Some(name) => {
            let mut lock_name = name.to_os_string();
            lock_name.push(".lock");
            target.with_file_name(lock_name)
        }
        None => target.with_extension("lock"),
    }
}

/// Whether an existing lock file is old enough to be considered abandoned.
#[cfg(not(unix))]
fn is_stale(lock_path: &Path) -> bool {
    std::fs::metadata(lock_path)
        .and_then(|m| m.modified())
        .map(|modified| {
            modified
                .elapsed()
                .map(|age| age > STALE_LOCK_AGE)
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn state_lock_refuses_symlinked_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("installed.toml");
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"keep me").unwrap();

        // A pre-created symlink must not be followed (it would let another
        // user aim the lock's chmod/truncate at an arbitrary file).
        std::os::unix::fs::symlink(&victim, dir.path().join("installed.toml.lock")).unwrap();

        assert!(StateLock::acquire_timeout(&target, Duration::from_millis(50)).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
    }

    #[test]
    fn write_atomic_preserves_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dotfiles-config.toml");
        std::fs::write(&target, b"old").unwrap();
        let link = dir.path().join("config.toml");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(not(unix))]
        {
            // Symlinks are the behaviour under test; skip elsewhere.
            return;
        }

        write_atomic(&link, b"new").unwrap();

        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
    }
}
