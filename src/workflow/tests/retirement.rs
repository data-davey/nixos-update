use super::*;
use crate::transaction::{fail_next_boundary, fail_next_write_of};

#[test]
fn retirement_preserves_delivered_and_superseded_transactions() {
    for superseded in [false, true] {
        let (repo, state_dir, system, _, initial, baseline, candidate, fake, paths, _, _, original) =
            setup(false);
        let receiver = tempfile::tempdir().unwrap();
        let remote = receiver.path().join("origin");
        fs::create_dir(&remote).unwrap();
        let state = configure_publish_upstream(&initial, &remote);
        let cli = Cli::try_parse_from(["update", "--push"]).unwrap();
        let store = JournalStore::new(state_dir.path().join("active"));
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
        let journal = store.load().unwrap();
        assert_eq!(journal.phase, Phase::Committed);
        let git = |args: &[&str]| {
            let result = crate::command::test_git_command()
                .args(args)
                .current_dir(repo.path())
                .output()
                .unwrap();
            assert!(result.status.success(), "{args:?}");
        };

        // A sibling of the recorded commit is present locally but excludes it.
        git(&["switch", "-qc", "sibling", &journal.original_head]);
        git(&["commit", "-qm", "unrelated", "--allow-empty"]);
        git(&["push", "origin", "sibling:main"]);
        git(&["switch", "-q", "main"]);
        let rejected = || {
            retire_reconciled(&fake, &store, repo.path(), &paths, || {
                panic!("unexpected prompt")
            })
            .unwrap_err()
            .to_string()
        };
        assert!(rejected().contains("divergent"));
        let offline = receiver.path().join("offline");
        fs::rename(&remote, &offline).unwrap();
        assert!(rejected().contains("unverifiable upstream"));
        fs::rename(offline, &remote).unwrap();
        git(&["push", "--force", "origin", "main"]); // fixture owner resolves the divergence
        let lock = repo.path().join("flake.lock");
        if superseded {
            let later = system.path().join("later-system");
            create_closure(&later);
            for link in [&paths.current_system, &paths.system_profile] {
                fs::remove_file(link).unwrap();
                symlink(&later, link).unwrap();
            }
            // Replace the live inode as a subsequent lock installation would.
            fs::remove_file(&lock).unwrap();
            let newer = String::from_utf8(candidate.lock().to_vec())
                .unwrap()
                .replace("newrev00", "laterrev");
            fs::write(&lock, newer).unwrap();
            git(&["commit", "-qam", "later update"]);
            git(&["push", "origin", "main"]);
        }
        let snapshot = || {
            (
                git::safety_snapshot(&SystemRunner, repo.path()).unwrap(),
                FileIdentity::from(&fs::metadata(&lock).unwrap()),
                checked_system(&paths).unwrap(),
                git::git_text(&SystemRunner, &remote, ["rev-parse", "main"]).unwrap(),
            )
        };
        let before = snapshot();
        let displaced = displaced_path(&store, &journal);
        let retained = displaced.with_extension("retained");
        fs::rename(&displaced, &retained).unwrap();
        rejected();
        fs::copy(&retained, &displaced).unwrap();
        assert!(rejected().contains("identity"));
        fs::rename(retained, displaced).unwrap();

        fake.calls.borrow_mut().clear();
        assert!(
            retire_reconciled(&fake, &store, repo.path(), &paths, || Ok(false))
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
        assert_eq!(journal, store.load().unwrap());
        fail_next_boundary(Boundary::RetireRename);
        assert!(retire_reconciled(&fake, &store, repo.path(), &paths, || Ok(true)).is_err());
        assert_eq!(store.load().unwrap().phase, Phase::Retired);
        retire_reconciled(&fake, &store, repo.path(), &paths, || {
            panic!("already confirmed")
        })
        .unwrap();
        assert!(!store.exists());
        assert_eq!(snapshot(), before);
        let archived = JournalStore::new(
            state_dir
                .path()
                .join(format!("retired-{}", journal.transaction_id)),
        );
        let record = archived.load().unwrap();
        assert_eq!(record.phase, Phase::Retired);
        assert_eq!(record.push_receipt, None);
        let evidence = record.retirement.unwrap();
        assert_eq!(evidence.head, before.0.head);
        assert_eq!(evidence.upstream_tip, Some(before.3));
        assert_eq!(evidence.system, Some(before.2));
        assert_eq!(fs::read(archived.original_lock_path()).unwrap(), original);
        assert_eq!(
            fs::read(archived.candidate_lock_path()).unwrap(),
            candidate.lock()
        );
        assert_eq!(
            fs::read(archived.directory().join("displaced.lock")).unwrap(),
            original
        );
        assert!(fake.calls.borrow().iter().all(|c| c.program == "git"
            && !["commit", "push", "reset", "add"].contains(&c.args[0].to_str().unwrap())));
        if superseded {
            let (next, _) = preflight(&SystemRunner, repo.path(), true, true).unwrap();
            let source = nix::materialize(&fake, repo.path(), &next.head).unwrap();
            let next_candidate = nix::resolve(&fake, source, &[]).unwrap();
            run_update(
                &fake,
                &cli,
                &next,
                &before.0,
                &next_candidate,
                "host",
                &paths,
                store.directory(),
            )
            .unwrap();
            assert!(!store.exists());
        }
    }
}

#[test]
fn retirement_of_a_local_only_commit_needs_no_remote() {
    let (repo, state_dir, _system, _, state, baseline, candidate, fake, paths, _, _, _) =
        setup(false);
    let store = JournalStore::new(state_dir.path().join("active"));
    let cli = Cli::try_parse_from(["update"]).unwrap();
    fail_next_write_of(Phase::Completed);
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
    retire_reconciled(&fake, &store, repo.path(), &paths, || Ok(true)).unwrap();
    let archive = JournalStore::new(
        state_dir
            .path()
            .join(format!("retired-{}", journal.transaction_id)),
    );
    let record = archive.load().unwrap();
    assert_eq!(record.retirement.unwrap().upstream_tip, None);
    assert_eq!(record.push_receipt, None);
}
