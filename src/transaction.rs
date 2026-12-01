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
    pub current_closure: Option<PathBuf>,
    pub profile_closure: Option<PathBuf>,
    pub boot_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

impl From<&fs::Metadata> for FileIdentity {
    fn from(metadata: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            mode: metadata.mode(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockExchange {
    pub original: FileIdentity,
    pub candidate: FileIdentity,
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
    pub activated_system: Option<SystemSnapshot>,
    pub switch_exit: Option<i32>,
    pub failed_system: Option<SystemSnapshot>,
    pub failure_summary: Option<String>,
    pub original_index: Option<String>,
    pub repository_id: Option<FileIdentity>,
    pub original_lock_id: Option<FileIdentity>,
    pub exchange: Option<LockExchange>,
    pub endpoint_id: Option<FileIdentity>,
    pub push_retryable: bool,
    #[serde(default)]
    pub push_process_quiescent: bool,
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
    pub original_index: Option<String>,
    pub repository_id: Option<FileIdentity>,
    pub original_lock_id: Option<FileIdentity>,
    pub endpoint_id: Option<FileIdentity>,
    pub flags: RequestedFlags,
}

#[derive(Debug, Error)]
pub enum JournalError {
    #[error("a transaction journal already exists; use --resume or recover it manually")]
    Existing,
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
        !matches!(fs::symlink_metadata(&self.directory), Err(error) if error.kind() == io::ErrorKind::NotFound)
    }

    pub fn create(
        &self,
        start: JournalStart,
        original_lock: &[u8],
        candidate_lock: &[u8],
    ) -> Result<Journal, JournalError> {
        if self.exists() {
            return Err(JournalError::Existing);
        }
        let parent = self.directory.parent().expect("active slot has a parent");
        let staging = tempfile::Builder::new()
            .prefix("staging-")
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir_in(parent)
            .map_err(|source| self.io_error(source))?;
        let pending = Self::new(staging.path());
        write_new_private(&pending.original_lock_path, original_lock)
            .map_err(|source| self.io_error(source))?;
        write_new_private(&pending.candidate_lock_path, candidate_lock)
            .map_err(|source| self.io_error(source))?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let journal = Journal {
            schema_version: 2,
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
            activated_system: None,
            switch_exit: None,
            failed_system: None,
            failure_summary: None,
            original_index: start.original_index,
            repository_id: start.repository_id,
            original_lock_id: start.original_lock_id,
            endpoint_id: start.endpoint_id,
            exchange: None,
            push_retryable: false,
            push_process_quiescent: false,
            flags: start.flags,
            phase: Phase::Prepared,
            recovery_from: None,
            commit: None,
            push_destination: None,
        };
        pending.save(&journal)?;
        checkpoint(Boundary::PublishRename).map_err(|source| self.io_error(source))?;
        rename_with_flags(staging.path(), &self.directory, libc::RENAME_NOREPLACE)
            .map_err(|source| self.io_error(source))?;
        checkpoint(Boundary::PublishSync)
            .and_then(|()| sync_dir(parent))
            .map_err(|source| self.io_error(source))?;
        Ok(journal)
    }

    pub fn load(&self) -> Result<Journal, JournalError> {
        validate_private(&self.directory, true).map_err(|source| self.io_error(source))?;
        for path in [
            &self.journal_path,
            &self.original_lock_path,
            &self.candidate_lock_path,
        ] {
            validate_private(path, false).map_err(|source| self.io_error(source))?;
        }
        let bytes = fs::read(&self.journal_path).map_err(|source| self.io_error(source))?;
        let journal: Journal =
            serde_json::from_slice(&bytes).map_err(|e| JournalError::Corrupt(e.to_string()))?;
        if journal.schema_version != 2 {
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
        validate_evidence(&journal)?;
        if !journal
            .transaction_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
            || journal.transaction_id.is_empty()
        {
            return Err(JournalError::Corrupt(
                "invalid transaction identifier".into(),
            ));
        }
        sync_dir(&self.directory).map_err(|source| self.io_error(source))?;
        sync_dir(self.directory.parent().expect("active slot has a parent"))
            .map_err(|source| self.io_error(source))?;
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
        self.save(journal)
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
        validate_evidence(journal)?;
        #[cfg(test)]
        if PHASE_WRITE_FAILURE.get() == Some(journal.phase) {
            PHASE_WRITE_FAILURE.set(None);
            return Err(self.io_error(io::Error::other(format!(
                "injected journal write failure at {:?}",
                journal.phase
            ))));
        }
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
        let parent = self.directory.parent().expect("active slot has a parent");
        let retired = parent.join(format!("retired-{}", journal.transaction_id));
        checkpoint(Boundary::RetireRename).map_err(|source| self.io_error(source))?;
        rename_with_flags(&self.directory, &retired, libc::RENAME_NOREPLACE)
            .map_err(|source| self.io_error(source))?;
        checkpoint(Boundary::RetireSync)
            .and_then(|()| sync_dir(parent))
            .map_err(|source| self.io_error(source))?;
        checkpoint(Boundary::RetireCleanup).map_err(|source| self.io_error(source))?;
        let root = retired.join("built-system");
        match fs::remove_file(root) {
            Ok(()) => sync_dir(&retired).map_err(|source| self.io_error(source)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(self.io_error(error)),
        }
    }

    fn io_error(&self, source: io::Error) -> JournalError {
        JournalError::Io {
            path: self.directory.clone(),
            source,
        }
    }
}

fn validate_evidence(journal: &Journal) -> Result<(), JournalError> {
    let phase = journal.recovery_from.unwrap_or(journal.phase);
    let after_activation = matches!(
        phase,
        Phase::Activated
            | Phase::CommitStarted
            | Phase::Committed
            | Phase::PushStarted
            | Phase::Pushed
            | Phase::Completed
    );
    let verified_switch = journal.switch_exit == Some(0)
        && journal.built_closure.as_ref().is_some_and(|closure| {
            journal.activated_system.as_ref().is_some_and(|system| {
                system.current_closure.as_ref() == Some(closure)
                    && system.profile_closure.as_ref() == Some(closure)
                    && system.boot_id.is_some()
                    && system.boot_id == journal.original_system.boot_id
                    && system.current_system.is_some()
                    && system.system_profile.is_some()
            })
        });
    let requires_commit = matches!(phase, Phase::Committed | Phase::PushStarted | Phase::Pushed)
        || (phase == Phase::Completed && !journal.flags.no_commit);
    let invalid_recovery = (journal.phase == Phase::RecoveryRequired)
        != journal.recovery_from.is_some()
        || journal.recovery_from.is_some_and(|phase| {
            matches!(
                phase,
                Phase::RecoveryRequired | Phase::Completed | Phase::Aborted
            )
        });
    if invalid_recovery
        || (after_activation && !verified_switch)
        || (requires_commit && journal.commit.is_none())
    {
        return Err(JournalError::Corrupt(
            "phase evidence is incomplete or inconsistent".into(),
        ));
    }
    Ok(())
}

fn allowed(from: Phase, to: Phase) -> bool {
    use Phase::*;
    if to == RecoveryRequired {
        return !matches!(from, Completed | Aborted | RecoveryRequired);
    }
    matches!(
        (from, to),
        (Prepared, BuildStarted)
            | (Prepared, Aborted)
            | (BuildStarted, Aborted)
            | (BuildStarted, Built)
            | (Built, Aborted)
            | (Built, LockInstallStarted)
            | (LockInstallStarted, LockInstalled)
            | (LockInstalled, ActivationStarted)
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

pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write_new_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .mode(0o600)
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
    checkpoint(Boundary::ManifestFileSync)?;
    temp.as_file().sync_all()?;
    checkpoint(Boundary::ManifestRename)?;
    temp.persist(path).map_err(|e| e.error)?;
    checkpoint(Boundary::ManifestDirectorySync)?;
    sync_dir(directory)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Boundary {
    ManifestFileSync,
    ManifestRename,
    ManifestDirectorySync,
    PublishRename,
    PublishSync,
    RetireRename,
    RetireSync,
    RetireCleanup,
}

#[cfg(test)]
thread_local! {
    static FAULT: std::cell::Cell<Option<Boundary>> = const { std::cell::Cell::new(None) };
    static PHASE_WRITE_FAILURE: std::cell::Cell<Option<Phase>> = const { std::cell::Cell::new(None) };
    static INTERRUPT: std::cell::Cell<Option<Boundary>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn fail_next_write_of(phase: Phase) {
    PHASE_WRITE_FAILURE.set(Some(phase));
}

fn checkpoint(_boundary: Boundary) -> io::Result<()> {
    #[cfg(test)]
    if INTERRUPT.get() == Some(_boundary) {
        // The isolated test subprocess kills itself at this exact boundary.
        unsafe { libc::raise(libc::SIGKILL) };
        unreachable!("SIGKILL cannot return");
    }
    #[cfg(test)]
    if FAULT.get() == Some(_boundary) {
        FAULT.set(None);
        return Err(io::Error::other(format!(
            "injected failure at {_boundary:?}"
        )));
    }
    Ok(())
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

fn validate_private(path: &Path, directory: bool) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || if directory {
            !metadata.is_dir()
        } else {
            !metadata.is_file() || metadata.nlink() != 1
        }
    {
        return Err(io::Error::other(
            "unsafe ownership, permissions or file type in journal",
        ));
    }
    Ok(())
}

pub fn rename_with_flags(from: &Path, to: &Path, flags: u32) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // Both buffers remain live for the duration of the syscall.
    let status = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            flags,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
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
        let store = JournalStore::new(dir.path().join("active"));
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
                    original_index: None,
                    repository_id: None,
                    original_lock_id: None,
                    endpoint_id: None,
                    flags: flags(),
                },
                b"old-lock",
                b"new-lock",
            )
            .unwrap();
        assert_eq!(store.load().unwrap(), journal);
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
        store.transition(&mut journal, Phase::Aborted).unwrap();
        store.remove_completed(&journal).unwrap();
        assert!(!store.exists());
    }

    #[test]
    fn refuses_unsafe_transitions_and_corrupt_backups() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().join("active"));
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
                    original_index: None,
                    repository_id: None,
                    original_lock_id: None,
                    endpoint_id: None,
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
    fn start() -> JournalStart {
        JournalStart {
            repository: "/fixture".into(),
            original_head: "original".into(),
            host: "fixture".into(),
            branch: Some("main".into()),
            upstream: None,
            upstream_remote: None,
            upstream_branch: None,
            upstream_url: None,
            original_system: SystemSnapshot::default(),
            original_index: None,
            repository_id: None,
            original_lock_id: None,
            endpoint_id: None,
            flags: flags(),
        }
    }

    #[test]
    fn publication_faults_leave_either_no_active_slot_or_a_complete_journal() {
        for (fault, published) in [
            (Boundary::ManifestFileSync, false),
            (Boundary::ManifestRename, false),
            (Boundary::ManifestDirectorySync, false),
            (Boundary::PublishRename, false),
            (Boundary::PublishSync, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = JournalStore::new(dir.path().join("active"));
            FAULT.set(Some(fault));
            assert!(store.create(start(), b"original", b"candidate").is_err());
            assert_eq!(store.exists(), published, "{fault:?}");
            if published {
                assert_eq!(store.load().unwrap().phase, Phase::Prepared);
                assert!(matches!(
                    store.create(start(), b"other", b"other"),
                    Err(JournalError::Existing)
                ));
                assert_eq!(fs::read(store.original_lock_path()).unwrap(), b"original");
                assert_eq!(fs::read(store.candidate_lock_path()).unwrap(), b"candidate");
            } else {
                store.create(start(), b"original", b"candidate").unwrap();
            }
        }
    }

    #[test]
    fn manifest_faults_leave_last_complete_revision_readable() {
        for (fault, visible_phase) in [
            (Boundary::ManifestFileSync, Phase::Prepared),
            (Boundary::ManifestRename, Phase::Prepared),
            (Boundary::ManifestDirectorySync, Phase::BuildStarted),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = JournalStore::new(dir.path().join("active"));
            let mut journal = store.create(start(), b"original", b"candidate").unwrap();
            FAULT.set(Some(fault));
            assert!(store.transition(&mut journal, Phase::BuildStarted).is_err());
            assert_eq!(store.load().unwrap().phase, visible_phase, "{fault:?}");
            assert_eq!(fs::read(store.original_lock_path()).unwrap(), b"original");
        }
    }

    #[test]
    fn retirement_faults_preserve_one_complete_terminal_record() {
        for (fault, active) in [
            (Boundary::RetireRename, true),
            (Boundary::RetireSync, false),
            (Boundary::RetireCleanup, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = JournalStore::new(dir.path().join("active"));
            let mut journal = store.create(start(), b"original", b"candidate").unwrap();
            store.transition(&mut journal, Phase::Aborted).unwrap();
            FAULT.set(Some(fault));
            assert!(store.remove_completed(&journal).is_err());
            assert_eq!(store.exists(), active, "{fault:?}");
            let location = if active {
                store
            } else {
                JournalStore::new(
                    dir.path()
                        .join(format!("retired-{}", journal.transaction_id)),
                )
            };
            assert_eq!(location.load().unwrap(), journal);
            assert_eq!(
                fs::read(location.original_lock_path()).unwrap(),
                b"original"
            );
            assert_eq!(
                fs::read(location.candidate_lock_path()).unwrap(),
                b"candidate"
            );
        }
    }
    #[test]
    fn phase_requiring_switch_receipt_cannot_be_persisted_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().join("active"));
        let mut journal = store.create(start(), b"original", b"candidate").unwrap();
        journal.phase = Phase::ActivationStarted;
        store.save(&journal).unwrap();
        journal.switch_exit = Some(0);
        assert!(matches!(
            store.transition(&mut journal, Phase::Activated),
            Err(JournalError::Corrupt(_))
        ));
        assert_eq!(store.load().unwrap().phase, Phase::ActivationStarted);
    }
    #[test]
    #[ignore = "subprocess entry point for the journal interruption test"]
    fn interrupted_journal_subprocess() {
        let Some(active) = std::env::var_os("NIXOS_UPDATE_FAULT_TEST_ACTIVE") else {
            return;
        };
        let store = JournalStore::new(PathBuf::from(active));
        match std::env::var("NIXOS_UPDATE_FAULT_TEST_ACTION")
            .unwrap()
            .as_str()
        {
            "publish" => {
                INTERRUPT.set(Some(Boundary::PublishSync));
                store.create(start(), b"original", b"candidate").unwrap();
            }
            "intent" => {
                let mut journal = store.load().unwrap();
                INTERRUPT.set(Some(Boundary::ManifestDirectorySync));
                store.transition(&mut journal, Phase::BuildStarted).unwrap();
            }
            "retire" => {
                let journal = store.load().unwrap();
                INTERRUPT.set(Some(Boundary::RetireSync));
                store.remove_completed(&journal).unwrap();
            }
            scenario => panic!("unexpected scenario {scenario}"),
        }
        panic!("expected process interruption");
    }

    #[test]
    fn journal_reopens_after_kill_at_publication_intent_and_retirement() {
        use std::{os::unix::process::ExitStatusExt, process::Command};
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().join("active"));
        let kill_at = |action: &str| {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "transaction::tests::interrupted_journal_subprocess",
                    "--ignored",
                ])
                .env("NIXOS_UPDATE_FAULT_TEST_ACTIVE", store.directory())
                .env("NIXOS_UPDATE_FAULT_TEST_ACTION", action)
                .output()
                .unwrap();
            assert_eq!(
                output.status.signal(),
                Some(libc::SIGKILL),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
        };
        kill_at("publish");
        assert_eq!(store.load().unwrap().phase, Phase::Prepared);
        kill_at("intent");
        let mut journal = store.load().unwrap();
        assert_eq!(journal.phase, Phase::BuildStarted);
        assert_eq!(fs::read(store.candidate_lock_path()).unwrap(), b"candidate");
        store.transition(&mut journal, Phase::Aborted).unwrap();
        kill_at("retire");
        assert!(!store.exists());
        let archive = JournalStore::new(
            dir.path()
                .join(format!("retired-{}", journal.transaction_id)),
        );
        assert_eq!(archive.load().unwrap(), journal);
    }
}
