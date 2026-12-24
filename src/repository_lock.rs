use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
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
        crate::progress::internal("Locked", "Acquire repository lock", || {
            let root = state_root(repo)?;
            Self::acquire_file(root.join(format!("{}.lock", repo_key(repo))))
        })
    }

    pub fn acquire_host(repo: &Path) -> Result<Self, LockError> {
        crate::progress::internal("Locked", "Acquire host transaction lock", || {
            Self::acquire_file(state_root(repo)?.join("host.lock"))
        })
    }

    fn acquire_file(lock_path: PathBuf) -> Result<Self, LockError> {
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
    let root = state_root(repo)?;
    let failure = |source| LockError::StateDirectory {
        path: root.clone(),
        source,
    };
    for entry in fs::read_dir(&root).map_err(failure)? {
        let entry = entry.map_err(failure)?;
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        if name.len() == 64
            && name.iter().all(u8::is_ascii_hexdigit)
            && (!entry.file_type().map_err(failure)?.is_dir()
                || fs::read_dir(entry.path())
                    .map_err(failure)?
                    .next()
                    .is_some())
        {
            return Err(LockError::StateDirectory {
                path: entry.path(),
                source: io::Error::other(
                    "legacy transaction state requires manual reconciliation before mutation",
                ),
            });
        }
    }
    // Sync the entries leading to the journal, including directories left
    // behind by a failed sync or created by an earlier read-only run.
    sync_state_path(&root, |path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?
            .sync_all()
    })?;
    Ok(root.join("active"))
}

fn sync_state_path(root: &Path, sync: impl Fn(&Path) -> io::Result<()>) -> Result<(), LockError> {
    for path in root.ancestors() {
        sync(path).map_err(|source| LockError::StateDirectory {
            path: path.to_owned(),
            source,
        })?;
    }
    Ok(())
}

fn state_root(repo: &Path) -> Result<PathBuf, LockError> {
    let base = if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        PathBuf::from(xdg)
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".local/state")
    } else {
        return Err(LockError::MissingStateDirectory);
    };
    let root = base.join("nixos-update");
    if !base.is_absolute()
        || root.starts_with(repo)
        || base
            .components()
            .any(|segment| matches!(segment, std::path::Component::ParentDir))
    {
        return Err(LockError::StateDirectory {
            path: root,
            source: io::Error::other("state root must be absolute and outside the checkout"),
        });
    }
    ensure_private_dir(&root)?;
    Ok(root)
}

fn repo_key(repo: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(repo.as_os_str().as_encoded_bytes());
    format!("{:x}", hasher.finalize())
}

fn ensure_private_dir(path: &Path) -> Result<(), LockError> {
    let error = |source| LockError::StateDirectory {
        path: path.to_owned(),
        source,
    };
    let uid = unsafe { libc::geteuid() };
    let root_owner = fs::metadata("/").map_err(error)?.uid();
    let mut current = PathBuf::new();
    for segment in path.components() {
        current.push(segment);
        let metadata = match fs::symlink_metadata(&current) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match DirBuilder::new().mode(0o700).create(&current) {
                    Ok(()) => (),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
                    Err(err) => return Err(error(err)),
                }
                fs::symlink_metadata(&current).map_err(error)?
            }
            other => other.map_err(error)?,
        };
        let sticky_root = metadata.uid() == root_owner && metadata.mode() & 0o1000 != 0;
        if !metadata.is_dir()
            || metadata.uid() != root_owner && metadata.uid() != uid
            || (metadata.mode() & 0o022 != 0 && !sticky_root)
            || (current == path && (metadata.uid() != uid || metadata.mode() & 0o077 != 0))
        {
            return Err(error(io::Error::other(format!(
                "unsafe state directory {}",
                current.display()
            ))));
        }
    }
    Ok(())
}

fn open_private_file(path: &Path) -> Result<File, LockError> {
    let error = |source| LockError::Acquire {
        path: path.to_owned(),
        source,
    };
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(error)?;
    let metadata = file.metadata().map_err(error)?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
    {
        return Err(error(io::Error::other(
            "unsafe lock ownership, permissions or type",
        )));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_use_sync_retries_every_ancestor_before_mutation() {
        use std::cell::RefCell;
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("new/state/nixos-update");
        ensure_private_dir(&root).unwrap();
        let expected: Vec<_> = root.ancestors().map(Path::to_owned).collect();
        let calls = RefCell::new(Vec::new());
        for (index, failure) in expected.iter().enumerate() {
            calls.borrow_mut().clear();
            assert!(
                sync_state_path(&root, |path| {
                    calls.borrow_mut().push(path.to_owned());
                    if path == failure {
                        return Err(io::Error::other("injected directory sync failure"));
                    }
                    Ok(())
                })
                .is_err()
            );
            assert_eq!(calls.borrow().as_slice(), &expected[..=index]);
            assert!(!root.join("active").exists());
        }
        calls.borrow_mut().clear();
        sync_state_path(&root, |path| {
            calls.borrow_mut().push(path.to_owned());
            File::open(path)?.sync_all()
        })
        .unwrap();
        assert_eq!(*calls.borrow(), expected);
    }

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
    #[test]
    fn untrusted_state_symlinks_and_shared_lock_permissions_are_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let fixture = tempfile::tempdir().unwrap();
        let target = fixture.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let alias = fixture.path().join("alias");
        symlink(&target, &alias).unwrap();
        assert!(ensure_private_dir(&alias).is_err());
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let file = target.join("lock");
        fs::write(&file, b"outside evidence").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let link = fixture.path().join("host.lock");
        symlink(&file, &link).unwrap();
        assert!(open_private_file(&link).is_err());
        assert!(open_private_file(&file).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"outside evidence");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
}
