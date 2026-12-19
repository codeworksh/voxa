//! Portable single-instance lock for the desktop host.
//!
//! The lock is an OS advisory file lock held for the lifetime of the guard.
//! A crashed process releases the lock automatically; a stale lock file never
//! blocks a later launch. Paths and OS error strings are deliberately omitted
//! from diagnostics.

use std::{
    fmt, fs,
    fs::{File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
};

use crate::paths::{AppPaths, Directory};

const LOCK_FILENAME: &str = "instance.lock";

/// Why the host could not become the single running instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleInstanceError {
    /// Another live Voxa instance already holds the lock.
    AlreadyRunning,
    /// The lock location could not be resolved or locked safely.
    Unavailable,
}

impl fmt::Display for SingleInstanceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::AlreadyRunning => "another Voxa instance is already running",
            Self::Unavailable => "the single-instance lock is unavailable",
        })
    }
}

impl std::error::Error for SingleInstanceError {}

impl From<io::Error> for SingleInstanceError {
    fn from(_: io::Error) -> Self {
        Self::Unavailable
    }
}

/// Held for the lifetime of the primary desktop process. Dropping it releases
/// the OS lock so a new process can acquire it.
#[must_use = "dropping the single-instance guard releases the lock"]
pub struct SingleInstance {
    _file: File,
    _path: PathBuf,
}

impl fmt::Debug for SingleInstance {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SingleInstance(<held>)")
    }
}

impl SingleInstance {
    /// Acquire the default per-user lock under the application settings
    /// directory. Never touches user preferences or history files.
    pub fn acquire_default() -> Result<Self, SingleInstanceError> {
        let paths = AppPaths::current()?;
        let directory = paths.ensure(Directory::Settings)?;
        Self::acquire(directory.join(LOCK_FILENAME))
    }

    /// Acquire the lock at an explicit absolute path. The parent directory
    /// must exist; this keeps test fixtures and callers explicit.
    pub fn acquire(path: impl AsRef<Path>) -> Result<Self, SingleInstanceError> {
        let path = path.as_ref();
        if !path.is_absolute() {
            return Err(SingleInstanceError::Unavailable);
        }
        if let Ok(metadata) = fs::symlink_metadata(path)
            && (metadata.file_type().is_symlink() || !metadata.file_type().is_file())
        {
            return Err(SingleInstanceError::Unavailable);
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                _file: file,
                _path: path.to_path_buf(),
            }),
            Err(TryLockError::WouldBlock) => Err(SingleInstanceError::AlreadyRunning),
            Err(TryLockError::Error(_)) => Err(SingleInstanceError::Unavailable),
        }
    }
}
