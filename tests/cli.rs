use std::{
    ffi::OsString,
    fs,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{PermissionsExt, chown},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const LOCK: &str = r#"{"version":7,"root":"root","nodes":{"root":{}}}"#;
const FIXTURE_UID: u32 = 65534;
const FIXTURE_GID: u32 = 65534;

// A concurrent fork can briefly inherit a writable fixture descriptor before
// exec closes it. Retry only ETXTBSY, which means execution has not started.
fn retry_executable_busy<T>(mut launch: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match launch() {
            Err(error)
                if error.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

fn updater() -> Command {
    let binary = std::env::var_os("NIXOS_UPDATE_CLI_FIXTURE_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_nixos-update").into());
    Command::new(binary)
}

fn running_as_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

fn rerun_unprivileged(test: &str) -> bool {
    if !running_as_root() {
        return false;
    }

    // The target directory may be inside a private root home. Stage only the
    // executables in a temporary directory accessible to the fixture user.
    let staging = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let test_binary = staging.path().join("cli-tests");
    let updater_binary = staging.path().join("nixos-update");
    fs::copy(std::env::current_exe().unwrap(), &test_binary).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_nixos-update"), &updater_binary).unwrap();
    for binary in [&test_binary, &updater_binary] {
        fs::set_permissions(binary, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let workspace = staging.path();
    chown(workspace, Some(FIXTURE_UID), Some(FIXTURE_GID)).unwrap();

    let output = Command::new(&test_binary)
        .args(["--exact", test])
        .uid(FIXTURE_UID)
        .gid(FIXTURE_GID)
        .current_dir(workspace)
        .env("HOME", workspace)
        .env("TMPDIR", workspace)
        .env("XDG_CONFIG_HOME", workspace)
        .env("NIXOS_UPDATE_CLI_FIXTURE_BINARY", &updater_binary)
        .output()
        .expect("could not launch CLI fixture as an ordinary user");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed; 0 failed"),
        "unprivileged CLI fixture {test} failed: {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    true
}

#[test]
fn production_cli_rejects_root() {
    if running_as_root() {
        let result = Command::new(env!("CARGO_BIN_EXE_nixos-update"))
            .arg("--check")
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(3));
        assert!(String::from_utf8_lossy(&result.stderr).contains("must run as an ordinary user"));
    }
}

struct FixtureCommands {
    bin: PathBuf,
    home: PathBuf,
    path: OsString,
    original_path: OsString,
}

impl FixtureCommands {
    fn new(root: &Path) -> Self {
        let bin = root.join("bin");
        let home = root.join("home");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&home).unwrap();

        // Apply Git's config overrides in the Git subprocess. The real CLI
        // must still reject GIT_* overrides in its own environment.
        let git = bin.join("git");
        fs::write(
            &git,
            r#"#!/bin/sh
export PATH="$NIXOS_UPDATE_FIXTURE_ORIGINAL_PATH"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_ATTR_NOSYSTEM=1
exec git "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();

        let original_path = std::env::var_os("PATH").unwrap();
        let path = std::env::join_paths(
            std::iter::once(bin.clone()).chain(std::env::split_paths(&original_path)),
        )
        .unwrap();
        Self {
            bin,
            home,
            path,
            original_path,
        }
    }

    fn configure(&self, mut command: Command) -> Command {
        command
            .env("PATH", &self.path)
            .env("NIXOS_UPDATE_FIXTURE_ORIGINAL_PATH", &self.original_path)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.home);
        command
    }

    fn updater(&self) -> Command {
        self.configure(updater())
    }

    fn git(&self, repo: &Path, args: &[&str]) -> Vec<u8> {
        let mut command = self.configure(Command::new("git"));
        command.current_dir(repo).args(args);
        let output = retry_executable_busy(|| command.output()).unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn initialize_checkout(&self, repo: &Path) {
        self.git(repo, &["init", "-q", "-b", "main", "--template="]);
        self.git(repo, &["config", "user.name", "Fixture"]);
        self.git(repo, &["config", "user.email", "fixture@example.invalid"]);
        fs::write(repo.join("flake.nix"), "{}").unwrap();
        fs::write(repo.join("flake.lock"), LOCK).unwrap();
        self.git(repo, &["add", "flake.nix", "flake.lock"]);
        self.git(repo, &["commit", "-qm", "fixture"]);
    }
}

#[test]
fn input_resolution_rate_limits_are_reported_safely() {
    if rerun_unprivileged("input_resolution_rate_limits_are_reported_safely") {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("checkout");
    let state = fixture.path().join("state");
    fs::create_dir(&repo).unwrap();
    let commands = FixtureCommands::new(fixture.path());
    commands.initialize_checkout(&repo);
    let script = commands.bin.join("nix");
    fs::write(
        &script,
        r#"#!/bin/sh
test "$1 $2" = 'flake update' || exit 91
echo "unable to download 'https://user:fixture-secret@api.github.com/private-path'" >&2
echo 'Authorization: Bearer fixture-token' >&2
echo "$FIXTURE_DIAGNOSTIC" >&2
if [ "$FIXTURE_EXIT" = 0 ]; then cp flake.lock "$6" || exit 92; fi
exit "$FIXTURE_EXIT"
"#,
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let resolve = |args: &[&str], diagnostic: &str, exit: &str| {
        let output = commands
            .updater()
            .env("XDG_STATE_HOME", &state)
            .env("FIXTURE_DIAGNOSTIC", diagnostic)
            .env("FIXTURE_EXIT", exit)
            .arg("--flake")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        for stream in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(stream);
            for private in [
                "https://",
                "private-path",
                "fixture-secret",
                "Authorization",
                "fixture-token",
                diagnostic,
            ] {
                assert!(!text.contains(private), "subprocess diagnostics leaked");
            }
        }
        output
    };
    for (args, diagnostic) in [
        (&[][..], "HTTP error 403: API rate limit exceeded for test"),
        (
            &["--check"],
            r#"{"message":"You have exceeded a secondary rate limit."}"#,
        ),
        (&["--dry-run", "--verbose"], "HTTP error 429"),
        (&["--build-only"], "HTTP/2 429"),
        (
            &["--publish", "--all-hosts"],
            "HTTP 403 Forbidden\nX-RateLimit-Remaining: 0",
        ),
    ] {
        let output = resolve(args, diagnostic, "1");
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(4), "{args:?}: {error}");
        assert!(
            error.contains("rate limit")
                && error.contains("retrying")
                && error.contains("access-tokens"),
            "{error}"
        );
    }
    for diagnostic in [
        "HTTP error 403: Resource not accessible by integration\nX-RateLimit-Remaining: 42",
        "revision 429 does not exist",
    ] {
        let output = resolve(&["--check"], diagnostic, "1");
        assert_eq!(output.status.code(), Some(4));
        assert!(String::from_utf8_lossy(&output.stderr).contains("diagnostics withheld"));
    }
    let cached = resolve(
        &["--check"],
        "warning: API rate limit exceeded; using cached input",
        "0",
    );
    assert!(cached.status.success());
    assert!(String::from_utf8_lossy(&cached.stdout).contains("Inputs: no changes"));
    let compact = String::from_utf8_lossy(&cached.stderr);
    assert!(compact.contains("nixos-update") && compact.contains("branch main"));
    assert!(!compact.contains("Verify repository concurrency"));
    assert!(!compact.contains("Detect input changes"));
    assert!(!compact.contains("Candidate lock SHA-256"));
    let detailed = resolve(&["--verbose", "--check"], "safe diagnostic", "0");
    let messages = String::from_utf8_lossy(&detailed.stderr);
    assert!(
        messages.find("Resolve flake inputs...").unwrap()
            < messages.find("Detect input changes completed").unwrap()
    );
    assert!(
        messages.find("Detect input changes completed").unwrap()
            < messages.find("Resolve flake inputs completed").unwrap()
    );
    assert!(!messages.contains("Build candidate"));
    let quiet = resolve(&["--quiet", "--check"], "hidden diagnostic", "0");
    assert!(quiet.status.success());
    assert_eq!(String::from_utf8_lossy(&quiet.stderr).lines().count(), 1);
    assert!(String::from_utf8_lossy(&quiet.stdout).contains("Inputs: no changes"));
    assert_eq!(
        resolve(&["--quiet", "--verbose"], "hidden diagnostic", "0")
            .status
            .code(),
        Some(2)
    );
    assert_eq!(fs::read(repo.join("flake.lock")).unwrap(), LOCK.as_bytes());
    assert!(!state.join("nixos-update/active").exists());
}

#[test]
fn read_only_modes_preserve_live_git_and_reject_unknown_selector() {
    if rerun_unprivileged("read_only_modes_preserve_live_git_and_reject_unknown_selector") {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("checkout with spaces ");
    let state = fixture.path().join("state");
    for directory in [&repo, &state] {
        fs::create_dir(directory).unwrap();
    }
    let commands = FixtureCommands::new(fixture.path());
    // Hosted runners can provide filters even for projects that do not use LFS.
    fs::write(
        commands.home.join(".gitconfig"),
        "[filter \"lfs\"]\n    process = git-lfs filter-process\n",
    )
    .unwrap();
    commands.initialize_checkout(&repo);
    let script = commands.bin.join("nix");
    fs::write(
        &script,
        "#!/bin/sh\ntest \"$1 $2\" = 'flake update' || exit 91\ncp flake.lock \"$6\"\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let initial_index = fs::read(repo.join(".git/index")).unwrap();
    let initial_refs = commands.git(&repo, &["show-ref"]);
    let cli = |args: &[&str]| {
        let mut command = commands.updater();
        command
            .env("XDG_STATE_HOME", &state)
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
    commands.git(
        &repo,
        &["config", "filter.fixture.process", "fixture-filter"],
    );
    let local_filter = cli(&["--check"]).output().unwrap();
    assert_eq!(local_filter.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&local_filter.stderr).contains("unsupported Git layout"));
    commands.git(&repo, &["config", "--unset", "filter.fixture.process"]);
    let bad = cli(&["--check", "--input", "misspelled"]).output().unwrap();
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unsupported input selector"));
    fs::write(
        &script,
        r#"#!/bin/sh
test "$1 $2" = 'flake update' || exit 91
cat > "$6" <<'CANDIDATE'
{"version":7,"root":"root","nodes":{"root":{"inputs":{"fixture":"fixture"}},"fixture":{"locked":{"rev":"123456789abc"}}}}
CANDIDATE
"#,
    )
    .unwrap();
    let dry_run = cli(&["--dry-run", "--host", "fixture-host"])
        .output()
        .unwrap();
    assert!(
        dry_run.status.success(),
        "{}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let plan = String::from_utf8_lossy(&dry_run.stdout);
    assert!(plan.contains("fixture: (absent) -> 12345678"), "{plan}");
    assert!(
        plan.contains(&format!(
            "Plan: build and activate {}#fixture-host",
            repo.canonicalize().unwrap().display()
        )),
        "{plan}"
    );
    assert_eq!(fs::read(repo.join("flake.lock")).unwrap(), LOCK.as_bytes());
    assert_eq!(fs::read(repo.join(".git/index")).unwrap(), initial_index);
    assert_eq!(commands.git(&repo, &["show-ref"]), initial_refs);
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

// Capture a real terminal on stderr while leaving stdout piped, as in a
// command substitution. Some Nix build sandboxes omit /dev/ptmx entirely.
fn terminal_output(mut command: Command) -> Option<(std::process::Output, String)> {
    use std::{io::Read, os::fd::FromRawFd};
    let size = libc::winsize {
        ws_row: 24,
        ws_col: 88,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (mut master, mut slave) = (-1, -1);
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &size,
        )
    } != 0
    {
        let error = std::io::Error::last_os_error();
        if matches!(
            error.raw_os_error(),
            Some(libc::ENOENT | libc::ENODEV | libc::EACCES)
        ) {
            return None;
        }
        panic!("openpty: {error}");
    }
    for fd in [master, slave] {
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    let mut master = unsafe { fs::File::from_raw_fd(master) };
    command.stderr(unsafe { fs::File::from_raw_fd(slave) });
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Err(error) = master.read_to_end(&mut bytes) {
            assert_eq!(error.raw_os_error(), Some(libc::EIO)); // Linux PTY hangup
        }
        String::from_utf8(bytes).unwrap()
    });
    let out = command.output().unwrap();
    drop(command);
    Some((out, reader.join().unwrap()))
}

#[test]
fn discovers_committed_hosts_and_builds_one_frozen_candidate() {
    if rerun_unprivileged("discovers_committed_hosts_and_builds_one_frozen_candidate") {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let repo = root.join("checkout with spaces");
    let state = root.join("state");
    let closure = root.join("fixture-system");
    fs::create_dir(&repo).unwrap();
    fs::create_dir_all(closure.join("bin")).unwrap();
    fs::write(closure.join("nixos-version"), "fixture").unwrap();
    fs::write(closure.join("bin/switch-to-configuration"), "").unwrap();
    let commands = FixtureCommands::new(&root);
    commands.initialize_checkout(&repo);
    let nix = commands.bin.join("nix");
    fs::write(
        &nix,
        r#"#!/bin/sh
set -eu
stage=$1
shift
case "$stage" in
    flake)
        test "$1" = update
        pwd -P > "$FIXTURE/source"
        printf 'update\n' >> "$FIXTURE/calls"
        if [ "$SCENARIO" = unchanged ]; then
            cp flake.lock "$5"
            sha256sum "$5" | cut -d ' ' -f1 > "$FIXTURE/digest"
        else
            cat > "$5" <<'LOCK'
{"version":7,"root":"root","nodes":{"root":{"inputs":{"deps":"deps"}},"deps":{"locked":{"rev":"123456789abc"}}}}
LOCK
            sha256sum "$5" | cut -d ' ' -f1 > "$FIXTURE/digest"
        fi
        ;;
    eval|build)
        if [ "$*" = '--no-accept-flake-config --help' ]; then
            printf '%s\n' '--out-link --print-out-paths --no-update-lock-file --no-write-lock-file --log-format internal-json'
            exit 0
        fi
        case "$*" in
            *'--no-update-lock-file --no-write-lock-file --no-accept-flake-config --option pure-eval true'*) ;;
            *) exit 91 ;;
        esac
        if [ "$stage" = eval ] && ! grep -q 123456789abc flake.lock; then
            printf 'list\n' >> "$FIXTURE/calls"
            if [ "$SCENARIO" = unchanged ]; then
                test "$(cat flake.nix)" = local
                printf '["web","db.prod"]\n'
            else
                printf '["web","base"]\n'
            fi
            exit 0
        fi
        test "$(pwd -P)" = "$(cat "$FIXTURE/source")"
        test "$(sha256sum flake.lock | cut -d ' ' -f1)" = "$(cat "$FIXTURE/digest")"
        if [ "$stage" = eval ]; then
            case "$*" in *'--json --apply builtins.attrNames '*'.nixosConfigurations') ;; *) exit 91 ;; esac
            printf 'discover\n' >> "$FIXTURE/calls"
            case "$SCENARIO" in
                empty) printf '[]\n' ;;
                unsupported) printf '["ok","bad#host"]\n' ;;
                available) printf '["web","db.prod"]\n' ;;
                *) printf '["web","db.prod","missing-builder"]\n' ;;
            esac
        else
            while [ "$1" != --out-link ]; do shift; done
            root=$2
            target=$3
            case "$target" in
                *'#.nixosConfigurations."db.prod".config.system.build.toplevel') host=db.prod ;;
                *'#.nixosConfigurations."web".config.system.build.toplevel') host=web ;;
                *'#.nixosConfigurations."missing-builder".config.system.build.toplevel') host=missing-builder ;;
                *) exit 91 ;;
            esac
            printf 'build %s\n' "$host" >> "$FIXTURE/calls"
            printf '%s\n' "$root" >> "$FIXTURE/roots"
            if [ "$SCENARIO" = terminal ] || [ "$SCENARIO" = interrupt ]; then
                case "$*" in *'--log-format internal-json'*)
                    echo '@nix {"action":"start","type":101,"id":91}' >&2
                    echo '@nix {"action":"result","type":105,"id":91,"fields":[17,25,0,0]}' >&2
                    sleep 0.45
                    if [ "$SCENARIO" = interrupt ]; then kill -TERM "$PPID"; sleep 0.2; fi
                    echo '@nix {"action":"msg","msg":"ghp_fixture_secret"}' >&2
                    ;;
                esac
            fi
            test "$host" != missing-builder
            if [ "$host" = web ]; then test -L "$(head -n 1 "$FIXTURE/roots")"; fi
            ln -s "$FIXTURE/fixture-system" "$root"
            printf '%s\n' "$FIXTURE/fixture-system"
        fi
        ;;
    path-info)
        test "$1" = "$FIXTURE/fixture-system"
        printf 'verify\n' >> "$FIXTURE/calls"
        test "$SCENARIO" != unregistered
        printf '%s\n' "$1"
        ;;
    *) exit 91 ;;
esac
"#,
    ).unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o700)).unwrap();
    let index = fs::read(repo.join(".git/index")).unwrap();
    let refs = commands.git(&repo, &["show-ref"]);
    let profiles = ["/run/current-system", "/nix/var/nix/profiles/system"];
    let raw_profiles = profiles.map(|path| fs::read_link(path).ok());
    let cli = |args: &[&str], scenario: &str| {
        fs::write(root.join("calls"), "").unwrap();
        fs::write(root.join("roots"), "").unwrap();
        let output = commands
            .updater()
            .env("XDG_STATE_HOME", &state)
            .env("FIXTURE", &root)
            .env("SCENARIO", scenario)
            .env("NO_COLOR", "1")
            .arg("--flake")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(fs::read(repo.join("flake.lock")).unwrap(), LOCK.as_bytes());
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index);
        assert_eq!(commands.git(&repo, &["show-ref"]), refs);
        assert!(!repo.join("result").exists());
        assert!(!state.join("nixos-update/active").exists());
        assert_eq!(profiles.map(|path| fs::read_link(path).ok()), raw_profiles);
        for root_path in fs::read_to_string(root.join("roots")).unwrap().lines() {
            assert!(fs::symlink_metadata(root_path).is_err(), "{root_path}");
        }
        (output, fs::read_to_string(root.join("calls")).unwrap())
    };
    let (listed, calls) = cli(&["--list-hosts"], "normal");
    assert!(listed.status.success(), "{listed:?}");
    assert_eq!(listed.stdout, b"base\nweb\n");
    assert_eq!(calls, "list\n");

    let (built, calls) = cli(
        &[
            "--build-only",
            "--host",
            "web",
            "--host",
            "db.prod",
            "--host",
            "web",
        ],
        "normal",
    );
    assert!(built.status.success(), "{built:?}");
    assert_eq!(
        calls,
        "update\ndiscover\nbuild db.prod\nverify\nbuild web\nverify\n"
    );
    assert!(String::from_utf8_lossy(&built.stdout).contains("Build-only: verified db.prod, web."));
    let progress = String::from_utf8_lossy(&built.stderr);
    assert!(!progress.contains("Verify repository concurrency"));
    assert!(!progress.contains("configured kernel unavailable"));
    assert!(!progress.contains("Candidate lock SHA-256"));
    assert!(progress.contains("nixos-update"));
    assert!(progress.contains("input"));
    assert!(progress.contains("system already deployed") || !progress.contains("generation"));
    assert!(!progress.contains('\x1b'));
    let stdout = String::from_utf8_lossy(&built.stdout);
    assert!(
        stdout.find("Build: verified db.prod").unwrap()
            < stdout.find("Build: verified web").unwrap()
    );
    assert!(!stdout.contains("changed locked."));
    assert!(!stdout.contains("locked.rev"));
    assert!(!stdout.contains("fixture-system"));
    for (scenario, host, code) in [
        ("terminal", "db.prod", 0),
        ("terminal", "missing-builder", 5),
        ("interrupt", "db.prod", 5),
    ] {
        let mut command = commands.updater();
        command
            .env_remove("CI")
            .env("TERM", "xterm")
            .env("NO_COLOR", "1")
            .env("XDG_STATE_HOME", &state)
            .env("FIXTURE", &root)
            .env("SCENARIO", scenario)
            .arg("--flake")
            .arg(&repo)
            .args(["--build-only", "--host", host]);
        if let Some((out, transcript)) = terminal_output(command) {
            assert_eq!(out.status.code(), Some(code), "{transcript}");
            assert!(transcript.contains("[======----] 17/25 B"), "{transcript}");
            let (_, after_clear) = transcript.rsplit_once("\r\x1b[2K").unwrap();
            assert!(after_clear.starts_with(' '), "{after_clear}");
            assert!(after_clear.contains(if code == 0 { "Finished" } else { "Failed" }));
            assert!(!transcript.contains("fixture_secret"));
            assert!(!transcript.contains("\x1b[32m"));
            assert!(!out.stdout.contains(&0x1b));
            if host == "missing-builder" {
                assert!(transcript.contains("diagnostics withheld"));
            }
        }
    }
    let (all, all_calls) = cli(&["--build-only", "--all-hosts"], "available");
    assert!(all.status.success(), "{all:?}");
    assert_eq!(all_calls, calls);

    let (failed, calls) = cli(&["--build-only", "--all-hosts"], "normal");
    assert_eq!(failed.status.code(), Some(5), "{failed:?}");
    assert_eq!(
        calls,
        "update\ndiscover\nbuild db.prod\nverify\nbuild missing-builder\n"
    );
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.contains("Build failed for missing-builder"));
    assert!(stderr.contains("Build candidate system missing-builder failed"));
    assert!(!stderr.contains("Build candidate system missing-builder completed"));
    assert!(stderr.contains("Verified hosts: db.prod"));
    assert!(stderr.contains("Unbuilt hosts: web"));
    for (args, scenario) in [
        (
            &["--build-only", "--host", "web", "--host", "base"][..],
            "normal",
        ),
        (&["--build-only", "--all-hosts"], "empty"),
        (&["--build-only", "--all-hosts"], "unsupported"),
    ] {
        let (rejected, calls) = cli(args, scenario);
        assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
        assert_eq!(calls, "update\ndiscover\n");
    }
    let (unregistered, calls) = cli(&["--build-only", "--host", "db.prod"], "unregistered");
    assert_eq!(unregistered.status.code(), Some(5), "{unregistered:?}");
    assert_eq!(calls, "update\ndiscover\nbuild db.prod\nverify\n");
    let (unchanged, calls) = cli(&["--build-only", "--all-hosts"], "unchanged");
    assert!(unchanged.status.success(), "{unchanged:?}");
    assert_eq!(calls, "update\n");
    let stdout = String::from_utf8_lossy(&unchanged.stdout);
    assert!(stdout.contains("Inputs: no changes"));
    assert!(!stdout.contains("Build-only: verified"));
    assert!(
        String::from_utf8_lossy(&unchanged.stderr).contains("Skipped Candidate builds skipped")
    );
    let (forced, _) = cli(
        &["--color", "always", "--build-only", "--all-hosts"],
        "unchanged",
    );
    assert!(forced.status.success());
    assert!(forced.stderr.contains(&0x1b));
    assert!(!forced.stderr.contains(&b'\r'));
    assert!(String::from_utf8_lossy(&forced.stdout).contains("Unchanged"));
    fs::write(repo.join("flake.nix"), "local").unwrap();
    let (dirty, calls) = cli(&["--build-only", "--all-hosts"], "unchanged");
    assert!(dirty.status.success(), "{dirty:?}");
    assert_eq!(
        calls,
        "update\nlist\nbuild db.prod\nverify\nbuild web\nverify\n"
    );
    assert!(!String::from_utf8_lossy(&dirty.stderr).contains("Warning"));
    for args in [&["--publish", "--host", "web"][..], &["--push"]] {
        let (rejected, calls) = cli(args, "normal");
        assert_eq!(rejected.status.code(), Some(3), "{rejected:?}");
        assert!(calls.is_empty());
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("cannot publish"));
    }
    let (preview, _) = cli(&["--dry-run", "--host", "web"], "normal");
    assert!(String::from_utf8_lossy(&preview.stdout).contains("leave flake.lock uncommitted"));
    fs::write(repo.join("extra.nix"), "excluded").unwrap();
    let (checked, _) = cli(&["--check"], "unchanged");
    assert!(String::from_utf8_lossy(&checked.stderr).contains("git add"));
    assert!(checked.status.success());
}

#[test]
fn publish_commits_locally_without_an_upstream_or_activation() {
    if rerun_unprivileged("publish_commits_locally_without_an_upstream_or_activation") {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let repo = root.join("checkout");
    let state = root.join("state");
    let system = root.join("fixture-system");
    fs::create_dir(&repo).unwrap();
    fs::create_dir_all(system.join("bin")).unwrap();
    fs::write(system.join("nixos-version"), "fixture").unwrap();
    fs::write(system.join("bin/switch-to-configuration"), "fixture").unwrap();
    let commands = FixtureCommands::new(&root);
    commands.initialize_checkout(&repo);
    let base = commands.git(&repo, &["rev-parse", "HEAD"]);
    let live_lock = fs::File::open(repo.join("flake.lock")).unwrap();
    let attributes = unsafe { libc::flistxattr(live_lock.as_raw_fd(), std::ptr::null_mut(), 0) };
    let xattrs_unavailable =
        attributes < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EOPNOTSUPP);
    let profile_paths = ["/run/current-system", "/nix/var/nix/profiles/system"];
    let profiles = profile_paths.map(|path| fs::read_link(path).ok());
    let nix = commands.bin.join("nix");
    fs::write(&nix, r#"#!/bin/sh
set -eu
case "$1" in
    flake)
        printf '%s\n' '{"version":7,"root":"root","nodes":{"root":{"inputs":{"deps":"deps"}},"deps":{"locked":{"rev":"123456789abc"}}}}' > "$6"
        ;;
    eval) printf '["db.prod"]\n' ;;
    build)
        if [ "${2:-}" = --no-accept-flake-config ]; then
            printf '%s\n' '--out-link --print-out-paths --no-update-lock-file --no-write-lock-file'
            exit 0
        fi
        while [ "$1" != --out-link ]; do shift; done
        case "$2" in
            *publish-candidate-0) test "$(git -C "$REPO" rev-parse HEAD)" = "$BASE" ;;
            *publish-revision-0)
                commit=$(git -C "$REPO" rev-parse HEAD)
                test "$commit" != "$BASE"
                test -z "$(git status --porcelain)"
                case "$3" in *"?rev=$commit"'#.nixosConfigurations."db.prod".config.system.build.toplevel') ;; *) exit 91 ;; esac
                ;;
            *) exit 91 ;;
        esac
        ln -s "$CLOSURE" "$2"
        printf '%s\n' "$CLOSURE"
        ;;
    path-info) test "$2" = "$CLOSURE"; printf '%s\n' "$2" ;;
    *) exit 91 ;;
esac
"#).unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o700)).unwrap();
    let result = commands
        .updater()
        .env("XDG_STATE_HOME", &state)
        .env("REPO", &repo)
        .env("BASE", String::from_utf8_lossy(&base).trim())
        .env("CLOSURE", &system)
        .args(["--publish", "--host", "db.prod", "--flake"])
        .arg(&repo)
        .output()
        .unwrap();
    // Some package builders cannot inspect xattrs on the test filesystem.
    // In that environment exercise the real CLI's refusal before any live
    // mutation. The VM runs publication on a filesystem that supports it.
    if xattrs_unavailable {
        assert_eq!(result.status.code(), Some(3), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains("could not inspect flake.lock extended attributes"),
            "{result:?}"
        );
        assert_eq!(fs::read(repo.join("flake.lock")).unwrap(), LOCK.as_bytes());
        assert_eq!(commands.git(&repo, &["rev-parse", "HEAD"]), base);
        assert_eq!(profile_paths.map(|path| fs::read_link(path).ok()), profiles);
        assert!(!state.join("nixos-update/active").exists());
        return;
    }
    assert!(result.status.success(), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stdout).contains("committed locally"));
    assert_eq!(commands.git(&repo, &["rev-parse", "HEAD^"]), base);
    assert_eq!(
        commands.git(
            &repo,
            &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]
        ),
        b"flake.lock\n"
    );
    assert!(commands.git(&repo, &["status", "--porcelain"]).is_empty());
    assert!(commands.git(&repo, &["remote"]).is_empty());
    assert_eq!(profile_paths.map(|path| fs::read_link(path).ok()), profiles);
    assert!(!state.join("nixos-update/active").exists());
}

#[test]
fn modified_lock_is_preserved_and_never_reported_as_current() {
    if rerun_unprivileged("modified_lock_is_preserved_and_never_reported_as_current") {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let repo = root.join("checkout");
    fs::create_dir(&repo).unwrap();
    let commands = FixtureCommands::new(root);
    commands.initialize_checkout(&repo);
    let nix = commands.bin.join("nix");
    fs::write(&nix, "#!/bin/sh\ntouch \"$HOME/ran-nix\"\nexit 91\n").unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o700)).unwrap();
    let lock = repo.join("flake.lock");
    let check = |args: &[&str]| {
        commands
            .updater()
            .arg("--flake")
            .arg(&repo)
            .arg("--check")
            .args(args)
            .output()
            .unwrap()
    };
    fs::write(&lock, format!("{LOCK} ")).unwrap();
    for phase in ["unstaged", "staged", "partial"] {
        if phase == "staged" {
            commands.git(&repo, &["add", "flake.lock"]);
        }
        if phase == "partial" {
            fs::write(&lock, format!("{LOCK}  ")).unwrap();
        }
        let index = fs::read(repo.join(".git/index")).unwrap();
        let bytes = fs::read(&lock).unwrap();
        let result = check(&[]);
        assert!(result.status.success(), "{result:?}");
        let report = String::from_utf8_lossy(&result.stdout);
        assert!(report.contains("refresh skipped") && !report.contains("no changes"));
        assert!(!String::from_utf8_lossy(&result.stderr).contains("inputs unchanged"));
        let selected = check(&["--input", "deps"]);
        assert_eq!(selected.status.code(), Some(4));
        assert!(String::from_utf8_lossy(&selected.stderr).contains("Reconcile the lock"));
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index);
        assert_eq!(fs::read(&lock).unwrap(), bytes);
    }
    fs::write(&lock, "invalid").unwrap();
    assert_eq!(check(&[]).status.code(), Some(4));
    assert!(!commands.home.join("ran-nix").exists());
}

#[test]
fn converted_private_checkout_is_rejected_before_nix_runs() {
    if rerun_unprivileged("converted_private_checkout_is_rejected_before_nix_runs") {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("checkout");
    fs::create_dir(&repo).unwrap();
    let commands = FixtureCommands::new(fixture.path());
    commands.initialize_checkout(&repo);
    fs::write(repo.join("marker"), b"line\n").unwrap();
    commands.git(&repo, &["add", "marker"]);
    commands.git(&repo, &["commit", "-qm", "add marker"]);
    fs::create_dir(commands.home.join("git")).unwrap();
    let attributes = commands.home.join("git/attributes");
    fs::write(&attributes, "marker text eol=crlf\n").unwrap();
    assert!(commands.git(&repo, &["status", "--porcelain"]).is_empty());

    // Exercise the same Git checkout behavior without involving the updater.
    let probe = fixture.path().join("probe");
    commands.git(
        &repo,
        &["clone", "-q", "--no-local", ".", probe.to_str().unwrap()],
    );
    assert_eq!(fs::read(probe.join("marker")).unwrap(), b"line\r\n");

    let nix = commands.bin.join("nix");
    fs::write(&nix, "#!/bin/sh\nexit 91\n").unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o700)).unwrap();
    let check = || {
        commands
            .updater()
            .env("XDG_STATE_HOME", fixture.path().join("state"))
            .arg("--flake")
            .arg(&repo)
            .arg("--check")
            .output()
            .unwrap()
    };
    let refused = check();
    assert_eq!(refused.status.code(), Some(3), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("private checkout does not match recorded Git commit"),
        "{refused:?}"
    );
    assert_eq!(fs::read(repo.join("marker")).unwrap(), b"line\n");

    fs::remove_file(attributes).unwrap();
    fs::write(
        &nix,
        "#!/bin/sh\ntest \"$1 $2\" = 'flake update' || exit 91\ncp flake.lock \"$6\"\n",
    )
    .unwrap();
    let accepted = check();
    assert!(accepted.status.success(), "{accepted:?}");
    assert!(String::from_utf8_lossy(&accepted.stdout).contains("Inputs: no changes"));
}

#[test]
fn push_preflight_uses_the_exact_configured_path() {
    if rerun_unprivileged("push_preflight_uses_the_exact_configured_path") {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let repo = root.join("checkout");
    fs::create_dir(&repo).unwrap();
    let commands = FixtureCommands::new(&root);
    commands.initialize_checkout(&repo);

    let configured = root.join("remote.git ");
    let sibling = root.join("remote.git");
    let configured = configured.to_str().unwrap();
    let sibling = sibling.to_str().unwrap();
    commands.git(&root, &["init", "-q", "--bare", configured]);
    commands.git(&root, &["init", "-q", "--bare", sibling]);
    commands.git(&repo, &["push", "-q", sibling, "HEAD:refs/heads/main"]);
    commands.git(&repo, &["remote", "add", "origin", configured]);
    commands.git(&repo, &["config", "branch.main.remote", "origin"]);
    commands.git(&repo, &["config", "branch.main.merge", "refs/heads/main"]);

    let script = commands.bin.join("nix");
    fs::write(
        &script,
        "#!/bin/sh\ntest \"$1 $2\" = 'flake update' || exit 91\ncp flake.lock \"$6\"\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let state = root.join("state");
    let update = || {
        commands
            .updater()
            .env("XDG_STATE_HOME", &state)
            .arg("--flake")
            .arg(&repo)
            .args(["--publish", "--all-hosts", "--push"])
            .output()
            .unwrap()
    };
    let tip = |endpoint| commands.git(&repo, &["ls-remote", "--refs", endpoint, "refs/heads/main"]);
    let sibling_tip = tip(sibling);
    assert!(!sibling_tip.is_empty());
    let denied = update();
    let stderr = String::from_utf8_lossy(&denied.stderr);
    assert_eq!(denied.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("upstream branch does not point to the starting commit"),
        "{stderr}"
    );
    assert!(tip(configured).is_empty());

    commands.git(&repo, &["push", "-q", configured, "HEAD:refs/heads/main"]);
    let checked = update();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    assert!(String::from_utf8_lossy(&checked.stdout).contains("Inputs: no changes"));

    for (key, value) in [
        ("branch.main.remote", "origin"),
        ("branch.main.merge", "refs/heads/main"),
    ] {
        commands.git(&repo, &["config", "--add", key, ""]);
        let rejected = update();
        let stderr = String::from_utf8_lossy(&rejected.stderr);
        assert_eq!(rejected.status.code(), Some(3), "{stderr}");
        assert!(
            stderr.contains("expected exactly one UTF-8 upstream setting"),
            "{stderr}"
        );
        commands.git(&repo, &["config", "--unset-all", key]);
        commands.git(&repo, &["config", key, value]);
    }
    commands.git(&repo, &["config", "remote.origin.pushurl", configured]);
    {
        let key = "remote.origin.pushurl";
        commands.git(&repo, &["config", "--add", key, configured]);
        let rejected = update();
        let stderr = String::from_utf8_lossy(&rejected.stderr);
        assert_eq!(rejected.status.code(), Some(3), "{stderr}");
        assert!(
            stderr.contains("expected exactly one UTF-8 Git path"),
            "{stderr}"
        );
        commands.git(&repo, &["config", "--unset-all", key]);
        commands.git(&repo, &["config", key, configured]);
    }
    commands.git(&repo, &["config", "remote.origin.mirror", "true"]);
    let rejected = update();
    assert_eq!(rejected.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("mirror"));
    commands.git(&repo, &["config", "--unset", "remote.origin.mirror"]);

    // Exercise Git's SSH invocation offline. Only serve the fixture repository.
    let ssh = root.join("fixture-ssh");
    fs::write(&ssh, "#!/bin/sh\ntest \"$1\" = fixture.invalid || exit 1\ntest \"$2\" = \"git-upload-pack '/config'\" || exit 1\nexec git-upload-pack \"$FIXTURE_RECEIVER\"\n").unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    commands.git(
        &repo,
        &[
            "config",
            "remote.origin.pushurl",
            "ssh://fixture.invalid/config",
        ],
    );
    let checked = commands
        .updater()
        .env("XDG_STATE_HOME", &state)
        .env("GIT_SSH", &ssh)
        .env("GIT_SSH_VARIANT", "simple")
        .env("FIXTURE_RECEIVER", configured)
        .arg("--flake")
        .arg(&repo)
        .args(["--publish", "--all-hosts", "--push"])
        .output()
        .unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    assert_eq!(tip(sibling), sibling_tip);
    assert!(!state.join("nixos-update/active").exists());
}

#[test]
fn updater_for_two_checkout_paths_contends_for_the_same_host_lock() {
    use fs2::FileExt;
    use std::os::unix::fs::OpenOptionsExt;
    if rerun_unprivileged("updater_for_two_checkout_paths_contends_for_the_same_host_lock") {
        return;
    }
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
    for (checkout, mode) in [("first", "--no-commit"), ("second", "--retire")] {
        let checkout = fixture.path().join(checkout);
        fs::create_dir(&checkout).unwrap();
        let result = updater()
            .args([mode, "--flake"])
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
    let empty = updater()
        .args(["--retire", "--flake"])
        .arg(fixture.path().join("second"))
        .env("XDG_STATE_HOME", &state)
        .output()
        .unwrap();
    assert_eq!(empty.status.code(), Some(9));
    assert!(String::from_utf8_lossy(&empty.stderr).contains("no pending transaction"));
    let after_release = updater()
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
    if rerun_unprivileged("updater_stops_for_detached_descendants_with_or_without_inherited_pipes")
    {
        return;
    }
    for keep_pipes in [true, false] {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("checkout");
        let state = fixture.path().join("state");
        for directory in [&repo, &state] {
            fs::create_dir(directory).unwrap();
        }
        let commands = FixtureCommands::new(fixture.path());
        commands.initialize_checkout(&repo);
        let script = commands.bin.join("nix");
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
        let output = commands
            .updater()
            .args(["--check", "--flake"])
            .arg(&repo)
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
