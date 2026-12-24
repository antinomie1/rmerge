use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, flock};

use crate::RepoError;

/// RAII advisory file lock compatible with Portage's lock files.
#[derive(Debug)]
pub struct FileLock {
    file: File,
    path: PathBuf,
}

impl FileLock {
    /// Acquires an exclusive advisory lock on `path` (blocking).
    pub fn lock_exclusive(path: impl AsRef<Path>) -> Result<Self, RepoError> {
        Self::acquire(path.as_ref(), FlockOperation::LockExclusive)
    }

    /// Acquires a shared advisory lock on `path` (blocking).
    pub fn lock_shared(path: impl AsRef<Path>) -> Result<Self, RepoError> {
        Self::acquire(path.as_ref(), FlockOperation::LockShared)
    }

    fn acquire(path: &Path, op: FlockOperation) -> Result<Self, RepoError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| RepoError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|source| RepoError::Io {
                path: path.to_path_buf(),
                source,
            })?;

        flock(&file, op).map_err(|e| RepoError::Lock {
            path: path.to_path_buf(),
            msg: e.to_string(),
        })?;

        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}
