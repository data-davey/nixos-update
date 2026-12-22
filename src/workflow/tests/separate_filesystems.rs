use super::*;
use crate::transaction::{fail_next_boundary, fail_next_write_of};
use tempfile::{NamedTempFile, TempDir};

// Package builders need not provide a writable second mount. CI and local
// acceptance runs can require a specific mount (or subvolume) explicitly.
fn separate_state(checkout: &Path) -> Option<TempDir> {
    let required = std::env::var_os("NIXOS_UPDATE_TEST_STATE_PARENT");
    let parent = required
        .as_deref()
        .map(Path::new)
        .unwrap_or(Path::new("/dev/shm"));
    let state = match tempfile::tempdir_in(parent) {
        Ok(dir) => dir,
        Err(err) if required.is_none() => {
            eprintln!(
                "second test filesystem unavailable at {}: {err}",
                parent.display()
            );
            return None;
        }
        Err(err) => panic!("cannot create test state under {}: {err}", parent.display()),
    };
    let left = NamedTempFile::new_in(checkout.join(".git")).unwrap();
    let right = NamedTempFile::new_in(state.path()).unwrap();
    match rename_with_flags(left.path(), right.path(), libc::RENAME_EXCHANGE) {
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => Some(state),
        Ok(()) if required.is_none() => None,
        result => panic!("expected a real cross-device exchange failure: {result:?}"),
    }
}

fn stage(journal: &Journal) -> PathBuf {
    assert!(journal.checkout_staging());
    journal
        .repository
        .join(".git")
        .join(format!("nixos-update-{}", journal.transaction_id))
}

#[test]
fn durability_failures_preserve_evidence_and_gate_resume() {
    use Boundary::*;
    for (boundary, phase, exchanged, resumable) in [
        (StageParentSync, Phase::Prepared, false, false),
        (CandidateFileSync, Phase::BuildStarted, false, false),
        (CandidateDirectorySync, Phase::BuildStarted, false, false),
        (BeforeExchange, Phase::LockInstallStarted, false, false),
        (ExchangeLiveSync, Phase::LockInstallStarted, true, true),
        (ExchangeStageSync, Phase::LockInstallStarted, true, true),
        (ArchiveSync, Phase::Completed, true, true),
        (UnlinkSync, Phase::Completed, true, true),
        (RemovalSync, Phase::Completed, true, true),
    ] {
        let (_repo, _same, _system, cli, state, baseline, candidate, fake, paths, _, _, original) =
            setup(false);
        let Some(second) = separate_state(&state.root) else {
            return;
        };
        let store = JournalStore::new(second.path().join("active"));
        let live = state.root.join("flake.lock");
        let original_id = FileIdentity::from(&fs::metadata(&live).unwrap());
        fail_next_boundary(boundary);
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
            error.to_string().contains("injected failure"),
            "{boundary:?}: {error}"
        );
        let journal = store.load().unwrap();
        assert_eq!(journal.phase, phase);
        assert_eq!(fs::read(store.original_lock_path()).unwrap(), original);
        assert_eq!(
            fs::read(store.candidate_lock_path()).unwrap(),
            candidate.lock()
        );
        let directory = stage(&journal);
        if exchanged {
            assert_eq!(fs::read(&live).unwrap(), candidate.lock());
            if phase != Phase::Completed {
                assert_eq!(
                    FileIdentity::from(&fs::metadata(directory.join("displaced.lock")).unwrap()),
                    original_id
                );
            }
        } else {
            assert_eq!(
                FileIdentity::from(&fs::metadata(&live).unwrap()),
                original_id
            );
        }

        let recovery = resume(&fake, &store, &state, &paths);
        assert_eq!(recovery.is_ok(), resumable, "{boundary:?}: {recovery:?}");
        assert_eq!(store.exists(), !resumable);
        assert_eq!(directory.exists(), !resumable);
        let activations = fake
            .calls
            .borrow()
            .iter()
            .filter(|call| call.program == "sudo")
            .count();
        assert_eq!(activations, usize::from(resumable));
        if resumable {
            let retired = JournalStore::new(
                second
                    .path()
                    .join(format!("retired-{}", journal.transaction_id)),
            );
            assert_eq!(retired.load().unwrap().phase, Phase::Completed);
            assert_eq!(
                fs::read(retired.directory().join("displaced.lock")).unwrap(),
                original
            );
            assert_eq!(fs::read(retired.original_lock_path()).unwrap(), original);
        }
    }
}

#[test]
fn recovery_checks_both_names_and_the_staging_directory_before_acting() {
    for (failed, phase) in [
        (Phase::LockInstallStarted, Phase::Built),
        (Phase::LockInstalled, Phase::LockInstallStarted),
        (Phase::ActivationStarted, Phase::LockInstalled),
    ] {
        let (_repo, _same, _system, cli, state, baseline, candidate, fake, paths, _, _, _) =
            setup(false);
        let Some(second) = separate_state(&state.root) else {
            return;
        };
        let store = JournalStore::new(second.path().join("active"));
        fail_next_write_of(failed);
        assert!(matches!(
            run_update(
                &fake,
                &cli,
                &state,
                &baseline,
                &candidate,
                "host",
                &paths,
                store.directory()
            ),
            Err(WorkflowError::Journal(_))
        ));
        let journal = store.load().unwrap();
        assert_eq!(journal.phase, phase);
        let mut invalid = journal.clone();
        invalid.staging_id = None;
        assert!(matches!(
            store.save(&invalid),
            Err(JournalError::Corrupt(_))
        ));
        invalid = journal.clone();
        invalid.exchange = None;
        assert!(matches!(
            store.save(&invalid),
            Err(JournalError::Corrupt(_))
        ));
        invalid = journal.clone();
        invalid.transaction_id = "../other".into();
        assert!(matches!(
            store.save(&invalid),
            Err(JournalError::Corrupt(_))
        ));
        let directory = stage(&journal);
        let displaced = directory.join("displaced.lock");
        let bytes = fs::read(&displaced).unwrap();
        let live = fs::read(state.root.join("flake.lock")).unwrap();
        let saved = directory.with_extension("saved");
        let refuse = || {
            assert!(resume(&fake, &store, &state, &paths).is_err());
            assert_eq!(fs::read(state.root.join("flake.lock")).unwrap(), live);
            assert_eq!(store.load().unwrap(), journal);
            assert!(
                fake.calls
                    .borrow()
                    .iter()
                    .all(|call| call.program != "sudo")
            );
        };
        fs::rename(&directory, &saved).unwrap();
        refuse();
        symlink(&saved, &directory).unwrap();
        refuse();
        fs::remove_file(&directory).unwrap();
        std::fs::DirBuilder::new().create(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        fs::copy(saved.join("displaced.lock"), &displaced).unwrap();
        refuse();
        fs::remove_file(&displaced).unwrap();
        fs::remove_dir(&directory).unwrap();
        fs::rename(&saved, &directory).unwrap();
        fs::rename(&displaced, &saved).unwrap();
        refuse();
        symlink(&saved, &displaced).unwrap();
        refuse();
        fs::remove_file(&displaced).unwrap();
        fs::copy(&saved, &displaced).unwrap();
        refuse(); // Same bytes, different inode.
        fs::remove_file(&displaced).unwrap();
        fs::rename(&saved, &displaced).unwrap();
        fs::write(&displaced, b"external edit").unwrap();
        refuse(); // Same inode, different bytes.
        fs::write(&displaced, bytes).unwrap();
        resume(&fake, &store, &state, &paths).unwrap();
        assert!(!directory.exists());
    }
}

#[test]
fn terminal_cleanup_requires_a_verified_archive_before_releasing_evidence() {
    let (_repo, _same, _system, cli, state, baseline, candidate, fake, paths, _, _, original) =
        setup(false);
    let Some(second) = separate_state(&state.root) else {
        return;
    };
    let store = JournalStore::new(second.path().join("active"));
    fail_next_boundary(Boundary::ArchiveSync);
    assert!(
        run_update(
            &fake,
            &cli,
            &state,
            &baseline,
            &candidate,
            "host",
            &paths,
            store.directory()
        )
        .is_err()
    );
    let journal = store.load().unwrap();
    assert_eq!(journal.phase, Phase::Completed);
    let archive = store.directory().join("displaced.lock");
    let displaced = stage(&journal).join("displaced.lock");
    assert_eq!(fs::read(&archive).unwrap(), original);
    assert_eq!(fs::metadata(&archive).unwrap().mode() & 0o777, 0o600);
    fs::write(&archive, b"external edit").unwrap();
    assert!(retire(&store, &journal, LockInspector::Fixture).is_err());
    assert_eq!(fs::read(&displaced).unwrap(), original);
    fs::remove_file(&archive).unwrap();
    let saved = stage(&journal).with_extension("saved");
    fs::rename(&displaced, &saved).unwrap();
    assert!(retire(&store, &journal, LockInspector::Fixture).is_err());
    symlink(&saved, &archive).unwrap();
    assert!(retire(&store, &journal, LockInspector::Fixture).is_err());
    assert_eq!(fs::read(&saved).unwrap(), original);
    fs::remove_file(&archive).unwrap();
    fs::rename(&saved, &displaced).unwrap();
    retire(&store, &journal, LockInspector::Fixture).unwrap();
    assert!(!stage(&journal).exists());
    assert!(!store.exists());
}

#[test]
fn build_activation_commit_and_uncertain_push_failures() {
    for (fails_build, expected) in [
        (true, Phase::Aborted),
        (false, Phase::ActivationStarted),
        (false, Phase::CommitStarted),
        (false, Phase::PushStarted),
    ] {
        let (_repo, _same, _system, _, state, baseline, candidate, fake, paths, _, _, original) =
            setup(fails_build);
        let Some(second) = separate_state(&state.root) else {
            return;
        };
        let remote = tempfile::tempdir().unwrap();
        let state = configure_publish_upstream(&state, remote.path());
        let cli = Cli::try_parse_from(["nixos-update", "--host", "host", "--push"]).unwrap();
        fake.fail_activation
            .set(expected == Phase::ActivationStarted);
        fake.fail_commit.set(expected == Phase::CommitStarted);
        fake.lose_push_result.set(expected == Phase::PushStarted);
        let store = JournalStore::new(second.path().join("active"));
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
        if fails_build {
            assert_eq!(error.exit_code(), 5);
            assert!(!store.exists());
            assert_eq!(fs::read(state.root.join("flake.lock")).unwrap(), original);
            assert!(fs::read_dir(state.root.join(".git")).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .as_bytes()
                    .starts_with(b"nixos-update-")
            }));
        } else {
            let journal = store.load().unwrap();
            assert_eq!(journal.recovery_from, Some(expected));
            assert_eq!(
                fs::read(stage(&journal).join("displaced.lock")).unwrap(),
                original
            );
            assert_eq!(
                fs::read(state.root.join("flake.lock")).unwrap(),
                candidate.lock()
            );
            let result = resume(&fake, &store, &state, &paths);
            if expected == Phase::PushStarted {
                result.unwrap();
                assert!(!store.exists());
            } else {
                assert!(result.is_err());
                assert_eq!(store.load().unwrap(), journal);
            }
            assert_eq!(
                fake.calls
                    .borrow()
                    .iter()
                    .filter(|call| call.program == "git" && call.args[0] == "push")
                    .count(),
                usize::from(expected == Phase::PushStarted)
            );
        }
    }
}

#[test]
fn publish_resumes_the_verified_commit_and_cleans_staging() {
    let (_repo, _same, _system, _, state, baseline, candidate, fake, paths, _, _, original) =
        setup(false);
    let Some(second) = separate_state(&state.root) else {
        return;
    };
    let remote = tempfile::tempdir().unwrap();
    let state = configure_publish_upstream(&state, remote.path());
    let cli = Cli::try_parse_from(["nixos-update", "--publish", "--all-hosts", "--push"]).unwrap();
    let hosts = vec!["db.prod".into(), "web".into()];
    let store = JournalStore::new(second.path().join("active"));
    fail_next_write_of(Phase::RevisionValidationStarted);
    assert!(matches!(
        run_publish_with_inspector(
            &fake,
            &cli,
            &state,
            &baseline,
            &candidate,
            hosts,
            store.directory(),
            LockInspector::Fixture
        ),
        Err(WorkflowError::Journal(_))
    ));
    let journal = store.load().unwrap();
    assert_eq!(journal.phase, Phase::Committed);
    assert_eq!(
        fs::read(stage(&journal).join("displaced.lock")).unwrap(),
        original
    );
    let state = git::preflight_resume(&SystemRunner, &state.root, &journal).unwrap();
    assert!(
        resume(&fake, &store, &state, &paths)
            .unwrap()
            .contains("pushed to")
    );
    assert!(!stage(&journal).exists());
    assert!(!store.exists());
    assert_eq!(
        git::git_text(
            &SystemRunner,
            &state.root,
            ["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]
        )
        .unwrap(),
        "flake.lock"
    );
    assert_eq!(
        git::git_text(
            &SystemRunner,
            remote.path(),
            ["rev-parse", "refs/heads/main"]
        )
        .unwrap(),
        journal.commit.unwrap()
    );
}

#[test]
fn confirmed_retirement_recovers_after_displaced_inode_unlink() {
    let (_repo, _same, _system, _, initial, baseline, candidate, fake, paths, _, _, original) =
        setup(false);
    let Some(second) = separate_state(&initial.root) else {
        return;
    };
    let receiver = tempfile::tempdir().unwrap();
    let state = configure_publish_upstream(&initial, receiver.path());
    let store = JournalStore::new(second.path().join("active"));
    let cli = Cli::try_parse_from(["update", "--push"]).unwrap();
    fail_next_write_of(Phase::PushStarted);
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
    let pending = store.load().unwrap();
    assert_eq!(pending.phase, Phase::Committed);
    git::git_text(&SystemRunner, &state.root, ["push", "origin", "main"]).unwrap();
    let directory = stage(&pending);
    let saved = directory.with_extension("saved");
    fs::rename(&directory, &saved).unwrap();
    fs::create_dir(&directory).unwrap();
    assert!(
        retire_reconciled(&fake, &store, &state.root, &paths, || panic!(
            "substituted staging"
        ))
        .is_err()
    );
    fs::remove_dir(&directory).unwrap();
    fs::rename(saved, &directory).unwrap();
    fail_next_boundary(Boundary::UnlinkSync);
    assert!(retire_reconciled(&fake, &store, &state.root, &paths, || Ok(true)).is_err());
    assert_eq!(store.load().unwrap().phase, Phase::Retired);
    assert!(!directory.join("displaced.lock").exists());
    assert_eq!(
        fs::read(store.directory().join("displaced.lock")).unwrap(),
        original
    );
    retire_reconciled(&fake, &store, &state.root, &paths, || {
        panic!("already confirmed")
    })
    .unwrap();
    assert!(!directory.exists());
    assert!(!store.exists());
    let archive = JournalStore::new(
        second
            .path()
            .join(format!("retired-{}", pending.transaction_id)),
    );
    assert_eq!(archive.load().unwrap().phase, Phase::Retired);
    assert_eq!(
        fs::read(archive.directory().join("displaced.lock")).unwrap(),
        original
    );
}
