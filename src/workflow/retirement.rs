use super::*;
use crate::transaction::Retirement;

pub fn retire_reconciled<R: CommandRunner>(
    runner: &R,
    store: &JournalStore,
    checkout: &Path,
    paths: &SystemPaths,
    confirm: impl FnOnce() -> io::Result<bool>,
) -> Result<(), WorkflowError> {
    if !store.exists() {
        return Err(WorkflowError::Recovery("no pending transaction".into()));
    }
    let mut journal = store.load()?;
    if checkout != journal.repository
        || Some(directory_identity(checkout.join(".git"))?) != journal.repository_id
    {
        return Err(WorkflowError::Recovery(
            "use the recorded checkout to retire this transaction".into(),
        ));
    }
    if journal.phase != Phase::Retired {
        let inspect = || inspect_retirement(runner, store, &journal, paths);
        let observed = inspect()?;
        let commit = journal.commit.as_deref().unwrap();
        let disposition = match observed.upstream_tip.as_deref() {
            Some(tip) if tip == commit && observed.head == commit => "delivered",
            Some(_) => "delivered and superseded",
            None if observed.head == commit => "committed locally",
            None => "superseded locally",
        };
        eprintln!(
            "Transaction {} ({:?}): {disposition}. Commit {commit}, HEAD {}.",
            journal.transaction_id, observed.from, observed.head
        );
        if let (Some(upstream), Some(tip)) = (&journal.upstream, &observed.upstream_tip) {
            eprintln!(
                "Recorded upstream {}/{} at {tip}.",
                upstream.remote, upstream.branch
            );
        }
        eprintln!(
            "Live lock {} (candidate {}).",
            observed.lock_hash, journal.candidate_lock_hash
        );
        if let (Some(system), Some(candidate)) = (&observed.system, &journal.built_closure) {
            eprintln!(
                "Current system and profile {}. Recorded candidate {}.",
                system.current_closure.as_ref().unwrap().display(),
                candidate.display()
            );
        }
        eprintln!(
            "Archive this journal and its lock evidence and release the pending update. Type RETIRE to confirm you have checked system health and manually reconciled this transaction."
        );
        if !confirm()? {
            return Err(WorkflowError::Recovery("retirement cancelled".into()));
        }
        if store.load()? != journal || inspect()? != observed {
            return Err(WorkflowError::Recovery(
                "state changed during confirmation; run --retire again".into(),
            ));
        }
        journal.retirement = Some(observed);
        journal.phase = Phase::Retired;
        store.save(&journal)?;
    }
    // The durable acknowledgement authorizes only evidence archival on retry.
    if !journal.checkout_staging() {
        ExchangePaths::for_journal(store, &journal, paths.lock_inspector)?
            .verify_displaced(&journal)?;
    }
    retire(store, &journal, paths.lock_inspector)
}

fn inspect_retirement<R: CommandRunner>(
    runner: &R,
    store: &JournalStore,
    journal: &Journal,
    paths: &SystemPaths,
) -> Result<Retirement, WorkflowError> {
    let from = journal.recovery_from.unwrap_or(journal.phase);
    if !journal.can_retire_from(from) {
        return Err(WorkflowError::Recovery(
            "unsupported retirement state; use --resume or the manual recovery instructions".into(),
        ));
    }
    let state = git::preflight_retire(runner, &journal.repository, journal.upstream.is_some())
        .map_err(RevalidationError::from)?;
    let tx = Transaction {
        runner,
        store,
        state: &state,
        paths: journal.publish().is_none().then_some(paths),
        lock_inspector: paths.lock_inspector,
        journal: journal.clone(),
    };
    tx.check_repository_identity()?;
    if state.branch != journal.branch {
        return Err(tx.manual("current branch differs from recorded branch"));
    }
    let commit = journal.commit.as_deref().unwrap();
    tx.verify_commit_contents(commit)?;
    if hash(&tx.git_bytes(["show", &format!("{}:flake.lock", journal.original_head)])?)
        != journal.original_lock_hash
    {
        return Err(tx.manual("original commit and lock backup disagree"));
    }
    ExchangePaths::for_journal(store, journal, paths.lock_inspector)?.verify_displaced(journal)?;
    tx.verify_candidate_builds()?;
    if let Some(revision) = journal.publish().and_then(|p| p.revision.as_ref()) {
        tx.verify_publish_roots(&revision.closures, true)?;
    }
    let system = tx.paths.map(checked_system).transpose()?;
    if system
        .as_ref()
        .is_some_and(|s| s.current_closure != s.profile_closure)
    {
        return Err(tx.manual("current system and profile disagree"));
    }
    let lock_hash = hash(&paths.lock_inspector.open(&state.root.join("flake.lock"))?.1);
    if lock_hash != hash(&tx.git_bytes(["show", &format!("{}:flake.lock", state.head)])?) {
        return Err(tx.manual("live lock does not match current HEAD"));
    }
    let ancestor = |a: &str, b: &str| -> Result<bool, WorkflowError> {
        let result = runner.run(
            &CommandSpec::new("git")
                .args(["merge-base", "--is-ancestor", a, b])
                .cwd(&state.root),
        )?;
        match result.code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(tx.manual(
                "unverifiable ancestry; history for the observed tips must be available locally",
            )),
        }
    };
    if !ancestor(commit, &state.head)? {
        return Err(tx.manual("divergent local history; retirement refused"));
    }
    let tip = if journal.upstream.is_some() {
        let (_, tip) = tx
            .observe_upstream()
            .map_err(|e| WorkflowError::Recovery(format!("unverifiable upstream: {e}")))?;
        let tip =
            tip.ok_or_else(|| tx.manual("unverifiable upstream: recorded branch is missing"))?;
        if !ancestor(commit, &tip)?
            || !(ancestor(&state.head, &tip)? || ancestor(&tip, &state.head)?)
        {
            return Err(tx.manual("divergent or undelivered upstream history; retirement refused"));
        }
        Some(tip)
    } else {
        None
    };
    Ok(Retirement {
        from,
        head: state.head,
        upstream_tip: tip,
        system,
        lock_hash,
    })
}
