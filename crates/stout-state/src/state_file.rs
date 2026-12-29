//! Generic load/save/lock plumbing shared by every state type.
//!
//! `InstalledPackages`, `Config`, `PackageHistory`, `TapManager`, `Lockfile`
//! and `InstalledCasks` all persisted a single serializable value through the
//! same sequence: read, deserialize, reconcile/validate, atomic write, all
//! guarded by [`crate::io::StateLock`]. Keeping that sequence in one place
//! means a fix to locking, permissions or error handling cannot land in only
//! some of the copies.

use crate::error::Result;
use crate::io::{self, StateLock};
use serde::{de::DeserializeOwned, Serialize};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

/// On-disk serialization format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Toml,
    Json,
}

/// Intended file permissions for the state file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Privacy {
    /// World-readable unless the destination already exists.
    Shared,
    /// Owner-only (0600).
    Private,
}

/// What to do when the state file does not exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    /// Load [`Default::default`].
    Default,
    /// Surface the underlying I/O error.
    Error,
}

/// A state value persisted to a single file.
///
/// `Context` carries whatever the type needs beyond its path, such as [`Paths`]
/// for reconciliation against the Cellar/Caskroom.
pub trait StateData: Serialize + DeserializeOwned + Default {
    type Context;

    /// Run after deserializing (and after choosing `Default` for a missing
    /// file), before the value is returned or mutated.
    fn reconcile(&mut self, _context: &Self::Context) {}

    /// Reject values this build cannot represent faithfully.
    fn validate(&self) -> Result<()> {
        Ok(())
    }

    /// Write supplementary copies of the state before the primary file.
    fn persist_extra(&self, _context: &Self::Context) -> Result<()> {
        Ok(())
    }
}

/// A typed state file: path, format, permissions and missing-file policy.
pub struct StateFile<T: StateData> {
    path: PathBuf,
    format: Format,
    privacy: Privacy,
    missing: Missing,
    _marker: PhantomData<T>,
}

impl<T: StateData> StateFile<T> {
    /// A state file that loads as `T::default()` when it is absent.
    pub fn new(path: impl Into<PathBuf>, format: Format, privacy: Privacy) -> Self {
        Self {
            path: path.into(),
            format,
            privacy,
            missing: Missing::Default,
            _marker: PhantomData,
        }
    }

    /// A state file that must already exist.
    pub fn required(path: impl Into<PathBuf>, format: Format, privacy: Privacy) -> Self {
        Self {
            path: path.into(),
            format,
            privacy,
            missing: Missing::Error,
            _marker: PhantomData,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Result<T> {
        let contents = match std::fs::read_to_string(&self.path) {
            Ok(contents) => contents,
            // Only a genuinely absent file falls back to the default. Treating
            // any failed `exists()` (EACCES on the parent, ELOOP, ENOTDIR) as
            // "missing" would let a later save overwrite a real state file
            // with a fresh default.
            Err(e)
                if self.missing == Missing::Default && e.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(T::default())
            }
            Err(e) => return Err(e.into()),
        };
        match self.format {
            Format::Toml => Ok(toml::from_str(&contents)?),
            Format::Json => Ok(serde_json::from_str(&contents)?),
        }
    }

    pub fn load(&self, context: &T::Context) -> Result<T> {
        let mut value = self.read()?;
        value.reconcile(context);
        value.validate()?;
        Ok(value)
    }

    /// Load the persisted value without running [`StateData::reconcile`].
    ///
    /// Use this when a caller needs to compare the stored state against the
    /// external source of truth it is reconciled with (for example Cellar
    /// drift detection or import); the reconciled view would already match
    /// and hide the drift.
    pub fn load_stored(&self) -> Result<T> {
        let value = self.read()?;
        value.validate()?;
        Ok(value)
    }

    fn save_unlocked(&self, value: &T, context: &T::Context) -> Result<()> {
        value.persist_extra(context)?;
        let contents = match self.format {
            Format::Toml => toml::to_string_pretty(value)?,
            Format::Json => serde_json::to_string_pretty(value)?,
        };
        match self.privacy {
            Privacy::Shared => io::write_atomic(&self.path, contents),
            Privacy::Private => io::write_atomic_private(&self.path, contents),
        }
    }

    /// Load the state, acquiring the lock only for the read.
    pub fn load_locked(&self, context: &T::Context) -> Result<(StateLock, T)> {
        let lock = StateLock::acquire(&self.path)?;
        let state = self.load(context)?;
        Ok((lock, state))
    }

    /// Persist the state while the caller already holds the lock.
    pub fn save_locked(&self, value: &T, lock: &StateLock, context: &T::Context) -> Result<()> {
        lock.ensure_guards(&self.path)?;
        self.save_unlocked(value, context)
    }

    /// Save the state, acquiring the lock only for the write.
    pub fn save(&self, value: &T, context: &T::Context) -> Result<()> {
        self.save_locked(value, &StateLock::acquire(&self.path)?, context)
    }

    /// Atomically load, mutate and save, holding the lock for the whole cycle.
    pub fn update<F>(&self, context: &T::Context, f: F) -> Result<T>
    where
        F: FnOnce(&mut T),
    {
        self.update_with(context, |state| {
            f(state);
            Ok(())
        })
        .map(|(state, ())| state)
    }

    /// Fallible [`update`](Self::update); nothing is written when `f` fails.
    pub fn update_with<F, R>(&self, context: &T::Context, f: F) -> Result<(T, R)>
    where
        F: FnOnce(&mut T) -> Result<R>,
    {
        io::with_state_lock(&self.path, |lock| {
            let mut state = self.load(context)?;
            let out = f(&mut state)?;
            self.save_locked(&state, lock, context)?;
            Ok((state, out))
        })
    }

    /// Async counterpart of [`load_locked`](Self::load_locked).
    pub async fn load_locked_async(&self, context: &T::Context) -> Result<(StateLock, T)> {
        let lock = StateLock::acquire_async(&self.path).await?;
        let state = self.load(context)?;
        Ok((lock, state))
    }

    /// Async counterpart of [`update`](Self::update).
    pub async fn update_async<F>(&self, context: &T::Context, f: F) -> Result<T>
    where
        F: FnOnce(&mut T),
    {
        self.update_with_async(context, |state| {
            f(state);
            Ok(())
        })
        .await
        .map(|(state, ())| state)
    }

    /// Async counterpart of [`update_with`](Self::update_with).
    pub async fn update_with_async<F, R>(&self, context: &T::Context, f: F) -> Result<(T, R)>
    where
        F: FnOnce(&mut T) -> Result<R>,
    {
        io::with_state_lock_async(&self.path, |lock| {
            let mut state = self.load(context)?;
            let out = f(&mut state)?;
            self.save_locked(&state, lock, context)?;
            Ok((state, out))
        })
        .await
    }
}
