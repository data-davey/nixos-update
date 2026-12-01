use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const LOCK: &str = r#"{"version":7,"root":"root","nodes":{"root":{}}}"#;

fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .current_dir(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn initialize_checkout(repo: &Path) {
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.name", "Fixture"]);
    git(repo, &["config", "user.email", "fixture@example.invalid"]);
    fs::write(repo.join("flake.nix"), "{}").unwrap();
    fs::write(repo.join("flake.lock"), LOCK).unwrap();
    git(repo, &["add", "flake.nix", "flake.lock"]);
    git(repo, &["commit", "-qm", "fixture"]);
}

#[test]
fn check_no_changes_preserves_live_git_and_rejects_unknown_selector() {
    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("checkout with spaces");
    let bin = fixture.path().join("bin");
    let state = fixture.path().join("state");
    for directory in [&repo, &bin, &state] {
        fs::create_dir(directory).unwrap();
    }
    initialize_checkout(&repo);
    let script = bin.join("nix");
    fs::write(
        &script,
        "#!/bin/sh\ntest \"$1 $2\" = 'flake update' || exit 91\ncp flake.lock \"$6\"\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let initial_index = fs::read(repo.join(".git/index")).unwrap();
    let initial_refs = git(&repo, &["show-ref"]);
    let parent_path = std::env::var_os("PATH").unwrap();
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&parent_path)))
            .unwrap();
    let cli = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nixos-update"));
        command
            .env("XDG_STATE_HOME", &state)
            .env("PATH", &path)
            .arg("--flake")
            .arg(&repo)
            .args(args);
        command
    };
    let checked = cli(&["--check"]).output().unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    assert!(String::from_utf8_lossy(&checked.stdout).contains("Inputs: no changes"));
    let git_override = cli(&["--check"])
        .env("GIT_DIR", repo.join(".git"))
        .output()
        .unwrap();
    assert_eq!(git_override.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&git_override.stderr)
            .contains("inherited Git environment overrides are unsupported")
    );
    let bad = cli(&["--check", "--input", "misspelled"]).output().unwrap();
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unsupported input selector"));
    assert_eq!(fs::read(repo.join("flake.lock")).unwrap(), LOCK.as_bytes());
    assert_eq!(fs::read(repo.join(".git/index")).unwrap(), initial_index);
    assert_eq!(git(&repo, &["show-ref"]), initial_refs);
    fs::write(
        &script,
        "#!/bin/sh\nprintf '%s\\n' 'https://fixture:very-secret@example.invalid' >&2\nexit 1\n",
    )
    .unwrap();
    let failed = cli(&["--check"]).output().unwrap();
    assert_eq!(failed.status.code(), Some(4));
    let error = String::from_utf8_lossy(&failed.stderr);
    assert!(error.contains("diagnostics withheld"));
    assert!(!error.contains("very-secret"));
    assert!(!state.join("nixos-update/active").exists());
    fs::write(
        &script,
        r#"#!/bin/sh
trap 'touch "$XDG_STATE_HOME/child-cancelled"; exit 130' INT
touch "$XDG_STATE_HOME/child-ready"
i=0
while [ "$i" -lt 120 ]; do sleep 0.1; i=$((i + 1)); done
exit 99
"#,
    )
    .unwrap();
    let mut child = cli(&["--check"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id() as libc::pid_t;
    let ready = state.join("child-ready");
    let cancelled = state.join("child-cancelled");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready.exists() && Instant::now() < deadline {
        assert!(
            child.try_wait().unwrap().is_none(),
            "updater exited before the fixture child was ready"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let signal_sent = unsafe { libc::kill(pid, libc::SIGINT) } == 0;
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("updater failed to cancel its child");
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(signal_sent && ready.exists() && cancelled.exists());
    assert_eq!(status.code(), Some(4));
    assert_eq!(fs::read(repo.join("flake.lock")).unwrap(), LOCK.as_bytes());
}

#[test]
fn updater_for_two_checkout_paths_contends_for_the_same_host_lock() {
    use fs2::FileExt;
    use std::os::unix::fs::OpenOptionsExt;
    let fixture = tempfile::tempdir().unwrap();
    let state = fixture.path().join("state");
    let state_root = state.join("nixos-update");
    fs::create_dir(&state).unwrap();
    fs::create_dir(&state_root).unwrap();
    fs::set_permissions(&state_root, fs::Permissions::from_mode(0o700)).unwrap();
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(state_root.join("host.lock"))
        .unwrap();
    lock.try_lock_exclusive().unwrap();
    for checkout in ["first", "second"] {
        let checkout = fixture.path().join(checkout);
        fs::create_dir(&checkout).unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_nixos-update"))
            .args(["--no-commit", "--flake"])
            .arg(checkout)
            .env("XDG_STATE_HOME", &state)
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(9),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stderr).contains("host transaction lock"));
    }
    FileExt::unlock(&lock).unwrap();
    let after_release = Command::new(env!("CARGO_BIN_EXE_nixos-update"))
        .args(["--no-commit", "--flake"])
        .arg(fixture.path().join("second"))
        .env("XDG_STATE_HOME", &state)
        .output()
        .unwrap();
    assert_eq!(
        after_release.status.code(),
        Some(3),
        "released lock should allow Git preflight"
    );
}

#[test]
#[ignore = "subprocess entry point for the detached descendant test"]
fn detached_fixture() {
    let Some(state) = std::env::var_os("NIXOS_UPDATE_DESCENDANT_TEST_STATE") else {
        return;
    };
    let state = std::path::PathBuf::from(state);
    assert!(unsafe { libc::setsid() } > 0);
    fs::write(state.join("descendant-ready"), b"ready").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !state.join("release-descendant").exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let _ = fs::write(state.join("descendant-done"), b"done");
}

#[test]
fn updater_stops_for_detached_descendants_with_or_without_inherited_pipes() {
    for keep_pipes in [true, false] {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("checkout");
        let bin = fixture.path().join("bin");
        let state = fixture.path().join("state");
        for directory in [&repo, &bin, &state] {
            fs::create_dir(directory).unwrap();
        }
        initialize_checkout(&repo);
        let script = bin.join("nix");
        let redirect = if keep_pipes { "" } else { ">/dev/null 2>&1" };
        let script_bytes = format!(
            r#"#!/bin/sh
cp flake.lock "$6" || exit 1
"$NIXOS_UPDATE_DESCENDANT_TEST_BIN" --exact detached_fixture --ignored {redirect} </dev/null &
i=0
while [ ! -e "$NIXOS_UPDATE_DESCENDANT_TEST_STATE/descendant-ready" ] && [ "$i" -lt 100 ]; do
    sleep 0.02
    i=$((i + 1))
done
test -e "$NIXOS_UPDATE_DESCENDANT_TEST_STATE/descendant-ready"
"#
        );
        fs::write(&script, script_bytes).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let parent_path = std::env::var_os("PATH").unwrap();
        let path =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&parent_path)))
                .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_nixos-update"))
            .args(["--check", "--flake"])
            .arg(&repo)
            .env("PATH", path)
            .env("XDG_STATE_HOME", &state)
            .env("NIXOS_UPDATE_DESCENDANT_TEST_STATE", &state)
            .env(
                "NIXOS_UPDATE_DESCENDANT_TEST_BIN",
                std::env::current_exe().unwrap(),
            )
            .output()
            .unwrap();
        let descendant_was_running = !state.join("descendant-done").exists();
        fs::write(state.join("release-descendant"), b"release").unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(4), "{error}");
        assert!(
            error.contains("descendants are still running or output pipes remain open"),
            "{error}"
        );
        assert!(
            descendant_was_running,
            "the updater waited for the detached process to exit"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while !state.join("descendant-done").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(state.join("descendant-done").exists());
        assert_eq!(fs::read(repo.join("flake.lock")).unwrap(), LOCK.as_bytes());
    }
}
