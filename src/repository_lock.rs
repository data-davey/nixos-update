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

impl RepositoryLock {
    pub fn acquire(repo: &Path) -> Result<Self, LockError> {
        let state_root = if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
            PathBuf::from(xdg).join("nixos-update")
        } else if let Some(home) = std::env::var_os("HOME") {
            PathBuf::from(home).join(".local/state/nixos-update")
        } else {
            return Err(LockError::MissingStateDirectory);
        };
        Self::acquire_at(repo, &state_root)
    }

    fn acquire_at(repo: &Path, state_root: &Path) -> Result<Self, LockError> {
        let state_root = state_root.to_path_buf();
        fs::create_dir_all(&state_root).map_err(|source| LockError::StateDirectory {
            path: state_root.clone(),
            source,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&state_root, fs::Permissions::from_mode(0o700)).map_err(
                |source| LockError::StateDirectory {
                    path: state_root.clone(),
                    source,
                },
            )?;
        }
        let mut hasher = Sha256::new();
        hasher.update(repo.as_os_str().as_encoded_bytes());
        let name = format!("{}.lock", format_args!("{:x}", hasher.finalize()));
        let path = state_root.join(name);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|source| LockError::Acquire {
                path: path.clone(),
                source,
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|source| LockError::Acquire {
                    path: path.clone(),
                    source,
                })?;
        }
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
