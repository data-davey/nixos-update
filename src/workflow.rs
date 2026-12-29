use std::{
    ffi::CString,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

use thiserror::Error;

mod retirement;
pub use retirement::retire_reconciled;
mod staging;
use staging::{CheckoutStage, ExchangePaths};

use crate::{
    cli::Cli,
    command::{CommandRunner, CommandSpec, UncertainCommand, describe_outcome},
    git::{self, GitState, RevalidationError, SafetySnapshot},
    nix::{self, BuildError, Candidate},
    transaction::{
        Boundary, FileIdentity, Journal, JournalError, JournalStart, JournalStore, LockExchange,
        Operation, Phase, PublishEvidence, RequestedFlags, RevisionEvidence, SystemSnapshot,
        checkpoint, hash, rename_with_flags,
    },
};

#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("preflight failed: {0}")]
    Preflight(#[source] io::Error),
    #[error("transaction journal error: {0}")]
    Journal(#[from] JournalError),
    #[error("transaction filesystem operation failed: {0}")]
    Io(#[from] io::Error),
    #[error("repository changed during transaction: {0}")]
    Conflict(#[from] RevalidationError),
    #[error("build failed: {0}")]
    Build(#[from] BuildError),
    #[error("activation failed: {0}")]
    Activation(String),
    #[error("commit failed: {0}")]
    Commit(String),
    #[error("push failed: {0}")]
    Push(String),
    #[error("recovery required: {0}")]
    Recovery(String),
    #[error("{primary}; journal update failed: {journal}")]
    JournalWhileHandling {
        primary: Box<WorkflowError>,
        journal: JournalError,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPaths {
    pub current_system: PathBuf,
    pub system_profile: PathBuf,
    boot_id: PathBuf,
    lock_inspector: LockInspector,
}

impl Default for SystemPaths {
    fn default() -> Self {
        Self {
            current_system: PathBuf::from("/run/current-system"),
            system_profile: PathBuf::from("/nix/var/nix/profiles/system"),
            boot_id: PathBuf::from("/proc/sys/kernel/random/boot_id"),
            lock_inspector: LockInspector::Native,
        }
    }
}

impl WorkflowError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Preflight(_) => 3,
            Self::Build(_) => 5,
            Self::Activation(_) => 6,
            Self::Commit(_) => 7,
            Self::Push(_) => 8,
            Self::JournalWhileHandling { primary, .. } => primary.exit_code(),
            _ => 9,
        }
    }
}

struct Transaction<'a, R> {
    runner: &'a R,
    store: &'a JournalStore,
    state: &'a GitState,
    paths: Option<&'a SystemPaths>,
    lock_inspector: LockInspector,
    journal: Journal,
}

#[allow(clippy::too_many_arguments)]
pub fn run_update<R: CommandRunner>(
    runner: &R,
    cli: &Cli,
    git_state: &GitState,
    baseline: &SafetySnapshot,
    candidate: &Candidate,
    host: &str,
    system_paths: &SystemPaths,
    transaction_directory: &Path,
) -> Result<String, WorkflowError> {
    run_transaction(
        runner,
        cli,
        git_state,
        baseline,
        candidate,
        host,
        Some(system_paths),
        system_paths.lock_inspector,
        if candidate.changes.is_empty() {
            Operation::ConfigurationOnly
        } else {
            Operation::ActivateLocal
        },
        transaction_directory,
    )
}

pub fn run_publish<R: CommandRunner>(
    runner: &R,
    cli: &Cli,
    state: &GitState,
    baseline: &SafetySnapshot,
    candidate: &Candidate,
    hosts: Vec<String>,
    transaction_directory: &Path,
) -> Result<String, WorkflowError> {
    run_publish_with_inspector(
        runner,
        cli,
        state,
        baseline,
        candidate,
        hosts,
        transaction_directory,
        LockInspector::Native,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_publish_with_inspector<R: CommandRunner>(
    runner: &R,
    cli: &Cli,
    state: &GitState,
    baseline: &SafetySnapshot,
    candidate: &Candidate,
    hosts: Vec<String>,
    transaction_directory: &Path,
    lock_inspector: LockInspector,
) -> Result<String, WorkflowError> {
    run_transaction(
        runner,
        cli,
        state,
        baseline,
        candidate,
        "",
        None,
        lock_inspector,
        Operation::Publish(PublishEvidence {
            hosts,
            all_hosts: cli.all_hosts,
            candidate_closures: Vec::new(),
            revision: None,
        }),
        transaction_directory,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_transaction<R: CommandRunner>(
    runner: &R,
    cli: &Cli,
    git_state: &GitState,
    baseline: &SafetySnapshot,
    candidate: &Candidate,
    host: &str,
    system_paths: Option<&SystemPaths>,
    lock_inspector: LockInspector,
    mut operation: Operation,
    transaction_directory: &Path,
) -> Result<String, WorkflowError> {
    if git_state.head != baseline.head || git_state.branch != baseline.branch {
        return Err(WorkflowError::Recovery(
            "Git changed during preflight".into(),
        ));
    }
    git::revalidate(
        runner,
        &git_state.root,
        baseline,
        &baseline.original_lock_hash,
        false,
    )?;
    let no_commit = cli.no_commit || baseline.source.tracked_dirty;
    if baseline.source.tracked_dirty && (cli.pushes() || matches!(operation, Operation::Publish(_)))
    {
        return Err(WorkflowError::Preflight(io::Error::other(
            git::PreflightError::Uncommitted,
        )));
    }
    if baseline.source.lock_dirty && !candidate.changes.is_empty() {
        return Err(WorkflowError::Recovery(
            "refusing to replace a modified flake.lock".into(),
        ));
    }
    let live = git_state.root.join("flake.lock");
    let (live_file, original_lock) = lock_inspector
        .open(&live)
        .map_err(WorkflowError::Preflight)?;
    let lock_metadata = live_file.metadata().map_err(WorkflowError::Preflight)?;
    if hash(&original_lock) != baseline.original_lock_hash
        || FileIdentity::from(&lock_metadata) != baseline.original_lock_id
    {
        return Err(WorkflowError::Recovery(
            "live flake.lock changed during preparation".into(),
        ));
    }
    let configuration_only = operation == Operation::ConfigurationOnly;
    let mut desired = None;
    let original_system = if let Some(paths) = system_paths {
        if crate::progress::verbose() {
            crate::progress::section("System");
        }
        let system = crate::progress::internal("Identified", "Identify activated system", || {
            checked_system(paths)
        })
        .map_err(WorkflowError::Preflight)?;
        crate::identity::current(&system, host, &git_state.head, &paths.system_profile);
        if system.current_closure != system.profile_closure {
            return Err(WorkflowError::Preflight(io::Error::other(
                "current-system and system-profile disagree before update",
            )));
        }
        let closure = crate::progress::operation("Evaluated", "Evaluate desired system", || {
            nix::desired_closure(runner, candidate, host)
        })?;
        if system.current_closure.as_ref() == Some(&closure) {
            validate_closure(runner, paths, &closure, &paths.system_profile)?;
            if configuration_only {
                git::revalidate(
                    runner,
                    &git_state.root,
                    baseline,
                    &baseline.original_lock_hash,
                    false,
                )?;
                if checked_system(paths)? != system {
                    return Err(WorkflowError::Recovery(
                        "system changed during evaluation".into(),
                    ));
                }
                crate::progress::record(|s| s.unchanged = true);
                crate::identity::activated(&system, &system);
                return Ok(format!("Desired system for {host} is already deployed."));
            }
            operation = Operation::UpdateLockOnly;
        } else {
            activation_command(runner, paths).map_err(WorkflowError::Preflight)?;
        }
        desired = Some(closure);
        system
    } else {
        SystemSnapshot::default()
    };
    let preparation = crate::progress::begin("Prepared", "Prepare durable transaction");
    let checkout_staging = !configuration_only
        && staging::check_filesystems(
            &git_state.root,
            transaction_directory,
            &live_file,
            !no_commit,
        )
        .map_err(WorkflowError::Preflight)?;
    let store = JournalStore::new(transaction_directory);
    let journal = store.create(
        JournalStart {
            checkout_staging,
            source: baseline.source.clone(),
            repository: git_state.root.clone(),
            original_head: git_state.head.clone(),
            host: host.to_owned(),
            branch: git_state.branch.clone(),
            upstream: git_state.upstream.clone(),
            original_system,
            original_index: Some(baseline.index_hash.clone()),
            repository_id: Some(directory_identity(git_state.root.join(".git"))?),
            original_lock_id: Some(FileIdentity::from(&lock_metadata)),
            operation,
            flags: RequestedFlags {
                inputs: cli.inputs.clone(),
                build_only: false,
                no_commit,
                no_push: !cli.pushes(),
            },
        },
        &original_lock,
        candidate.lock(),
    )?;
    let mut tx = Transaction {
        runner,
        store: &store,
        state: git_state,
        paths: system_paths,
        lock_inspector,
        journal,
    };
    if checkout_staging {
        let stage = CheckoutStage::open(&tx.journal)?;
        let directory = stage.create()?;
        tx.journal.staging_id = Some(FileIdentity::from(&directory.metadata()?));
        tx.store.save(&tx.journal)?;
        staging::probe_exchange(&directory).map_err(WorkflowError::Preflight)?;
    }
    preparation.done();
    crate::progress::section("Build");
    tx.transition(Phase::BuildStarted)?;
    let build = if let Some(evidence) = tx.journal.publish() {
        let hosts = evidence.hosts.clone();
        tx.build_publish_hosts(&hosts, false, |host, root| {
            nix::build_candidate(runner, candidate, host, root)
        })
    } else {
        let paths = tx.local_paths()?;
        let root = store.directory().join("built-system");
        crate::progress::operation("Verified", format!("Build candidate system {host}"), || {
            let desired = desired.as_ref().expect("evaluated local target");
            let result = if tx.journal.lock_only() {
                // Pin the already registered output directly, without rebuilding the flake.
                let spec = CommandSpec::new("nix")
                    .args(["build", "--print-out-paths", "--out-link"])
                    .args([root.as_os_str(), desired.as_os_str()])
                    .with_build_activity();
                nix::build_output(runner, &spec)
            } else {
                nix::build_candidate(runner, candidate, host, &root)
            };
            result.and_then(|closure| {
                if &closure != desired {
                    return Err(BuildError::InvalidOutput);
                }
                crate::progress::internal("Verified", "Verify local candidate closure", || {
                    validate_closure(runner, paths, &closure, &root)
                })?;
                if crate::progress::verbose() {
                    crate::progress::line(format_args!(
                        "Build: verified {}",
                        crate::identity::closure(&closure)
                    ));
                } else if crate::progress::visible() {
                    crate::progress::notice(
                        "Verified",
                        crate::progress::Style::Success,
                        format_args!("{host} system"),
                    );
                }
                crate::identity::compare(&tx.journal.original_system, &closure);
                Ok(vec![closure])
            })
        })
    };
    let result = match build {
        Ok(closures) => closures,
        Err(error @ BuildError::UncertainExecution(_)) => {
            return Err(tx.fail(WorkflowError::Build(error)));
        }
        Err(error) => {
            return match tx.abort() {
                Ok(_) => {
                    crate::progress::status(
                        "Warning",
                        crate::progress::Style::Warning,
                        format_args!(
                            "Candidate build failed before installation. Original lock verified. No commit or push attempted."
                        ),
                    );
                    Err(error.into())
                }
                Err(secondary) => Err(WorkflowError::Build(BuildError::Spawn(format!(
                    "{error}; journal retained: {secondary}"
                )))),
            };
        }
    };
    tx.check_original(false)?;
    tx.check_system(false)?;
    if let Some(Operation::Publish(evidence)) = &mut tx.journal.operation {
        evidence.candidate_closures = result;
    } else {
        tx.journal.built_closure = result.into_iter().next();
    }
    if checkout_staging {
        let paths = ExchangePaths::for_journal(&store, &tx.journal, lock_inspector)?;
        tx.journal.exchange = Some(tx.stage_candidate(&paths)?);
    }
    tx.transition(Phase::Built)?;
    if !configuration_only {
        tx.install()?;
    }
    let summary = candidate
        .changes
        .iter()
        .map(|change| change.summary())
        .collect::<Vec<_>>()
        .join("\n");
    if tx.journal.publish().is_some() {
        tx.finish_publish_install(&summary)
    } else {
        tx.activate()?;
        tx.finish_activated(&summary)
    }
}

fn check_directory_writable(path: &Path) -> io::Result<()> {
    let operand = CString::new(path.as_os_str().as_bytes())?;
    if unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            operand.as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    } != 0
    {
        return Err(io::Error::other(format!(
            "cannot write to {}: {}",
            path.display(),
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

pub fn resume<R: CommandRunner>(
    runner: &R,
    store: &JournalStore,
    state: &GitState,
    paths: &SystemPaths,
) -> Result<String, WorkflowError> {
    crate::progress::operation("Recovered", "Recover transaction", || {
        let journal = store.load()?;
        if journal.repository != state.root {
            return Err(WorkflowError::Recovery(
                "journal belongs to a different repository".into(),
            ));
        }
        if journal.phase == Phase::Retired {
            return Err(WorkflowError::Recovery(
                "run --retire to finish confirmed archival".into(),
            ));
        }
        let phase = journal.recovery_from.unwrap_or(journal.phase);
        let publish = journal.publish().is_some();
        if crate::progress::visible() {
            crate::progress::status(
                "Recovering",
                crate::progress::Style::Warning,
                format_args!("from {phase:?}. {}", receipts(&journal)),
            );
        }
        if !publish && crate::progress::visible() {
            let current = read_system(paths);
            crate::identity::current(
                &current,
                &journal.host,
                &journal.original_head,
                &paths.system_profile,
            );
            if let Some(candidate) = journal
                .built_closure
                .as_ref()
                .filter(|_| crate::progress::verbose())
            {
                crate::progress::line(format_args!(
                    "Recorded candidate for {}: {}",
                    journal.host,
                    crate::identity::closure(candidate)
                ));
                crate::identity::compare(&current, candidate);
            }
        }
        if let Some(source) = &journal.source {
            if crate::progress::verbose() {
                crate::progress::line(format_args!(
                    "Tracked source SHA-256 (excluding lock): {}",
                    source.digest
                ));
            }
            if source.lock_dirty {
                crate::progress::record(|s| {
                    s.inputs = Some("input refresh skipped (modified flake.lock)".into())
                });
            }
        }
        let mut tx = Transaction {
            runner,
            store,
            state,
            paths: (!publish).then_some(paths),
            lock_inspector: paths.lock_inspector,
            journal,
        };
        match phase {
        Phase::ActivationStarted => return Err(tx.manual("switch outcome is unverified; inspect NixOS generations and services before choosing a manual recovery")),
        Phase::CommitStarted => return Err(tx.manual("commit or hook outcome is unverified; inspect immutable commits, the index and live edits")),
        Phase::RestoreStarted => return Err(tx.manual("lock restoration was interrupted; preserve and compare the live lock and both retained names")),
        Phase::PushStarted => {
            if tx.journal.push_quiescence_unknown() {
                return Err(tx.manual("push child ownership is unknown; inspect processes and reconcile manually"));
            }
            return tx.finish_committed();
        }
        Phase::BuildStarted => return Err(tx.manual("interrupted build child ownership is unknown; verify quiescence and archive manually")),
        Phase::RevisionValidationStarted => return Err(tx.manual(tx.journal.failure_summary.as_deref().unwrap_or("clean revision validation was interrupted; inspect the retained commit and build roots"))),
        Phase::RecoveryRequired => return Err(tx.manual("no interrupted phase is recorded")),
        _ => {}
    }
        if tx.journal.phase == Phase::RecoveryRequired {
            tx.store.resume_phase(&mut tx.journal)?;
        }
        if publish {
            return tx.resume_publish(phase);
        }
        match phase {
            Phase::Prepared => tx.abort(),
            Phase::Built => {
                if !tx.journal.configuration_only() {
                    tx.install()?;
                }
                tx.activate()?;
                tx.finish_activated("Recovered an interrupted nixos-update transaction.")
            }
            Phase::LockInstallStarted => {
                tx.reconcile_install()?;
                tx.activate()?;
                tx.finish_activated("Recovered an interrupted nixos-update transaction.")
            }
            Phase::LockInstalled => {
                tx.activate()?;
                tx.finish_activated("Recovered an interrupted nixos-update transaction.")
            }
            Phase::Activated => {
                tx.finish_activated("Recovered an interrupted nixos-update transaction.")
            }
            Phase::Committed | Phase::Pushed => tx.finish_committed(),
            Phase::Completed | Phase::Aborted => {
                retire(tx.store, &tx.journal, tx.lock_inspector)?;
                Ok("Retired the terminal transaction.".into())
            }
            _ => unreachable!("manual phases were handled above"),
        }
    })
}

impl<R: CommandRunner> Transaction<'_, R> {
    fn resume_publish(&mut self, phase: Phase) -> Result<String, WorkflowError> {
        match phase {
            Phase::Prepared => self.abort(),
            Phase::Built => {
                self.install()?;
                self.finish_publish_install("Recovered an interrupted nixos-update publication.")
            }
            Phase::LockInstallStarted => {
                self.reconcile_install()?;
                self.finish_publish_install("Recovered an interrupted nixos-update publication.")
            }
            Phase::LockInstalled => {
                self.finish_publish_install("Recovered an interrupted nixos-update publication.")
            }
            Phase::Committed => self.validate_publish_revision(),
            Phase::RevisionValidated | Phase::Pushed => self.finish_committed(),
            Phase::Completed | Phase::Aborted => {
                retire(self.store, &self.journal, self.lock_inspector)?;
                Ok("Retired the terminal publication.".into())
            }
            _ => Err(self.manual("the phase cannot be resumed as publication")),
        }
    }

    fn local_paths(&self) -> Result<&SystemPaths, WorkflowError> {
        self.paths
            .ok_or_else(|| self.manual("activation requires a local update transaction"))
    }

    fn transition(&mut self, phase: Phase) -> Result<(), WorkflowError> {
        self.store.transition(&mut self.journal, phase)?;
        if crate::progress::verbose() {
            crate::progress::line(format_args!("Journal phase: {phase:?}"));
        }
        Ok(())
    }

    fn manual(&self, reason: &str) -> WorkflowError {
        let Some(paths) = self.paths else {
            return WorkflowError::Recovery(format!(
                "{reason}. {}",
                publish_recovery_summary(self.store, &self.journal)
            ));
        };
        let targets = read_system(paths);
        WorkflowError::Recovery(format!(
            "{reason}. Transaction {} ({:?}), journal {}. current-system={:?}, system-profile={:?}; original lock {}, candidate lock {}. Preserve the journal and live files. See README.md for manual recovery.",
            self.journal.transaction_id,
            self.journal.phase,
            self.store.directory().display(),
            targets.current_system,
            targets.system_profile,
            self.journal.original_lock_hash,
            self.journal.candidate_lock_hash,
        ))
    }

    fn check_repository_identity(&self) -> Result<(), WorkflowError> {
        let actual = directory_identity(self.state.root.join(".git"))?;
        if self.journal.repository_id.as_ref() != Some(&actual) {
            return Err(self.manual("repository directory identity changed"));
        }
        Ok(())
    }

    fn check_original(&self, installed: bool) -> Result<(), WorkflowError> {
        self.check_repository_identity()?;
        let installed = installed && !self.journal.configuration_only();
        if !installed {
            let (file, bytes) = self
                .lock_inspector
                .open(&self.state.root.join("flake.lock"))?;
            if hash(&bytes) != self.journal.original_lock_hash
                || self.journal.original_lock_id.as_ref()
                    != Some(&FileIdentity::from(&file.metadata()?))
            {
                return Err(self.manual("original lock identity, metadata or bytes changed"));
            }
        }
        let index = self
            .journal
            .original_index
            .as_deref()
            .ok_or_else(|| self.manual("journal lacks original index evidence"))?;
        let expected_hash = if installed {
            &self.journal.candidate_lock_hash
        } else {
            &self.journal.original_lock_hash
        };
        let source = match &self.journal.source {
            Some(source) => source.clone(),
            None => git::legacy_source(self.runner, &self.state.root, installed)
                .map_err(RevalidationError::from)?,
        };
        let expected = SafetySnapshot {
            source,
            head: self.journal.original_head.clone(),
            branch: self.journal.branch.clone(),
            index_hash: index.to_owned(),
            original_lock_hash: self.journal.original_lock_hash.clone(),
            original_lock_id: self
                .journal
                .original_lock_id
                .clone()
                .ok_or_else(|| self.manual("missing original lock identity"))?,
        };
        if installed {
            self.check_live_candidate()?;
        }
        git::revalidate(
            self.runner,
            &self.state.root,
            &expected,
            expected_hash,
            installed,
        )?;
        Ok(())
    }

    fn check_live_candidate(&self) -> Result<(), WorkflowError> {
        let exchange = self
            .journal
            .exchange
            .as_ref()
            .ok_or_else(|| self.manual("missing candidate installation evidence"))?;
        if self.journal.checkout_staging() {
            return Ok(
                ExchangePaths::for_journal(self.store, &self.journal, self.lock_inspector)?
                    .verify(
                        exchange,
                        &self.journal.original_lock_hash,
                        &self.journal.candidate_lock_hash,
                    )?,
            );
        }
        let (file, bytes) = self
            .lock_inspector
            .open(&self.state.root.join("flake.lock"))?;
        if FileIdentity::from(&file.metadata()?) != exchange.candidate
            || hash(&bytes) != self.journal.candidate_lock_hash
        {
            return Err(self.manual("live lock identity, metadata or bytes changed"));
        }
        Ok(())
    }

    fn check_system(&self, activated: bool) -> Result<(), WorkflowError> {
        let Some(paths) = self.paths else {
            return Ok(());
        };
        let expected = if activated {
            self.journal
                .activated_system
                .as_ref()
                .ok_or_else(|| self.manual("durable switch evidence is missing"))?
        } else {
            &self.journal.original_system
        };
        if &checked_system(paths)? != expected {
            return Err(self.manual("system identity changed since the transaction observation"));
        }
        Ok(())
    }

    fn abort(&mut self) -> Result<String, WorkflowError> {
        self.check_original(false)?;
        self.check_system(false)?;
        self.transition(Phase::Aborted)?;
        retire(self.store, &self.journal, self.lock_inspector)?;
        Ok("Aborted before installation; the original flake.lock is intact.".into())
    }

    fn verify_closure(&self) -> Result<PathBuf, WorkflowError> {
        let closure = self
            .journal
            .built_closure
            .as_ref()
            .ok_or_else(|| self.manual("journal has no built closure"))?;
        validate_closure(
            self.runner,
            self.local_paths()?,
            closure,
            &self.store.directory().join("built-system"),
        )?;
        Ok(closure.clone())
    }

    fn build_publish_hosts(
        &self,
        hosts: &[String],
        revision: bool,
        build: impl Fn(&str, &Path) -> Result<PathBuf, BuildError>,
    ) -> Result<Vec<PathBuf>, BuildError> {
        let phase = if revision {
            "Clean revision"
        } else {
            "Candidate"
        };
        let mut closures = Vec::with_capacity(hosts.len());
        for (index, host) in hosts.iter().enumerate() {
            let root = self
                .store
                .directory()
                .join(PublishEvidence::root_name(index, revision));
            let closure = crate::progress::operation(
                "Verified",
                format!(
                    "[{}/{}] {phase} validation for {host}",
                    index + 1,
                    hosts.len()
                ),
                || {
                    crate::progress::hosts_verified(index, hosts.len());
                    build(host, &root).and_then(|closure| {
                        nix::verify_rooted_closure(self.runner, &closure, &root)?;
                        Ok(closure)
                    })
                },
            )
            .inspect_err(|error| {
                eprintln!("{phase} build failed for {host}: {error}");
                if index + 1 < hosts.len() {
                    eprintln!("Unbuilt hosts: {}", hosts[index + 1..].join(", "));
                }
            })?;
            if crate::progress::verbose() {
                println!(
                    "{phase} build: verified {host} ({})",
                    crate::identity::closure(&closure)
                );
            }
            if crate::progress::visible() && !crate::progress::verbose() {
                crate::progress::result(
                    "Verified",
                    crate::progress::Style::Success,
                    "",
                    format_args!("{phase} build: verified {host}"),
                );
            }
            crate::identity::candidate(host, &closure);
            closures.push(closure);
        }
        Ok(closures)
    }

    fn verify_publish_roots(
        &self,
        closures: &[PathBuf],
        revision: bool,
    ) -> Result<(), WorkflowError> {
        for (index, closure) in closures.iter().enumerate() {
            let root = self
                .store
                .directory()
                .join(PublishEvidence::root_name(index, revision));
            nix::verify_rooted_closure(self.runner, closure, &root)?;
        }
        Ok(())
    }

    fn verify_candidate_builds(&self) -> Result<(), WorkflowError> {
        if let Some(evidence) = self.journal.publish() {
            self.verify_publish_roots(&evidence.candidate_closures, false)
        } else {
            self.verify_closure().map(|_| ())
        }
    }

    fn stage_candidate(&self, paths: &ExchangePaths) -> Result<LockExchange, WorkflowError> {
        let live = self.state.root.join("flake.lock");
        let (original, bytes) = self.lock_inspector.open(&live)?;
        let metadata = original.metadata()?;
        if hash(&bytes) != self.journal.original_lock_hash {
            return Err(self.manual("live lock changed before staging"));
        }
        let candidate = fs::read(self.store.candidate_lock_path())?;
        if hash(&candidate) != self.journal.candidate_lock_hash {
            return Err(self.manual("candidate backup hash mismatch"));
        }
        let file = match staging::create_candidate(&paths.staged) {
            Ok(mut file) => {
                file.write_all(&candidate)?;
                file.set_permissions(fs::Permissions::from_mode(metadata.mode() & 0o777))?;
                file
            }
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && !self.journal.checkout_staging() =>
            {
                let (file, bytes) = self
                    .lock_inspector
                    .open_at(&paths.staged, c"displaced.lock")
                    .map_err(|_| {
                        self.manual(
                            "a previously staged lock is unsafe; preserve it for manual inspection",
                        )
                    })?;
                if bytes != candidate {
                    return Err(self.manual("a previously staged lock differs from the candidate; preserve it for manual inspection"));
                }
                file
            }
            Err(error) => return Err(error.into()),
        };
        checkpoint(Boundary::CandidateFileSync)?;
        file.sync_all()?;
        checkpoint(Boundary::CandidateDirectorySync)?;
        paths.staged.sync_all()?;
        if !same_permissions(&metadata, &file.metadata()?) {
            return Err(self.manual("candidate owner, group or mode cannot be preserved"));
        }
        Ok(LockExchange {
            original: FileIdentity::from(&metadata),
            candidate: FileIdentity::from(&file.metadata()?),
        })
    }

    fn install(&mut self) -> Result<(), WorkflowError> {
        crate::progress::operation("Installed", "Install candidate lock", || {
            if !self.journal.lock_only() {
                if let Some(paths) = self.paths {
                    activation_command(self.runner, paths)?;
                }
            }
            self.verify_candidate_builds()?;
            self.check_original(false)?;
            self.check_system(false)?;
            if !self.journal.flags.no_push
                && self.observe_upstream()?.1.as_deref() != Some(&self.journal.original_head)
            {
                return Err(self.manual(&git::PreflightError::UpstreamMismatch.to_string()));
            }
            let paths = ExchangePaths::for_journal(self.store, &self.journal, self.lock_inspector)?;
            let exchange = match &self.journal.exchange {
                Some(receipt) => receipt.clone(),
                None => self.stage_candidate(&paths)?,
            };
            paths.verify_before(
                &exchange,
                &self.journal.original_lock_hash,
                &self.journal.candidate_lock_hash,
            )?;
            self.journal.exchange = Some(exchange.clone());
            self.transition(Phase::LockInstallStarted)?;
            self.check_original(false)?;
            self.check_system(false)?;
            paths
                .exchange(
                    &exchange,
                    &self.journal.original_lock_hash,
                    &self.journal.candidate_lock_hash,
                )
                .map_err(|error| {
                    self.manual(&format!("lock installation could not be verified: {error}"))
                })?;
            self.check_original(true)?;
            self.transition(Phase::LockInstalled)
        })
    }

    fn reconcile_install(&mut self) -> Result<(), WorkflowError> {
        let exchange =
            self.journal.exchange.as_ref().ok_or_else(|| {
                self.manual("lock write was interrupted without exchange evidence")
            })?;
        let paths = ExchangePaths::for_journal(self.store, &self.journal, self.lock_inspector)?;
        paths.verify(exchange, &self.journal.original_lock_hash, &self.journal.candidate_lock_hash)
            .map_err(|_| self.manual("lock write was interrupted; preserve and compare the live lock and both retained names"))?;
        self.check_original(true)?;
        self.check_system(false)?;
        self.verify_candidate_builds()?;
        self.transition(Phase::LockInstalled)
    }

    fn activate(&mut self) -> Result<(), WorkflowError> {
        crate::progress::operation("Verified", "Activate and verify candidate system", || {
            let closure = self.verify_closure()?;
            if self.journal.configuration_only()
                && !self.journal.flags.no_push
                && self.observe_upstream()?.1.as_deref() != Some(&self.journal.original_head)
            {
                return Err(self.manual(&git::PreflightError::UpstreamMismatch.to_string()));
            }
            if self.journal.lock_only() {
                self.check_original(true)?;
                self.check_system(false)?;
                self.journal.activated_system = Some(self.journal.original_system.clone());
                return self.transition(Phase::Activated);
            }
            crate::progress::section("Activation");
            let switch =
                activation_command(self.runner, self.local_paths()?)?.args([closure.as_os_str()]);
            self.check_original(true)?;
            self.check_system(false)?;
            self.transition(Phase::ActivationStarted)?;
            self.check_original(true)?;
            self.check_system(false)?;
            let output = self.runner.run_interactive(&switch);
            let verification = crate::progress::begin("Verified", "Verify activation outcome");
            let observed = read_system(self.local_paths()?);
            self.journal.switch_exit = output.as_ref().ok().and_then(|out| out.code);
            if observed.current_system.is_none()
                || observed.system_profile.is_none()
                || !output.as_ref().is_ok_and(|output| output.code == Some(0))
                || observed.boot_id != self.journal.original_system.boot_id
                || observed.current_closure.as_deref() != Some(&closure)
                || observed.profile_closure.as_deref() != Some(&closure)
            {
                self.journal.failed_system = Some(observed.clone());
                return Err(self.fail(WorkflowError::Activation(format!(
                    "switch outcome {}; current-system={:?}, system-profile={:?}; {}",
                    describe_outcome(&output),
                    observed.current_system,
                    observed.system_profile,
                    self.manual("inspect NixOS generations and services before manual recovery"),
                ))));
            }
            self.check_original(true)?;
            self.journal.activated_system = Some(observed);
            self.journal.switch_exit = Some(0);
            self.transition(Phase::Activated)?;
            verification.done();
            if crate::progress::verbose() {
                println!(
                    "Activation: verified {}",
                    crate::identity::closure(&closure)
                );
            } else {
                crate::progress::result(
                    "Activated",
                    crate::progress::Style::Success,
                    "Activation: verified ",
                    format_args!("{}", self.journal.host),
                );
            }
            Ok(())
        })
    }

    fn finish_activated(&mut self, summary: &str) -> Result<String, WorkflowError> {
        self.check_original(true)?;
        self.check_system(true)?;
        if self.journal.configuration_only() {
            let head = self.journal.original_head.clone();
            if !self.journal.flags.no_push {
                if self.observe_upstream()?.1.as_ref() != Some(&head) {
                    return Err(self.manual(&git::PreflightError::UpstreamMismatch.to_string()));
                }
                self.journal.push_receipt = Some(head.clone());
            }
            if self
                .journal
                .source
                .as_ref()
                .is_some_and(|s| s.tracked_dirty)
            {
                return self
                    .complete("Activated working configuration. Local changes preserved.".into());
            }
            return self.complete(format!("Activated configuration at {head}."));
        }
        if self
            .journal
            .source
            .as_ref()
            .is_some_and(|s| s.tracked_dirty)
        {
            let outcome = if self.journal.lock_only() {
                "Desired system already deployed"
            } else {
                "Activated working configuration"
            };
            return self.complete(format!("{outcome}. Automatic commit skipped because of local changes. Updated flake.lock remains unstaged."));
        }
        if self.journal.flags.no_commit && self.journal.lock_only() {
            return self.complete(
                "Desired system already deployed. Updated flake.lock is uncommitted.".into(),
            );
        }
        if self.journal.flags.no_commit {
            return self.complete("Activated; flake.lock is intentionally uncommitted. Git does not represent the activated configuration.".into());
        }
        self.commit_lock(summary)?;
        self.finish_committed()
    }

    fn finish_publish_install(&mut self, summary: &str) -> Result<String, WorkflowError> {
        self.verify_candidate_builds()?;
        self.check_original(true)?;
        self.commit_lock(summary)?;
        self.validate_publish_revision()
    }

    fn commit_lock(&mut self, summary: &str) -> Result<(), WorkflowError> {
        crate::progress::section("Git");
        crate::progress::operation("Committed", "Create and verify Git commit", || {
            self.transition(Phase::CommitStarted)?;
            self.check_original(true)?;
            self.check_system(true)?;
            let spec = CommandSpec::new("git")
                .args([
                    "commit",
                    "--only",
                    "-m",
                    "chore(nix): update flake inputs",
                    "-m",
                    summary,
                    "--",
                    "flake.lock",
                ])
                .cwd(&self.state.root);
            let outcome = self.runner.run_interactive(&spec);
            if !outcome.as_ref().is_ok_and(|out| out.code == Some(0)) {
                return Err(self.fail(WorkflowError::Commit(format!(
                    "{}; {}",
                    outcome
                        .as_ref()
                        .map(|out| git::git_failure("commit", out))
                        .unwrap_or_else(|err| err.to_string()),
                    self.manual("inspect commit and hook effects before retrying manually")
                ))));
            }
            let commit = self.git_text(["rev-parse", "HEAD"])?;
            self.check_commit(&commit)?;
            self.journal.commit = Some(commit);
            self.transition(Phase::Committed)?;
            if crate::progress::verbose() {
                crate::progress::line(format_args!(
                    "Verified Git commit {}",
                    self.journal.commit.as_deref().unwrap_or("unavailable")
                ));
            } else if crate::progress::visible() {
                crate::progress::notice(
                    "Committed",
                    crate::progress::Style::Success,
                    format_args!("flake.lock"),
                );
            }
            Ok(())
        })
    }

    fn validate_publish_revision(&mut self) -> Result<String, WorkflowError> {
        let commit = self
            .journal
            .commit
            .clone()
            .ok_or_else(|| self.manual("missing verified publication commit"))?;
        let evidence = self
            .journal
            .publish()
            .ok_or_else(|| self.manual("missing publication evidence"))?;
        let hosts = evidence.hosts.clone();
        let all_hosts = evidence.all_hosts;
        self.check_commit(&commit)?;
        self.verify_candidate_builds()?;
        self.transition(Phase::RevisionValidationStarted)?;
        crate::progress::section("Publication");
        let stage = crate::progress::begin("Validated", "Validate exact committed revision");
        let validation = (|| {
            let source = nix::materialize_revision(
                self.runner,
                &self.state.root,
                &commit,
                &self.journal.candidate_lock_hash,
            )?;
            if all_hosts
                && source
                    .list_revision_hosts(self.runner)
                    .map_err(|err| BuildError::Source(io::Error::other(err)))?
                    != hosts
            {
                return Err(BuildError::Source(io::Error::other(
                    "the clean commit exposes a different set of NixOS configurations",
                )));
            }
            self.build_publish_hosts(&hosts, true, |host, root| {
                source.build_revision(self.runner, host, root)
            })
        })();
        let closures = match validation {
            Ok(closures) => closures,
            Err(error) => {
                eprintln!("Clean revision {commit} retained for manual recovery.");
                return Err(self.fail(error.into()));
            }
        };
        self.check_commit(&commit)?;
        let Some(Operation::Publish(evidence)) = &mut self.journal.operation else {
            return Err(self.manual("missing publication operation"));
        };
        evidence.revision = Some(RevisionEvidence { commit, closures });
        self.transition(Phase::RevisionValidated)?;
        stage.done();
        self.finish_committed()
    }

    fn check_commit(&self, commit: &str) -> Result<(), WorkflowError> {
        self.check_repository_identity()?;
        self.check_system(true)?;
        self.check_live_candidate()?;
        self.verify_commit_contents(commit)?;
        let snapshot =
            git::safety_snapshot(self.runner, &self.state.root).map_err(RevalidationError::from)?;
        if self.journal.source.is_none() {
            git::legacy_source(self.runner, &self.state.root, false)
                .map_err(RevalidationError::from)?;
        }
        if snapshot.source.tracked_dirty
            || self
                .journal
                .source
                .as_ref()
                .is_some_and(|s| s.digest != snapshot.source.digest)
            || snapshot.head != commit
            || snapshot.branch != self.journal.branch
        {
            return Err(self.manual("branch, HEAD, index or tracked source changed after commit"));
        }
        git::revalidate(
            self.runner,
            &self.state.root,
            &snapshot,
            &self.journal.candidate_lock_hash,
            false,
        )?;
        Ok(())
    }

    fn verify_commit_contents(&self, commit: &str) -> Result<(), WorkflowError> {
        let revision = self.git_text(["rev-list", "--parents", "-n", "1", commit])?;
        let expected_revision = format!("{commit} {}", self.journal.original_head);
        let changed = self.git_text([
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            &self.journal.original_head,
            commit,
        ])?;
        let index = self.git_text(["ls-tree", commit, "--", "flake.lock"])?;
        let original_mode =
            self.git_text(["ls-tree", &self.journal.original_head, "--", "flake.lock"])?;
        let blob = self.git_bytes(["show", &format!("{commit}:flake.lock")])?;
        if revision != expected_revision
            || changed != "flake.lock"
            || index.split(' ').next() != original_mode.split(' ').next()
            || hash(&blob) != self.journal.candidate_lock_hash
        {
            return Err(
                self.manual("commit does not preserve the expected parent, paths or lock entry")
            );
        }
        Ok(())
    }

    fn finish_committed(&mut self) -> Result<String, WorkflowError> {
        let commit = self
            .journal
            .commit
            .clone()
            .ok_or_else(|| self.manual("missing verified local commit"))?;
        let publish = self.journal.publish().is_some();
        if let Some(evidence) = self.journal.publish() {
            let revision = evidence
                .revision
                .as_ref()
                .filter(|revision| revision.commit == commit)
                .ok_or_else(|| self.manual("missing clean revision validation receipt"))?;
            self.verify_publish_roots(&revision.closures, true)?;
        }
        self.check_commit(&commit)?;
        let deployment = if self.journal.lock_only() {
            "Desired system already deployed"
        } else {
            "Activated"
        };
        if self.journal.flags.no_push {
            if publish {
                return self.complete(format!("Validated and committed locally as {commit}."));
            }
            return self.complete(format!(
                "{deployment} and committed locally as {commit}; not pushed."
            ));
        }
        if self.journal.phase != Phase::Pushed {
            let (upstream, tip) = self.observe_upstream()?;
            let delivered = tip.as_deref() == Some(&commit);
            if !delivered && tip.as_deref() != Some(&self.journal.original_head) {
                return Err(self.manual("upstream branch is missing or points to neither the starting commit nor the transaction commit"));
            }
            if self.journal.phase == Phase::RecoveryRequired {
                self.store.resume_phase(&mut self.journal)?;
            }
            if self.journal.phase != Phase::PushStarted {
                self.transition(Phase::PushStarted)?;
            }
            if !delivered {
                self.push_commit(&commit, &upstream)?;
            }
            self.journal.push_receipt = Some(commit.clone());
            self.transition(Phase::Pushed)?;
            self.check_commit(&commit)?;
        }
        if publish {
            return self.complete(format!(
                "Validated {commit} and pushed to the configured upstream."
            ));
        }
        self.complete(format!(
            "{deployment}, committed {commit}, and pushed to the configured upstream."
        ))
    }

    fn push_commit(&mut self, commit: &str, upstream: &git::Upstream) -> Result<(), WorkflowError> {
        let git::Upstream { remote, branch, .. } = upstream;
        let push = CommandSpec::new("git")
            .args([
                "push",
                "--porcelain",
                "--no-force",
                "--no-follow-tags",
                "--recurse-submodules=no",
                "--",
                remote,
            ])
            .args([format!("{commit}:refs/heads/{branch}")])
            .cwd(&self.state.root);
        let stage = crate::progress::begin("Published", "Push verified commit to upstream");
        let result = self.runner.run_interactive(&push);
        if !result.as_ref().is_ok_and(|out| out.code == Some(0)) {
            let outcome = if result.as_ref().is_ok_and(|out| {
                out.code == Some(1)
                    && String::from_utf8_lossy(&out.stdout).lines().any(|line| {
                        line.strip_prefix("!\t")
                            .and_then(|status| status.split_once('\t'))
                            .is_some_and(|(_, summary)| {
                                summary.starts_with("[rejected]")
                                    || summary.starts_with("[remote rejected]")
                            })
                    })
            }) {
                "Git rejected the push"
            } else {
                "push outcome uncertain"
            };
            self.journal.push_children_unverified =
                result.as_ref().is_err_and(UncertainCommand::from_error);
            let detail = result
                .as_ref()
                .map(|out| git::git_failure("push", out))
                .unwrap_or_else(|err| err.to_string());
            let recovery = if self.journal.push_children_unverified {
                "Inspect processes and reconcile manually."
            } else {
                "Use --resume to verify the upstream."
            };
            return Err(self.fail(WorkflowError::Push(format!(
                "{outcome} ({detail}). Local commit {commit} retained. {recovery}"
            ))));
        }
        stage.done();
        Ok(())
    }

    fn observe_upstream(&self) -> Result<(git::Upstream, Option<String>), WorkflowError> {
        let upstream = self
            .journal
            .upstream
            .as_ref()
            .ok_or_else(|| self.manual("missing recorded upstream"))?;
        let local = self
            .journal
            .branch
            .as_deref()
            .ok_or_else(|| self.manual("missing local branch"))?;
        git::observe_upstream(self.runner, &self.state.root, local, Some(upstream))
            .map_err(|error| self.manual(&format!("upstream check failed: {error}")))
    }

    fn complete(&mut self, message: String) -> Result<String, WorkflowError> {
        crate::progress::internal("Finalised", "Finalise transaction", || {
            self.transition(Phase::Completed)?;
            retire(self.store, &self.journal, self.lock_inspector)?;
            if let Some(system) = self.journal.activated_system.as_ref() {
                crate::identity::activated(&self.journal.original_system, system);
            }
            crate::progress::record(|s| {
                s.completion = if self.journal.publish().is_some() {
                    None
                } else if self.journal.configuration_only() {
                    Some("Configuration updated")
                } else if self.journal.lock_only() {
                    Some("Flake inputs updated")
                } else {
                    Some("System updated")
                };
                let git = if self
                    .journal
                    .source
                    .as_ref()
                    .is_some_and(|s| s.tracked_dirty)
                {
                    if self.journal.configuration_only() {
                        "local changes preserved"
                    } else {
                        "commit skipped (local changes), flake.lock unstaged"
                    }
                } else if self.journal.configuration_only() {
                    if self.journal.push_receipt.is_some() {
                        "existing commit verified upstream"
                    } else {
                        "existing commit retained"
                    }
                } else if self.journal.push_receipt.is_some() {
                    "pushed to upstream"
                } else if self.journal.commit.is_some() {
                    "committed locally"
                } else {
                    "flake.lock uncommitted; Git does not represent the updated configuration"
                };
                s.git = Some(git.to_owned());
                if self.journal.lock_only() {
                    s.system.push("system already deployed".into());
                }
            });
            if let Some(p) = self
                .journal
                .publish()
                .filter(|_| crate::progress::verbose())
            {
                crate::progress::line(format_args!(
                    "Validated candidate and committed revision for {}",
                    p.hosts.join(", ")
                ));
            }
            Ok(message)
        })
    }

    fn fail(&mut self, primary: WorkflowError) -> WorkflowError {
        self.journal.failure_summary = Some(primary.to_string());
        if let Err(error) = self
            .store
            .transition(&mut self.journal, Phase::RecoveryRequired)
        {
            return WorkflowError::JournalWhileHandling {
                primary: Box::new(primary),
                journal: error,
            };
        }
        primary
    }

    fn git_bytes<const N: usize>(&self, args: [&str; N]) -> Result<Vec<u8>, WorkflowError> {
        let result = self
            .runner
            .run(&CommandSpec::new("git").args(args).cwd(&self.state.root))?;
        if result.code == Some(0) {
            Ok(result.stdout)
        } else {
            Err(self.manual(&git::git_failure(args[0], &result)))
        }
    }

    fn git_text<const N: usize>(&self, args: [&str; N]) -> Result<String, WorkflowError> {
        Ok(String::from_utf8_lossy(&self.git_bytes(args)?)
            .trim()
            .to_owned())
    }
}

fn displaced_path(store: &JournalStore, journal: &Journal) -> PathBuf {
    let directory = if journal.checkout_staging() {
        journal.repository.join(".git").join(journal.staging_name())
    } else {
        store.directory().to_owned()
    };
    directory.join("displaced.lock")
}

fn receipts(journal: &Journal) -> String {
    let activation = if journal.publish().is_some() {
        "outside publication workflow"
    } else if journal.lock_only() {
        "already deployed at preflight"
    } else if journal.activated_system.is_some() {
        "verified"
    } else {
        "unverified"
    };
    format!(
        "Recorded outcomes: activation {activation}, commit {}, push {}.",
        journal
            .commit
            .as_deref()
            .unwrap_or(if journal.flags.no_commit {
                "skipped"
            } else if journal.configuration_only() {
                "existing HEAD"
            } else {
                "unverified"
            }),
        if journal.push_receipt.is_some() {
            "verified"
        } else if journal.flags.no_push {
            "not requested"
        } else {
            "unverified"
        }
    )
}

pub fn recovery_summary(store: &JournalStore, journal: &Journal, paths: &SystemPaths) -> String {
    if journal.publish().is_some() {
        return format!(
            "{} {}",
            publish_recovery_summary(store, journal),
            receipts(journal)
        );
    }
    let now = read_system(paths);
    let source = journal.source.as_ref().map_or(String::new(), |source| {
        format!(
            " Base HEAD {}, tracked source {}.",
            journal.original_head, source.digest
        )
    });
    let exchange = if journal.configuration_only() {
        "Original lock retained in place.".to_string()
    } else {
        format!(
            "Exchange file {}.",
            displaced_path(store, journal).display()
        )
    };
    format!(
        "Transaction {} ({:?}) for {:?} host {}. Journal {}.{source} {exchange} Commit {:?}. Original {}, candidate {}. current-system={:?} (recorded {:?}), system-profile={:?} (recorded {:?}). Preserve all files and see README.md manual recovery. {}",
        journal.transaction_id,
        journal.recovery_from.unwrap_or(journal.phase),
        journal.repository,
        journal.host,
        store.directory().display(),
        journal.commit,
        journal.original_lock_hash,
        journal.candidate_lock_hash,
        now.current_system,
        journal.original_system.current_system,
        now.system_profile,
        journal.original_system.system_profile,
        receipts(journal),
    )
}

fn publish_recovery_summary(store: &JournalStore, journal: &Journal) -> String {
    let hosts = journal
        .publish()
        .map(|evidence| evidence.hosts.join(", "))
        .unwrap_or_default();
    format!(
        "Publication {} ({:?}) for {:?}, hosts [{}]. Journal {}. Exchange file {}. Commit {:?}. Original lock {}, candidate lock {}. Preserve the journal and live files. See README.md manual recovery.",
        journal.transaction_id,
        journal.recovery_from.unwrap_or(journal.phase),
        journal.repository,
        hosts,
        store.directory().display(),
        displaced_path(store, journal).display(),
        journal.commit,
        journal.original_lock_hash,
        journal.candidate_lock_hash,
    )
}

pub(crate) fn read_system(paths: &SystemPaths) -> SystemSnapshot {
    SystemSnapshot {
        current_system: fs::read_link(&paths.current_system)
            .ok()
            .map(|p| p.to_string_lossy().into_owned()),
        system_profile: fs::read_link(&paths.system_profile)
            .ok()
            .map(|p| p.to_string_lossy().into_owned()),
        current_closure: fs::canonicalize(&paths.current_system).ok(),
        profile_closure: fs::canonicalize(&paths.system_profile).ok(),
        boot_id: fs::read_to_string(&paths.boot_id).ok(),
    }
}

fn checked_system(paths: &SystemPaths) -> io::Result<SystemSnapshot> {
    let snapshot = read_system(paths);
    if snapshot.current_system.is_none()
        || snapshot.system_profile.is_none()
        || snapshot.current_closure.is_none()
        || snapshot.profile_closure.is_none()
        || snapshot.boot_id.is_none()
    {
        return Err(io::Error::other(format!(
            "system identity is incomplete: {snapshot:?}"
        )));
    }
    Ok(snapshot)
}

fn activation_command<R: CommandRunner>(
    runner: &R,
    paths: &SystemPaths,
) -> io::Result<CommandSpec> {
    if paths != &SystemPaths::default() {
        return Ok(CommandSpec::new("sudo").args(["nixos-rebuild", "switch", "--store-path"]));
    }
    let rebuild = fs::canonicalize("/run/current-system/sw/bin/nixos-rebuild")?;
    let sudo = Path::new("/run/wrappers/bin/sudo");
    if !rebuild.starts_with("/nix/store") || !sudo.is_file() || fs::metadata(&rebuild)?.uid() != 0 {
        return Err(io::Error::other(
            "trusted NixOS rebuild or sudo executable is unavailable",
        ));
    }
    let help = runner.run(&CommandSpec::new(rebuild.as_os_str()).args(["switch", "--help"]))?;
    let has_store_path = [&help.stdout, &help.stderr]
        .iter()
        .any(|output| String::from_utf8_lossy(output).contains("--store-path"));
    if help.code != Some(0) || !has_store_path {
        return Err(io::Error::other(
            "installed nixos-rebuild lacks verified store-path support",
        ));
    }
    Ok(CommandSpec::new(sudo.as_os_str()).args([
        rebuild.as_os_str(),
        std::ffi::OsStr::new("switch"),
        std::ffi::OsStr::new("--store-path"),
    ]))
}

fn validate_closure<R: CommandRunner>(
    runner: &R,
    paths: &SystemPaths,
    closure: &Path,
    root: &Path,
) -> Result<(), BuildError> {
    if !nix::is_rooted_system_closure(closure, root) {
        return Err(BuildError::InvalidOutput);
    }
    if paths != &SystemPaths::default() {
        return Ok(());
    }
    if closure.parent() != Some(Path::new("/nix/store"))
        || fs::canonicalize(closure).ok().as_deref() != Some(closure)
        || !fs::metadata(closure.join("bin/switch-to-configuration"))
            .is_ok_and(|metadata| metadata.mode() & 0o111 != 0)
    {
        return Err(BuildError::InvalidOutput);
    }
    nix::verify_registered_closure(runner, closure, Some("daemon"))
}

fn directory_identity(endpoint: impl AsRef<Path>) -> io::Result<FileIdentity> {
    let metadata = fs::symlink_metadata(endpoint)?;
    if !metadata.is_dir() {
        return Err(io::Error::other(
            "bound repository is no longer a directory",
        ));
    }
    Ok(FileIdentity::from(&metadata))
}

pub fn retire_terminal(store: &JournalStore, journal: &Journal) -> Result<(), WorkflowError> {
    crate::progress::operation("Archived", "Retire terminal transaction", || {
        retire(store, journal, LockInspector::Native)
    })
}

fn retire(
    store: &JournalStore,
    journal: &Journal,
    inspector: LockInspector,
) -> Result<(), WorkflowError> {
    if journal.checkout_staging() {
        // Re-read and sync terminal evidence and both backups before releasing
        // the original inode. A retry may observe either side of each unlink.
        if !matches!(
            journal.phase,
            Phase::Completed | Phase::Aborted | Phase::Retired
        ) || store.load()? != *journal
        {
            return Err(WorkflowError::Recovery(
                "terminal evidence changed before staging cleanup".into(),
            ));
        }
        CheckoutStage::open(journal)?.cleanup(store, journal, inspector)?;
    }
    store.remove_completed(journal)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockInspector {
    Native,
    #[cfg(test)]
    Fixture,
}

impl LockInspector {
    fn open_at(self, parent: &File, name: &std::ffi::CStr) -> io::Result<(File, Vec<u8>)> {
        use std::os::fd::{AsRawFd, FromRawFd};
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        self.inspect(unsafe { File::from_raw_fd(fd) })
    }

    fn open(self, path: &Path) -> io::Result<(File, Vec<u8>)> {
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        self.inspect(file)
    }

    fn inspect(self, mut file: File) -> io::Result<(File, Vec<u8>)> {
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.mode() & 0o7000 != 0
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Err(io::Error::other(
                "unsupported flake.lock type, ownership, link count or mode",
            ));
        }
        let attributes = match self {
            Self::Native => list_lock_attributes(&file),
            #[cfg(test)]
            Self::Fixture => list_lock_attributes(&file).or_else(|error| {
                // The fixtures create ordinary locks on a private filesystem.
                // Some builders cannot list xattrs at all. Exercise the rest
                // of the transaction on those builders, retaining real checks
                // for non-empty attributes and all other errors.
                if error.raw_os_error() == Some(libc::EOPNOTSUPP) {
                    Ok(0)
                } else {
                    Err(error)
                }
            }),
        };
        check_lock_attributes(attributes)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok((file, bytes))
    }
}

fn list_lock_attributes(file: &File) -> io::Result<usize> {
    use std::os::fd::AsRawFd;
    // A null buffer with length zero queries the size without reading xattr names.
    let attributes = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0) };
    if attributes < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(attributes as usize)
}

fn check_lock_attributes(attributes: io::Result<usize>) -> io::Result<()> {
    let attributes = attributes.map_err(|error| {
        io::Error::other(format!(
            "could not inspect flake.lock extended attributes: {error}"
        ))
    })?;
    if attributes > 0 {
        return Err(io::Error::other(
            "flake.lock has extended attributes or an ACL",
        ));
    }
    Ok(())
}

fn same_permissions(left: &Metadata, right: &Metadata) -> bool {
    left.uid() == right.uid() && left.gid() == right.gid() && left.mode() == right.mode()
}

#[cfg(test)]
mod tests {
    mod retirement;
    mod separate_filesystems;
    use super::*;
    use crate::{
        command::{CommandOutput, SystemRunner, UncertainCommand},
        git::preflight,
    };
    use clap::Parser;
    use std::cell::{Cell, RefCell};

    type Setup = (
        tempfile::TempDir,
        tempfile::TempDir,
        tempfile::TempDir,
        Cli,
        GitState,
        SafetySnapshot,
        Candidate,
        FakeNix,
        SystemPaths,
        PathBuf,
        PathBuf,
        Vec<u8>,
    );

    struct FakeNix {
        candidate: Vec<u8>,
        closure: PathBuf,
        paths: SystemPaths,
        fail_build: bool,
        fail_activation: Cell<bool>,
        partial_activation: Cell<bool>,
        lose_push_result: Cell<bool>,
        push_leaves_descendants: Cell<bool>,
        build_leaves_descendants: Cell<bool>,
        fail_commit: Cell<bool>,
        activation_then_fail: Cell<bool>,
        commit_then_fail: Cell<bool>,
        revision_closure: PathBuf,
        revision_hosts: RefCell<Vec<String>>,
        calls: RefCell<Vec<CommandSpec>>,
    }

    impl CommandRunner for FakeNix {
        fn run(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
            self.calls.borrow_mut().push(spec.clone());
            match spec.program.to_string_lossy().as_ref() {
                "nix" if spec.args.first().is_some_and(|arg| arg == "flake") => {
                    fs::write(PathBuf::from(&spec.args[5]), &self.candidate)?;
                    Ok(success(Vec::new()))
                }
                "nix" if spec.args.starts_with(&["eval".into(), "--raw".into()]) => {
                    Ok(success(self.closure.as_os_str().as_bytes().to_vec()))
                }
                "nix" if spec.args[0] == "eval" => {
                    assert!(
                        spec.args
                            .last()
                            .unwrap()
                            .to_string_lossy()
                            .contains("?rev=")
                    );
                    Ok(success(
                        serde_json::to_vec(&*self.revision_hosts.borrow()).unwrap(),
                    ))
                }
                "nix" if spec.args[0] == "path-info" => Ok(success(
                    format!("{}\n", spec.args.last().unwrap().to_string_lossy()).into_bytes(),
                )),
                "nix" => {
                    let revision_build = spec
                        .args
                        .last()
                        .unwrap()
                        .to_string_lossy()
                        .contains("?rev=");
                    let closure = if revision_build {
                        &self.revision_closure
                    } else {
                        &self.closure
                    };
                    if let Some(root) = spec.args.iter().position(|arg| arg == "--out-link") {
                        symlink(closure, &PathBuf::from(&spec.args[root + 1]))?;
                    }
                    if self.build_leaves_descendants.get() {
                        return Err(UncertainCommand::error("simulated live build descendant"));
                    }
                    if self.fail_build {
                        Ok(CommandOutput {
                            code: Some(1),
                            signal: None,
                            stdout: vec![],
                            stderr: b"fake failure".to_vec(),
                        })
                    } else {
                        Ok(success(format!("{}\n", closure.display()).into_bytes()))
                    }
                }
                "git" => SystemRunner.run(spec),
                program => Err(io::Error::other(format!("unexpected command {program}"))),
            }
        }

        fn run_interactive(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
            self.calls.borrow_mut().push(spec.clone());
            match spec.program.to_string_lossy().as_ref() {
                "git"
                    if spec.args.first().is_some_and(|arg| arg == "commit")
                        && self.fail_commit.get() =>
                {
                    if self.commit_then_fail.get() {
                        let _ = SystemRunner.run_interactive(spec)?;
                    }
                    Ok(CommandOutput {
                        code: Some(1),
                        signal: None,
                        stdout: vec![],
                        stderr: b"simulated commit failure".to_vec(),
                    })
                }
                "git"
                    if spec.args.first().is_some_and(|arg| arg == "push")
                        && self.lose_push_result.replace(false) =>
                {
                    let output = SystemRunner.run_interactive(spec)?;
                    assert_eq!(output.code, Some(0));
                    if self.push_leaves_descendants.get() {
                        Err(UncertainCommand::error(
                            "simulated live receive hook after delivery",
                        ))
                    } else {
                        Ok(CommandOutput {
                            code: Some(128),
                            signal: None,
                            stdout: vec![],
                            stderr: b"fatal: connection reset by peer".to_vec(),
                        })
                    }
                }
                "git" => SystemRunner.run_interactive(spec),
                "sudo" => {
                    if self.partial_activation.get() {
                        let closure = PathBuf::from(spec.args.last().unwrap());
                        fs::remove_file(&self.paths.system_profile)?;
                        symlink(&closure, &self.paths.system_profile)?;
                        return Ok(success(Vec::new()));
                    }
                    if self.fail_activation.get() {
                        if self.activation_then_fail.get() {
                            let closure = PathBuf::from(spec.args.last().unwrap());
                            for target in [&self.paths.current_system, &self.paths.system_profile] {
                                if target.exists() {
                                    fs::remove_file(target)?;
                                }
                                symlink(&closure, target)?;
                            }
                        }
                        return Ok(CommandOutput {
                            code: Some(1),
                            signal: None,
                            stdout: vec![],
                            stderr: b"simulated activation failure".to_vec(),
                        });
                    }
                    let closure = PathBuf::from(spec.args.last().unwrap());
                    for target in [&self.paths.current_system, &self.paths.system_profile] {
                        if target.exists() {
                            fs::remove_file(target)?;
                        }
                        symlink(&closure, target)?;
                    }
                    Ok(success(vec![]))
                }
                program => Err(io::Error::other(format!(
                    "unexpected interactive command {program}"
                ))),
            }
        }
    }

    fn success(stdout: Vec<u8>) -> CommandOutput {
        CommandOutput {
            code: Some(0),
            signal: None,
            stdout,
            stderr: vec![],
        }
    }

    #[cfg(unix)]
    fn symlink(from: &Path, to: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(from, to)
    }

    fn lock_fixture_directory() -> tempfile::TempDir {
        use std::os::fd::AsRawFd;

        let directory = tempfile::tempdir().unwrap();
        let file = File::open(directory.path()).unwrap();
        // These fixtures model ordinary locks. An inherited default ACL would
        // put extended attributes on newly created lock files and backups.
        if unsafe { libc::fremovexattr(file.as_raw_fd(), c"system.posix_acl_default".as_ptr()) }
            != 0
        {
            let error = io::Error::last_os_error();
            assert!(
                matches!(error.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP)),
                "could not clear the default ACL from the workflow fixture: {error}"
            );
        }
        directory
    }

    fn setup(fail_build: bool) -> Setup {
        let repo = lock_fixture_directory();
        let run_git = |args: &[&str]| {
            let output = crate::command::test_git_command()
                .args(args)
                .current_dir(repo.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@example.invalid"]);
        fs::write(repo.path().join("flake.nix"), "{}").unwrap();
        let original = br#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"nixpkgs"}},"nixpkgs":{"locked":{"rev":"oldrev00"}}}}"#.to_vec();
        let candidate_bytes = br#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"nixpkgs"}},"nixpkgs":{"locked":{"rev":"newrev00"}}}}"#.to_vec();
        fs::write(repo.path().join("flake.lock"), &original).unwrap();
        run_git(&["add", "flake.nix", "flake.lock"]);
        run_git(&["commit", "-qm", "initial"]);

        let (state, baseline) = preflight(&SystemRunner, repo.path(), true, false).unwrap();
        let state_dir = lock_fixture_directory();
        let system = tempfile::tempdir().unwrap();
        let system_root = fs::canonicalize(system.path()).unwrap();
        let original_closure = system_root.join("old-system");
        let new_closure = system_root.join("new-system");
        create_closure(&original_closure);
        create_closure(&new_closure);
        let paths = SystemPaths {
            current_system: system_root.join("current-system"),
            system_profile: system_root.join("profiles/system"),
            boot_id: system_root.join("boot_id"),
            lock_inspector: LockInspector::Fixture,
        };
        fs::write(&paths.boot_id, "fixture-boot\n").unwrap();
        fs::create_dir_all(paths.system_profile.parent().unwrap()).unwrap();
        symlink(&original_closure, &paths.current_system).unwrap();
        symlink(&original_closure, &paths.system_profile).unwrap();
        let fake = FakeNix {
            candidate: candidate_bytes.clone(),
            closure: new_closure.clone(),
            paths: paths.clone(),
            fail_build,
            fail_activation: Cell::new(false),
            partial_activation: Cell::new(false),
            lose_push_result: Cell::new(false),
            push_leaves_descendants: Cell::new(false),
            build_leaves_descendants: Cell::new(false),
            fail_commit: Cell::new(false),
            activation_then_fail: Cell::new(false),
            commit_then_fail: Cell::new(false),
            revision_closure: original_closure.clone(),
            revision_hosts: RefCell::new(vec!["db.prod".into(), "web".into()]),
            calls: RefCell::new(Vec::new()),
        };
        let source = nix::materialize(&fake, &state.root, &baseline.head).unwrap();
        let candidate = nix::resolve(&fake, source, &[]).unwrap();
        let cli = Cli::try_parse_from([
            "nixos-update",
            "--flake",
            repo.path().to_str().unwrap(),
            "--host",
            "host",
            "--no-commit",
        ])
        .unwrap();
        (
            repo,
            state_dir,
            system,
            cli,
            state,
            baseline,
            candidate,
            fake,
            paths,
            original_closure,
            new_closure,
            original,
        )
    }

    fn create_closure(path: &Path) {
        fs::create_dir_all(path.join("bin")).unwrap();
        fs::write(path.join("nixos-version"), "test").unwrap();
        fs::write(path.join("bin/switch-to-configuration"), "").unwrap();
    }

    #[test]
    fn publish_resumes_durable_phases_without_system_profiles() {
        for (failed, saved) in [
            (Phase::LockInstallStarted, Phase::Built),
            (Phase::LockInstalled, Phase::LockInstallStarted),
            (Phase::CommitStarted, Phase::LockInstalled),
            (Phase::RevisionValidationStarted, Phase::Committed),
            (Phase::Completed, Phase::RevisionValidated),
        ] {
            let (
                _repo,
                state_dir,
                _system,
                _,
                state,
                baseline,
                candidate,
                fake,
                paths,
                old,
                new,
                original,
            ) = setup(false);
            let cli = Cli::try_parse_from(["nixos-update", "--publish", "--all-hosts"]).unwrap();
            for path in [&paths.current_system, &paths.system_profile, &paths.boot_id] {
                fs::remove_file(path).unwrap();
            }
            let store = JournalStore::new(state_dir.path().join("active"));
            crate::transaction::fail_next_write_of(failed);
            let hosts = vec!["db.prod".into(), "web".into()];
            let error = run_publish_with_inspector(
                &fake,
                &cli,
                &state,
                &baseline,
                &candidate,
                hosts,
                store.directory(),
                LockInspector::Fixture,
            )
            .unwrap_err();
            assert!(
                matches!(error, WorkflowError::Journal(_)),
                "{failed:?}: {error}"
            );
            let journal = store.load().unwrap();
            assert_eq!(journal.phase, saved);
            let publish = journal.publish().unwrap();
            assert_eq!(publish.candidate_closures, [new.clone(), new]);
            if saved == Phase::RevisionValidated {
                assert_eq!(
                    publish.revision.as_ref().unwrap().closures,
                    [old.clone(), old]
                );
            }
            let resume_state = git::preflight_resume(&SystemRunner, &state.root, &journal).unwrap();
            assert!(
                resume(&fake, &store, &resume_state, &paths)
                    .unwrap()
                    .contains("committed locally")
            );
            assert!(!store.exists());
            let retired = state_dir
                .path()
                .join(format!("retired-{}", journal.transaction_id));
            for phase in [false, true] {
                for index in 0..2 {
                    assert!(
                        fs::symlink_metadata(
                            retired.join(PublishEvidence::root_name(index, phase))
                        )
                        .is_err()
                    );
                }
            }
            assert_eq!(fs::read(retired.join("displaced.lock")).unwrap(), original);
            assert_eq!(
                fs::read(state.root.join("flake.lock")).unwrap(),
                candidate.lock()
            );
            let head = git::git_text(&SystemRunner, &state.root, ["rev-parse", "HEAD"]).unwrap();
            let calls = fake.calls.borrow();
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call.program == "git" && call.args[0] == "commit")
                    .count(),
                1
            );
            let builds: Vec<_> = calls
                .iter()
                .filter(|call| call.program == "nix" && call.args[0] == "build")
                .collect();
            assert_eq!(builds.len(), 4);
            assert!(builds[..2].iter().all(|call| {
                !call
                    .args
                    .last()
                    .unwrap()
                    .to_string_lossy()
                    .contains("?rev=")
            }));
            assert!(builds[2..].iter().all(|call| {
                call.args
                    .last()
                    .unwrap()
                    .to_string_lossy()
                    .contains(&format!("?rev={head}#."))
            }));
            assert!(!calls.iter().any(|call| call.program == "sudo"
                || call.program == "nixos-rebuild"
                || call.program == "git"
                    && (call.args[0] == "push" || call.args[0] == "ls-remote")));
            assert!(!paths.current_system.exists());
            assert!(!paths.system_profile.exists());
        }
    }

    #[test]
    fn publish_preserves_commit_when_upstream_moves_or_rejects() {
        for rejects_push in [false, true] {
            let (
                _repo,
                state_dir,
                _system,
                _,
                initial,
                baseline,
                candidate,
                fake,
                paths,
                _,
                _,
                original,
            ) = setup(false);
            let remote = tempfile::tempdir().unwrap();
            let endpoint = remote.path().to_str().unwrap();
            let state = configure_publish_upstream(&initial, remote.path());
            let cli = Cli::try_parse_from(["nixos-update", "--publish", "--all-hosts", "--push"])
                .unwrap();
            let store = JournalStore::new(state_dir.path().join("active"));

            // Stop immediately before push dispatch, with revision validation durable.
            crate::transaction::fail_next_write_of(Phase::PushStarted);
            let error = run_publish_with_inspector(
                &fake,
                &cli,
                &state,
                &baseline,
                &candidate,
                vec!["db.prod".into(), "web".into()],
                store.directory(),
                LockInspector::Fixture,
            )
            .unwrap_err();
            assert!(matches!(error, WorkflowError::Journal(_)), "{error}");
            let validated = store.load().unwrap();
            assert_eq!(validated.phase, Phase::RevisionValidated);
            let commit = validated.commit.as_deref().unwrap();
            assert_eq!(
                validated
                    .publish()
                    .unwrap()
                    .revision
                    .as_ref()
                    .unwrap()
                    .commit,
                commit
            );

            let receive_hook = remote.path().join("hooks/pre-receive");
            let expected_tip = if rejects_push {
                fs::write(&receive_hook, "#!/bin/sh\nexit 1\n").unwrap();
                fs::set_permissions(&receive_hook, fs::Permissions::from_mode(0o700)).unwrap();
                state.head.clone()
            } else {
                // Send a competing fast-forward without moving the publisher's HEAD.
                let base_tree = format!("{}^{{tree}}", state.head);
                let competitor = git::git_text(
                    &SystemRunner,
                    &state.root,
                    [
                        "commit-tree",
                        &base_tree,
                        "-p",
                        &state.head,
                        "-m",
                        "competing update",
                    ],
                )
                .unwrap();
                let refspec = format!("{competitor}:refs/heads/main");
                git::git_text(&SystemRunner, &state.root, ["push", endpoint, &refspec]).unwrap();
                competitor
            };

            let resume_state =
                git::preflight_resume(&SystemRunner, &state.root, &validated).unwrap();
            let error = resume(&fake, &store, &resume_state, &paths).unwrap_err();
            let retained = store.load().unwrap();
            assert_eq!(retained.publish(), validated.publish());
            assert_eq!(retained.commit.as_deref(), Some(commit));
            assert!(retained.push_receipt.is_none());
            if rejects_push {
                assert_eq!(error.exit_code(), 8, "{error}");
                assert!(error.to_string().contains("Git rejected the push"));
                assert_eq!(retained.recovery_from, Some(Phase::PushStarted));
            } else {
                assert_eq!(error.exit_code(), 9, "{error}");
                assert!(
                    error
                        .to_string()
                        .contains("neither the starting commit nor the transaction commit")
                );
                assert_eq!(retained, validated);
            }

            assert_eq!(
                git::remote_tip(&SystemRunner, &state.root, endpoint, "main")
                    .unwrap()
                    .as_deref(),
                Some(expected_tip.as_str())
            );
            assert_eq!(
                git::git_text(&SystemRunner, &state.root, ["rev-parse", "HEAD"]).unwrap(),
                commit
            );
            assert!(
                git::git_text(&SystemRunner, &state.root, ["status", "--porcelain"])
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                fs::read(store.directory().join("displaced.lock")).unwrap(),
                original
            );
            assert_eq!(store.load().unwrap(), retained);
            let calls = fake.calls.borrow();
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call.program == "git" && call.args[0] == "push")
                    .count(),
                usize::from(rejects_push)
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call.program == "git" && call.args[0] == "commit")
                    .count(),
                1
            );
            assert!(!calls.iter().any(|call| call.program == "sudo"));
        }
    }

    fn configure_publish_upstream(initial: &GitState, remote: &Path) -> GitState {
        git::git_text(&SystemRunner, remote, ["init", "--bare"]).unwrap();
        git::git_text(
            &SystemRunner,
            &initial.root,
            ["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .unwrap();
        git::git_text(
            &SystemRunner,
            &initial.root,
            ["push", "-u", "origin", "main"],
        )
        .unwrap();
        preflight(&SystemRunner, &initial.root, true, true)
            .unwrap()
            .0
    }

    #[test]
    fn publish_withholds_push_until_clean_revision_validation() {
        for failed in [
            None,
            Some(Phase::RevisionValidationStarted),
            Some(Phase::Pushed),
            Some(Phase::Completed),
        ] {
            let (_repo, state_dir, _system, _, initial, baseline, candidate, fake, paths, _, _, _) =
                setup(false);
            let remote = tempfile::tempdir().unwrap();
            let endpoint = remote.path().to_str().unwrap();
            let state = configure_publish_upstream(&initial, remote.path());
            let cli = Cli::try_parse_from(["nixos-update", "--publish", "--all-hosts", "--push"])
                .unwrap();
            let store = JournalStore::new(state_dir.path().join("active"));
            if let Some(phase) = failed {
                crate::transaction::fail_next_write_of(phase);
            } else {
                fake.revision_hosts.replace(vec!["web".into()]);
            }
            let hosts = vec!["db.prod".into(), "web".into()];
            let result = run_publish_with_inspector(
                &fake,
                &cli,
                &state,
                &baseline,
                &candidate,
                hosts,
                store.directory(),
                LockInspector::Fixture,
            );
            let journal = store.load().unwrap();
            let commit = journal.commit.as_deref().unwrap();
            let tip = git::remote_tip(&SystemRunner, &state.root, endpoint, "main")
                .unwrap()
                .unwrap();
            if failed.is_none() {
                assert!(matches!(result, Err(WorkflowError::Build(_))));
                assert_eq!(
                    journal.recovery_from,
                    Some(Phase::RevisionValidationStarted)
                );
                assert_eq!(tip, state.head);
                assert!(journal.publish().unwrap().revision.is_none());
            } else if failed == Some(Phase::RevisionValidationStarted) {
                assert!(matches!(result, Err(WorkflowError::Journal(_))));
                assert_eq!(journal.phase, Phase::Committed);
                assert_eq!(tip, state.head);
                assert!(journal.publish().unwrap().revision.is_none());
            } else {
                assert!(matches!(result, Err(WorkflowError::Journal(_))));
                assert_eq!(
                    journal.phase,
                    if failed == Some(Phase::Pushed) {
                        Phase::PushStarted
                    } else {
                        Phase::Pushed
                    }
                );
                assert_eq!(tip, commit);
                assert_eq!(
                    journal.publish().unwrap().revision.as_ref().unwrap().commit,
                    commit
                );
            }
            assert_eq!(
                git::git_text(&SystemRunner, &state.root, ["rev-parse", "HEAD"]).unwrap(),
                commit
            );
            let resume_state = git::preflight_resume(&SystemRunner, &state.root, &journal).unwrap();
            let resumed = resume(&fake, &store, &resume_state, &paths);
            if matches!(
                failed,
                Some(Phase::RevisionValidationStarted | Phase::Pushed | Phase::Completed)
            ) {
                assert!(resumed.unwrap().contains("pushed to"));
                assert!(!store.exists());
                let retired = JournalStore::new(
                    state_dir
                        .path()
                        .join(format!("retired-{}", journal.transaction_id)),
                );
                let completed = retired.load().unwrap();
                assert_eq!(completed.push_receipt.as_deref(), Some(commit));
                assert_eq!(
                    git::remote_tip(&SystemRunner, &state.root, endpoint, "main")
                        .unwrap()
                        .as_deref(),
                    Some(commit)
                );
            } else {
                assert_eq!(resumed.unwrap_err().exit_code(), 9);
                assert_eq!(store.load().unwrap(), journal);
            }
            let calls = fake.calls.borrow();
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call.program == "git" && call.args[0] == "push")
                    .count(),
                usize::from(failed.is_some())
            );
            assert!(!calls.iter().any(|call| call.program == "sudo"));
        }
    }

    #[test]
    fn no_commit_activates_candidate_and_leaves_only_lock_uncommitted() {
        let (
            repo,
            state_dir,
            _system,
            cli,
            state,
            baseline,
            candidate,
            fake,
            paths,
            _old_closure,
            new_closure,
            _,
        ) = setup(false);
        let message = run_update(
            &fake,
            &cli,
            &state,
            &baseline,
            &candidate,
            "host",
            &paths,
            &state_dir.path().join("active"),
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
        assert!(message.contains("intentionally uncommitted"));
        assert_eq!(
            fs::canonicalize(&paths.current_system).unwrap(),
            new_closure
        );
        assert_eq!(
            fs::canonicalize(&paths.system_profile).unwrap(),
            new_closure
        );
        assert_eq!(
            fs::read(repo.path().join("flake.lock")).unwrap(),
            fake.candidate
        );
        assert!(
            !fake
                .calls
                .borrow()
                .iter()
                .any(|call| call.args.iter().any(|arg| arg == "commit" || arg == "push"))
        );
        assert!(!JournalStore::new(state_dir.path().join("active")).exists());
    }

    #[test]
    fn dirty_update_preserves_partial_staging_across_resume_and_rejects_drift() {
        let (repo, state_dir, _system, _, state, _, _, fake, paths, _, new, _) = setup(false);
        let root = repo.path();
        let file = root.join("flake.nix");
        fs::write(&file, "staged").unwrap();
        git::git_text(&fake, root, ["add", "flake.nix"]).unwrap();
        fs::write(&file, "working").unwrap();
        let baseline = git::safety_snapshot(&fake, root).unwrap();
        let source = nix::materialize_working(&fake, root, &baseline).unwrap();
        let candidate = nix::resolve(&fake, source, &[]).unwrap();
        let cli = Cli::try_parse_from(["nixos-update"]).unwrap();
        let active = state_dir.path().join("active");
        crate::transaction::fail_next_write_of(Phase::Completed);
        assert!(
            run_update(
                &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active
            )
            .is_err()
        );
        let store = JournalStore::new(&active);
        let journal = store.load().unwrap();
        assert_eq!(journal.phase, Phase::Activated);
        assert!(journal.flags.no_commit);
        assert_eq!(journal.source.as_ref(), Some(&baseline.source));
        fs::write(&file, "changed").unwrap();
        assert!(git::preflight_resume(&fake, root, &journal).is_err());
        fs::write(&file, "working").unwrap();
        git::git_text(&fake, root, ["add", "flake.nix"]).unwrap();
        assert!(git::preflight_resume(&fake, root, &journal).is_err());
        fs::write(&file, "staged").unwrap();
        git::git_text(&fake, root, ["add", "flake.nix"]).unwrap();
        fs::write(&file, "working").unwrap();
        let recovered = git::preflight_resume(&fake, root, &journal).unwrap();
        let message = resume(&fake, &store, &recovered, &paths).unwrap();
        assert!(message.contains("Automatic commit skipped"));
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), new);
        let after = git::safety_snapshot(&fake, root).unwrap();
        assert_eq!(after.head, baseline.head);
        assert_eq!(after.index_hash, baseline.index_hash);
        assert_eq!(after.source.digest, baseline.source.digest);
        assert_eq!(fs::read(root.join("flake.lock")).unwrap(), fake.candidate);
        assert_eq!(
            git::git_text(&fake, root, ["show", ":flake.nix"]).unwrap(),
            "staged"
        );
        assert_eq!(fs::read(file).unwrap(), b"working");
        assert_eq!(
            fake.calls
                .borrow()
                .iter()
                .filter(|c| c.program == "sudo")
                .count(),
            1
        );
        assert!(!fake.calls.borrow().iter().any(|c| c.program == "git"
            && matches!(c.args[0].to_str(), Some("commit" | "push" | "ls-remote"))));
    }

    #[test]
    fn user_managed_lock_activates_without_refresh_or_replacement() {
        let (repo, state_dir, _system, _, state, _, _, fake, paths, _, new, original) =
            setup(false);
        let root = repo.path();
        let lock = root.join("flake.lock");
        fs::write(&lock, &fake.candidate).unwrap();
        git::git_text(&fake, root, ["add", "flake.lock"]).unwrap();
        // Working bytes equal HEAD, but the index holds a distinct lock.
        fs::write(&lock, original).unwrap();
        let identity = FileIdentity::from(&fs::metadata(&lock).unwrap());
        let baseline = git::safety_snapshot(&fake, root).unwrap();
        assert!(baseline.source.lock_dirty);
        fake.calls.borrow_mut().clear();
        let source = nix::materialize_working(&fake, root, &baseline).unwrap();
        let candidate = nix::resolve(&fake, source, &[]).unwrap();
        let cli = Cli::try_parse_from(["nixos-update"]).unwrap();
        let active = state_dir.path().join("active");
        run_update(
            &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active,
        )
        .unwrap();
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), new);
        assert_eq!(git::safety_snapshot(&fake, root).unwrap(), baseline);
        assert_eq!(FileIdentity::from(&fs::metadata(&lock).unwrap()), identity);
        assert!(
            !fake
                .calls
                .borrow()
                .iter()
                .any(|c| c.program == "nix" && c.args[0] == "flake")
        );
    }

    #[test]
    fn dirty_failures_preserve_configuration_and_index() {
        for fail_build in [true, false] {
            let (repo, state_dir, _system, _, state, _, _, fake, paths, _, _, original) =
                setup(fail_build);
            let root = repo.path();
            fs::write(root.join("flake.nix"), "local").unwrap();
            git::git_text(&fake, root, ["add", "flake.nix"]).unwrap();
            let baseline = git::safety_snapshot(&fake, root).unwrap();
            let source = nix::materialize_working(&fake, root, &baseline).unwrap();
            let candidate = nix::resolve(&fake, source, &[]).unwrap();
            fake.fail_activation.set(true);
            let cli = Cli::try_parse_from(["nixos-update"]).unwrap();
            let active = state_dir.path().join("active");
            let err = run_update(
                &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active,
            )
            .unwrap_err();
            assert_eq!(err.exit_code(), if fail_build { 5 } else { 6 });
            let after = git::safety_snapshot(&fake, root).unwrap();
            assert_eq!(after.index_hash, baseline.index_hash);
            assert_eq!(after.head, baseline.head);
            assert_eq!(after.source.digest, baseline.source.digest);
            if fail_build {
                assert_eq!(after, baseline);
                assert!(!active.exists());
            } else {
                let store = JournalStore::new(&active);
                assert_eq!(fs::read(store.original_lock_path()).unwrap(), original);
                assert_eq!(fs::read(root.join("flake.lock")).unwrap(), fake.candidate);
                assert!(store.load().unwrap().flags.no_commit);
                assert!(resume(&fake, &store, &state, &paths).is_err());
            }
        }
    }

    #[test]
    fn configuration_only_resumes_verified_activation_and_preserves_existing_commit() {
        let (repo, state_dir, _system, _, state, _, _, mut fake, paths, _, new, original) =
            setup(false);
        let remote = tempfile::tempdir().unwrap();
        let state = configure_publish_upstream(&state, remote.path());
        let baseline = git::safety_snapshot(&SystemRunner, &state.root).unwrap();
        let lock = repo.path().join("flake.lock");
        let identity = FileIdentity::from(&fs::metadata(&lock).unwrap());
        fake.candidate = original;
        let candidate = nix::resolve(
            &fake,
            nix::materialize(&fake, &state.root, &state.head).unwrap(),
            &[],
        )
        .unwrap();
        let cli = Cli::try_parse_from(["nixos-update", "--push"]).unwrap();
        let active = state_dir.path().join("active");
        crate::transaction::fail_next_write_of(Phase::Completed);
        assert!(
            run_update(
                &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active
            )
            .is_err()
        );
        let store = JournalStore::new(&active);
        let journal = store.load().unwrap();
        assert_eq!(journal.phase, Phase::Activated);
        assert!(journal.configuration_only() && journal.exchange.is_none());
        let recovered = git::preflight_resume(&fake, &state.root, &journal).unwrap();
        resume(&fake, &store, &recovered, &paths).unwrap();
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), new);
        assert_eq!(git::safety_snapshot(&fake, &state.root).unwrap(), baseline);
        assert_eq!(FileIdentity::from(&fs::metadata(lock).unwrap()), identity);
        assert!(!store.exists());
        assert_eq!(
            fake.calls
                .borrow()
                .iter()
                .filter(|s| s.program == "sudo")
                .count(),
            1
        );
        assert!(
            !fake.calls.borrow().iter().any(|s| s.program == "git"
                && s.args.first().is_some_and(|a| a == "commit" || a == "push"))
        );
        fake.calls.borrow_mut().clear();
        assert!(
            run_update(
                &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active
            )
            .unwrap()
            .contains("already deployed")
        );
        assert!(
            !fake
                .calls
                .borrow()
                .iter()
                .any(|s| s.program == "sudo" || s.program == "nix" && s.args[0] == "build")
        );
        assert!(!store.exists());
    }

    #[test]
    fn lock_only_commits_without_building_a_derivation_or_switching() {
        let (_repo, state_dir, _system, _, state, baseline, candidate, mut fake, paths, old, _, _) =
            setup(false);
        fake.closure = old.clone();
        let cli = Cli::try_parse_from(["nixos-update"]).unwrap();
        let active = state_dir.path().join("active");
        run_update(
            &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active,
        )
        .unwrap();
        assert!(fake.calls.borrow().iter().all(|s| s.program != "sudo"
            && (s.program != "nix"
                || s.args[0] != "build"
                || s.args.last().unwrap() == old.as_os_str())));
        assert_eq!(
            fs::read(state.root.join("flake.lock")).unwrap(),
            candidate.lock()
        );
        assert_eq!(
            git::git_text(&fake, &state.root, ["rev-parse", "HEAD^"]).unwrap(),
            state.head
        );
    }

    #[test]
    fn default_update_commits_locally_without_an_upstream() {
        let (repo, state_dir, _system, _, _, _, candidate, fake, paths, _, new, _) = setup(false);
        let cli = Cli::try_parse_from(["nixos-update", "--host", "host"]).unwrap();
        let (state, baseline) = preflight(&SystemRunner, repo.path(), true, cli.pushes()).unwrap();
        let active = state_dir.path().join("active");
        let message = run_update(
            &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active,
        )
        .unwrap();
        assert!(message.contains("committed locally"));
        assert!(message.contains("not pushed"));
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), new);
        assert_ne!(
            git::git_text(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap(),
            state.head
        );
        let calls = fake.calls.borrow();
        let nix_sources: Vec<_> = calls
            .iter()
            .filter(|call| call.program == "nix")
            .map(|call| call.cwd.as_ref().unwrap())
            .collect();
        assert_eq!(nix_sources.len(), 3);
        assert!(nix_sources.iter().all(|source| *source == nix_sources[0]));
        assert_ne!(nix_sources[0], &state.root);
        assert!(!calls.iter().any(|call| {
            call.args
                .iter()
                .any(|arg| arg == "push" || arg == "ls-remote")
        }));
        assert!(!JournalStore::new(active).exists());
    }

    #[test]
    fn missing_system_identity_fails_preflight_before_build_or_journal() {
        let (
            repo,
            state_dir,
            _system,
            cli,
            state,
            baseline,
            candidate,
            fake,
            paths,
            _,
            _,
            original,
        ) = setup(false);
        fs::remove_file(&paths.system_profile).unwrap();
        let active = state_dir.path().join("active");
        let error = run_update(
            &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active,
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), 3, "{error}");
        assert!(error.to_string().contains("system identity is incomplete"));
        assert!(!active.exists());
        assert_eq!(fs::read(repo.path().join("flake.lock")).unwrap(), original);
        assert!(fake.calls.borrow().iter().all(|call| call.program != "sudo"
            && call.args.first().is_none_or(|argument| argument != "build")));
    }

    #[test]
    fn checkout_without_write_permission_fails_preflight() {
        if unsafe { libc::geteuid() } == 0 {
            // Root can modify directories without a write mode bit.
            return;
        }
        let (
            repo,
            state_dir,
            _system,
            cli,
            state,
            baseline,
            candidate,
            fake,
            paths,
            _,
            _,
            original,
        ) = setup(false);
        let permissions = fs::metadata(repo.path()).unwrap().permissions();
        fs::set_permissions(repo.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let active = state_dir.path().join("active");
        let result = run_update(
            &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active,
        );
        fs::set_permissions(repo.path(), permissions).unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.exit_code(), 3, "{error}");
        assert!(error.to_string().contains("cannot write to"));
        assert!(!active.exists());
        assert_eq!(fs::read(repo.path().join("flake.lock")).unwrap(), original);
        assert!(fake.calls.borrow().iter().all(|call| call.program != "sudo"
            && call.args.first().is_none_or(|argument| argument != "build")));
    }

    #[test]
    fn build_failure_leaves_original_lock_without_activation() {
        let (
            repo,
            state_dir,
            _system,
            cli,
            state,
            baseline,
            candidate,
            fake,
            paths,
            original_closure,
            _new_closure,
            original_lock,
        ) = setup(true);
        let error = run_update(
            &fake,
            &cli,
            &state,
            &baseline,
            &candidate,
            "host",
            &paths,
            &state_dir.path().join("active"),
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), 5);
        assert_eq!(
            fs::read(repo.path().join("flake.lock")).unwrap(),
            original_lock
        );
        assert_eq!(
            fs::canonicalize(&paths.current_system).unwrap(),
            original_closure
        );
        assert!(
            !fake
                .calls
                .borrow()
                .iter()
                .any(|call| call.program == "sudo")
        );
        assert!(!JournalStore::new(state_dir.path().join("active")).exists());
    }

    #[test]
    fn interrupted_exchange_preserves_the_candidate_and_stops() {
        let (repo, state_dir, _system, _, state, _, _, fake, paths, old, _, original) =
            setup(false);
        let store = JournalStore::new(state_dir.path().join("active"));
        let mut journal = store
            .create(
                JournalStart {
                    checkout_staging: false,
                    source: git::safety_snapshot(&SystemRunner, &state.root)
                        .unwrap()
                        .source,
                    operation: Operation::ActivateLocal,
                    repository: state.root.clone(),
                    original_head: state.head.clone(),
                    host: "host".into(),
                    branch: state.branch.clone(),
                    upstream: state.upstream.clone(),
                    original_system: checked_system(&paths).unwrap(),
                    original_index: Some(
                        git::safety_snapshot(&SystemRunner, &state.root)
                            .unwrap()
                            .index_hash,
                    ),
                    repository_id: Some(directory_identity(state.root.join(".git")).unwrap()),
                    original_lock_id: Some(FileIdentity::from(
                        &fs::metadata(state.root.join("flake.lock")).unwrap(),
                    )),
                    flags: RequestedFlags {
                        inputs: Vec::new(),
                        build_only: false,
                        no_commit: true,
                        no_push: true,
                    },
                },
                &original,
                &fake.candidate,
            )
            .unwrap();
        store.transition(&mut journal, Phase::BuildStarted).unwrap();
        journal.built_closure = Some(fake.closure.clone());
        store.transition(&mut journal, Phase::Built).unwrap();
        let original_id = journal.original_lock_id.clone().unwrap();
        let mut candidate_id = original_id.clone();
        candidate_id.inode += 1;
        journal.exchange = Some(LockExchange {
            original: original_id,
            candidate: candidate_id,
        });
        store
            .transition(&mut journal, Phase::LockInstallStarted)
            .unwrap();
        fs::write(repo.path().join("flake.lock"), &fake.candidate).unwrap();
        store
            .transition(&mut journal, Phase::RecoveryRequired)
            .unwrap();

        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        let error = resume(&fake, &store, &resume_state, &paths).unwrap_err();
        assert!(error.to_string().contains("lock write was interrupted"));
        assert_eq!(
            fs::read(repo.path().join("flake.lock")).unwrap(),
            fake.candidate
        );
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), old);
        assert!(store.exists());
        assert!(
            !fake
                .calls
                .borrow()
                .iter()
                .any(|call| call.program == "sudo"),
            "pre-activation recovery must never invoke activation"
        );
    }

    #[test]
    fn shared_git_directory_blocks_update_and_resume() {
        let (_repo, state_dir, _system, _, state, baseline, candidate, _, paths, _, _, original) =
            setup(false);
        let store = JournalStore::new(state_dir.path().join("active"));
        let git_dir = state.root.join(".git");
        let journal = store
            .create(
                JournalStart {
                    checkout_staging: false,
                    source: git::safety_snapshot(&SystemRunner, &state.root)
                        .unwrap()
                        .source,
                    operation: Operation::ActivateLocal,
                    repository: state.root.clone(),
                    original_head: state.head.clone(),
                    host: "host".into(),
                    branch: state.branch.clone(),
                    upstream: None,
                    original_system: checked_system(&paths).unwrap(),
                    original_index: Some(baseline.index_hash.clone()),
                    repository_id: Some(directory_identity(&git_dir).unwrap()),
                    original_lock_id: Some(FileIdentity::from(
                        &fs::metadata(state.root.join("flake.lock")).unwrap(),
                    )),
                    flags: RequestedFlags {
                        inputs: vec![],
                        build_only: false,
                        no_commit: true,
                        no_push: true,
                    },
                },
                &original,
                candidate.lock(),
            )
            .unwrap();

        // Share refs and objects while retaining a real checkout-local .git
        // directory with its own HEAD and index.
        let common = state_dir.path().join("common.git");
        fs::rename(&git_dir, &common).unwrap();
        fs::create_dir(&git_dir).unwrap();
        for name in ["HEAD", "index"] {
            fs::copy(common.join(name), git_dir.join(name)).unwrap();
        }
        fs::write(git_dir.join("commondir"), format!("{}\n", common.display())).unwrap();
        assert_eq!(
            git::git_text(&SystemRunner, &state.root, ["status", "--porcelain"]).unwrap(),
            ""
        );

        for result in [
            preflight(&SystemRunner, &state.root, true, false).map(|(state, _)| state),
            git::preflight_resume(&SystemRunner, &state.root, &journal),
        ] {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("unsupported Git layout")
            );
        }
        assert!(
            git::revalidate(
                &SystemRunner,
                &state.root,
                &baseline,
                &baseline.original_lock_hash,
                false,
            )
            .is_err()
        );
        assert_eq!(store.load().unwrap(), journal);
        assert_eq!(fs::read(state.root.join("flake.lock")).unwrap(), original);
    }

    #[test]
    fn resume_clears_prepared_transaction_without_touching_live_lock() {
        let (repo, state_dir, _system, _, state, _, _, fake, paths, old, _, original) =
            setup(false);
        let store = JournalStore::new(state_dir.path().join("active"));
        store
            .create(
                JournalStart {
                    checkout_staging: false,
                    source: git::safety_snapshot(&SystemRunner, &state.root)
                        .unwrap()
                        .source,
                    operation: Operation::ActivateLocal,
                    repository: state.root.clone(),
                    original_head: state.head.clone(),
                    host: "host".into(),
                    branch: state.branch.clone(),
                    upstream: state.upstream.clone(),
                    original_system: checked_system(&paths).unwrap(),
                    original_index: Some(
                        git::safety_snapshot(&SystemRunner, &state.root)
                            .unwrap()
                            .index_hash,
                    ),
                    repository_id: Some(directory_identity(state.root.join(".git")).unwrap()),
                    original_lock_id: Some(FileIdentity::from(
                        &fs::metadata(state.root.join("flake.lock")).unwrap(),
                    )),
                    flags: RequestedFlags {
                        inputs: Vec::new(),
                        build_only: false,
                        no_commit: true,
                        no_push: true,
                    },
                },
                &original,
                &fake.candidate,
            )
            .unwrap();

        let journal = store.load().unwrap();
        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        let message = resume(&fake, &store, &resume_state, &paths).unwrap();

        assert!(message.contains("original flake.lock is intact"));
        assert_eq!(fs::read(repo.path().join("flake.lock")).unwrap(), original);
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), old);
        assert!(!store.exists());
        assert!(
            !fake
                .calls
                .borrow()
                .iter()
                .any(|call| call.program == "sudo"),
            "prepared recovery must never invoke activation"
        );
    }

    #[test]
    fn interrupted_exchange_before_write_stops_with_original_intact() {
        let (repo, state_dir, _system, _, state, _, _, fake, paths, old, _, original) =
            setup(false);
        let store = JournalStore::new(state_dir.path().join("active"));
        let mut journal = store
            .create(
                JournalStart {
                    checkout_staging: false,
                    source: git::safety_snapshot(&SystemRunner, &state.root)
                        .unwrap()
                        .source,
                    operation: Operation::ActivateLocal,
                    repository: state.root.clone(),
                    original_head: state.head.clone(),
                    host: "host".into(),
                    branch: state.branch.clone(),
                    upstream: state.upstream.clone(),
                    original_system: checked_system(&paths).unwrap(),
                    original_index: Some(
                        git::safety_snapshot(&SystemRunner, &state.root)
                            .unwrap()
                            .index_hash,
                    ),
                    repository_id: Some(directory_identity(state.root.join(".git")).unwrap()),
                    original_lock_id: Some(FileIdentity::from(
                        &fs::metadata(state.root.join("flake.lock")).unwrap(),
                    )),
                    flags: RequestedFlags {
                        inputs: Vec::new(),
                        build_only: false,
                        no_commit: true,
                        no_push: true,
                    },
                },
                &original,
                &fake.candidate,
            )
            .unwrap();
        store.transition(&mut journal, Phase::BuildStarted).unwrap();
        journal.built_closure = Some(fake.closure.clone());
        store.transition(&mut journal, Phase::Built).unwrap();
        let original_id = journal.original_lock_id.clone().unwrap();
        let mut candidate_id = original_id.clone();
        candidate_id.inode += 1;
        journal.exchange = Some(LockExchange {
            original: original_id,
            candidate: candidate_id,
        });
        store
            .transition(&mut journal, Phase::LockInstallStarted)
            .unwrap();

        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        let error = resume(&fake, &store, &resume_state, &paths).unwrap_err();
        assert!(error.to_string().contains("lock write was interrupted"));
        assert_eq!(fs::read(repo.path().join("flake.lock")).unwrap(), original);
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), old);
        assert!(store.exists());
        assert!(
            !fake
                .calls
                .borrow()
                .iter()
                .any(|call| call.program == "sudo"),
            "lock-install recovery must never invoke activation"
        );
    }

    #[test]
    fn activation_failure_retains_recovery_journal_and_does_not_commit() {
        let (repo, state_dir, _system, _, state, baseline, candidate, fake, paths, old, _, _) =
            setup(false);
        fake.fail_activation.set(true);
        let cli = Cli::try_parse_from([
            "nixos-update",
            "--flake",
            repo.path().to_str().unwrap(),
            "--host",
            "host",
            "--no-push",
        ])
        .unwrap();
        assert!(
            run_update(
                &fake,
                &cli,
                &state,
                &baseline,
                &candidate,
                "host",
                &paths,
                &state_dir.path().join("active")
            )
            .is_err()
        );
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), old);
        let journal = JournalStore::new(state_dir.path().join("active"))
            .load()
            .unwrap();
        assert_eq!(journal.phase, Phase::RecoveryRequired);
        assert_eq!(journal.recovery_from, Some(Phase::ActivationStarted));
        assert_eq!(
            git::git_text(&SystemRunner, &state.root, ["rev-parse", "HEAD"]).unwrap(),
            state.head
        );
        let store = JournalStore::new(state_dir.path().join("active"));
        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        let activation_calls = fake
            .calls
            .borrow()
            .iter()
            .filter(|call| call.program == "sudo")
            .count();
        assert!(resume(&fake, &store, &resume_state, &paths).is_err());
        assert_eq!(
            fake.calls
                .borrow()
                .iter()
                .filter(|call| call.program == "sudo")
                .count(),
            activation_calls,
            "ambiguous activation recovery must not repeat switch"
        );
    }

    #[test]
    fn resume_refuses_failed_activation_with_matching_links() {
        let (repo, state_dir, _system, cli, state, baseline, candidate, fake, paths, _, new, _) =
            setup(false);
        fake.fail_activation.set(true);
        fake.activation_then_fail.set(true);
        assert!(
            run_update(
                &fake,
                &cli,
                &state,
                &baseline,
                &candidate,
                "host",
                &paths,
                &state_dir.path().join("active")
            )
            .is_err()
        );
        let store = JournalStore::new(state_dir.path().join("active"));
        let journal = store.load().unwrap();
        assert_eq!(journal.recovery_from, Some(Phase::ActivationStarted));
        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        let error = resume(&fake, &store, &resume_state, &paths).unwrap_err();
        assert!(error.to_string().contains("switch outcome is unverified"));
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), new);
        assert_eq!(
            git::git_text(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap(),
            state.head
        );
        assert!(store.exists());
    }

    #[test]
    fn resume_preserves_written_commit_without_repeating_hooks_or_pushing() {
        let (repo, state_dir, _system, _, _state, _baseline, candidate, fake, paths, _, new, _) =
            setup(false);
        let remote_dir = tempfile::tempdir().unwrap();
        let bare = remote_dir.path().join("origin.git");
        let git_cmd = |cwd: &Path, args: &[&str]| {
            let output = crate::command::test_git_command()
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git_cmd(remote_dir.path(), &["init", "--bare", "-q", "origin.git"]);
        git_cmd(
            repo.path(),
            &["remote", "add", "team/origin", bare.to_str().unwrap()],
        );
        git_cmd(repo.path(), &["push", "-u", "team/origin", "main"]);
        let (state, baseline) = preflight(&SystemRunner, repo.path(), true, true).unwrap();
        fake.fail_commit.set(true);
        fake.commit_then_fail.set(true);
        let cli = Cli::try_parse_from([
            "nixos-update",
            "--flake",
            repo.path().to_str().unwrap(),
            "--host",
            "host",
            "--push",
        ])
        .unwrap();
        assert!(
            run_update(
                &fake,
                &cli,
                &state,
                &baseline,
                &candidate,
                "host",
                &paths,
                &state_dir.path().join("active")
            )
            .is_err()
        );
        let store = JournalStore::new(state_dir.path().join("active"));
        let journal = store.load().unwrap();
        assert_eq!(journal.recovery_from, Some(Phase::CommitStarted));
        assert!(journal.commit.is_none());
        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        let error = resume(&fake, &store, &resume_state, &paths).unwrap_err();
        assert!(error.to_string().contains("hook outcome is unverified"));
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), new);
        assert_ne!(
            git::git_text(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap(),
            state.head
        );
        let remote_lock = crate::command::test_git_command()
            .args([
                "--git-dir",
                bare.to_str().unwrap(),
                "show",
                "main:flake.lock",
            ])
            .output()
            .unwrap();
        assert!(remote_lock.status.success());
        assert_eq!(
            remote_lock.stdout,
            fs::read(store.original_lock_path()).unwrap()
        );
        let commit_calls = fake
            .calls
            .borrow()
            .iter()
            .filter(|call| {
                call.program == "git" && call.args.first().is_some_and(|arg| arg == "commit")
            })
            .count();
        assert_eq!(commit_calls, 1, "resume must not rerun commit hooks");
        assert!(store.exists());
    }

    #[test]
    fn commit_failure_keeps_activated_system_and_candidate_journal() {
        let (repo, state_dir, _system, _, state, baseline, candidate, fake, paths, _, new, _) =
            setup(false);
        fake.fail_commit.set(true);
        let cli = Cli::try_parse_from([
            "nixos-update",
            "--flake",
            repo.path().to_str().unwrap(),
            "--host",
            "host",
            "--no-push",
        ])
        .unwrap();
        assert!(
            run_update(
                &fake,
                &cli,
                &state,
                &baseline,
                &candidate,
                "host",
                &paths,
                &state_dir.path().join("active")
            )
            .is_err()
        );
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), new);
        assert_eq!(
            fs::read(repo.path().join("flake.lock")).unwrap(),
            candidate.lock()
        );
        let journal = JournalStore::new(state_dir.path().join("active"))
            .load()
            .unwrap();
        assert_eq!(journal.phase, Phase::RecoveryRequired);
        assert_eq!(journal.recovery_from, Some(Phase::CommitStarted));
        assert_eq!(
            git::git_text(&SystemRunner, &state.root, ["rev-parse", "HEAD"]).unwrap(),
            state.head
        );
        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        assert!(
            resume(
                &fake,
                &JournalStore::new(state_dir.path().join("active")),
                &resume_state,
                &paths
            )
            .is_err()
        );
        let commit_calls = fake
            .calls
            .borrow()
            .iter()
            .filter(|call| {
                call.program == "git" && call.args.first().is_some_and(|arg| arg == "commit")
            })
            .count();
        assert_eq!(
            commit_calls, 1,
            "resume must not rerun possibly executed hooks"
        );
    }

    #[test]
    fn full_update_commits_only_lock_and_pushes_verified_tip() {
        let (
            repo,
            state_dir,
            _system,
            _old_cli,
            _state,
            _baseline,
            candidate,
            fake,
            paths,
            _old_closure,
            _new_closure,
            _,
        ) = setup(false);
        let remote_dir = tempfile::tempdir().unwrap();
        let receiver = remote_dir.path().join("origin.git ");
        let sibling = remote_dir.path().join("origin.git");
        let git = |cwd: &Path, args: &[&str]| {
            let output = crate::command::test_git_command()
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(
            remote_dir.path(),
            &["init", "-b", "work", "-q", "origin.git "],
        );
        git(remote_dir.path(), &["init", "--bare", "-q", "origin.git"]);
        git(
            repo.path(),
            &["push", "-q", sibling.to_str().unwrap(), "main"],
        );
        git(
            repo.path(),
            &["remote", "add", "team/origin", sibling.to_str().unwrap()],
        );
        let push_url = "https://push.example.invalid/config";
        git(
            repo.path(),
            &[
                "config",
                &format!("url.{}.insteadOf", receiver.display()),
                push_url,
            ],
        );
        git(
            repo.path(),
            &["remote", "set-url", "--push", "team/origin", push_url],
        );
        git(repo.path(), &["push", "-u", "team/origin", "main:deployed"]);
        git(repo.path(), &["tag", "main"]);
        git(
            repo.path(),
            &["config", "branch.heads/main.remote", "wrong-remote"],
        );
        // An explicit immutable refspec must win over configured force and tag settings.
        git(
            repo.path(),
            &[
                "config",
                "remote.team/origin.push",
                "+refs/heads/*:refs/heads/*",
            ],
        );
        git(repo.path(), &["config", "push.followTags", "true"]);
        git(repo.path(), &["tag", "-am", "local tag", "local-only"]);

        let (state, baseline) = preflight(&SystemRunner, repo.path(), true, true).unwrap();
        let cli = Cli::try_parse_from([
            "nixos-update",
            "--flake",
            repo.path().to_str().unwrap(),
            "--host",
            "host",
            "--push",
        ])
        .unwrap();
        let result = run_update(
            &fake,
            &cli,
            &state,
            &baseline,
            &candidate,
            "host",
            &paths,
            &state_dir.path().join("active"),
        )
        .unwrap();
        assert!(result.contains("pushed to"));
        let committed_paths = crate::command::test_git_command()
            .args(["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"])
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(committed_paths.stdout).unwrap().trim(),
            "flake.lock"
        );
        let remote_lock = crate::command::test_git_command()
            .args([
                "-C",
                receiver.to_str().unwrap(),
                "show",
                "deployed:flake.lock",
            ])
            .output()
            .unwrap();
        assert!(remote_lock.status.success());
        assert_eq!(
            git::git_text(
                &SystemRunner,
                &receiver,
                ["for-each-ref", "--format=%(refname)"]
            )
            .unwrap(),
            "refs/heads/deployed"
        );
        assert_eq!(
            remote_lock.stdout,
            fs::read(repo.path().join("flake.lock")).unwrap()
        );
        assert_eq!(
            git::remote_tip(
                &SystemRunner,
                repo.path(),
                sibling.to_str().unwrap(),
                "main"
            )
            .unwrap()
            .as_deref(),
            Some(baseline.head.as_str())
        );
        assert!(!JournalStore::new(state_dir.path().join("active")).exists());
    }

    #[test]
    fn rejected_push_retries_from_start_without_repeating_activation_or_commit() {
        let (
            repo,
            state_dir,
            _system,
            _old_cli,
            _old_state,
            _old_baseline,
            candidate,
            fake,
            paths,
            _old_closure,
            _new_closure,
            _,
        ) = setup(false);
        let remote_dir = tempfile::tempdir().unwrap();
        let bare = remote_dir.path().join("origin.git");
        let git_cmd = |cwd: &Path, args: &[&str]| {
            let output = crate::command::test_git_command()
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git_cmd(remote_dir.path(), &["init", "--bare", "-q", "origin.git"]);
        git_cmd(
            repo.path(),
            &["remote", "add", "team/origin", bare.to_str().unwrap()],
        );
        git_cmd(repo.path(), &["push", "-u", "team/origin", "main"]);
        let (state, baseline) = preflight(&SystemRunner, repo.path(), true, true).unwrap();
        let cli = Cli::try_parse_from([
            "nixos-update",
            "--flake",
            repo.path().to_str().unwrap(),
            "--host",
            "host",
            "--push",
        ])
        .unwrap();
        let receive_hook = bare.join("hooks/pre-receive");
        fs::write(&receive_hook, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&receive_hook, fs::Permissions::from_mode(0o700)).unwrap();
        let error = run_update(
            &fake,
            &cli,
            &state,
            &baseline,
            &candidate,
            "host",
            &paths,
            &state_dir.path().join("active"),
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), 8, "{error}");
        assert!(error.to_string().contains("Git rejected the push"));
        let store = JournalStore::new(state_dir.path().join("active"));
        let journal = store.load().unwrap();
        assert_eq!(journal.phase, Phase::RecoveryRequired);
        assert_eq!(journal.recovery_from, Some(Phase::PushStarted));
        let commit = journal.commit.clone().unwrap();
        assert_eq!(
            journal.activated_system.as_ref(),
            Some(&checked_system(&paths).unwrap())
        );
        fs::remove_file(receive_hook).unwrap();
        let resumed_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        resume(&fake, &store, &resumed_state, &paths).unwrap();
        assert_eq!(
            git::remote_tip(&SystemRunner, repo.path(), bare.to_str().unwrap(), "main")
                .unwrap()
                .as_deref(),
            Some(commit.as_str())
        );
        let current_head =
            git::git_text(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap();
        assert_eq!(current_head, commit);
        let nix_builds = fake
            .calls
            .borrow()
            .iter()
            .filter(|call| call.program == "nix" && call.args.first().is_some_and(|a| a == "build"))
            .count();
        let commits = fake
            .calls
            .borrow()
            .iter()
            .filter(|call| {
                call.program == "git" && call.args.first().is_some_and(|a| a == "commit")
            })
            .count();
        assert_eq!(nix_builds, 1);
        assert_eq!(commits, 1);
        assert!(!store.exists());
    }
    #[test]
    fn changed_generation_before_switch_leaves_host_and_git_untouched() {
        let (
            repo,
            state_dir,
            _system,
            cli,
            state,
            baseline,
            candidate,
            fake,
            paths,
            old,
            _,
            original,
        ) = setup(false);
        let newer = old.parent().unwrap().join("newer-system");
        create_closure(&newer);
        for target in [&paths.current_system, &paths.system_profile] {
            fs::remove_file(target).unwrap();
            symlink(&newer, target).unwrap();
        }
        let seed = JournalStore::new(state_dir.path().join("active"));
        let mut old_system = checked_system(&paths).unwrap();
        old_system.current_system = Some(old.display().to_string());
        old_system.system_profile = old_system.current_system.clone();
        old_system.current_closure = Some(old.clone());
        old_system.profile_closure = Some(old);
        let mut journal = seed
            .create(
                JournalStart {
                    checkout_staging: false,
                    source: git::safety_snapshot(&SystemRunner, &state.root)
                        .unwrap()
                        .source,
                    operation: Operation::ActivateLocal,
                    repository: state.root.clone(),
                    original_head: state.head.clone(),
                    host: "host".into(),
                    branch: state.branch.clone(),
                    upstream: None,
                    original_system: old_system,
                    original_index: Some(baseline.index_hash),
                    repository_id: Some(directory_identity(state.root.join(".git")).unwrap()),
                    original_lock_id: Some(FileIdentity::from(
                        &fs::metadata(state.root.join("flake.lock")).unwrap(),
                    )),
                    flags: RequestedFlags {
                        inputs: vec![],
                        build_only: false,
                        no_commit: cli.no_commit,
                        no_push: true,
                    },
                },
                &original,
                candidate.lock(),
            )
            .unwrap();
        seed.transition(&mut journal, Phase::BuildStarted).unwrap();
        journal.built_closure = Some(fake.closure.clone());
        symlink(&fake.closure, &seed.directory().join("built-system")).unwrap();
        seed.transition(&mut journal, Phase::Built).unwrap();
        let error = resume(&fake, &seed, &state, &paths).unwrap_err();
        assert!(error.to_string().contains("system identity changed"));
        assert_eq!(fs::read(repo.path().join("flake.lock")).unwrap(), original);
        assert_eq!(fs::canonicalize(paths.current_system).unwrap(), newer);
        assert!(
            !fake
                .calls
                .borrow()
                .iter()
                .any(|call| call.program == "sudo")
        );
    }

    #[test]
    fn lock_metadata_policy_requires_successful_attribute_inspection() {
        assert!(check_lock_attributes(Ok(0)).is_ok());
        assert_eq!(
            check_lock_attributes(Ok(1)).unwrap_err().to_string(),
            "flake.lock has extended attributes or an ACL"
        );
        for errno in [libc::EOPNOTSUPP, libc::EACCES] {
            let error =
                check_lock_attributes(Err(io::Error::from_raw_os_error(errno))).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("could not inspect flake.lock extended attributes")
            );
        }
    }

    #[test]
    fn lock_inspection_rejects_extended_attributes_and_preserves_bytes() {
        use std::os::fd::AsRawFd;

        let directory = lock_fixture_directory();
        let lock = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        fs::write(lock.path(), b"original lock").unwrap();
        if let Err(error) = list_lock_attributes(lock.as_file()) {
            assert_eq!(error.raw_os_error(), Some(libc::EOPNOTSUPP));
            let error = LockInspector::Native.open(lock.path()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("could not inspect flake.lock extended attributes")
            );
            assert_eq!(fs::read(lock.path()).unwrap(), b"original lock");
            return;
        }
        assert!(LockInspector::Native.open(lock.path()).is_ok());
        let attribute = b"fixture metadata";
        let result = unsafe {
            libc::fsetxattr(
                lock.as_file().as_raw_fd(),
                c"user.nixos-update-fixture".as_ptr(),
                attribute.as_ptr().cast(),
                attribute.len(),
                0,
            )
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EOPNOTSUPP) {
                eprintln!("fixture filesystem does not support user extended attributes");
                return;
            }
            panic!("could not set the fixture extended attribute: {error}");
        }
        let error = LockInspector::Native.open(lock.path()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "flake.lock has extended attributes or an ACL"
        );
        assert_eq!(fs::read(lock.path()).unwrap(), b"original lock");
    }

    #[test]
    fn lock_exchange_rejects_third_version_and_keeps_both_files() {
        let repo = lock_fixture_directory();
        let state = lock_fixture_directory();
        let live = repo.path().join("flake.lock");
        let staged = state.path().join("displaced.lock");
        fs::write(&live, b"original").unwrap();
        fs::write(&staged, b"candidate").unwrap();
        let exchange = LockExchange {
            original: FileIdentity::from(&fs::metadata(&live).unwrap()),
            candidate: FileIdentity::from(&fs::metadata(&staged).unwrap()),
        };
        fs::write(&live, b"outside editor").unwrap();
        assert!(
            ExchangePaths::in_state(repo.path(), state.path(), LockInspector::Fixture)
                .unwrap()
                .exchange(&exchange, &hash(b"original"), &hash(b"candidate"))
                .is_err()
        );
        assert_eq!(fs::read(&live).unwrap(), b"outside editor");
        assert_eq!(fs::read(&staged).unwrap(), b"candidate");

        // Interleave the editor after observation and before the actual exchange.
        crate::transaction::rename_with_flags(&staged, &live, libc::RENAME_EXCHANGE).unwrap();
        assert!(
            ExchangePaths::in_state(repo.path(), state.path(), LockInspector::Fixture)
                .unwrap()
                .verify(&exchange, &hash(b"original"), &hash(b"candidate"))
                .is_err()
        );
        assert_eq!(fs::read(&staged).unwrap(), b"outside editor");
        assert_eq!(fs::read(&live).unwrap(), b"candidate");
    }
    #[test]
    fn resume_after_verified_switch_commits_and_completes_in_one_invocation() {
        let (repo, state_dir, _system, _, state, baseline, _, fake, paths, _, _, original) =
            setup(false);
        let store = JournalStore::new(state_dir.path().join("active"));
        let mut journal = store
            .create(
                JournalStart {
                    checkout_staging: false,
                    source: git::safety_snapshot(&SystemRunner, &state.root)
                        .unwrap()
                        .source,
                    operation: Operation::ActivateLocal,
                    repository: state.root.clone(),
                    original_head: state.head.clone(),
                    host: "host".into(),
                    branch: state.branch.clone(),
                    upstream: None,
                    original_system: checked_system(&paths).unwrap(),
                    original_index: Some(baseline.index_hash),
                    repository_id: Some(directory_identity(state.root.join(".git")).unwrap()),
                    original_lock_id: Some(FileIdentity::from(
                        &fs::metadata(state.root.join("flake.lock")).unwrap(),
                    )),
                    flags: RequestedFlags {
                        inputs: vec![],
                        build_only: false,
                        no_commit: false,
                        no_push: true,
                    },
                },
                &original,
                &fake.candidate,
            )
            .unwrap();
        store.transition(&mut journal, Phase::BuildStarted).unwrap();
        journal.built_closure = Some(fake.closure.clone());
        symlink(&fake.closure, &store.directory().join("built-system")).unwrap();
        store.transition(&mut journal, Phase::Built).unwrap();
        let mut tx = Transaction {
            runner: &fake,
            store: &store,
            state: &state,
            paths: Some(&paths),
            lock_inspector: paths.lock_inspector,
            journal,
        };
        tx.install().unwrap();
        tx.activate().unwrap();
        assert_eq!(store.load().unwrap().phase, Phase::Activated);
        let completed = resume(&fake, &store, &state, &paths).unwrap();
        assert!(completed.contains("committed locally"));
        assert!(!store.exists());
        assert_eq!(
            fs::read(repo.path().join("flake.lock")).unwrap(),
            fake.candidate
        );
        assert_eq!(
            fake.calls
                .borrow()
                .iter()
                .filter(|call| call.program == "sudo")
                .count(),
            1
        );
    }
    #[test]
    fn zero_switch_exit_with_partial_activation_requires_manual_recovery() {
        let (repo, state_dir, _system, cli, state, baseline, candidate, fake, paths, old, new, _) =
            setup(false);
        fake.partial_activation.set(true);
        let active = state_dir.path().join("active");
        let error = run_update(
            &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active,
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), 6);
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), old);
        assert_eq!(fs::canonicalize(&paths.system_profile).unwrap(), new);
        let store = JournalStore::new(active);
        let journal = store.load().unwrap();
        assert_eq!(journal.recovery_from, Some(Phase::ActivationStarted));
        assert_eq!(journal.switch_exit, Some(0));
        assert!(journal.activated_system.is_none());
        assert_eq!(
            resume(&fake, &store, &state, &paths)
                .unwrap_err()
                .exit_code(),
            9
        );
        assert_eq!(
            git::git_text(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap(),
            state.head
        );
    }

    #[test]
    fn resume_after_manual_push_and_remote_outage() {
        let (repo, state_dir, _system, _, initial, baseline, candidate, fake, paths, _, _, _) =
            setup(false);
        let receiver = tempfile::tempdir().unwrap();
        let remote = receiver.path().join("private-endpoint");
        fs::create_dir(&remote).unwrap();
        let state = configure_publish_upstream(&initial, &remote);
        let cli = Cli::try_parse_from(["nixos-update", "--host", "host", "--push"]).unwrap();
        let store = JournalStore::new(state_dir.path().join("active"));
        crate::transaction::fail_next_write_of(Phase::PushStarted);
        run_update(
            &fake,
            &cli,
            &state,
            &baseline,
            &candidate,
            "host",
            &paths,
            store.directory(),
        )
        .unwrap_err();
        let journal = store.load().unwrap();
        assert_eq!(journal.phase, Phase::Committed);
        let commit = journal.commit.as_deref().unwrap();
        git::git_text(
            &SystemRunner,
            repo.path(),
            ["push", "origin", &format!("{commit}:refs/heads/main")],
        )
        .unwrap();

        let offline = receiver.path().join("offline");
        fs::rename(&remote, &offline).unwrap();
        fake.calls.borrow_mut().clear();
        let state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        let error = resume(&fake, &store, &state, &paths)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("git ls-remote failed with exit status 128"),
            "{error}"
        );
        assert!(
            error.contains("does not appear to be a git repository"),
            "{error}"
        );
        assert!(!error.contains("private-endpoint"), "{error}");
        assert_eq!(store.load().unwrap(), journal);
        fs::rename(offline, remote).unwrap();
        resume(&fake, &store, &state, &paths).unwrap();
        assert!(!store.exists());
        let retired = JournalStore::new(
            state_dir
                .path()
                .join(format!("retired-{}", journal.transaction_id)),
        )
        .load()
        .unwrap();
        assert_eq!(retired.phase, Phase::Completed);
        assert_eq!(retired.push_receipt, journal.commit);
        assert!(
            !fake.calls.borrow().iter().any(|call| call.program == "sudo"
                || (call.program == "nix" && call.args[0] == "build")
                || (call.program == "git" && (call.args[0] == "push" || call.args[0] == "commit")))
        );
    }

    #[test]
    fn lost_push_result_after_delivery_is_uncertain_and_never_replayed() {
        for descendants in [false, true] {
            let (repo, state_dir, _system, _, _, _, candidate, fake, paths, _, _, _) = setup(false);
            let receiver = tempfile::tempdir().unwrap();
            let git = |cwd: &Path, args: &[&str]| {
                let result = crate::command::test_git_command()
                    .args(args)
                    .current_dir(cwd)
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stderr)
                );
            };
            git(receiver.path(), &["init", "--bare", "-q"]);
            git(
                repo.path(),
                &["remote", "add", "origin", receiver.path().to_str().unwrap()],
            );
            git(repo.path(), &["push", "-qu", "-u", "origin", "main"]);
            let (state, baseline) = preflight(&SystemRunner, repo.path(), true, true).unwrap();
            let cli = Cli::try_parse_from(["nixos-update", "--host", "host", "--push"]).unwrap();
            fake.lose_push_result.set(true);
            fake.push_leaves_descendants.set(descendants);
            let active = state_dir.path().join("active");
            let error = run_update(
                &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active,
            )
            .unwrap_err();
            assert_eq!(error.exit_code(), 8);
            assert!(
                error.to_string().contains("push outcome uncertain"),
                "{error}"
            );
            let store = JournalStore::new(active);
            let journal = store.load().unwrap();
            let delivered = git::remote_tip(
                &SystemRunner,
                repo.path(),
                receiver.path().to_str().unwrap(),
                "main",
            )
            .unwrap();
            assert_eq!(delivered, journal.commit);
            let resumed = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
            let result = resume(&fake, &store, &resumed, &paths);
            if descendants {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("child ownership is unknown")
                );
                assert_eq!(store.load().unwrap(), journal);
            } else {
                result.unwrap();
                assert!(!store.exists());
            }
            assert_eq!(
                fake.calls
                    .borrow()
                    .iter()
                    .filter(|call| call.args.first().is_some_and(|arg| arg == "push"))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn real_commit_failures_and_hook_edits_keep_the_journal_and_live_data() {
        for scenario in [
            "failing-hook",
            "mutating-hook",
            "signing-failure",
            "identity-failure",
        ] {
            let (repo, state_dir, _system, _, state, baseline, candidate, fake, paths, _, new, _) =
                setup(false);
            let hook = |name, script| {
                let path = repo.path().join(".git/hooks").join(name);
                fs::write(&path, script).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            };
            match scenario {
                "failing-hook" => hook("pre-commit", "#!/bin/sh\nexit 1\n"),
                "mutating-hook" => {
                    hook("post-commit", "#!/bin/sh\nprintf 'hook edit' > flake.nix\n")
                }
                "signing-failure" => {
                    for (key, value) in [
                        ("commit.gpgsign", "true"),
                        ("gpg.program", "/nonexistent-nixos-update-gpg"),
                    ] {
                        git::git_text(&SystemRunner, repo.path(), ["config", key, value]).unwrap();
                    }
                }
                "identity-failure" => {
                    git::git_text(
                        &SystemRunner,
                        repo.path(),
                        ["config", "user.useConfigOnly", "true"],
                    )
                    .unwrap();
                    git::git_text(
                        &SystemRunner,
                        repo.path(),
                        ["config", "--unset", "user.email"],
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }
            let cli = Cli::try_parse_from(["nixos-update", "--host", "host", "--no-push"]).unwrap();
            let active = state_dir.path().join("active");
            let error = run_update(
                &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active,
            )
            .unwrap_err();
            assert_eq!(
                error.exit_code(),
                if scenario == "mutating-hook" { 9 } else { 7 }
            );
            assert_eq!(fs::canonicalize(paths.current_system.clone()).unwrap(), new);
            assert_eq!(
                fs::read(repo.path().join("flake.lock")).unwrap(),
                fake.candidate
            );
            let store = JournalStore::new(active);
            let journal = store.load().unwrap();
            assert_eq!(
                journal.recovery_from.unwrap_or(journal.phase),
                Phase::CommitStarted
            );
            if scenario == "mutating-hook" {
                assert_eq!(
                    fs::read(repo.path().join("flake.nix")).unwrap(),
                    b"hook edit"
                );
            } else {
                assert_eq!(
                    git::git_text(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap(),
                    state.head
                );
            }
        }
    }
    #[test]
    fn surviving_build_descendants_keep_the_active_journal() {
        let (
            repo,
            state_dir,
            _system,
            cli,
            state,
            baseline,
            candidate,
            fake,
            paths,
            _,
            _,
            original,
        ) = setup(false);
        fake.build_leaves_descendants.set(true);
        let active = state_dir.path().join("active");
        let error = run_update(
            &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active,
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), 5);
        let store = JournalStore::new(active);
        let journal = store.load().unwrap();
        assert_eq!(journal.recovery_from, Some(Phase::BuildStarted));
        assert_eq!(fs::read(repo.path().join("flake.lock")).unwrap(), original);
        assert!(
            resume(&fake, &store, &state, &paths)
                .unwrap_err()
                .to_string()
                .contains("build child ownership is unknown")
        );
        assert!(
            !fake
                .calls
                .borrow()
                .iter()
                .any(|call| call.program == "sudo")
        );
    }
    #[test]
    fn durable_live_phase_boundaries_resume_only_with_sufficient_evidence() {
        for (failed_receipt, saved_phase, effects_before, completes) in [
            (Phase::LockInstallStarted, Phase::Built, [0, 0, 0], true),
            (
                Phase::LockInstalled,
                Phase::LockInstallStarted,
                [0, 0, 0],
                true,
            ),
            (
                Phase::ActivationStarted,
                Phase::LockInstalled,
                [0, 0, 0],
                true,
            ),
            (Phase::Activated, Phase::ActivationStarted, [1, 0, 0], false),
            (Phase::CommitStarted, Phase::Activated, [1, 0, 0], true),
            (Phase::Committed, Phase::CommitStarted, [1, 1, 0], false),
            (Phase::PushStarted, Phase::Committed, [1, 1, 0], true),
            (Phase::Pushed, Phase::PushStarted, [1, 1, 1], true),
            (Phase::Completed, Phase::Pushed, [1, 1, 1], true),
        ] {
            let (repo, state_dir, _system, _, _, _, candidate, fake, paths, old, new, original) =
                setup(false);
            let remote = tempfile::tempdir().unwrap();
            let remote_path = remote.path().to_str().unwrap();
            git::git_text(&SystemRunner, remote.path(), ["init", "--bare", "-q"]).unwrap();
            git::git_text(
                &SystemRunner,
                repo.path(),
                ["remote", "add", "origin", remote_path],
            )
            .unwrap();
            git::git_text(
                &SystemRunner,
                repo.path(),
                ["push", "-qu", "-u", "origin", "main"],
            )
            .unwrap();
            let (state, baseline) = preflight(&SystemRunner, repo.path(), true, true).unwrap();
            let cli = Cli::try_parse_from(["nixos-update", "--host", "host", "--push"]).unwrap();
            let store = JournalStore::new(state_dir.path().join("active"));
            let live = repo.path().join("flake.lock");
            let displaced = store.directory().join("displaced.lock");
            let original_id = FileIdentity::from(&fs::metadata(&live).unwrap());
            let effects = || {
                let mut counts = [0; 4];
                for call in fake.calls.borrow().iter() {
                    match (
                        call.program.to_str(),
                        call.args.first().and_then(|arg| arg.to_str()),
                    ) {
                        (Some("nix"), Some("build")) => counts[0] += 1,
                        (Some("sudo"), _) => counts[1] += 1,
                        (Some("git"), Some("commit")) => counts[2] += 1,
                        (Some("git"), Some("push")) => counts[3] += 1,
                        _ => {}
                    }
                }
                counts
            };
            crate::transaction::fail_next_write_of(failed_receipt);
            let error = run_update(
                &fake,
                &cli,
                &state,
                &baseline,
                &candidate,
                "host",
                &paths,
                store.directory(),
            )
            .unwrap_err();
            assert!(
                matches!(error, WorkflowError::Journal(_)),
                "{failed_receipt:?}: {error}"
            );
            assert!(error.to_string().contains("injected journal write failure"));
            let journal = store.load().unwrap();
            assert_eq!(saved_phase, journal.phase);
            assert_eq!(
                effects(),
                [1, effects_before[0], effects_before[1], effects_before[2]]
            );
            if saved_phase == Phase::Built {
                assert_eq!(fs::read(&live).unwrap(), original);
                assert_eq!(fs::read(&displaced).unwrap(), fake.candidate);
            } else {
                assert_eq!(fs::read(&live).unwrap(), fake.candidate);
                assert_eq!(fs::read(&displaced).unwrap(), original);
            }
            let candidate_id = FileIdentity::from(
                &fs::metadata(if saved_phase == Phase::Built {
                    &displaced
                } else {
                    &live
                })
                .unwrap(),
            );
            let expected_system = if effects_before[0] == 0 { &old } else { &new };
            for link in [&paths.current_system, &paths.system_profile] {
                assert_eq!(&fs::canonicalize(link).unwrap(), expected_system);
            }
            let head_before =
                git::git_text(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap();
            let tip_before =
                git::remote_tip(&SystemRunner, repo.path(), remote_path, "main").unwrap();
            assert_eq!(
                tip_before.as_deref(),
                Some(if effects_before[2] == 0 {
                    state.head.as_str()
                } else {
                    head_before.as_str()
                })
            );

            let state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
            if saved_phase == Phase::Committed {
                git::git_text(
                    &SystemRunner,
                    repo.path(),
                    [
                        "config",
                        "remote.origin.pushurl",
                        "ssh://other.invalid/repository",
                    ],
                )
                .unwrap();
                let error = resume(&fake, &store, &state, &paths).unwrap_err();
                assert!(error.to_string().contains("push URL changed"));
                assert_eq!(effects(), [1, 1, 1, 0]);
                git::git_text(
                    &SystemRunner,
                    repo.path(),
                    ["config", "--unset", "remote.origin.pushurl"],
                )
                .unwrap();
            }
            let result = resume(&fake, &store, &state, &paths);
            if !completes {
                assert_eq!(result.unwrap_err().exit_code(), 9);
                assert_eq!(
                    effects(),
                    [1, effects_before[0], effects_before[1], effects_before[2]]
                );
                assert_eq!(store.load().unwrap(), journal);
                assert_eq!(fs::read(&live).unwrap(), fake.candidate);
                assert_eq!(
                    git::git_text(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap(),
                    head_before
                );
                assert_eq!(
                    git::remote_tip(&SystemRunner, repo.path(), remote_path, "main").unwrap(),
                    tip_before
                );
                continue;
            }

            assert!(result.unwrap().contains("pushed to"));
            assert_eq!(effects(), [1, 1, 1, 1], "{saved_phase:?}");
            assert_eq!(fs::read(&live).unwrap(), fake.candidate);
            assert_eq!(
                FileIdentity::from(&fs::metadata(&live).unwrap()),
                candidate_id
            );
            for link in [&paths.current_system, &paths.system_profile] {
                assert_eq!(fs::canonicalize(link).unwrap(), new);
            }
            let head = git::git_text(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap();
            assert_eq!(
                git::git_text(
                    &SystemRunner,
                    repo.path(),
                    ["rev-list", "--parents", "-n1", &head]
                )
                .unwrap(),
                format!("{head} {}", journal.original_head)
            );
            assert!(
                git::git_text(&SystemRunner, repo.path(), ["status", "--porcelain"])
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                git::remote_tip(&SystemRunner, repo.path(), remote_path, "main")
                    .unwrap()
                    .as_deref(),
                Some(head.as_str())
            );
            let pushed_lock = crate::command::test_git_command()
                .current_dir(remote.path())
                .args(["show", "refs/heads/main:flake.lock"])
                .output()
                .unwrap();
            assert!(pushed_lock.status.success());
            assert_eq!(pushed_lock.stdout, fake.candidate);
            assert!(!store.exists());
            let retired = JournalStore::new(
                state_dir
                    .path()
                    .join(format!("retired-{}", journal.transaction_id)),
            );
            let completed = retired.load().unwrap();
            assert_eq!(completed.phase, Phase::Completed);
            assert_eq!(completed.commit.as_deref(), Some(head.as_str()));
            assert_eq!(
                fs::read(retired.directory().join("displaced.lock")).unwrap(),
                original
            );
            assert_eq!(
                FileIdentity::from(
                    &fs::metadata(retired.directory().join("displaced.lock")).unwrap()
                ),
                original_id
            );
            assert!(!retired.directory().join("built-system").is_symlink());
        }
    }
}
