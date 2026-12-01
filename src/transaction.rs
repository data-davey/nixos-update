use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Prepared,
    LockInstallStarted,
    LockInstalled,
    BuildStarted,
    Built,
    ActivationStarted,
    Activated,
    CommitStarted,
    Committed,
    PushStarted,
    Pushed,
    RestoreStarted,
    Aborted,
    Completed,
    RecoveryRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestedFlags {
    pub inputs: Vec<String>,
    pub build_only: bool,
    pub no_commit: bool,
    pub no_push: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SystemSnapshot {
    pub current_system: Option<String>,
    pub system_profile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub schema_version: u32,
    pub transaction_id: String,
    pub repository: PathBuf,
    pub original_head: String,
    pub original_lock_hash: String,
    pub candidate_lock_hash: String,
    pub built_closure: Option<PathBuf>,
    pub host: String,
    pub branch: Option<String>,
    pub upstream: Option<String>,
    #[serde(default)]
    pub upstream_remote: Option<String>,
    #[serde(default)]
    pub upstream_branch: Option<String>,
    #[serde(default)]
    pub upstream_url: Option<String>,
    pub original_system: SystemSnapshot,
    pub flags: RequestedFlags,
    pub phase: Phase,
    #[serde(default)]
    pub recovery_from: Option<Phase>,
    pub commit: Option<String>,
    pub push_destination: Option<String>,
}

#[derive(Debug, Clone)]
pub struct JournalStart {
    pub repository: PathBuf,
    pub original_head: String,
    pub host: String,
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub upstream_remote: Option<String>,
    pub upstream_branch: Option<String>,
    pub upstream_url: Option<String>,
    pub original_system: SystemSnapshot,
    pub flags: RequestedFlags,
}

#[derive(Debug, Error)]
pub enum JournalError {
    #[error("a transaction journal already exists; use --resume or recover it manually")]
    Existing,
    #[error("orphaned transaction data exists at {0}; refusing to overwrite it")]
    Orphaned(PathBuf),
    #[error("cannot access transaction state at {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("cannot serialize transaction journal: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("invalid transaction phase transition: {from:?} -> {to:?}")]
    InvalidTransition { from: Phase, to: Phase },
    #[error("transaction journal is corrupt: {0}")]
    Corrupt(String),
}

pub struct JournalStore {
    directory: PathBuf,
    journal_path: PathBuf,
    original_lock_path: PathBuf,
    candidate_lock_path: PathBuf,
}

impl JournalStore {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        let directory = directory.into();
        Self {
            journal_path: directory.join("transaction.json"),
            original_lock_path: directory.join("original.lock"),
            candidate_lock_path: directory.join("candidate.lock"),
            directory,
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }
    pub fn original_lock_path(&self) -> &Path {
        &self.original_lock_path
    }
    pub fn candidate_lock_path(&self) -> &Path {
        &self.candidate_lock_path
    }

    pub fn exists(&self) -> bool {
        self.journal_path.exists()
            || self.original_lock_path.exists()
            || self.candidate_lock_path.exists()
    }

    pub fn create(
        &self,
        start: JournalStart,
        original_lock: &[u8],
        candidate_lock: &[u8],
    ) -> Result<Journal, JournalError> {
        fs::create_dir_all(&self.directory).map_err(|source| self.io_error(source))?;
        set_private_dir(&self.directory).map_err(|source| self.io_error(source))?;
        if self.journal_path.exists() {
            return Err(JournalError::Existing);
        }
        for path in [&self.original_lock_path, &self.candidate_lock_path] {
            if path.exists() {
                return Err(JournalError::Orphaned(path.clone()));
            }
        }
        write_new_private(&self.original_lock_path, original_lock)
            .map_err(|source| self.io_error(source))?;
        write_new_private(&self.candidate_lock_path, candidate_lock)
            .map_err(|source| self.io_error(source))?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let journal = Journal {
            schema_version: 1,
            transaction_id: format!("{}-{now}", std::process::id()),
            repository: start.repository,
            original_head: start.original_head,
            original_lock_hash: hash(original_lock),
            candidate_lock_hash: hash(candidate_lock),
            built_closure: None,
            host: start.host,
            branch: start.branch,
            upstream: start.upstream,
            upstream_remote: start.upstream_remote,
            upstream_branch: start.upstream_branch,
            upstream_url: start.upstream_url,
            original_system: start.original_system,
            flags: start.flags,
            phase: Phase::Prepared,
            recovery_from: None,
            commit: None,
            push_destination: None,
        };
        self.save(&journal)?;
        Ok(journal)
    }

    pub fn load(&self) -> Result<Journal, JournalError> {
        let bytes = fs::read(&self.journal_path).map_err(|source| self.io_error(source))?;
        let journal: Journal =
            serde_json::from_slice(&bytes).map_err(|e| JournalError::Corrupt(e.to_string()))?;
        if journal.schema_version != 1 {
            return Err(JournalError::Corrupt(format!(
                "unsupported schema version {}",
                journal.schema_version
            )));
        }
        for (path, expected) in [
            (&self.original_lock_path, &journal.original_lock_hash),
            (&self.candidate_lock_path, &journal.candidate_lock_hash),
        ] {
            let contents = fs::read(path).map_err(|source| self.io_error(source))?;
            if hash(&contents) != *expected {
                return Err(JournalError::Corrupt(format!(
                    "lock backup hash mismatch at {}",
                    path.display()
                )));
            }
        }
        Ok(journal)
    }

    pub fn transition(&self, journal: &mut Journal, next: Phase) -> Result<(), JournalError> {
        if !allowed(journal.phase, next) {
            return Err(JournalError::InvalidTransition {
                from: journal.phase,
                to: next,
            });
        }
        let old = journal.phase;
        if next == Phase::RecoveryRequired {
            journal.recovery_from = Some(old);
        }
        journal.phase = next;
        if let Err(error) = self.save(journal) {
            journal.phase = old;
            if next == Phase::RecoveryRequired {
                journal.recovery_from = None;
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn resume_phase(&self, journal: &mut Journal) -> Result<Phase, JournalError> {
        if journal.phase != Phase::RecoveryRequired {
            return Err(JournalError::Corrupt(
                "transaction is not marked recovery_required".into(),
            ));
        }
        let previous = journal.recovery_from.ok_or_else(|| {
            JournalError::Corrupt("recovery phase is missing its interrupted phase".into())
        })?;
        journal.phase = previous;
        journal.recovery_from = None;
        self.save(journal)?;
        Ok(previous)
    }

    pub fn save(&self, journal: &Journal) -> Result<(), JournalError> {
        let bytes = serde_json::to_vec_pretty(journal)?;
        write_atomic(&self.journal_path, &bytes).map_err(|source| self.io_error(source))
    }

    pub fn remove_completed(&self, journal: &Journal) -> Result<(), JournalError> {
        if !matches!(journal.phase, Phase::Completed | Phase::Aborted) {
            return Err(JournalError::InvalidTransition {
                from: journal.phase,
                to: Phase::Completed,
            });
        }
        for path in [
            &self.journal_path,
            &self.original_lock_path,
            &self.candidate_lock_path,
        ] {
            if path.exists() {
                fs::remove_file(path).map_err(|source| self.io_error(source))?;
            }
        }
        sync_dir(&self.directory).map_err(|source| self.io_error(source))
    }

    fn io_error(&self, source: io::Error) -> JournalError {
        JournalError::Io {
            path: self.directory.clone(),
            source,
        }
    }
}

fn allowed(from: Phase, to: Phase) -> bool {
    use Phase::*;
    if to == RecoveryRequired {
        return !matches!(from, Completed | Aborted | RecoveryRequired);
    }
    matches!(
        (from, to),
        (Prepared, LockInstallStarted)
            | (Prepared, BuildStarted)
            | (Prepared, RestoreStarted)
            | (LockInstallStarted, LockInstalled)
            | (LockInstalled, BuildStarted)
            | (LockInstallStarted, RestoreStarted)
            | (LockInstalled, RestoreStarted)
            | (BuildStarted, RestoreStarted)
            | (RestoreStarted, Aborted)
            | (BuildStarted, Built)
            | (Built, ActivationStarted)
            | (Built, Completed)
            | (ActivationStarted, Activated)
            | (Activated, CommitStarted)
            | (Activated, Completed)
            | (CommitStarted, Committed)
            | (Committed, PushStarted)
            | (Committed, Completed)
            | (PushStarted, Pushed)
            | (Pushed, Completed)
    )
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write_new_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    set_private_file(&file)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("journal has no parent directory"))?;
    let mut temp = NamedTempFile::new_in(directory)?;
    set_private_file(temp.as_file())?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    sync_dir(directory)
}

fn sync_dir(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}

fn set_private_file(file: &fs::File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn set_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags() -> RequestedFlags {
        RequestedFlags {
            inputs: vec!["nixpkgs".into()],
            build_only: false,
            no_commit: false,
            no_push: false,
        }
    }

    #[test]
    fn journal_is_durable_restricted_and_round_trips_transition_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path());
        let mut journal = store
            .create(
                JournalStart {
                    repository: PathBuf::from("/tmp/repo"),
                    original_head: "deadbeef".into(),
                    host: "host".into(),
                    branch: Some("main".into()),
                    upstream: Some("origin/main".into()),
                    upstream_remote: Some("origin".into()),
                    upstream_branch: Some("main".into()),
                    upstream_url: Some("file:///tmp/remote".into()),
                    original_system: SystemSnapshot::default(),
                    flags: flags(),
                },
                b"old-lock",
                b"new-lock",
            )
            .unwrap();
        assert_eq!(store.load().unwrap(), journal);
        store
            .transition(&mut journal, Phase::LockInstallStarted)
            .unwrap();
        store
            .transition(&mut journal, Phase::LockInstalled)
            .unwrap();
        store.transition(&mut journal, Phase::BuildStarted).unwrap();
        assert_eq!(store.load().unwrap().phase, Phase::BuildStarted);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(store.directory())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(store.candidate_lock_path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        store.transition(&mut journal, Phase::Built).unwrap();
        store.transition(&mut journal, Phase::Completed).unwrap();
        store.remove_completed(&journal).unwrap();
        assert!(!store.exists());
    }

    #[test]
    fn refuses_unsafe_transitions_and_corrupt_backups() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path());
        let mut journal = store
            .create(
                JournalStart {
                    repository: PathBuf::from("/tmp/repo"),
                    original_head: "head".into(),
                    host: "host".into(),
                    branch: None,
                    upstream: None,
                    upstream_remote: None,
                    upstream_branch: None,
                    upstream_url: None,
                    original_system: SystemSnapshot::default(),
                    flags: flags(),
                },
                b"old",
                b"new",
            )
            .unwrap();
        assert!(matches!(
            store.transition(&mut journal, Phase::Activated),
            Err(JournalError::InvalidTransition { .. })
        ));
        fs::write(store.candidate_lock_path(), b"tampered").unwrap();
        assert!(matches!(store.load(), Err(JournalError::Corrupt(_))));
    }
}
