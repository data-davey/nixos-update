use std::{
    ffi::CString,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

use thiserror::Error;

use crate::{
    cli::Cli,
    command::{CommandRunner, CommandSpec, UncertainCommand, describe_outcome},
    git::{self, GitState, RevalidationError, SafetySnapshot},
    nix::{self, BuildError, Candidate},
    transaction::{
        FileIdentity, Journal, JournalError, JournalStart, JournalStore, LockExchange, Phase,
        RequestedFlags, SystemSnapshot, hash, rename_with_flags,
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
            _ => 9,
        }
    }
}

struct Transaction<'a, R> {
    runner: &'a R,
    store: &'a JournalStore,
    state: &'a GitState,
    paths: &'a SystemPaths,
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
    let live = git_state.root.join("flake.lock");
    let (live_file, original_lock) = system_paths
        .lock_inspector
        .open(&live)
        .map_err(WorkflowError::Preflight)?;
    let lock_metadata = live_file.metadata().map_err(WorkflowError::Preflight)?;
    if hash(&original_lock) != baseline.original_lock_hash {
        return Err(WorkflowError::Recovery(
            "live flake.lock changed during preparation".into(),
        ));
    }
    let original_system = checked_system(system_paths).map_err(WorkflowError::Preflight)?;
    if original_system.current_closure != original_system.profile_closure {
        return Err(WorkflowError::Preflight(io::Error::other(
            "current-system and system-profile disagree before update",
        )));
    }
    activation_command(runner, system_paths).map_err(WorkflowError::Preflight)?;
    check_install_filesystem(
        &git_state.root,
        transaction_directory,
        &lock_metadata,
        !cli.no_commit,
    )
    .map_err(WorkflowError::Preflight)?;
    let store = JournalStore::new(transaction_directory);
    let candidate_lock = fs::read(&candidate.path)?;
    let journal = store.create(
        JournalStart {
            repository: git_state.root.clone(),
            original_head: git_state.head.clone(),
            host: host.to_owned(),
            branch: git_state.branch.clone(),
            upstream: git_state.upstream.clone(),
            upstream_remote: git_state.upstream_remote.clone(),
            upstream_branch: git_state.upstream_branch.clone(),
            upstream_url: git_state.upstream_url.clone(),
            original_system,
            original_index: Some(baseline.index_hash.clone()),
            repository_id: Some(endpoint_identity(git_state.root.join(".git"))?),
            original_lock_id: Some(FileIdentity::from(&lock_metadata)),
            endpoint_id: git_state
                .upstream_url
                .as_deref()
                .map(endpoint_identity)
                .transpose()?,
            flags: RequestedFlags {
                inputs: cli.inputs.clone(),
                build_only: false,
                no_commit: cli.no_commit,
                no_push: !cli.pushes(),
            },
        },
        &original_lock,
        &candidate_lock,
    )?;
    let mut tx = Transaction {
        runner,
        store: &store,
        state: git_state,
        paths: system_paths,
        journal,
    };
    tx.transition(Phase::BuildStarted)?;
    let root = store.directory().join("built-system");
    let build = nix::build_candidate(
        runner,
        &git_state.root,
        &baseline.head,
        host,
        store.candidate_lock_path(),
        Some(&root),
    );
    let closure = match build.and_then(|closure| {
        validate_closure(runner, system_paths, &closure, &root)?;
        Ok(closure)
    }) {
        Ok(closure) => closure,
        Err(error @ BuildError::UncertainExecution(_)) => {
            return Err(tx.fail(WorkflowError::Build(error)));
        }
        Err(error) => {
            return match tx.abort() {
                Ok(_) => Err(error.into()),
                Err(secondary) => Err(WorkflowError::Build(BuildError::Spawn(format!(
                    "{error}; journal retained: {secondary}"
                )))),
            };
        }
    };
    tx.check_original(false)?;
    tx.check_system(false)?;
    println!("Build: verified {}", closure.display());
    tx.journal.built_closure = Some(closure);
    tx.transition(Phase::Built)?;
    tx.install()?;
    tx.activate()?;
    tx.finish_activated(
        &candidate
            .changes
            .iter()
            .map(|change| change.summary())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn check_install_filesystem(
    checkout: &Path,
    transaction_directory: &Path,
    lock: &Metadata,
    commit: bool,
) -> io::Result<()> {
    let state = transaction_directory
        .parent()
        .ok_or_else(|| io::Error::other("missing state parent"))?;
    if fs::metadata(state)?.dev() != lock.dev() || fs::metadata(checkout)?.dev() != lock.dev() {
        return Err(io::Error::other(
            "private state and checkout must be on the same filesystem",
        ));
    }
    check_directory_writable(checkout)?;
    if commit {
        check_directory_writable(&checkout.join(".git"))?;
    }

    // Check exchange support in private state without touching the checkout.
    // Installation still verifies the actual exchange across both directories.
    let first = tempfile::NamedTempFile::new_in(state)?;
    let second = tempfile::NamedTempFile::new_in(state)?;
    rename_with_flags(first.path(), second.path(), libc::RENAME_EXCHANGE).map_err(|error| {
        io::Error::other(format!(
            "private state does not support lock exchange: {error}"
        ))
    })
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
    let journal = store.load()?;
    if journal.repository != state.root {
        return Err(WorkflowError::Recovery(
            "journal belongs to a different repository".into(),
        ));
    }
    let phase = journal.recovery_from.unwrap_or(journal.phase);
    let mut tx = Transaction {
        runner,
        store,
        state,
        paths,
        journal,
    };
    match phase {
        Phase::ActivationStarted => return Err(tx.manual("switch outcome is unverified; inspect NixOS generations and services before choosing a manual recovery")),
        Phase::CommitStarted => return Err(tx.manual("commit or hook outcome is unverified; inspect immutable commits, the index and live edits")),
        Phase::RestoreStarted => return Err(tx.manual("lock restoration was interrupted; preserve and compare the live lock and both retained names")),
        Phase::PushStarted if !tx.journal.push_process_quiescent => return Err(tx.manual("push process quiescence was not recorded; verify the sender and any local receive hooks have stopped before manual reconciliation")),
        Phase::BuildStarted => return Err(tx.manual("interrupted build child ownership is unknown; verify quiescence and archive manually")),
        Phase::RecoveryRequired => return Err(tx.manual("no interrupted phase is recorded")),
        _ => {}
    }
    if tx.journal.phase == Phase::RecoveryRequired {
        tx.store.resume_phase(&mut tx.journal)?;
    }
    match phase {
        Phase::Prepared => tx.abort(),
        Phase::Built => {
            tx.install()?;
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
        Phase::Committed | Phase::PushStarted | Phase::Pushed => tx.finish_committed(),
        Phase::Completed | Phase::Aborted => {
            tx.store.remove_completed(&tx.journal)?;
            Ok("Retired the terminal transaction.".into())
        }
        _ => unreachable!("manual phases were handled above"),
    }
}

impl<R: CommandRunner> Transaction<'_, R> {
    fn transition(&mut self, phase: Phase) -> Result<(), WorkflowError> {
        self.store.transition(&mut self.journal, phase)?;
        Ok(())
    }

    fn manual(&self, reason: &str) -> WorkflowError {
        let targets = read_system(self.paths);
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
        if let Some(expected) = &self.journal.repository_id {
            if endpoint_identity(self.state.root.join(".git"))? != *expected {
                return Err(self.manual("repository directory identity changed"));
            }
        }
        Ok(())
    }

    fn check_original(&self, installed: bool) -> Result<(), WorkflowError> {
        self.check_repository_identity()?;
        if !installed {
            let (file, bytes) = self
                .paths
                .lock_inspector
                .open(&self.state.root.join("flake.lock"))?;
            if hash(&bytes) != self.journal.original_lock_hash
                || self.journal.original_lock_id.as_ref().is_some_and(|id| {
                    file.metadata()
                        .ok()
                        .map(|metadata| FileIdentity::from(&metadata))
                        .as_ref()
                        != Some(id)
                })
            {
                return Err(self.manual("original lock identity, metadata or bytes changed"));
            }
        }
        let actual =
            git::safety_snapshot(self.runner, &self.state.root).map_err(RevalidationError::from)?;
        let index = self
            .journal
            .original_index
            .as_deref()
            .unwrap_or(&actual.index_hash);
        let expected_hash = if installed {
            &self.journal.candidate_lock_hash
        } else {
            &self.journal.original_lock_hash
        };
        let expected = SafetySnapshot {
            head: self.journal.original_head.clone(),
            branch: self.journal.branch.clone(),
            index_hash: index.to_owned(),
            original_lock_hash: self.journal.original_lock_hash.clone(),
        };
        if self.journal.original_index.is_none() && self.journal.phase != Phase::Prepared {
            return Err(self.manual("journal lacks original index evidence"));
        }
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
        let (file, bytes) = self
            .paths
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
        let expected = if activated {
            self.journal
                .activated_system
                .as_ref()
                .ok_or_else(|| self.manual("durable switch evidence is missing"))?
        } else {
            &self.journal.original_system
        };
        if &checked_system(self.paths)? != expected {
            return Err(self.manual("system identity changed since the transaction observation"));
        }
        Ok(())
    }

    fn abort(&mut self) -> Result<String, WorkflowError> {
        self.check_original(false)?;
        self.check_system(false)?;
        self.transition(Phase::Aborted)?;
        self.store.remove_completed(&self.journal)?;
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
            self.paths,
            closure,
            &self.store.directory().join("built-system"),
        )?;
        Ok(closure.clone())
    }

    fn install(&mut self) -> Result<(), WorkflowError> {
        activation_command(self.runner, self.paths)?;
        self.verify_closure()?;
        self.check_original(false)?;
        self.check_system(false)?;
        if !self.journal.flags.no_push {
            let (endpoint, branch) = self.endpoint()?;
            if git::remote_tip(self.runner, &self.state.root, &endpoint, &branch)
                .map_err(|_| self.manual("could not read the bound upstream"))?
                .as_deref()
                != Some(&self.journal.original_head)
            {
                return Err(self.manual("upstream advanced before lock installation"));
            }
        }
        let live = self.state.root.join("flake.lock");
        let staged = self.store.directory().join("displaced.lock");
        let (original, bytes) = self.paths.lock_inspector.open(&live)?;
        let metadata = original.metadata()?;
        if hash(&bytes) != self.journal.original_lock_hash {
            return Err(self.manual("live lock changed before staging"));
        }
        let candidate = fs::read(self.store.candidate_lock_path())?;
        if hash(&candidate) != self.journal.candidate_lock_hash {
            return Err(self.manual("candidate backup hash mismatch"));
        }
        let file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)
        {
            Ok(mut file) => {
                file.write_all(&candidate)?;
                file.set_permissions(fs::Permissions::from_mode(metadata.mode() & 0o777))?;
                file
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let (file, bytes) = self.paths.lock_inspector.open(&staged).map_err(|_| {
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
        file.sync_all()?;
        if !same_permissions(&metadata, &file.metadata()?) {
            return Err(self.manual("candidate owner, group or mode cannot be preserved"));
        }
        let exchange = LockExchange {
            original: FileIdentity::from(&metadata),
            candidate: FileIdentity::from(&file.metadata()?),
        };
        self.journal.exchange = Some(exchange.clone());
        self.transition(Phase::LockInstallStarted)?;
        self.check_original(false)?;
        self.check_system(false)?;
        preserve_exchange(
            self.paths.lock_inspector,
            &live,
            &staged,
            &exchange,
            &self.journal.original_lock_hash,
            &self.journal.candidate_lock_hash,
        )
        .map_err(|error| {
            self.manual(&format!("lock installation could not be verified: {error}"))
        })?;
        self.check_original(true)?;
        self.transition(Phase::LockInstalled)
    }

    fn reconcile_install(&mut self) -> Result<(), WorkflowError> {
        let exchange =
            self.journal.exchange.as_ref().ok_or_else(|| {
                self.manual("lock write was interrupted without exchange evidence")
            })?;
        let live = self.state.root.join("flake.lock");
        let staged = self.store.directory().join("displaced.lock");
        let paths = ExchangePaths::open(self.paths.lock_inspector, &live, &staged)?;
        paths.verify(exchange, &self.journal.original_lock_hash, &self.journal.candidate_lock_hash)
            .map_err(|_| self.manual("lock write was interrupted; preserve and compare the live lock and both retained names"))?;
        self.check_original(true)?;
        self.check_system(false)?;
        self.verify_closure()?;
        self.transition(Phase::LockInstalled)
    }

    fn activate(&mut self) -> Result<(), WorkflowError> {
        let closure = self.verify_closure()?;
        let switch = activation_command(self.runner, self.paths)?.args([closure.as_os_str()]);
        self.check_original(true)?;
        self.check_system(false)?;
        self.transition(Phase::ActivationStarted)?;
        self.check_original(true)?;
        self.check_system(false)?;
        let output = self.runner.run_interactive(&switch);
        let observed = read_system(self.paths);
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
        println!("Activation: verified {}", closure.display());
        Ok(())
    }

    fn finish_activated(&mut self, summary: &str) -> Result<String, WorkflowError> {
        self.check_original(true)?;
        self.check_system(true)?;
        if self.journal.flags.no_commit {
            return self.complete("Activated; flake.lock is intentionally uncommitted. Git does not represent the activated configuration.".into());
        }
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
                "git commit outcome {}; {}",
                describe_outcome(&outcome),
                self.manual("inspect commit and hook effects before retrying manually")
            ))));
        }
        let commit = self.git_text(["rev-parse", "HEAD"])?;
        self.check_commit(&commit)?;
        self.journal.commit = Some(commit);
        self.transition(Phase::Committed)?;
        self.finish_committed()
    }

    fn check_commit(&self, commit: &str) -> Result<(), WorkflowError> {
        self.check_repository_identity()?;
        self.check_system(true)?;
        self.check_live_candidate()?;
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
        let snapshot =
            git::safety_snapshot(self.runner, &self.state.root).map_err(RevalidationError::from)?;
        if snapshot.head != commit || snapshot.branch != self.journal.branch {
            return Err(self.manual("branch or HEAD changed"));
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

    fn finish_committed(&mut self) -> Result<String, WorkflowError> {
        let commit = self
            .journal
            .commit
            .clone()
            .ok_or_else(|| self.manual("missing verified local commit"))?;
        self.check_commit(&commit)?;
        if self.journal.flags.no_push {
            return self.complete(format!(
                "Activated and committed locally as {commit}; not pushed."
            ));
        }
        let (endpoint, branch) = self.endpoint()?;
        let tip = git::remote_tip(self.runner, &self.state.root, &endpoint, &branch)
            .map_err(|_| self.manual("upstream could not be verified"))?;
        if tip.as_deref() != Some(&commit) {
            if tip.as_deref() != Some(&self.journal.original_head)
                || self.journal.phase == Phase::Pushed
                || (self.journal.phase == Phase::PushStarted && !self.journal.push_retryable)
            {
                return Err(
                    self.manual("upstream moved, disappeared, or prior push work is unverified")
                );
            }
            self.check_commit(&commit)?;
            if self.endpoint()? != (endpoint.clone(), branch.clone()) {
                return Err(self.manual("push destination changed at dispatch"));
            }
            let push_source = nix::materialize(self.runner, &self.state.root, &commit)?;
            let push = CommandSpec::new("git")
                .args([
                    "push",
                    "--porcelain",
                    "--no-follow-tags",
                    "--recurse-submodules=no",
                    "--",
                    &endpoint,
                ])
                .args([format!("{commit}:refs/heads/{branch}")])
                .cwd(push_source.path().join("source"))
                .isolated_git();
            self.check_commit(&commit)?;
            if self.endpoint()? != (endpoint.clone(), branch.clone()) {
                return Err(self.manual("push destination changed during preparation"));
            }
            if git::remote_tip(self.runner, &self.state.root, &endpoint, &branch)
                .map_err(|_| {
                    self.manual("could not recheck the upstream immediately before dispatch")
                })?
                .as_deref()
                != Some(&self.journal.original_head)
            {
                return Err(self.manual("upstream changed at push dispatch"));
            }
            // An interrupted updater cannot prove the local receive process
            // stopped. Persist the blocker before handing control to Git.
            self.journal.push_process_quiescent = false;
            self.journal.push_retryable = false;
            if self.journal.phase == Phase::Committed {
                self.transition(Phase::PushStarted)?;
            } else {
                self.store.save(&self.journal)?;
            }
            let result = self.runner.run_interactive(&push);
            self.journal.push_process_quiescent =
                !result.as_ref().is_err_and(UncertainCommand::from_error);
            if !result.as_ref().is_ok_and(|out| out.code == Some(0)) {
                // A protocol-level rejection from the local receiver establishes an observed outcome.
                self.journal.push_retryable = result.as_ref().is_ok_and(|out| {
                    out.code == Some(1)
                        && String::from_utf8_lossy(&out.stdout).lines().any(|line| {
                            line.starts_with("!\t") && line.contains("[remote rejected]")
                        })
                });
                let guidance = match (
                    self.journal.push_process_quiescent,
                    self.journal.push_retryable,
                ) {
                    (false, _) => {
                        "verify the sender and any local receive hooks have stopped before manual reconciliation"
                    }
                    (true, true) => {
                        "inspect the bound upstream; --resume can verify an already-delivered commit or retry after you resolve the rejection if the upstream is still at the original commit"
                    }
                    (true, false) => {
                        "inspect the bound upstream; use --resume only if it already points to the transaction commit, otherwise reconcile the push manually"
                    }
                };
                return Err(self.fail(WorkflowError::Push(format!(
                    "local push outcome {}; commit {commit} retained. {}",
                    describe_outcome(&result),
                    self.manual(guidance)
                ))));
            }
            self.store.save(&self.journal)?;
        }
        self.check_commit(&commit)?;
        let (endpoint, branch) = self.endpoint()?;
        if git::remote_tip(self.runner, &self.state.root, &endpoint, &branch)
            .map_err(|_| self.manual("push could not be verified"))?
            .as_deref()
            != Some(&commit)
        {
            return Err(self.manual("remote branch does not point to the transaction commit"));
        }
        if self.journal.phase == Phase::Committed {
            self.journal.push_process_quiescent = true;
            self.transition(Phase::PushStarted)?;
        }
        if self.journal.phase == Phase::PushStarted {
            self.transition(Phase::Pushed)?;
        }
        self.complete(format!(
            "Activated, committed {commit}, and verified push to {endpoint:?} refs/heads/{branch}."
        ))
    }

    fn endpoint(&self) -> Result<(String, String), WorkflowError> {
        let remote = self
            .journal
            .upstream_remote
            .as_deref()
            .ok_or_else(|| self.manual("missing recorded remote"))?;
        let branch = self
            .journal
            .upstream_branch
            .as_deref()
            .ok_or_else(|| self.manual("missing recorded branch"))?;
        let local = self
            .journal
            .branch
            .as_deref()
            .ok_or_else(|| self.manual("missing local branch"))?;
        let config = |name| {
            git::upstream_config_value(
                self.runner,
                &self.state.root,
                &format!("branch.{local}.{name}"),
            )
            .map_err(|_| self.manual("configured upstream cannot be verified"))
        };
        if config("remote")? != remote || config("merge")? != format!("refs/heads/{branch}") {
            return Err(self.manual("configured upstream changed"));
        }
        let actual = git::push_endpoint(self.runner, &self.state.root, remote)
            .map_err(|_| self.manual("effective push endpoint is unsupported or changed"))?;
        if Some(actual.as_str()) != self.journal.upstream_url.as_deref()
            || Some(endpoint_identity(&actual)?) != self.journal.endpoint_id
        {
            return Err(self.manual("effective push endpoint changed"));
        }
        Ok((actual, branch.to_owned()))
    }

    fn complete(&mut self, message: String) -> Result<String, WorkflowError> {
        self.transition(Phase::Completed)?;
        self.store.remove_completed(&self.journal)?;
        Ok(message)
    }

    fn fail(&mut self, primary: WorkflowError) -> WorkflowError {
        self.journal.failure_summary = Some(primary.to_string());
        if let Err(error) = self.transition(Phase::RecoveryRequired) {
            return match primary {
                WorkflowError::Activation(message) => {
                    WorkflowError::Activation(format!("{message}; journal update failed: {error}"))
                }
                WorkflowError::Commit(message) => {
                    WorkflowError::Commit(format!("{message}; journal update failed: {error}"))
                }
                WorkflowError::Push(message) => {
                    WorkflowError::Push(format!("{message}; journal update failed: {error}"))
                }
                other => other,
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
            Err(self.manual(&format!(
                "git {} failed with {}",
                args[0],
                result.termination()
            )))
        }
    }

    fn git_text<const N: usize>(&self, args: [&str; N]) -> Result<String, WorkflowError> {
        Ok(String::from_utf8_lossy(&self.git_bytes(args)?)
            .trim()
            .to_owned())
    }
}

pub fn recovery_summary(store: &JournalStore, journal: &Journal, paths: &SystemPaths) -> String {
    let now = read_system(paths);
    format!(
        "Transaction {} ({:?}) for {:?} host {}. Journal {}. Commit {:?}. Original {}, candidate {}. current-system={:?} (recorded {:?}), system-profile={:?} (recorded {:?}). Preserve all files and see README.md manual recovery.",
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
    )
}

fn read_system(paths: &SystemPaths) -> SystemSnapshot {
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
    if !nix::is_system_closure(closure) || fs::canonicalize(root).ok().as_deref() != Some(closure) {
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
    let result = runner
        .run(
            &CommandSpec::new("nix")
                .args(["path-info", "--store", "daemon"])
                .args([closure.as_os_str()]),
        )
        .map_err(BuildError::from_runner)?;
    if result.code != Some(0)
        || String::from_utf8_lossy(&result.stdout).trim() != closure.to_string_lossy()
    {
        return Err(BuildError::InvalidOutput);
    }
    Ok(())
}

fn endpoint_identity(endpoint: impl AsRef<Path>) -> io::Result<FileIdentity> {
    let metadata = fs::symlink_metadata(endpoint)?;
    if !metadata.is_dir() {
        return Err(io::Error::other("bound endpoint is no longer a directory"));
    }
    Ok(FileIdentity::from(&metadata))
}

struct ExchangePaths {
    inspector: LockInspector,
    live: File,
    staged: File,
}

impl ExchangePaths {
    fn open(inspector: LockInspector, live: &Path, staged: &Path) -> io::Result<Self> {
        let open_parent = |path: &Path| {
            File::options()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(
                    path.parent()
                        .ok_or_else(|| io::Error::other("missing exchange parent"))?,
                )
        };
        Ok(Self {
            inspector,
            live: open_parent(live)?,
            staged: open_parent(staged)?,
        })
    }

    fn verify(
        &self,
        exchange: &LockExchange,
        original_hash: &str,
        candidate_hash: &str,
    ) -> io::Result<()> {
        let (displaced, displaced_bytes) =
            self.inspector.open_at(&self.staged, c"displaced.lock")?;
        let (installed, installed_bytes) = self.inspector.open_at(&self.live, c"flake.lock")?;
        if FileIdentity::from(&displaced.metadata()?) != exchange.original
            || hash(&displaced_bytes) != original_hash
            || FileIdentity::from(&installed.metadata()?) != exchange.candidate
            || hash(&installed_bytes) != candidate_hash
        {
            return Err(io::Error::other(
                "competing edit detected; the displaced name was retained",
            ));
        }
        self.live.sync_all()?;
        self.staged.sync_all()
    }
}

fn preserve_exchange(
    inspector: LockInspector,
    live: &Path,
    staged: &Path,
    exchange: &LockExchange,
    original_hash: &str,
    candidate_hash: &str,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let paths = ExchangePaths::open(inspector, live, staged)?;
    let (before, bytes) = inspector.open_at(&paths.live, c"flake.lock")?;
    if FileIdentity::from(&before.metadata()?) != exchange.original || hash(&bytes) != original_hash
    {
        return Err(io::Error::other(
            "live lock identity or bytes changed before exchange",
        ));
    }
    let result = unsafe {
        libc::renameat2(
            paths.staged.as_raw_fd(),
            c"displaced.lock".as_ptr(),
            paths.live.as_raw_fd(),
            c"flake.lock".as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    paths.verify(exchange, original_hash, candidate_hash)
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
    use super::*;
    use crate::{
        command::{CommandOutput, SystemRunner},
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
                "nix" => {
                    if let Some(root) = spec.args.iter().position(|arg| arg == "--out-link") {
                        symlink(&self.closure, &PathBuf::from(&spec.args[root + 1]))?;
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
                        Ok(success(
                            format!("{}\n", self.closure.display()).into_bytes(),
                        ))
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
                        Err(io::Error::other("lost push response after delivery"))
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

        let state = preflight(&SystemRunner, repo.path(), true, false).unwrap();
        let baseline = git::safety_snapshot(&SystemRunner, &state.root).unwrap();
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
            calls: RefCell::new(Vec::new()),
        };
        let candidate = nix::resolve(&fake, &state.root, &[]).unwrap();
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
    fn default_update_commits_locally_without_an_upstream() {
        let (repo, state_dir, _system, _, _, _, candidate, fake, paths, _, new, _) = setup(false);
        let cli = Cli::try_parse_from(["nixos-update", "--host", "host"]).unwrap();
        let state = preflight(&SystemRunner, repo.path(), true, cli.pushes()).unwrap();
        let baseline = git::safety_snapshot(&SystemRunner, &state.root).unwrap();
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
        assert!(!fake.calls.borrow().iter().any(|call| {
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
                    repository: state.root.clone(),
                    original_head: state.head.clone(),
                    host: "host".into(),
                    branch: state.branch.clone(),
                    upstream: state.upstream.clone(),
                    upstream_remote: state.upstream_remote.clone(),
                    upstream_branch: state.upstream_branch.clone(),
                    upstream_url: state.upstream_url.clone(),
                    original_system: checked_system(&paths).unwrap(),
                    original_index: None,
                    repository_id: None,
                    original_lock_id: None,
                    endpoint_id: None,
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
        store.transition(&mut journal, Phase::Built).unwrap();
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
    fn resume_clears_prepared_transaction_without_touching_live_lock() {
        let (repo, state_dir, _system, _, state, _, _, fake, paths, old, _, original) =
            setup(false);
        let store = JournalStore::new(state_dir.path().join("active"));
        store
            .create(
                JournalStart {
                    repository: state.root.clone(),
                    original_head: state.head.clone(),
                    host: "host".into(),
                    branch: state.branch.clone(),
                    upstream: state.upstream.clone(),
                    upstream_remote: state.upstream_remote.clone(),
                    upstream_branch: state.upstream_branch.clone(),
                    upstream_url: state.upstream_url.clone(),
                    original_system: checked_system(&paths).unwrap(),
                    original_index: None,
                    repository_id: None,
                    original_lock_id: None,
                    endpoint_id: None,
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
                    repository: state.root.clone(),
                    original_head: state.head.clone(),
                    host: "host".into(),
                    branch: state.branch.clone(),
                    upstream: state.upstream.clone(),
                    upstream_remote: state.upstream_remote.clone(),
                    upstream_branch: state.upstream_branch.clone(),
                    upstream_url: state.upstream_url.clone(),
                    original_system: checked_system(&paths).unwrap(),
                    original_index: None,
                    repository_id: None,
                    original_lock_id: None,
                    endpoint_id: None,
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
        store.transition(&mut journal, Phase::Built).unwrap();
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
        let state = preflight(&SystemRunner, repo.path(), true, true).unwrap();
        let baseline = git::safety_snapshot(&SystemRunner, repo.path()).unwrap();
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
            fs::read(&candidate.path).unwrap()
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
        let bare = remote_dir.path().join("origin.git ");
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
        git(remote_dir.path(), &["init", "--bare", "-q", "origin.git "]);
        git(remote_dir.path(), &["init", "--bare", "-q", "origin.git"]);
        git(
            repo.path(),
            &["push", "-q", sibling.to_str().unwrap(), "main"],
        );
        git(
            repo.path(),
            &["remote", "add", "team/origin", bare.to_str().unwrap()],
        );
        git(repo.path(), &["push", "-u", "team/origin", "main"]);
        let state = preflight(&SystemRunner, repo.path(), true, true).unwrap();
        let baseline = git::safety_snapshot(&SystemRunner, &state.root).unwrap();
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
        assert!(result.contains("verified push"));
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
    fn resume_retries_pending_push_without_rebuilding_or_recommitting() {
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
        let state = preflight(&SystemRunner, repo.path(), true, true).unwrap();
        let baseline = git::safety_snapshot(&SystemRunner, &state.root).unwrap();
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
        assert!(
            error
                .to_string()
                .contains("retry after you resolve the rejection")
        );
        let store = JournalStore::new(state_dir.path().join("active"));
        let journal = store.load().unwrap();
        assert_eq!(journal.phase, Phase::RecoveryRequired);
        assert_eq!(journal.recovery_from, Some(Phase::PushStarted));
        let commit = journal.commit.clone().unwrap();
        assert!(journal.push_retryable);
        fs::remove_file(receive_hook).unwrap();
        let resumed_state = preflight(&SystemRunner, repo.path(), true, false).unwrap();
        let result = resume(&fake, &store, &resumed_state, &paths).unwrap();
        assert!(result.contains("verified push"));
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
                    repository: state.root.clone(),
                    original_head: state.head.clone(),
                    host: "host".into(),
                    branch: state.branch.clone(),
                    upstream: None,
                    upstream_remote: None,
                    upstream_branch: None,
                    upstream_url: None,
                    original_system: old_system,
                    original_index: Some(baseline.index_hash),
                    repository_id: None,
                    original_lock_id: None,
                    endpoint_id: None,
                    flags: RequestedFlags {
                        inputs: vec![],
                        build_only: false,
                        no_commit: cli.no_commit,
                        no_push: true,
                    },
                },
                &original,
                &fs::read(&candidate.path).unwrap(),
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
            preserve_exchange(
                LockInspector::Fixture,
                &live,
                &staged,
                &exchange,
                &hash(b"original"),
                &hash(b"candidate")
            )
            .is_err()
        );
        assert_eq!(fs::read(&live).unwrap(), b"outside editor");
        assert_eq!(fs::read(&staged).unwrap(), b"candidate");

        // Interleave the editor after observation and before the actual exchange.
        crate::transaction::rename_with_flags(&staged, &live, libc::RENAME_EXCHANGE).unwrap();
        assert!(
            ExchangePaths::open(LockInspector::Fixture, &live, &staged)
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
                    repository: state.root.clone(),
                    original_head: state.head.clone(),
                    host: "host".into(),
                    branch: state.branch.clone(),
                    upstream: None,
                    upstream_remote: None,
                    upstream_branch: None,
                    upstream_url: None,
                    original_system: checked_system(&paths).unwrap(),
                    original_index: Some(baseline.index_hash),
                    repository_id: None,
                    original_lock_id: None,
                    endpoint_id: None,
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
            paths: &paths,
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
    fn lost_push_result_after_delivery_requires_process_quiescence_to_resume() {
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
            let state = preflight(&SystemRunner, repo.path(), true, true).unwrap();
            let baseline = git::safety_snapshot(&SystemRunner, repo.path()).unwrap();
            let cli = Cli::try_parse_from(["nixos-update", "--host", "host", "--push"]).unwrap();
            fake.lose_push_result.set(true);
            fake.push_leaves_descendants.set(descendants);
            let active = state_dir.path().join("active");
            let error = run_update(
                &fake, &cli, &state, &baseline, &candidate, "host", &paths, &active,
            )
            .unwrap_err();
            assert_eq!(error.exit_code(), 8);
            let guidance = if descendants {
                "verify the sender and any local receive hooks have stopped"
            } else {
                "use --resume only if it already points to the transaction commit"
            };
            assert!(error.to_string().contains(guidance), "{error}");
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
            assert!(!journal.push_retryable);
            let resumed = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
            assert_eq!(journal.push_process_quiescent, !descendants);
            if descendants {
                let error = resume(&fake, &store, &resumed, &paths).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("push process quiescence was not recorded")
                );
                assert!(store.exists());
                assert!(
                    !fake
                        .calls
                        .borrow()
                        .iter()
                        .filter(|call| call.args.first().is_some_and(|arg| arg == "push"))
                        .nth(1)
                        .is_some()
                );
                continue;
            }

            let unexpected = tempfile::tempdir().unwrap();
            git(unexpected.path(), &["init", "--bare", "-q"]);
            git(
                repo.path(),
                &[
                    "remote",
                    "set-url",
                    "--push",
                    "origin",
                    unexpected.path().to_str().unwrap(),
                ],
            );
            assert_eq!(
                resume(&fake, &store, &resumed, &paths)
                    .unwrap_err()
                    .exit_code(),
                9
            );
            assert!(
                git::remote_tip(
                    &SystemRunner,
                    repo.path(),
                    unexpected.path().to_str().unwrap(),
                    "main"
                )
                .unwrap()
                .is_none()
            );
            git(repo.path(), &["config", "--unset", "remote.origin.pushurl"]);
            git(receiver.path(), &["update-ref", "-d", "refs/heads/main"]);
            assert_eq!(
                resume(&fake, &store, &resumed, &paths)
                    .unwrap_err()
                    .exit_code(),
                9
            );
            git(
                receiver.path(),
                &[
                    "update-ref",
                    "refs/heads/main",
                    delivered.as_deref().unwrap(),
                ],
            );
            assert!(
                resume(&fake, &store, &resumed, &paths)
                    .unwrap()
                    .contains("verified push")
            );
            assert_eq!(
                fake.calls
                    .borrow()
                    .iter()
                    .filter(|call| call.args.first().is_some_and(|arg| arg == "push"))
                    .count(),
                1
            );
            assert!(!store.exists());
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
            let state = preflight(&SystemRunner, repo.path(), true, true).unwrap();
            let baseline = git::safety_snapshot(&SystemRunner, repo.path()).unwrap();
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

            assert!(result.unwrap().contains("verified push"));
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
