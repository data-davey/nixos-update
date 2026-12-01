use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use fs2::FileExt;
use sha2::{Digest, Sha256};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LockError {
    #[error("cannot determine private state directory (HOME or XDG_STATE_HOME is unset)")]
    MissingStateDirectory,
    #[error("cannot prepare state directory {path}: {source}")]
    StateDirectory { path: PathBuf, source: io::Error },
    #[error("another nixos-update transaction holds the repository lock")]
    Busy,
    #[error("cannot acquire repository lock {path}: {source}")]
    Acquire { path: PathBuf, source: io::Error },
}

pub struct RepositoryLock {
    _file: File,
}

impl Drop for RepositoryLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self._file);
    }
}

impl RepositoryLock {
    pub fn acquire(repo: &Path) -> Result<Self, LockError> {
        let state_root = state_root()?;
        ensure_private_dir(&state_root)?;
        let lock_path = state_root.join(format!("{}.lock", repo_key(repo)));
        let file = open_private_file(&lock_path)?;
        file.try_lock_exclusive().map_err(|source| {
            if source.kind() == io::ErrorKind::WouldBlock {
                LockError::Busy
            } else {
                LockError::Acquire {
                    path: lock_path,
                    source,
                }
            }
        })?;
        Ok(Self { _file: file })
    }

    #[cfg(test)]
    fn acquire_at(repo: &Path, state_root: &Path) -> Result<Self, LockError> {
        let key = repo_key(repo);
        ensure_private_dir(state_root)?;
        let path = state_root.join(format!("{key}.lock"));
        let file = open_private_file(&path)?;
        file.try_lock_exclusive().map_err(|source| {
            if source.kind() == io::ErrorKind::WouldBlock {
                LockError::Busy
            } else {
                LockError::Acquire { path, source }
            }
        })?;
        Ok(Self { _file: file })
    }
}

pub fn transaction_dir(repo: &Path) -> Result<PathBuf, LockError> {
    let path = state_root()?.join(repo_key(repo));
    ensure_private_dir(&path)?;
    Ok(path)
}

fn state_root() -> Result<PathBuf, LockError> {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        Ok(PathBuf::from(xdg).join("nixos-update"))
    } else if let Some(home) = std::env::var_os("HOME") {
        Ok(PathBuf::from(home).join(".local/state/nixos-update"))
    } else {
        Err(LockError::MissingStateDirectory)
    }
}

fn repo_key(repo: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(repo.as_os_str().as_encoded_bytes());
    format!("{:x}", hasher.finalize())
}

fn ensure_private_dir(path: &Path) -> Result<(), LockError> {
    fs::create_dir_all(path).map_err(|source| LockError::StateDirectory {
        path: path.to_path_buf(),
        source,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|source| {
            LockError::StateDirectory {
                path: path.to_path_buf(),
                source,
            }
        })?;
    }
    Ok(())
}

fn open_private_file(path: &Path) -> Result<File, LockError> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|source| LockError::Acquire {
            path: path.to_path_buf(),
            source,
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|source| LockError::Acquire {
                path: path.to_path_buf(),
                source,
            })?;
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_is_exclusive_per_repository() {
        let state = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let state_root = state.path().join("nixos-update");
        let first = RepositoryLock::acquire_at(repo.path(), &state_root).unwrap();
        assert!(matches!(
            RepositoryLock::acquire_at(repo.path(), &state_root),
            Err(LockError::Busy)
        ));
        drop(first);
        assert!(RepositoryLock::acquire_at(repo.path(), &state_root).is_ok());
    }
}
