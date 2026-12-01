use std::{
    fs::{self, File, Metadata},
    io::{self, Write},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use thiserror::Error;

use crate::{
    cli::Cli,
    command::{CommandRunner, CommandSpec},
    git::{self, GitState, RevalidationError, SafetySnapshot},
    nix::{self, BuildError, Candidate},
    transaction::{
        Journal, JournalError, JournalStart, JournalStore, Phase, RequestedFlags, SystemSnapshot,
    },
};

#[derive(Debug, Error)]
pub enum WorkflowError {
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

#[derive(Debug, Clone)]
pub struct SystemPaths {
    pub current_system: PathBuf,
    pub system_profile: PathBuf,
}

impl Default for SystemPaths {
    fn default() -> Self {
        Self {
            current_system: PathBuf::from("/run/current-system"),
            system_profile: PathBuf::from("/nix/var/nix/profiles/system"),
        }
    }
}

impl WorkflowError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Build(_) => 5,
            Self::Activation(_) => 6,
            Self::Commit(_) => 7,
            Self::Push(_) => 8,
            Self::Conflict(_) | Self::Journal(_) | Self::Recovery(_) => 9,
            Self::Io(_) => 9,
        }
    }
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
    let store = JournalStore::new(transaction_directory);
    if store.exists() {
        return Err(JournalError::Existing.into());
    }
    let original_lock = fs::read(git_state.root.join("flake.lock"))
        .map_err(|e| WorkflowError::Recovery(format!("cannot read original flake.lock: {e}")))?;
    let candidate_lock = fs::read(&candidate.path)
        .map_err(|e| WorkflowError::Recovery(format!("cannot read candidate lock: {e}")))?;
    if digest(&original_lock) != baseline.original_lock_hash {
        return Err(WorkflowError::Recovery(
            "live flake.lock changed before transaction preparation".into(),
        ));
    }
    let original_system = read_system_snapshot(system_paths)
        .map_err(|e| WorkflowError::Recovery(format!("cannot read current system targets: {e}")))?;
    let flags = RequestedFlags {
        inputs: cli.inputs.clone(),
        build_only: false,
        no_commit: cli.no_commit,
        no_push: cli.no_push || cli.no_commit,
    };
    let mut journal = store.create(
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
            flags,
        },
        &original_lock,
        &candidate_lock,
    )?;

    if let Err(error) = ensure_revalidated(
        runner,
        git_state,
        baseline,
        &journal.original_lock_hash,
        false,
    ) {
        mark_recovery(&store, &mut journal)?;
        return Err(error);
    }
    store.transition(&mut journal, Phase::LockInstallStarted)?;
    if let Err(error) = install_lock(&git_state.root, &candidate_lock) {
        mark_recovery(&store, &mut journal)?;
        return Err(WorkflowError::Recovery(format!(
            "could not install candidate lock: {error}"
        )));
    }
    if let Err(error) = ensure_revalidated(
        runner,
        git_state,
        baseline,
        &journal.candidate_lock_hash,
        true,
    ) {
        mark_recovery(&store, &mut journal)?;
        return Err(error);
    }
    store.transition(&mut journal, Phase::LockInstalled)?;
    store.transition(&mut journal, Phase::BuildStarted)?;

    let build = nix::build_candidate(runner, &git_state.root, host, store.candidate_lock_path());
    let closure = match build {
        Ok(path) if nix::is_system_closure(&path) => path,
        Ok(_path) => {
            restore_after_build_failure(runner, &store, &mut journal, git_state, baseline)?;
            return Err(WorkflowError::Build(BuildError::InvalidOutput));
        }
        Err(error) => {
            restore_after_build_failure(runner, &store, &mut journal, git_state, baseline)?;
            return Err(WorkflowError::Build(error));
        }
    };
    if let Err(error) = ensure_revalidated(
        runner,
        git_state,
        baseline,
        &journal.candidate_lock_hash,
        true,
    ) {
        mark_recovery(&store, &mut journal)?;
        return Err(error);
    }
    journal.built_closure = Some(closure.clone());
    store.transition(&mut journal, Phase::Built)?;
    println!("Build: successful ({})", closure.display());

    if let Err(error) = ensure_revalidated(
        runner,
        git_state,
        baseline,
        &journal.candidate_lock_hash,
        true,
    ) {
        mark_recovery(&store, &mut journal)?;
        return Err(error);
    }
    store.transition(&mut journal, Phase::ActivationStarted)?;
    let switch = CommandSpec::new("sudo")
        .args(["nixos-rebuild", "switch", "--store-path"])
        .args([closure.as_os_str().to_owned()]);
    let activation = match runner.run_interactive(&switch) {
        Ok(output) => output,
        Err(error) => {
            mark_recovery(&store, &mut journal)?;
            return Err(WorkflowError::Activation(format!(
                "could not start switch: {error}"
            )));
        }
    };
    if activation.code != Some(0) {
        let observed = read_system_snapshot(system_paths).unwrap_or_default();
        mark_recovery(&store, &mut journal)?;
        return Err(WorkflowError::Activation(format!(
            "switch returned {:?}; current-system={:?}, system-profile={:?}; inspect NixOS generations and use `sudo nixos-rebuild switch --rollback` if manual recovery is needed",
            activation.code, observed.current_system, observed.system_profile
        )));
    }
    if let Err(error) = verify_system_targets(&closure, system_paths) {
        let observed = read_system_snapshot(system_paths).unwrap_or_default();
        mark_recovery(&store, &mut journal)?;
        return Err(WorkflowError::Activation(format!(
            "switch returned success but target verification failed ({error}); current-system={:?}, system-profile={:?}",
            observed.current_system, observed.system_profile
        )));
    }
    store.transition(&mut journal, Phase::Activated)?;
    println!("Activation: verified {}", closure.display());

    if cli.no_commit {
        store.transition(&mut journal, Phase::Completed)?;
        store.remove_completed(&journal)?;
        return Ok(
            "Activated configuration; flake.lock is intentionally uncommitted and was not pushed."
                .into(),
        );
    }
    if let Err(error) = ensure_revalidated(
        runner,
        git_state,
        baseline,
        &journal.candidate_lock_hash,
        true,
    ) {
        mark_recovery(&store, &mut journal)?;
        return Err(error);
    }
    store.transition(&mut journal, Phase::CommitStarted)?;
    let message_body = change_summary(&candidate.changes);
    let commit = CommandSpec::new("git")
        .args([
            "commit",
            "--only",
            "-m",
            "chore(nix): update flake inputs",
            "-m",
        ])
        .args([message_body])
        .args(["--", "flake.lock"])
        .cwd(&git_state.root);
    let commit_output = match runner.run_interactive(&commit) {
        Ok(output) => output,
        Err(error) => {
            mark_recovery(&store, &mut journal)?;
            return Err(WorkflowError::Commit(error.to_string()));
        }
    };
    if commit_output.code != Some(0) {
        mark_recovery(&store, &mut journal)?;
        return Err(WorkflowError::Commit(format!(
            "git commit exited with status {:?}; activated system remains running and journal was retained",
            commit_output.code
        )));
    }
    let commit_id = match verify_commit(runner, git_state, &journal.candidate_lock_hash) {
        Ok(id) => id,
        Err(error) => {
            mark_recovery(&store, &mut journal)?;
            return Err(error);
        }
    };
    journal.commit = Some(commit_id.clone());
    store.transition(&mut journal, Phase::Committed)?;

    if !cli.pushes() {
        store.transition(&mut journal, Phase::Completed)?;
        store.remove_completed(&journal)?;
        return Ok(format!(
            "Activated and committed locally as {commit_id}; not pushed."
        ));
    }
    let (remote, branch) = configured_upstream(git_state)?;
    let destination = format!("{remote}/{branch}");
    journal.push_destination = Some(destination.clone());
    store.transition(&mut journal, Phase::PushStarted)?;
    let push = CommandSpec::new("git")
        .args([
            "push",
            "--porcelain",
            "--no-follow-tags",
            "--recurse-submodules=no",
            "--",
            &remote,
        ])
        .args([format!("{commit_id}:refs/heads/{branch}")])
        .cwd(&git_state.root);
    if let Err(error) = verify_local_commit(
        runner,
        &git_state.root,
        &commit_id,
        &journal.candidate_lock_hash,
    ) {
        mark_recovery(&store, &mut journal)?;
        return Err(error);
    }
    let pushed = match runner.run_interactive(&push) {
        Ok(output) => output,
        Err(error) => {
            mark_recovery(&store, &mut journal)?;
            return Err(WorkflowError::Push(error.to_string()));
        }
    };
    if pushed.code != Some(0) {
        mark_recovery(&store, &mut journal)?;
        return Err(WorkflowError::Push(format!(
            "push to {destination} failed with status {:?}; local commit {commit_id} was retained",
            pushed.code
        )));
    }
    match verify_remote_tip(runner, &git_state.root, &remote, &branch, &commit_id) {
        Ok(()) => {}
        Err(error) => {
            mark_recovery(&store, &mut journal)?;
            return Err(error);
        }
    }
    store.transition(&mut journal, Phase::Pushed)?;
    store.transition(&mut journal, Phase::Completed)?;
    store.remove_completed(&journal)?;
    Ok(format!(
        "Activated, committed {commit_id}, and verified push to {destination}."
    ))
}

pub fn resume<R: CommandRunner>(
    runner: &R,
    store: &JournalStore,
    state: &GitState,
    system_paths: &SystemPaths,
) -> Result<String, WorkflowError> {
    let mut journal = store.load()?;
    if journal.repository != state.root {
        return Err(WorkflowError::Recovery(
            "journal belongs to a different repository".into(),
        ));
    }
    let phase = if journal.phase == Phase::RecoveryRequired {
        let interrupted = journal.recovery_from.ok_or_else(|| {
            WorkflowError::Recovery("journal has no recorded interrupted phase".into())
        })?;
        if !matches!(
            interrupted,
            Phase::Built
                | Phase::Prepared
                | Phase::LockInstallStarted
                | Phase::LockInstalled
                | Phase::BuildStarted
                | Phase::RestoreStarted
                | Phase::ActivationStarted
                | Phase::Activated
                | Phase::CommitStarted
                | Phase::Committed
                | Phase::PushStarted
                | Phase::Pushed
        ) {
            return Err(WorkflowError::Recovery(format!(
                "automatic resume is not supported for interrupted phase {interrupted:?}"
            )));
        }
        store.resume_phase(&mut journal)?
    } else {
        journal.phase
    };

    match phase {
        Phase::Prepared
        | Phase::LockInstallStarted
        | Phase::LockInstalled
        | Phase::BuildStarted
        | Phase::RestoreStarted => {
            restore_interrupted_pre_activation(runner, store, &mut journal, state)
        }
        Phase::Built => {
            activate_recorded_closure(runner, store, &mut journal, system_paths)?;
            finish_activated(runner, store, &mut journal, state, system_paths)
        }
        Phase::ActivationStarted => {
            let closure = recorded_closure(&journal)?;
            if verify_system_targets(closure, system_paths).is_err() {
                mark_recovery(store, &mut journal)?;
                return Err(WorkflowError::Recovery(
                    "activation was interrupted and the active system does not match the recorded closure; inspect NixOS generations and recover manually rather than repeating a possibly partial switch".into(),
                ));
            }
            store.transition(&mut journal, Phase::Activated)?;
            finish_activated(runner, store, &mut journal, state, system_paths)
        }
        Phase::Activated => {
            let closure = recorded_closure(&journal)?;
            verify_system_targets(closure, system_paths).map_err(|error| {
                WorkflowError::Recovery(format!(
                    "activated phase no longer matches the recorded closure: {error}"
                ))
            })?;
            finish_activated(runner, store, &mut journal, state, system_paths)
        }
        Phase::CommitStarted => {
            verify_system_targets(recorded_closure(&journal)?, system_paths).map_err(|error| {
                WorkflowError::Recovery(format!(
                    "cannot reconcile commit before verifying the active closure: {error}"
                ))
            })?;
            let original_state = GitState {
                head: journal.original_head.clone(),
                ..state.clone()
            };
            if state.head == journal.original_head {
                mark_recovery(store, &mut journal)?;
                return Err(WorkflowError::Recovery(
                    "commit may have been interrupted before writing a commit; hooks may have run, so automatic retry is disabled. Inspect the repository and hooks, then commit flake.lock manually or clear the transaction only after reconciling it".into(),
                ));
            }
            let commit = verify_commit(runner, &original_state, &journal.candidate_lock_hash)?;
            journal.commit = Some(commit);
            store.transition(&mut journal, Phase::Committed)?;
            finish_committed(runner, store, &mut journal, state, system_paths)
        }
        Phase::Committed => finish_committed(runner, store, &mut journal, state, system_paths),
        Phase::PushStarted => resume_push(runner, store, state, system_paths),
        Phase::Pushed => {
            let commit = journal.commit.as_deref().ok_or_else(|| {
                WorkflowError::Recovery("pushed phase has no recorded commit ID".into())
            })?;
            if state.head != commit {
                return Err(WorkflowError::Recovery(
                    "current HEAD does not match the recorded pushed commit".into(),
                ));
            }
            verify_local_commit(runner, &state.root, commit, &journal.candidate_lock_hash)?;
            let (remote, branch) = journal_upstream(&journal)?;
            verify_recorded_remote(runner, &state.root, &journal, remote)?;
            verify_remote_tip(runner, &state.root, remote, branch, commit)?;
            store.transition(&mut journal, Phase::Completed)?;
            store.remove_completed(&journal)?;
            Ok("The transaction push was already verified; recovery state was cleared.".into())
        }
        Phase::Completed | Phase::Aborted => {
            store.remove_completed(&journal)?;
            Ok("The transaction was already complete; leftover journal files were cleared.".into())
        }
        unsupported => Err(WorkflowError::Recovery(format!(
            "automatic resume is not supported for transaction phase {unsupported:?}"
        ))),
    }
}

fn restore_interrupted_pre_activation<R: CommandRunner>(
    runner: &R,
    store: &JournalStore,
    journal: &mut Journal,
    state: &GitState,
) -> Result<String, WorkflowError> {
    // Recheck immediately before writing: the earlier CLI preflight is not a
    // substitute for detecting edits made while the process was starting.
    git::preflight_resume(runner, &state.root, journal).map_err(|error| {
        WorkflowError::Recovery(format!(
            "repository changed during pre-activation recovery; no lock was restored: {error}"
        ))
    })?;
    if journal.phase != Phase::RestoreStarted {
        store.transition(journal, Phase::RestoreStarted)?;
    }
    let live_lock = fs::read(state.root.join("flake.lock"))
        .map_err(|error| WorkflowError::Recovery(format!("cannot read live lock: {error}")))?;
    if hash_bytes(&live_lock) != journal.original_lock_hash {
        let original = fs::read(store.original_lock_path()).map_err(|error| {
            WorkflowError::Recovery(format!("cannot read saved original lock: {error}"))
        })?;
        if let Err(error) = install_lock(&state.root, &original) {
            mark_recovery(store, journal)?;
            return Err(WorkflowError::Recovery(format!(
                "could not restore the original lock; transaction state was retained: {error}"
            )));
        }
    }
    if let Err(error) = git::preflight_resume(runner, &state.root, journal) {
        mark_recovery(store, journal)?;
        return Err(WorkflowError::Recovery(format!(
            "lock restoration could not be verified; transaction state was retained: {error}"
        )));
    }
    store.transition(journal, Phase::Aborted)?;
    store.remove_completed(journal)?;
    Ok(
        "interrupted before activation; original flake.lock restored and recovery state cleared"
            .into(),
    )
}

fn hash_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn activate_recorded_closure<R: CommandRunner>(
    runner: &R,
    store: &JournalStore,
    journal: &mut Journal,
    system_paths: &SystemPaths,
) -> Result<(), WorkflowError> {
    let closure = recorded_closure(journal)?.to_path_buf();
    if !nix::is_system_closure(&closure) {
        mark_recovery(store, journal)?;
        return Err(WorkflowError::Recovery(
            "recorded build closure is missing or invalid".into(),
        ));
    }
    if journal.phase == Phase::Built {
        store.transition(journal, Phase::ActivationStarted)?;
    }
    let switch = CommandSpec::new("sudo")
        .args(["nixos-rebuild", "switch", "--store-path"])
        .args([closure.as_os_str().to_owned()]);
    let output = match runner.run_interactive(&switch) {
        Ok(output) => output,
        Err(error) => {
            mark_recovery(store, journal)?;
            return Err(WorkflowError::Activation(format!(
                "could not resume activation: {error}"
            )));
        }
    };
    if output.code != Some(0) {
        mark_recovery(store, journal)?;
        return Err(WorkflowError::Activation(format!(
            "resumed switch exited with status {:?}; inspect NixOS generations and use `sudo nixos-rebuild switch --rollback` if manual recovery is needed",
            output.code
        )));
    }
    if let Err(error) = verify_system_targets(&closure, system_paths) {
        mark_recovery(store, journal)?;
        return Err(WorkflowError::Activation(format!(
            "resumed switch succeeded but verification failed: {error}"
        )));
    }
    store.transition(journal, Phase::Activated)?;
    Ok(())
}

fn finish_activated<R: CommandRunner>(
    runner: &R,
    store: &JournalStore,
    journal: &mut Journal,
    state: &GitState,
    system_paths: &SystemPaths,
) -> Result<String, WorkflowError> {
    if journal.flags.no_commit {
        store.transition(journal, Phase::Completed)?;
        store.remove_completed(journal)?;
        return Ok("Activation was verified; the lock remains intentionally uncommitted.".into());
    }
    verify_system_targets(recorded_closure(journal)?, system_paths).map_err(|error| {
        WorkflowError::Recovery(format!(
            "cannot resume commit before activation verification: {error}"
        ))
    })?;
    if state.head != journal.original_head {
        return Err(WorkflowError::Recovery(
            "HEAD changed before the transaction commit; refusing to create another commit".into(),
        ));
    }
    store.transition(journal, Phase::CommitStarted)?;
    let commit = CommandSpec::new("git")
        .args([
            "commit",
            "--only",
            "-m",
            "chore(nix): update flake inputs",
            "-m",
            "Recovered an interrupted nixos-update transaction.",
            "--",
            "flake.lock",
        ])
        .cwd(&state.root);
    let output = match runner.run_interactive(&commit) {
        Ok(output) => output,
        Err(error) => {
            mark_recovery(store, journal)?;
            return Err(WorkflowError::Commit(error.to_string()));
        }
    };
    if output.code != Some(0) {
        mark_recovery(store, journal)?;
        return Err(WorkflowError::Commit(format!(
            "recovery commit exited with status {:?}; inspect hooks and Git state before retrying",
            output.code
        )));
    }
    let original_state = GitState {
        head: journal.original_head.clone(),
        ..state.clone()
    };
    let commit_id = verify_commit(runner, &original_state, &journal.candidate_lock_hash)?;
    journal.commit = Some(commit_id.clone());
    store.transition(journal, Phase::Committed)?;
    finish_committed(runner, store, journal, state, system_paths)
}

fn finish_committed<R: CommandRunner>(
    runner: &R,
    store: &JournalStore,
    journal: &mut Journal,
    state: &GitState,
    system_paths: &SystemPaths,
) -> Result<String, WorkflowError> {
    let commit = journal.commit.clone().ok_or_else(|| {
        WorkflowError::Recovery("committed phase has no recorded commit ID".into())
    })?;
    if state.head != commit {
        return Err(WorkflowError::Recovery(
            "current HEAD does not match the transaction commit".into(),
        ));
    }
    verify_system_targets(recorded_closure(journal)?, system_paths).map_err(|error| {
        WorkflowError::Recovery(format!(
            "committed transaction's active system no longer matches its closure: {error}"
        ))
    })?;
    verify_local_commit(runner, &state.root, &commit, &journal.candidate_lock_hash)?;
    if journal.flags.no_push {
        store.transition(journal, Phase::Completed)?;
        store.remove_completed(journal)?;
        return Ok(format!(
            "Recovered local commit {commit}; it was not pushed."
        ));
    }
    let remote = journal.upstream_remote.as_deref().ok_or_else(|| {
        WorkflowError::Recovery("journal has no configured upstream remote".into())
    })?;
    let branch = journal.upstream_branch.as_deref().ok_or_else(|| {
        WorkflowError::Recovery("journal has no configured upstream branch".into())
    })?;
    journal.push_destination = Some(format!("{remote}/{branch}"));
    store.transition(journal, Phase::PushStarted)?;
    let push_state = GitState {
        head: commit,
        ..state.clone()
    };
    resume_push(runner, store, &push_state, system_paths)
}

fn recorded_closure(journal: &Journal) -> Result<&Path, WorkflowError> {
    journal
        .built_closure
        .as_deref()
        .ok_or_else(|| WorkflowError::Recovery("journal has no recorded build closure".into()))
}

pub fn resume_push<R: CommandRunner>(
    runner: &R,
    store: &JournalStore,
    state: &GitState,
    system_paths: &SystemPaths,
) -> Result<String, WorkflowError> {
    let mut journal = store.load()?;
    if journal.repository != state.root {
        return Err(WorkflowError::Recovery(
            "journal belongs to a different repository".into(),
        ));
    }
    if journal.phase == Phase::RecoveryRequired {
        let interrupted = journal.recovery_from.ok_or_else(|| {
            WorkflowError::Recovery("journal has no recorded interrupted phase".into())
        })?;
        if interrupted != Phase::PushStarted {
            return Err(WorkflowError::Recovery(format!(
                "automatic resume is only supported for interrupted pushes; recorded phase is {interrupted:?}"
            )));
        }
        store.resume_phase(&mut journal)?;
    }
    if journal.phase != Phase::PushStarted {
        return Err(WorkflowError::Recovery(format!(
            "automatic resume is only supported for a pending push; journal phase is {:?}",
            journal.phase
        )));
    }
    let commit = journal
        .commit
        .as_deref()
        .ok_or_else(|| WorkflowError::Recovery("push phase has no recorded local commit".into()))?;
    if state.head != commit || state.branch != journal.branch {
        mark_recovery(store, &mut journal)?;
        return Err(WorkflowError::Recovery(
            "local HEAD or branch no longer matches the recorded transaction commit".into(),
        ));
    }
    verify_local_commit(runner, &state.root, commit, &journal.candidate_lock_hash)?;
    let closure = journal.built_closure.as_deref().ok_or_else(|| {
        WorkflowError::Recovery("push phase has no recorded built closure".into())
    })?;
    verify_system_targets(closure, system_paths).map_err(|error| {
        WorkflowError::Recovery(format!(
            "active system no longer matches the transaction: {error}"
        ))
    })?;
    let (remote, branch) = journal_upstream(&journal)?;
    if let Err(error) = verify_recorded_remote(runner, &state.root, &journal, remote) {
        mark_recovery(store, &mut journal)?;
        return Err(error);
    }
    let destination = format!("{remote}/{branch}");
    let remote_ref = format!("refs/heads/{branch}");
    let current_tip = remote_tip(runner, &state.root, remote, &remote_ref)?;
    if current_tip.as_deref() == Some(commit) {
        store.transition(&mut journal, Phase::Pushed)?;
        store.transition(&mut journal, Phase::Completed)?;
        store.remove_completed(&journal)?;
        return Ok(format!(
            "Push was already completed and verified at {destination}."
        ));
    }
    if current_tip.as_deref() != Some(journal.original_head.as_str()) {
        mark_recovery(store, &mut journal)?;
        return Err(WorkflowError::Recovery(format!(
            "remote {destination} is neither the original HEAD nor the transaction commit; refusing to push"
        )));
    }
    let push = CommandSpec::new("git")
        .args([
            "push",
            "--porcelain",
            "--no-follow-tags",
            "--recurse-submodules=no",
            "--",
            remote,
        ])
        .args([format!("{commit}:{remote_ref}")])
        .cwd(&state.root);
    match runner.run_interactive(&push) {
        Ok(output) if output.code == Some(0) => {}
        Ok(output) => {
            mark_recovery(store, &mut journal)?;
            return Err(WorkflowError::Push(format!(
                "retry push to {destination} failed with status {:?}",
                output.code
            )));
        }
        Err(error) => {
            mark_recovery(store, &mut journal)?;
            return Err(WorkflowError::Push(format!("retry push failed: {error}")));
        }
    }
    verify_remote_tip(runner, &state.root, remote, branch, commit)?;
    store.transition(&mut journal, Phase::Pushed)?;
    store.transition(&mut journal, Phase::Completed)?;
    store.remove_completed(&journal)?;
    Ok(format!("Resumed and verified push to {destination}."))
}

fn ensure_revalidated<R: CommandRunner>(
    runner: &R,
    state: &GitState,
    baseline: &SafetySnapshot,
    lock_hash: &str,
    lock_changed: bool,
) -> Result<(), WorkflowError> {
    git::revalidate(runner, &state.root, baseline, lock_hash, lock_changed).map_err(Into::into)
}

fn restore_after_build_failure<R: CommandRunner>(
    runner: &R,
    store: &JournalStore,
    journal: &mut Journal,
    state: &GitState,
    baseline: &SafetySnapshot,
) -> Result<(), WorkflowError> {
    if ensure_revalidated(runner, state, baseline, &journal.candidate_lock_hash, true).is_err() {
        mark_recovery(store, journal)?;
        return Err(WorkflowError::Recovery("build failed and repository state changed; candidate lock retained for manual recovery".into()));
    }
    store.transition(journal, Phase::RestoreStarted)?;
    let original = fs::read(store.original_lock_path())
        .map_err(|e| WorkflowError::Recovery(format!("cannot read saved original lock: {e}")))?;
    if let Err(error) = install_lock(&state.root, &original) {
        mark_recovery(store, journal)?;
        return Err(WorkflowError::Recovery(format!(
            "failed to restore original lock: {error}"
        )));
    }
    ensure_revalidated(runner, state, baseline, &journal.original_lock_hash, false)?;
    store.transition(journal, Phase::Aborted)?;
    store.remove_completed(journal)?;
    Ok(())
}

fn mark_recovery(store: &JournalStore, journal: &mut Journal) -> Result<(), WorkflowError> {
    if journal.phase != Phase::RecoveryRequired {
        store.transition(journal, Phase::RecoveryRequired)?;
    }
    Ok(())
}

fn install_lock(root: &Path, bytes: &[u8]) -> io::Result<()> {
    let lock_path = root.join("flake.lock");
    let metadata = fs::symlink_metadata(&lock_path)?;
    if !metadata.file_type().is_file() {
        return Err(io::Error::other("flake.lock is not a regular file"));
    }
    let mut temp = NamedTempFile::new_in(root)?;
    set_permissions(temp.as_file(), &metadata)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(&lock_path).map_err(|e| e.error)?;
    File::open(root)?.sync_all()
}

fn set_permissions(file: &File, metadata: &Metadata) -> io::Result<()> {
    file.set_permissions(metadata.permissions())
}

fn read_system_snapshot(paths: &SystemPaths) -> io::Result<SystemSnapshot> {
    let current = fs::read_link(&paths.current_system)?;
    let profile = fs::read_link(&paths.system_profile)?;
    Ok(SystemSnapshot {
        current_system: Some(current.to_string_lossy().into_owned()),
        system_profile: Some(profile.to_string_lossy().into_owned()),
    })
}

fn verify_system_targets(expected: &Path, paths: &SystemPaths) -> Result<(), String> {
    let expected = fs::canonicalize(expected).map_err(|e| e.to_string())?;
    for target in [&paths.current_system, &paths.system_profile] {
        let actual = fs::canonicalize(target)
            .map_err(|e| format!("cannot resolve {}: {e}", target.display()))?;
        if actual != expected {
            return Err(format!(
                "{} points to {}, expected {}",
                target.display(),
                actual.display(),
                expected.display()
            ));
        }
    }
    Ok(())
}

fn change_summary(changes: &[crate::lockfile::NodeChange]) -> String {
    changes
        .iter()
        .map(|change| change.summary())
        .collect::<Vec<_>>()
        .join("; ")
}

fn verify_commit<R: CommandRunner>(
    runner: &R,
    state: &GitState,
    expected_lock_hash: &str,
) -> Result<String, WorkflowError> {
    let head = git_output(runner, &state.root, ["rev-parse", "HEAD"])?;
    let parent = git_output(runner, &state.root, ["rev-parse", "HEAD^"])?;
    if parent != state.head {
        return Err(WorkflowError::Commit(
            "new commit does not have the preflight HEAD as its parent".into(),
        ));
    }
    let paths = git_output(
        runner,
        &state.root,
        ["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"],
    )?;
    if paths.lines().collect::<Vec<_>>() != ["flake.lock"] {
        return Err(WorkflowError::Commit(
            "commit contains paths other than flake.lock".into(),
        ));
    }
    let committed_lock = git_bytes(runner, &state.root, ["show", "HEAD:flake.lock"])?;
    if digest(&committed_lock) != expected_lock_hash {
        return Err(WorkflowError::Commit(
            "committed flake.lock does not match the candidate".into(),
        ));
    }
    let status = git_bytes(
        runner,
        &state.root,
        [
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ],
    )?;
    if !status.is_empty() {
        return Err(WorkflowError::Commit(
            "Git hooks or concurrent changes left the working tree dirty".into(),
        ));
    }
    Ok(head)
}

fn verify_local_commit<R: CommandRunner>(
    runner: &R,
    root: &Path,
    commit: &str,
    lock_hash: &str,
) -> Result<(), WorkflowError> {
    let head = git_output(runner, root, ["rev-parse", "HEAD"])?;
    let lock = git_bytes(runner, root, ["show", "HEAD:flake.lock"])?;
    let status = git_bytes(
        runner,
        root,
        [
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ],
    )?;
    if head != commit || digest(&lock) != lock_hash || !status.is_empty() {
        return Err(WorkflowError::Push(
            "local commit or working tree changed before push".into(),
        ));
    }
    Ok(())
}

fn configured_upstream(state: &GitState) -> Result<(String, String), WorkflowError> {
    let remote = state.upstream_remote.as_ref().ok_or_else(|| {
        WorkflowError::Recovery("push is enabled but no upstream was recorded".into())
    })?;
    let branch = state.upstream_branch.as_ref().ok_or_else(|| {
        WorkflowError::Recovery("push is enabled but no upstream branch was recorded".into())
    })?;
    if remote.is_empty() || branch.is_empty() || remote.starts_with('-') || branch.starts_with('-')
    {
        return Err(WorkflowError::Recovery(
            "unsupported upstream format".into(),
        ));
    }
    Ok((remote.clone(), branch.clone()))
}

fn journal_upstream(journal: &Journal) -> Result<(&str, &str), WorkflowError> {
    let remote = journal.upstream_remote.as_deref().ok_or_else(|| {
        WorkflowError::Recovery("journal has no configured upstream remote".into())
    })?;
    let branch = journal.upstream_branch.as_deref().ok_or_else(|| {
        WorkflowError::Recovery("journal has no configured upstream branch".into())
    })?;
    Ok((remote, branch))
}

fn verify_recorded_remote<R: CommandRunner>(
    runner: &R,
    root: &Path,
    journal: &Journal,
    remote: &str,
) -> Result<(), WorkflowError> {
    let expected_url = journal
        .upstream_url
        .as_deref()
        .ok_or_else(|| WorkflowError::Recovery("journal has no recorded upstream URL".into()))?;
    let actual_url = git_output(runner, root, ["remote", "get-url", remote])?;
    if actual_url != expected_url {
        return Err(WorkflowError::Recovery(
            "configured upstream URL changed since the transaction; refusing to push".into(),
        ));
    }
    Ok(())
}

fn verify_remote_tip<R: CommandRunner>(
    runner: &R,
    root: &Path,
    remote: &str,
    branch: &str,
    commit: &str,
) -> Result<(), WorkflowError> {
    let refname = format!("refs/heads/{branch}");
    let remote_commit = remote_tip(runner, root, remote, &refname)?;
    if remote_commit.as_deref() != Some(commit) {
        return Err(WorkflowError::Push(
            "remote branch tip does not match transaction commit".into(),
        ));
    }
    Ok(())
}

fn remote_tip<R: CommandRunner>(
    runner: &R,
    root: &Path,
    remote: &str,
    refname: &str,
) -> Result<Option<String>, WorkflowError> {
    let output = git_bytes(
        runner,
        root,
        ["ls-remote", "--heads", "--", remote, refname],
    )
    .map_err(|e| WorkflowError::Push(format!("could not inspect remote tip: {e}")))?;
    let line = String::from_utf8_lossy(&output);
    let remote_commit = line.split_whitespace().next().unwrap_or_default();
    Ok((!remote_commit.is_empty()).then(|| remote_commit.to_owned()))
}

fn git_output<R: CommandRunner, const N: usize>(
    runner: &R,
    root: &Path,
    args: [&str; N],
) -> Result<String, WorkflowError> {
    Ok(String::from_utf8_lossy(&git_bytes(runner, root, args)?)
        .trim()
        .to_owned())
}

fn git_bytes<R: CommandRunner, const N: usize>(
    runner: &R,
    root: &Path,
    args: [&str; N],
) -> Result<Vec<u8>, WorkflowError> {
    let output = runner
        .run(&CommandSpec::new("git").args(args).cwd(root))
        .map_err(|e| WorkflowError::Recovery(e.to_string()))?;
    if output.code != Some(0) {
        return Err(WorkflowError::Recovery(format!(
            "Git command failed with status {:?}",
            output.code
        )));
    }
    Ok(output.stdout)
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        command::{CommandOutput, SystemRunner},
        git::preflight,
    };
    use clap::Parser;
    use std::{
        cell::{Cell, RefCell},
        process::Command,
    };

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
        fail_push: Cell<bool>,
        fail_activation: Cell<bool>,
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
                    if self.fail_build {
                        Ok(CommandOutput {
                            code: Some(1),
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
                    if spec.args.first().is_some_and(|arg| arg == "push")
                        && self.fail_push.get() =>
                {
                    Ok(CommandOutput {
                        code: Some(1),
                        stdout: vec![],
                        stderr: b"simulated rejection".to_vec(),
                    })
                }
                "git"
                    if spec.args.first().is_some_and(|arg| arg == "commit")
                        && self.fail_commit.get() =>
                {
                    if self.commit_then_fail.get() {
                        let _ = SystemRunner.run_interactive(spec)?;
                    }
                    Ok(CommandOutput {
                        code: Some(1),
                        stdout: vec![],
                        stderr: b"simulated commit failure".to_vec(),
                    })
                }
                "git" => SystemRunner.run_interactive(spec),
                "sudo" => {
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
            stdout,
            stderr: vec![],
        }
    }

    #[cfg(unix)]
    fn symlink(from: &Path, to: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(from, to)
    }

    fn setup(fail_build: bool) -> Setup {
        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let output = Command::new("git")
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
        let original = br#"{"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"nixpkgs"}},"nixpkgs":{"locked":{"rev":"oldrev00"}}}}"#.to_vec();
        let candidate_bytes = br#"{"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"nixpkgs"}},"nixpkgs":{"locked":{"rev":"newrev00"}}}}"#.to_vec();
        fs::write(repo.path().join("flake.lock"), &original).unwrap();
        run_git(&["add", "flake.nix", "flake.lock"]);
        run_git(&["commit", "-qm", "initial"]);

        let state = preflight(&SystemRunner, repo.path(), true, false).unwrap();
        let baseline = git::safety_snapshot(&SystemRunner, &state.root).unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        let original_closure = system.path().join("old-system");
        let new_closure = system.path().join("new-system");
        create_closure(&original_closure);
        create_closure(&new_closure);
        let paths = SystemPaths {
            current_system: system.path().join("current-system"),
            system_profile: system.path().join("profiles/system"),
        };
        fs::create_dir_all(paths.system_profile.parent().unwrap()).unwrap();
        symlink(&original_closure, &paths.current_system).unwrap();
        symlink(&original_closure, &paths.system_profile).unwrap();
        let fake = FakeNix {
            candidate: candidate_bytes.clone(),
            closure: new_closure.clone(),
            paths: paths.clone(),
            fail_build,
            fail_push: Cell::new(false),
            fail_activation: Cell::new(false),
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
            state_dir.path(),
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
        assert!(!JournalStore::new(state_dir.path()).exists());
    }

    #[test]
    fn build_failure_restores_original_lock_without_activation() {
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
            state_dir.path(),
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
        assert!(!JournalStore::new(state_dir.path()).exists());
    }

    #[test]
    fn resume_restores_candidate_lock_after_interrupted_pre_activation_phase() {
        let (repo, state_dir, _system, _, state, _, _, fake, paths, old, _, original) =
            setup(false);
        let store = JournalStore::new(state_dir.path());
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
                    original_system: read_system_snapshot(&paths).unwrap(),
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
        store
            .transition(&mut journal, Phase::LockInstallStarted)
            .unwrap();
        fs::write(repo.path().join("flake.lock"), &fake.candidate).unwrap();
        store
            .transition(&mut journal, Phase::LockInstalled)
            .unwrap();
        store.transition(&mut journal, Phase::BuildStarted).unwrap();
        store
            .transition(&mut journal, Phase::RecoveryRequired)
            .unwrap();

        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        let message = resume(&fake, &store, &resume_state, &paths).unwrap();

        assert!(message.contains("original flake.lock restored"));
        assert_eq!(fs::read(repo.path().join("flake.lock")).unwrap(), original);
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), old);
        assert!(!store.exists());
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
        let store = JournalStore::new(state_dir.path());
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
                    original_system: read_system_snapshot(&paths).unwrap(),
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

        assert!(message.contains("original flake.lock restored"));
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
    fn resume_handles_lock_install_interruption_before_atomic_replacement() {
        let (repo, state_dir, _system, _, state, _, _, fake, paths, old, _, original) =
            setup(false);
        let store = JournalStore::new(state_dir.path());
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
                    original_system: read_system_snapshot(&paths).unwrap(),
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
        store
            .transition(&mut journal, Phase::LockInstallStarted)
            .unwrap();

        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        let message = resume(&fake, &store, &resume_state, &paths).unwrap();

        assert!(message.contains("original flake.lock restored"));
        assert_eq!(fs::read(repo.path().join("flake.lock")).unwrap(), original);
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), old);
        assert!(!store.exists());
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
                state_dir.path()
            )
            .is_err()
        );
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), old);
        let journal = JournalStore::new(state_dir.path()).load().unwrap();
        assert_eq!(journal.phase, Phase::RecoveryRequired);
        assert_eq!(journal.recovery_from, Some(Phase::ActivationStarted));
        assert_eq!(
            git_output(&SystemRunner, &state.root, ["rev-parse", "HEAD"]).unwrap(),
            state.head
        );
        let store = JournalStore::new(state_dir.path());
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
    fn resume_recognizes_activation_that_completed_before_command_failure() {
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
                state_dir.path()
            )
            .is_err()
        );
        let store = JournalStore::new(state_dir.path());
        let journal = store.load().unwrap();
        assert_eq!(journal.recovery_from, Some(Phase::ActivationStarted));
        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        let result = resume(&fake, &store, &resume_state, &paths).unwrap();
        assert!(result.contains("intentionally uncommitted"));
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), new);
        assert_eq!(
            git_output(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap(),
            state.head
        );
        assert!(!store.exists());
    }

    #[test]
    fn resume_reconciles_written_commit_then_pushes_without_recommitting() {
        let (repo, state_dir, _system, _, _state, _baseline, candidate, fake, paths, _, new, _) =
            setup(false);
        let remote_dir = tempfile::tempdir().unwrap();
        let bare = remote_dir.path().join("origin.git");
        let git_cmd = |cwd: &Path, args: &[&str]| {
            let output = Command::new("git")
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
                state_dir.path()
            )
            .is_err()
        );
        let store = JournalStore::new(state_dir.path());
        let journal = store.load().unwrap();
        assert_eq!(journal.recovery_from, Some(Phase::CommitStarted));
        assert!(journal.commit.is_none());
        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        let result = resume(&fake, &store, &resume_state, &paths).unwrap();
        assert!(result.contains("Resumed and verified push"));
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), new);
        assert_ne!(
            git_output(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap(),
            state.head
        );
        let remote_lock = Command::new("git")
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
        let commit_calls = fake
            .calls
            .borrow()
            .iter()
            .filter(|call| {
                call.program == "git" && call.args.first().is_some_and(|arg| arg == "commit")
            })
            .count();
        assert_eq!(commit_calls, 1, "resume must not rerun commit hooks");
        assert!(!store.exists());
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
                state_dir.path()
            )
            .is_err()
        );
        assert_eq!(fs::canonicalize(&paths.current_system).unwrap(), new);
        assert_eq!(
            fs::read(repo.path().join("flake.lock")).unwrap(),
            fs::read(&candidate.path).unwrap()
        );
        let journal = JournalStore::new(state_dir.path()).load().unwrap();
        assert_eq!(journal.phase, Phase::RecoveryRequired);
        assert_eq!(journal.recovery_from, Some(Phase::CommitStarted));
        assert_eq!(
            git_output(&SystemRunner, &state.root, ["rev-parse", "HEAD"]).unwrap(),
            state.head
        );
        let resume_state = git::preflight_resume(&SystemRunner, repo.path(), &journal).unwrap();
        assert!(
            resume(
                &fake,
                &JournalStore::new(state_dir.path()),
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
        let bare = remote_dir.path().join("origin.git");
        let git = |cwd: &Path, args: &[&str]| {
            let output = Command::new("git")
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
        git(remote_dir.path(), &["init", "--bare", "-q", "origin.git"]);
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
            state_dir.path(),
        )
        .unwrap();
        assert!(result.contains("verified push"));
        let committed_paths = Command::new("git")
            .args(["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"])
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(committed_paths.stdout).unwrap().trim(),
            "flake.lock"
        );
        let remote_lock = Command::new("git")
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
        assert!(!JournalStore::new(state_dir.path()).exists());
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
            let output = Command::new("git")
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
        ])
        .unwrap();
        fake.fail_push.set(true);
        assert!(
            run_update(
                &fake,
                &cli,
                &state,
                &baseline,
                &candidate,
                "host",
                &paths,
                state_dir.path()
            )
            .is_err()
        );
        let store = JournalStore::new(state_dir.path());
        let journal = store.load().unwrap();
        assert_eq!(journal.phase, Phase::RecoveryRequired);
        assert_eq!(journal.recovery_from, Some(Phase::PushStarted));
        let commit = journal.commit.clone().unwrap();
        fake.fail_push.set(false);
        let resumed_state = preflight(&SystemRunner, repo.path(), true, false).unwrap();
        let result = resume_push(&fake, &store, &resumed_state, &paths).unwrap();
        assert!(result.contains("Resumed and verified push"));
        let current_head = git_output(&SystemRunner, repo.path(), ["rev-parse", "HEAD"]).unwrap();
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
}
