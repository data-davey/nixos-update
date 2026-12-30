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
    RevisionValidationStarted,
    RevisionValidated,
    PushStarted,
    Pushed,
    RestoreStarted,
    Aborted,
    Completed,
    Retired,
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
#[serde(rename_all = "snake_case")]
pub enum Operation {
    ActivateLocal,
    ConfigurationOnly,
    UpdateLockOnly,
    Publish(PublishEvidence),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishEvidence {
    pub hosts: Vec<String>,
    pub all_hosts: bool,
    pub candidate_closures: Vec<PathBuf>,
    pub revision: Option<RevisionEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionEvidence {
    pub commit: String,
    pub closures: Vec<PathBuf>,
}

impl PublishEvidence {
    pub fn root_name(index: usize, revision: bool) -> String {
        if revision {
            format!("publish-revision-{index}")
        } else {
            format!("publish-candidate-{index}")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retirement {
    pub from: Phase,
    pub head: String,
    pub upstream_tip: Option<String>,
    pub lock_hash: String,
    pub system: Option<SystemSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retirement: Option<Retirement>,
    pub schema_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::git::SourceState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staging_id: Option<FileIdentity>,
    pub transaction_id: String,
    pub repository: PathBuf,
    pub original_head: String,
    pub original_lock_hash: String,
    pub candidate_lock_hash: String,
    pub built_closure: Option<PathBuf>,
    pub host: String,
    pub branch: Option<String>,
    #[serde(rename = "push_target")]
    pub upstream: Option<crate::git::Upstream>,
    pub original_system: SystemSnapshot,
    pub activated_system: Option<SystemSnapshot>,
    pub switch_exit: Option<i32>,
    pub failed_system: Option<SystemSnapshot>,
    pub failure_summary: Option<String>,
    #[serde(default)]
    pub push_children_unverified: bool,
    pub original_index: Option<String>,
    pub repository_id: Option<FileIdentity>,
    pub original_lock_id: Option<FileIdentity>,
    pub exchange: Option<LockExchange>,
    pub flags: RequestedFlags,
    pub phase: Phase,
    #[serde(default)]
    pub recovery_from: Option<Phase>,
    pub commit: Option<String>,
    pub operation: Option<Operation>,
    pub push_receipt: Option<String>,
}

impl Journal {
    pub fn push_quiescence_unknown(&self) -> bool {
        // Before the structured flag, the supervisor error was saved only in
        // the failure summary. Preserve the manual stop for those journals.
        self.push_children_unverified
            || self.failure_summary.as_deref().is_some_and(|reason| {
                reason
                    .starts_with("push failed: push outcome uncertain (command outcome uncertain:")
            })
    }

    pub fn can_retire_from(&self, phase: Phase) -> bool {
        matches!(
            phase,
            Phase::Committed | Phase::RevisionValidated | Phase::PushStarted | Phase::Pushed
        ) && !self.push_quiescence_unknown()
            && self.publish().is_none_or(|p| p.revision.is_some())
    }

    pub fn lock_only(&self) -> bool {
        self.operation == Some(Operation::UpdateLockOnly)
    }

    pub fn configuration_only(&self) -> bool {
        self.operation == Some(Operation::ConfigurationOnly)
    }

    pub fn checkout_staging(&self) -> bool {
        matches!(self.schema_version, 5 | 7)
    }

    pub fn staging_name(&self) -> String {
        format!("nixos-update-{}", self.transaction_id)
    }

    pub fn publish(&self) -> Option<&PublishEvidence> {
        match &self.operation {
            Some(Operation::Publish(evidence)) => Some(evidence),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct JournalStart {
    pub checkout_staging: bool,
    pub source: crate::git::SourceState,
    pub repository: PathBuf,
    pub original_head: String,
    pub host: String,
    pub branch: Option<String>,
    pub upstream: Option<crate::git::Upstream>,
    pub original_system: SystemSnapshot,
    pub original_index: Option<String>,
    pub repository_id: Option<FileIdentity>,
    pub original_lock_id: Option<FileIdentity>,
    pub flags: RequestedFlags,
    pub operation: Operation,
}

#[derive(Debug, Error)]
pub enum JournalError {
    #[error(
        "a transaction journal already exists; use --resume to finish or --retire after reconciliation"
    )]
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
            retirement: None,
            schema_version: if start.checkout_staging { 7 } else { 6 },
            source: Some(start.source),
            staging_id: None,
            transaction_id: format!("{}-{now}", std::process::id()),
            repository: start.repository,
            original_head: start.original_head,
            original_lock_hash: hash(original_lock),
            candidate_lock_hash: hash(candidate_lock),
            built_closure: None,
            host: start.host,
            branch: start.branch,
            upstream: start.upstream,
            original_system: start.original_system,
            activated_system: None,
            switch_exit: None,
            failed_system: None,
            failure_summary: None,
            push_children_unverified: false,
            original_index: start.original_index,
            repository_id: start.repository_id,
            original_lock_id: start.original_lock_id,
            exchange: None,
            flags: start.flags,
            phase: Phase::Prepared,
            recovery_from: None,
            commit: None,
            operation: Some(start.operation),
            push_receipt: None,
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
        let mut journal: Journal =
            serde_json::from_slice(&bytes).map_err(|e| JournalError::Corrupt(e.to_string()))?;
        // Version 2 bound pushes to a local directory inode. Preserve that
        // contract by leaving pending legacy pushes for manual recovery.
        if (journal.schema_version == 3 || journal.schema_version == 2 && journal.flags.no_push)
            && journal.operation.is_none()
            && journal.push_receipt.is_none()
        {
            journal.schema_version = 4;
            journal.operation = Some(Operation::ActivateLocal);
            if journal.phase == Phase::Pushed {
                // The old workflow records Pushed only after Git exits zero.
                // A legacy Completed record alone cannot establish this edge.
                journal.push_receipt.clone_from(&journal.commit);
            }
        }
        if !matches!(journal.schema_version, 4..=7) {
            return Err(JournalError::Corrupt(format!(
                "unsupported schema version {} for this transaction; preserve and reconcile the journal manually",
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
        sync_dir(&self.directory).map_err(|source| self.io_error(source))?;
        sync_dir(self.directory.parent().expect("active slot has a parent"))
            .map_err(|source| self.io_error(source))?;
        Ok(journal)
    }

    pub fn transition(&self, journal: &mut Journal, next: Phase) -> Result<(), JournalError> {
        if !allowed(journal, next) {
            return Err(JournalError::InvalidTransition {
                from: journal.phase,
                to: next,
            });
        }
        let old = journal.phase;
        let recovery_from = journal.recovery_from;
        if next == Phase::RecoveryRequired {
            journal.recovery_from = Some(old);
        }
        journal.phase = next;
        if let Err(error) = self.save(journal) {
            journal.phase = old;
            journal.recovery_from = recovery_from;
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
        if let Err(error) = self.save(journal) {
            journal.phase = Phase::RecoveryRequired;
            journal.recovery_from = Some(previous);
            return Err(error);
        }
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

    /// Publish verified displaced bytes before the checkout-local inode can be
    /// released. On a cleanup retry the source may already have been unlinked.
    pub fn archive_displaced(&self, bytes: Option<&[u8]>, digest: &str) -> io::Result<()> {
        use std::io::{Read, Seek};
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        let archive = self.directory.join("displaced.lock");
        let mut file = match fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&archive)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let contents = bytes.ok_or_else(|| {
                    io::Error::other("both displaced lock and archival evidence are missing")
                })?;
                let mut temp = NamedTempFile::new_in(&self.directory)?;
                set_private_file(temp.as_file())?;
                temp.write_all(contents)?;
                temp.as_file().sync_all()?;
                temp.persist_noclobber(&archive)
                    .map_err(|error| error.error)?
            }
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.nlink() != 1
            || metadata.mode() & 0o7777 != 0o600
        {
            return Err(io::Error::other("unsafe displaced lock archive"));
        }
        let mut archived = Vec::new();
        file.rewind()?;
        file.read_to_end(&mut archived)?;
        if hash(&archived) != digest {
            return Err(io::Error::other("displaced lock archive hash mismatch"));
        }
        file.sync_all()?;
        checkpoint(Boundary::ArchiveSync)?;
        sync_dir(&self.directory)
    }

    pub fn remove_completed(&self, journal: &Journal) -> Result<(), JournalError> {
        validate_evidence(journal)?;
        if !matches!(
            journal.phase,
            Phase::Completed | Phase::Aborted | Phase::Retired
        ) {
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
        let roots = match journal.publish() {
            Some(evidence) => (0..evidence.hosts.len())
                .flat_map(|index| {
                    [
                        PublishEvidence::root_name(index, false),
                        PublishEvidence::root_name(index, true),
                    ]
                })
                .collect(),
            None => vec!["built-system".to_owned()],
        };
        for name in roots {
            match fs::remove_file(retired.join(name)) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(self.io_error(error)),
            }
        }
        sync_dir(&retired).map_err(|source| self.io_error(source))
    }

    fn io_error(&self, source: io::Error) -> JournalError {
        JournalError::Io {
            path: self.directory.clone(),
            source,
        }
    }
}

fn validate_evidence(journal: &Journal) -> Result<(), JournalError> {
    use Phase::*;
    let invalid = || JournalError::Corrupt("phase evidence is incomplete or inconsistent".into());
    let previous = match (&journal.retirement, journal.phase) {
        (Some(record), Retired)
            if valid_commit_id(&record.head)
                && record.upstream_tip.is_some() == journal.upstream.is_some()
                && record.upstream_tip.as_deref().is_none_or(valid_commit_id)
                && valid_digest(&record.lock_hash)
                && match (&record.system, journal.publish()) {
                    (Some(system), None) => valid_system(system),
                    (None, Some(_)) => true,
                    _ => false,
                }
                && journal.can_retire_from(record.from)
                && journal.recovery_from.is_none_or(|from| from == record.from) =>
        {
            record.from
        }
        (None, phase) if phase != Retired => phase,
        _ => return Err(invalid()),
    };
    let phase = journal.recovery_from.unwrap_or(previous);
    let flags = &journal.flags;
    let publish = journal.publish();
    if !matches!(journal.schema_version, 4..=7)
        || (journal.schema_version >= 6) != journal.source.is_some()
        || journal.source.as_ref().is_some_and(|source| {
            !valid_digest(&source.digest)
                || source.lock_dirty
                    && (!source.tracked_dirty
                        || !journal.configuration_only()
                        || !flags.inputs.is_empty())
                || source.tracked_dirty && (!flags.no_commit || !flags.no_push || publish.is_some())
        })
        || !journal.checkout_staging() && journal.staging_id.is_some()
        || journal.checkout_staging()
            && !matches!(phase, Prepared | Aborted)
            && journal.staging_id.is_none()
        || journal.staging_id.as_ref().is_some_and(|id| {
            id.mode & libc::S_IFMT != libc::S_IFDIR
                || id.mode & 0o777 != 0o700
                || journal
                    .original_lock_id
                    .as_ref()
                    .is_none_or(|lock| lock.device != id.device || lock.uid != id.uid)
        })
        || journal.operation.is_none()
        || journal.phase != Retired
            && (journal.phase == RecoveryRequired) != journal.recovery_from.is_some()
        || journal
            .recovery_from
            .is_some_and(|phase| matches!(phase, RecoveryRequired | Completed | Aborted | Retired))
        || !journal.repository.is_absolute()
        || !journal.branch.as_deref().is_some_and(valid_ref_name)
        || !valid_commit_id(&journal.original_head)
        || !journal.original_index.as_deref().is_some_and(valid_digest)
        || journal.repository_id.is_none()
        || journal.original_lock_id.is_none()
        || !valid_digest(&journal.original_lock_hash)
        || !valid_digest(&journal.candidate_lock_hash)
        || (journal.original_lock_hash == journal.candidate_lock_hash)
            != journal.configuration_only()
        || journal.configuration_only()
            && (journal.checkout_staging()
                || !matches!(
                    phase,
                    Prepared
                        | BuildStarted
                        | Built
                        | ActivationStarted
                        | Activated
                        | Completed
                        | Aborted
                ))
        || journal.transaction_id.is_empty()
        || !journal
            .transaction_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
        || flags.build_only
        || flags.no_commit && (!flags.no_push || publish.is_some())
        || flags.no_push != journal.upstream.is_none()
        || journal.upstream.as_ref().is_some_and(|upstream| {
            !valid_ref_name(&upstream.remote)
                || upstream.remote == "."
                || !valid_ref_name(&upstream.branch)
                || !valid_digest(&upstream.push_url_hash)
        })
        || matches!(phase, PushStarted | Pushed) && flags.no_push
    {
        return Err(invalid());
    }

    let installed = matches!(
        phase,
        LockInstallStarted
            | LockInstalled
            | ActivationStarted
            | Activated
            | CommitStarted
            | Committed
            | RevisionValidationStarted
            | RevisionValidated
            | PushStarted
            | Pushed
            | Completed
    );
    let built = phase == Built || installed;
    let staged = !journal.configuration_only()
        && (installed || journal.checkout_staging() && phase == Built);
    let switched = matches!(
        phase,
        Activated | CommitStarted | Committed | PushStarted | Pushed | Completed
    );
    let committed = matches!(
        phase,
        Committed | RevisionValidationStarted | RevisionValidated | PushStarted | Pushed
    ) || phase == Completed && !flags.no_commit && !journal.configuration_only();
    let pushed = phase == Pushed || phase == Completed && !flags.no_push;
    if (flags.no_commit && matches!(phase, CommitStarted | Committed))
        || committed != journal.commit.is_some()
        || journal
            .commit
            .as_deref()
            .is_some_and(|id| !valid_commit_id(id) || id == journal.original_head)
        || pushed != journal.push_receipt.is_some()
        || pushed
            && journal.push_receipt.as_ref()
                != (if journal.configuration_only() {
                    Some(&journal.original_head)
                } else {
                    journal.commit.as_ref()
                })
        || staged
            && !journal.exchange.as_ref().is_some_and(|exchange| {
                journal.original_lock_id.as_ref() == Some(&exchange.original)
                    && exchange.original.device == exchange.candidate.device
                    && exchange.original.inode != exchange.candidate.inode
                    && exchange.original.uid == exchange.candidate.uid
                    && exchange.original.gid == exchange.candidate.gid
                    && exchange.original.mode == exchange.candidate.mode
            })
        || !staged && phase != RestoreStarted && journal.exchange.is_some()
    {
        return Err(invalid());
    }

    if let Some(publish) = publish {
        let validated = matches!(phase, RevisionValidated | PushStarted | Pushed | Completed);
        if matches!(phase, ActivationStarted | Activated | RestoreStarted)
            || !journal.host.is_empty()
            || journal.original_system != SystemSnapshot::default()
            || journal.activated_system.is_some()
            || journal.failed_system.is_some()
            || journal.switch_exit.is_some()
            || journal.built_closure.is_some()
            || publish.hosts.is_empty()
            || !publish
                .hosts
                .iter()
                .all(|host| crate::cli::valid_host_name(host))
            || !publish.hosts.windows(2).all(|pair| pair[0] < pair[1])
            || built && !valid_closures(&publish.candidate_closures, publish.hosts.len())
            || !built
                && !publish.candidate_closures.is_empty()
                && !(phase == Aborted
                    && valid_closures(&publish.candidate_closures, publish.hosts.len()))
            || validated != publish.revision.is_some()
            || publish.revision.as_ref().is_some_and(|revision| {
                Some(&revision.commit) != journal.commit.as_ref()
                    || !valid_closures(&revision.closures, publish.hosts.len())
            })
        {
            return Err(invalid());
        }
    } else if matches!(phase, RevisionValidationStarted | RevisionValidated)
        || !crate::cli::valid_host_name(&journal.host)
        || !valid_system(&journal.original_system)
        || journal.lock_only()
            && (phase == ActivationStarted
                || journal.switch_exit.is_some()
                || built && journal.built_closure != journal.original_system.current_closure)
        || built
            && !journal
                .built_closure
                .as_ref()
                .is_some_and(|path| path.is_absolute())
        || !built && phase != Aborted && journal.built_closure.is_some()
        || switched
            && !((journal.switch_exit == Some(0)
                || (journal.switch_exit.is_none()
                    && journal.lock_only()
                    && journal.activated_system.as_ref() == Some(&journal.original_system)))
                && journal.activated_system.as_ref().is_some_and(|system| {
                    valid_system(system)
                        && system.boot_id == journal.original_system.boot_id
                        && system.current_closure == journal.built_closure
                }))
        || !switched && journal.activated_system.is_some()
        || phase != ActivationStarted && journal.failed_system.is_some()
        || !switched && phase != ActivationStarted && journal.switch_exit.is_some()
    {
        return Err(invalid());
    }
    Ok(())
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn valid_commit_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_ref_name(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-') && !value.chars().any(char::is_control)
}

fn valid_system(system: &SystemSnapshot) -> bool {
    system
        .current_system
        .as_deref()
        .is_some_and(|link| !link.is_empty())
        && system
            .system_profile
            .as_deref()
            .is_some_and(|link| !link.is_empty())
        && system
            .boot_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
        && system
            .current_closure
            .as_ref()
            .is_some_and(|path| path.is_absolute())
        && system.current_closure == system.profile_closure
}

fn valid_closures(closures: &[PathBuf], count: usize) -> bool {
    closures.len() == count && closures.iter().all(|path| path.is_absolute())
}

fn allowed(journal: &Journal, to: Phase) -> bool {
    use Phase::*;
    let from = journal.phase;
    let publish = journal.publish().is_some();
    match (from, to) {
        (Completed | Aborted | RecoveryRequired | Retired, _) => false,
        (_, RecoveryRequired) => true,
        (Prepared, BuildStarted | Aborted)
        | (BuildStarted, Built | Aborted)
        | (Built, Aborted | LockInstallStarted)
        | (LockInstallStarted, LockInstalled)
        | (CommitStarted, Committed)
        | (PushStarted, Pushed)
        | (Pushed, Completed) => true,
        (LockInstalled, ActivationStarted) | (ActivationStarted, Activated) => !publish,
        (Built, ActivationStarted) => journal.configuration_only(),
        (LockInstalled, Activated) => journal.lock_only(),
        (Activated, Completed) => {
            !publish && (journal.flags.no_commit || journal.configuration_only())
        }
        (Activated, CommitStarted) => !publish && !journal.flags.no_commit,
        (LockInstalled, CommitStarted)
        | (Committed, RevisionValidationStarted)
        | (RevisionValidationStarted, RevisionValidated) => publish,
        (Committed, Completed) => !publish && journal.flags.no_push,
        (Committed, PushStarted) => !publish && !journal.flags.no_push,
        (RevisionValidated, Completed) => publish && journal.flags.no_push,
        (RevisionValidated, PushStarted) => publish && !journal.flags.no_push,
        _ => false,
    }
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
pub(crate) enum Boundary {
    StageParentSync,
    CandidateFileSync,
    CandidateDirectorySync,
    BeforeExchange,
    ExchangeLiveSync,
    ExchangeStageSync,
    ArchiveSync,
    UnlinkSync,
    RemovalSync,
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
pub(crate) fn fail_next_boundary(boundary: Boundary) {
    FAULT.set(Some(boundary));
}

#[cfg(test)]
pub(crate) fn fail_next_write_of(phase: Phase) {
    PHASE_WRITE_FAILURE.set(Some(phase));
}

pub(crate) fn checkpoint(_boundary: Boundary) -> io::Result<()> {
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
            no_push: true,
        }
    }

    #[test]
    fn journal_is_durable_restricted_and_round_trips_transition_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().join("active"));
        let mut journal = store.create(start(), b"old-lock", b"new-lock").unwrap();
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
        journal.built_closure = Some("/store/system".into());
        store.transition(&mut journal, Phase::Built).unwrap();
        store.transition(&mut journal, Phase::Aborted).unwrap();
        store.remove_completed(&journal).unwrap();
        assert!(!store.exists());
    }

    #[test]
    fn refuses_unsafe_transitions_and_corrupt_backups() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().join("active"));
        let mut journal = store.create(start(), b"old", b"new").unwrap();
        assert!(matches!(
            store.transition(&mut journal, Phase::Activated),
            Err(JournalError::InvalidTransition { .. })
        ));
        fs::write(store.candidate_lock_path(), b"tampered").unwrap();
        assert!(matches!(store.load(), Err(JournalError::Corrupt(_))));
    }
    fn identity(inode: u64) -> FileIdentity {
        FileIdentity {
            device: 1,
            inode,
            uid: 1000,
            gid: 1000,
            mode: 0o100644,
        }
    }

    fn system() -> SystemSnapshot {
        SystemSnapshot {
            current_system: Some("/store/system".into()),
            system_profile: Some("system-1-link".into()),
            current_closure: Some("/store/system".into()),
            profile_closure: Some("/store/system".into()),
            boot_id: Some("fixture-boot".into()),
        }
    }

    fn start() -> JournalStart {
        JournalStart {
            checkout_staging: false,
            source: crate::git::SourceState {
                digest: hash(b"source"),
                tracked_dirty: false,
                lock_dirty: false,
            },
            repository: "/fixture".into(),
            original_head: "a".repeat(40),
            host: "fixture".into(),
            branch: Some("main".into()),
            upstream: None,
            original_system: system(),
            original_index: Some(hash(b"index")),
            repository_id: Some(identity(1)),
            original_lock_id: Some(identity(2)),
            operation: Operation::ActivateLocal,
            flags: flags(),
        }
    }

    #[test]
    fn source_evidence_required_for_new_schemas_only() {
        for checkout_staging in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = JournalStore::new(dir.path().join("active"));
            let mut initial = start();
            initial.checkout_staging = checkout_staging;
            let mut journal = store.create(initial, b"old", b"new").unwrap();
            assert_eq!(journal.schema_version, if checkout_staging { 7 } else { 6 });
            journal.source.as_mut().unwrap().lock_dirty = true;
            assert!(validate_evidence(&journal).is_err());
            journal.source = None;
            assert!(validate_evidence(&journal).is_err());
            journal.schema_version -= 2;
            fs::write(&store.journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
            assert_eq!(store.load().unwrap(), journal);
            assert_eq!(journal.checkout_staging(), checkout_staging);
        }
    }

    #[test]
    fn legacy_push_binding_requires_manual_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().join("active"));
        let journal = store.create(start(), b"old", b"new").unwrap();
        let mut legacy = serde_json::to_value(journal).unwrap();
        legacy.as_object_mut().unwrap().remove("source");
        legacy.as_object_mut().unwrap().remove("push_target");
        legacy.as_object_mut().unwrap().remove("operation");
        legacy.as_object_mut().unwrap().remove("push_receipt");
        legacy["upstream"] = "team/main".into();
        legacy["schema_version"] = 2.into();
        legacy["push_retryable"] = true.into();
        for no_push in [false, true] {
            legacy["flags"]["no_push"] = no_push.into();
            fs::write(&store.journal_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
            assert_eq!(store.load().is_ok(), no_push);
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
        journal.built_closure = Some("/store/system".into());
        journal.exchange = Some(LockExchange {
            original: identity(2),
            candidate: identity(3),
        });
        store.save(&journal).unwrap();
        journal.switch_exit = Some(0);
        assert!(matches!(
            store.transition(&mut journal, Phase::Activated),
            Err(JournalError::Corrupt(_))
        ));
        assert_eq!(store.load().unwrap().phase, Phase::ActivationStarted);
    }

    #[test]
    fn push_enabled_completion_requires_a_matching_push_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().join("active"));
        let mut start = start();
        start.flags.no_push = false;
        start.upstream = Some(crate::git::Upstream {
            remote: "origin".into(),
            branch: "main".into(),
            push_url_hash: hash(b"receiver"),
        });
        let mut journal = store.create(start, b"original", b"candidate").unwrap();
        store.transition(&mut journal, Phase::BuildStarted).unwrap();
        assert!(matches!(
            store.transition(&mut journal, Phase::Built),
            Err(JournalError::Corrupt(_))
        ));
        journal.built_closure = Some("/store/system".into());
        journal.exchange = Some(LockExchange {
            original: identity(2),
            candidate: identity(3),
        });
        journal.phase = Phase::Committed;
        journal.commit = Some("c".repeat(40));
        journal.switch_exit = Some(0);
        journal.activated_system = Some(system());
        store.save(&journal).unwrap();
        assert!(matches!(
            store.transition(&mut journal, Phase::Completed),
            Err(JournalError::InvalidTransition { .. })
        ));

        let mut incomplete = journal.clone();
        incomplete.phase = Phase::Completed;
        for receipt in [None, Some("d".repeat(40))] {
            incomplete.push_receipt = receipt;
            fs::write(
                &store.journal_path,
                serde_json::to_vec(&incomplete).unwrap(),
            )
            .unwrap();
            assert!(matches!(store.load(), Err(JournalError::Corrupt(_))));
            assert!(matches!(
                store.remove_completed(&incomplete),
                Err(JournalError::Corrupt(_))
            ));
            assert!(store.exists());
        }
        incomplete.source = None;
        incomplete.schema_version = 3;
        incomplete.operation = None;
        incomplete.push_receipt = None;
        fs::write(
            &store.journal_path,
            serde_json::to_vec(&incomplete).unwrap(),
        )
        .unwrap();
        assert!(matches!(store.load(), Err(JournalError::Corrupt(_))));

        store.transition(&mut journal, Phase::PushStarted).unwrap();
        journal.push_receipt.clone_from(&journal.commit);
        store.transition(&mut journal, Phase::Pushed).unwrap();
        store.transition(&mut journal, Phase::Completed).unwrap();
        assert_eq!(store.load().unwrap(), journal);
    }

    #[test]
    fn publish_cannot_be_loaded_as_activation_or_finish_before_revision_validation() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().join("active"));
        let mut start = start();
        start.host.clear();
        start.original_system = SystemSnapshot::default();
        start.operation = Operation::Publish(PublishEvidence {
            hosts: vec!["web".into()],
            all_hosts: false,
            candidate_closures: vec![],
            revision: None,
        });
        let mut journal = store.create(start, b"original", b"candidate").unwrap();
        journal.phase = Phase::LockInstalled;
        journal.exchange = Some(LockExchange {
            original: identity(2),
            candidate: identity(3),
        });
        let Some(Operation::Publish(evidence)) = &mut journal.operation else {
            unreachable!()
        };
        evidence.candidate_closures.push("/store/candidate".into());
        store.save(&journal).unwrap();
        assert!(matches!(
            store.transition(&mut journal, Phase::ActivationStarted),
            Err(JournalError::InvalidTransition { .. })
        ));
        store
            .transition(&mut journal, Phase::CommitStarted)
            .unwrap();
        journal.commit = Some("c".repeat(40));
        store.transition(&mut journal, Phase::Committed).unwrap();
        assert!(matches!(
            store.transition(&mut journal, Phase::Completed),
            Err(JournalError::InvalidTransition { .. })
        ));
        let mut incomplete = journal.clone();
        incomplete.operation = None;
        fs::write(
            &store.journal_path,
            serde_json::to_vec(&incomplete).unwrap(),
        )
        .unwrap();
        assert!(matches!(store.load(), Err(JournalError::Corrupt(_))));
        incomplete.operation.clone_from(&journal.operation);
        incomplete.repository_id = None;
        assert!(matches!(
            store.save(&incomplete),
            Err(JournalError::Corrupt(_))
        ));
        store
            .transition(&mut journal, Phase::RevisionValidationStarted)
            .unwrap();
        assert!(matches!(
            store.transition(&mut journal, Phase::RevisionValidated),
            Err(JournalError::Corrupt(_))
        ));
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
