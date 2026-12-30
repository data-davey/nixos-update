use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

use tempfile::TempDir;
use thiserror::Error;

use crate::{
    cli::valid_host_name,
    command::{CommandRunner, CommandSpec},
    git,
    lockfile::{LockGraph, LockfileError, NodeChange},
};

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error(transparent)]
    Source(#[from] io::Error),
    #[error(transparent)]
    Lockfile(#[from] LockfileError),
    #[error("Nix could not evaluate nixosConfigurations ({status}): {stderr}")]
    Eval { status: String, stderr: String },
    #[error("Nix did not return a JSON list of configuration names")]
    InvalidOutput,
}

#[derive(Debug, Error)]
pub enum CandidateError {
    #[error("could not prepare the private candidate: {0}")]
    Source(#[from] io::Error),
    #[error("Nix could not resolve flake inputs ({status}): {stderr}")]
    Update { status: String, stderr: String },
    #[error("Nix command could not be started: {0}")]
    Spawn(String),
    #[error(
        "cannot refresh selected inputs while flake.lock has local changes. Reconcile the lock first or omit --input to use it as-is"
    )]
    ProtectedLock,
    #[error("unknown or unsupported input selector")]
    Selector,
    #[error(transparent)]
    Lockfile(#[from] LockfileError),
}

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("Nix system build failed ({status}): {stderr}")]
    Failed { status: String, stderr: String },
    #[error("Nix command could not be started: {0}")]
    Spawn(String),
    #[error("{0}")]
    UncertainExecution(io::Error),
    #[error("unsupported host name: {0}")]
    InvalidHost(String),
    #[error("the installed Nix CLI does not expose required build capability {0}")]
    UnsupportedCapability(&'static str),
    #[error("Nix did not return exactly one system store path")]
    InvalidOutput,
    #[error("the Nix system closure is missing, unregistered, or has an invalid GC root")]
    InvalidClosure,
    #[error("private build source could not be verified: {0}")]
    Source(io::Error),
}

impl BuildError {
    pub fn from_runner(error: io::Error) -> Self {
        if crate::command::UncertainCommand::from_error(&error) {
            Self::UncertainExecution(error)
        } else {
            Self::Spawn(error.to_string())
        }
    }
}

pub struct Candidate {
    pub changes: Vec<NodeChange>,
    lock: Vec<u8>,
    source: PreparedSource,
}

impl Candidate {
    pub fn lock(&self) -> &[u8] {
        &self.lock
    }

    fn check_lock(&self) -> io::Result<()> {
        if fs::read(self.source.path.join("flake.lock"))? != self.lock {
            return Err(io::Error::other(
                "physical flake.lock differs from the candidate",
            ));
        }
        Ok(())
    }

    fn verify_source<R: CommandRunner>(&self, runner: &R) -> io::Result<()> {
        self.source.verify(runner, true)?;
        self.check_lock()
    }

    pub fn list_hosts<R: CommandRunner>(&self, runner: &R) -> Result<Vec<String>, DiscoveryError> {
        self.verify_source(runner)?;
        let hosts = eval_host_names(runner, &git_flake_ref(&self.source.path), &self.source.path)?;
        self.verify_source(runner)?;
        Ok(hosts)
    }

    pub fn build_root(&self, index: usize) -> PathBuf {
        self.source
            .path
            .with_file_name(format!("built-system-{index}"))
    }
}

pub struct PreparedSource {
    _temp: TempDir,
    path: PathBuf,
    snapshot: git::SafetySnapshot,
    protected_lock: bool,
}

impl PreparedSource {
    fn verify<R: CommandRunner>(&self, runner: &R, allow_lock: bool) -> io::Result<()> {
        let actual = git::safety_snapshot(runner, &self.path).map_err(io::Error::other)?;
        if actual.head != self.snapshot.head
            || actual.branch != self.snapshot.branch
            || actual.index_hash != self.snapshot.index_hash
            || actual.original_lock_id != self.snapshot.original_lock_id
            || actual.source.digest != self.snapshot.source.digest
            || (!allow_lock && actual.original_lock_hash != self.snapshot.original_lock_hash)
        {
            return Err(io::Error::other(
                "private source changed during preparation",
            ));
        }
        Ok(())
    }

    pub fn list_hosts<R: CommandRunner>(&self, runner: &R) -> Result<Vec<String>, DiscoveryError> {
        self.verify(runner, false)?;
        LockGraph::read(&self.path.join("flake.lock"))?.validate_snapshot_inputs()?;
        let hosts = eval_host_names(runner, &git_flake_ref(&self.path), &self.path)?;
        self.verify(runner, false)?;
        Ok(hosts)
    }

    pub fn list_revision_hosts<R: CommandRunner>(
        &self,
        runner: &R,
    ) -> Result<Vec<String>, DiscoveryError> {
        eval_host_names(runner, &self.revision_ref(), &self.path)
    }

    pub fn build_revision<R: CommandRunner>(
        &self,
        runner: &R,
        host: &str,
        gc_root: &Path,
    ) -> Result<PathBuf, BuildError> {
        let spec = build_spec(&self.revision_ref(), &self.path, host, gc_root)
            .map_err(BuildError::InvalidHost)?;
        build_output(runner, &spec)
    }

    fn revision_ref(&self) -> String {
        format!("{}?rev={}", git_flake_ref(&self.path), self.snapshot.head)
    }
}

const LOCKED_EVALUATION: [&str; 6] = [
    "--no-update-lock-file",
    "--no-write-lock-file",
    "--no-accept-flake-config",
    "--option",
    "pure-eval",
    "true",
];

fn eval_host_names<R: CommandRunner>(
    runner: &R,
    flake_ref: &str,
    flake: &Path,
) -> Result<Vec<String>, DiscoveryError> {
    crate::progress::operation("Discovered", "Discover configurations", || {
        let spec = CommandSpec::new("nix")
            .args(["eval", "--json", "--apply", "builtins.attrNames"])
            .args(LOCKED_EVALUATION)
            .args([format!("{flake_ref}#.nixosConfigurations")])
            .cwd(flake);
        let output = runner.run_streamed(&spec)?;
        if output.code != Some(0) {
            return Err(DiscoveryError::Eval {
                status: output.termination(),
                stderr: crate::command::redacted_diagnostics(&output.stderr),
            });
        }
        let mut hosts: Vec<String> =
            serde_json::from_slice(&output.stdout).map_err(|_| DiscoveryError::InvalidOutput)?;
        hosts.sort_unstable();
        hosts.dedup();
        Ok(hosts)
    })
}

fn resolution_diagnostics(stderr: &[u8]) -> String {
    let diagnostic = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let rate_limited = diagnostic.lines().any(|line| {
        line.contains("rate limit exceeded")
            || line.contains("exceeded a rate limit")
            || line.contains("rate limit reached")
            || line.contains("primary rate limit")
            || line.contains("secondary rate limit")
            || line.contains("too many requests")
            || line.split_once(':').is_some_and(|(header, value)| {
                header.trim() == "x-ratelimit-remaining" && value.trim() == "0"
            })
            || has_http_429(line)
    });
    if rate_limited {
        return "The input provider reported a rate limit. Wait for the limit to reset before retrying. \
                For unauthenticated GitHub API requests, configure Nix's access-tokens setting for github.com to use the authenticated quota."
            .into();
    }
    crate::command::redacted_diagnostics(stderr)
}

fn has_http_429(line: &str) -> bool {
    let mut words = line.split_ascii_whitespace().peekable();
    while let Some(word) = words.next() {
        if word == "http" {
            words.next_if_eq(&"error");
        } else if !word.starts_with("http/") {
            continue;
        }
        if words
            .peek()
            .is_some_and(|code| code.trim_end_matches([':', ',']) == "429")
        {
            return true;
        }
    }
    false
}

pub fn resolve<R: CommandRunner>(
    runner: &R,
    source: PreparedSource,
    input_names: &[String],
) -> Result<Candidate, CandidateError> {
    if source.protected_lock {
        if !input_names.is_empty() {
            return Err(CandidateError::ProtectedLock);
        }
        source.verify(runner, false)?;
        let lock = fs::read(source.path.join("flake.lock"))?;
        LockGraph::parse(&lock)?.validate_snapshot_inputs()?;
        return Ok(Candidate {
            changes: Vec::new(),
            lock,
            source,
        });
    }
    crate::progress::operation("Resolved", "Resolve flake inputs", || {
        let flake = &source.path;
        let physical_lock = flake.join("flake.lock");
        let original_bytes = fs::read(&physical_lock)?;
        let original = LockGraph::parse(&original_bytes)?;
        original.validate_snapshot_inputs()?;
        for name in input_names {
            if !original.has_selector(name) {
                return Err(CandidateError::Selector);
            }
        }
        let candidate_path = flake.with_file_name("candidate.lock");
        let mut args: Vec<OsString> = vec![
            "flake".into(),
            "update".into(),
            "--flake".into(),
            flake.as_os_str().to_owned(),
            "--output-lock-file".into(),
            candidate_path.as_os_str().to_owned(),
        ];
        args.push("--no-accept-flake-config".into());
        args.extend(input_names.iter().map(OsString::from));
        let output = runner
            .run_streamed(&CommandSpec::new("nix").args(args).cwd(flake))
            .map_err(|e| CandidateError::Spawn(e.to_string()))?;
        if output.code != Some(0) {
            return Err(CandidateError::Update {
                status: output.termination(),
                stderr: resolution_diagnostics(&output.stderr),
            });
        }
        let mut lock = fs::read(&candidate_path)?;
        let detection = crate::progress::begin_internal("Compared", "Detect input changes");
        let graph = LockGraph::parse(&lock)?;
        graph.validate_snapshot_inputs()?;
        let changes = original.diff(&graph);
        detection.done();
        source.verify(runner, false)?;
        if !changes.is_empty() {
            // Input resolution should write only the separate output lock. Check
            // the baseline before replacing the lock in the source used for builds.
            fs::write(&physical_lock, &lock)?;
        } else {
            lock = original_bytes;
        }
        Ok(Candidate {
            changes,
            lock,
            source,
        })
    })
}

pub fn materialize<R: CommandRunner>(
    runner: &R,
    flake: &Path,
    head: &str,
) -> io::Result<PreparedSource> {
    prepare(runner, flake, head, None)
}

pub fn materialize_working<R: CommandRunner>(
    runner: &R,
    flake: &Path,
    baseline: &git::SafetySnapshot,
) -> io::Result<PreparedSource> {
    prepare(runner, flake, &baseline.head, Some(baseline))
}

fn prepare<R: CommandRunner>(
    runner: &R,
    flake: &Path,
    head: &str,
    baseline: Option<&git::SafetySnapshot>,
) -> io::Result<PreparedSource> {
    crate::progress::internal("Prepared", "Prepare isolated source", || {
        let temp = tempfile::Builder::new()
            .prefix("nixos-update-source-")
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir()?;
        let source = fs::canonicalize(temp.path())?.join("source");
        let run = |spec: CommandSpec| -> io::Result<()> {
            if runner.run(&spec.isolated_git())?.code != Some(0) {
                return Err(io::Error::other(
                    "could not materialise the recorded Git source",
                ));
            }
            Ok(())
        };
        run(CommandSpec::new("git")
            .args([
                "-c",
                "init.templateDir=/dev/null",
                "clone",
                "--no-local",
                "--no-checkout",
                "--",
            ])
            .args([flake.as_os_str(), source.as_os_str()]))?;
        let private = || {
            CommandSpec::new("git")
                .args(["-c", "core.hooksPath=/dev/null"])
                .cwd(&source)
        };
        if let Some(start) = baseline.filter(|s| s.source.tracked_dirty) {
            // Start with an empty worktree. Only validated tracked files are
            // copied, including newly added files ignored by current rules.
            run(private().args(["update-ref", "--no-deref", "HEAD", head]))?;
            // Restaging the working bytes would hide index-only changes
            // from Nix when the working bytes happen to equal HEAD.
            let index_info = temp.path().join("index-info");
            git::copy_working_source(runner, flake, start, &source, &index_info)
                .map_err(io::Error::other)?;
            run(private()
                .args(["update-index", "--info-only", "-z", "--index-info"])
                .stdin_file(index_info))?;
        } else {
            run(private().args(["checkout", "--detach", head]))?;
        }
        let snapshot = git::safety_snapshot(runner, &source).map_err(io::Error::other)?;
        if snapshot.head != head
            || snapshot.branch.is_some()
            || baseline.is_some_and(|start| {
                snapshot.source != start.source
                    || snapshot.index_hash != start.index_hash
                    || (snapshot.original_lock_id.mode ^ start.original_lock_id.mode) & 0o100 != 0
                    || snapshot.original_lock_hash != start.original_lock_hash
            })
            || (!baseline.is_some_and(|s| s.source.tracked_dirty) && snapshot.source.tracked_dirty)
        {
            return Err(io::Error::other(
                if baseline.is_some_and(|s| s.source.tracked_dirty) {
                    "private source differs from recorded configuration"
                } else {
                    "private checkout does not match recorded Git commit"
                },
            ));
        }
        Ok(PreparedSource {
            _temp: temp,
            path: source,
            snapshot,
            protected_lock: baseline.is_some_and(|s| s.source.lock_dirty),
        })
    })
}

pub fn verify_build_capabilities<R: CommandRunner>(runner: &R) -> Result<(), BuildError> {
    crate::progress::internal("Checked", "Check build capabilities", || {
        let result = runner
            .run(&CommandSpec::new("nix").args(["build", "--no-accept-flake-config", "--help"]))
            .map_err(|err| BuildError::Spawn(err.to_string()))?;
        let help = String::from_utf8_lossy(&result.stdout);
        crate::progress::nix_log_capability(
            help.contains("--log-format") && help.contains("internal-json"),
        );
        for option in [
            "--out-link",
            "--print-out-paths",
            "--no-update-lock-file",
            "--no-write-lock-file",
        ] {
            if result.code != Some(0) || !help.contains(option) {
                return Err(BuildError::UnsupportedCapability(option));
            }
        }
        Ok(())
    })
}

pub fn materialize_revision<R: CommandRunner>(
    runner: &R,
    checkout: &Path,
    commit: &str,
    lock_hash: &str,
) -> Result<PreparedSource, BuildError> {
    if !crate::transaction::valid_commit_id(commit) {
        return Err(BuildError::Source(io::Error::other(
            "invalid clean commit ID",
        )));
    }
    let source = materialize(runner, checkout, commit).map_err(BuildError::from_runner)?;
    let lock = fs::read(source.path.join("flake.lock")).map_err(BuildError::Source)?;
    if crate::transaction::hash(&lock) != lock_hash {
        return Err(BuildError::Source(io::Error::other(
            "clean revision flake.lock differs from the candidate",
        )));
    }
    LockGraph::parse(&lock)
        .and_then(|graph| graph.validate_snapshot_inputs())
        .map_err(|error| BuildError::Source(io::Error::other(error)))?;
    Ok(source)
}

fn toplevel(flake_ref: &str, host: &str) -> Result<String, String> {
    if !valid_host_name(host) {
        return Err(format!("{host:?}"));
    }
    let host_attr = serde_json::to_string(host).map_err(|e| e.to_string())?;
    Ok(format!(
        "{flake_ref}#.nixosConfigurations.{host_attr}.config.system.build.toplevel"
    ))
}

pub fn desired_closure<R: CommandRunner>(
    runner: &R,
    candidate: &Candidate,
    host: &str,
) -> Result<PathBuf, BuildError> {
    let source = &candidate.source;
    candidate
        .verify_source(runner)
        .map_err(BuildError::Source)?;
    let target = toplevel(&git_flake_ref(&source.path), host).map_err(BuildError::InvalidHost)?;
    let spec = CommandSpec::new("nix")
        .args(["eval", "--raw"])
        .args(LOCKED_EVALUATION)
        .args([format!("{target}.outPath")])
        .cwd(&source.path);
    let stdout = execute_build(runner, &spec)?;
    candidate
        .verify_source(runner)
        .map_err(BuildError::Source)?;
    parse_build_output(&stdout)
}

fn build_spec(
    flake_ref: &str,
    flake: &Path,
    host: &str,
    root: &Path,
) -> Result<CommandSpec, String> {
    let installable = toplevel(flake_ref, host)?;
    Ok(CommandSpec::new("nix")
        .args(["build", "--print-out-paths"])
        .args(LOCKED_EVALUATION)
        .args([std::ffi::OsStr::new("--out-link"), root.as_os_str()])
        .args([installable])
        .with_build_activity()
        .cwd(flake))
}

pub fn build_candidate<R: CommandRunner>(
    runner: &R,
    candidate: &Candidate,
    host: &str,
    gc_root: &Path,
) -> Result<PathBuf, BuildError> {
    let source = &candidate.source.path;
    candidate
        .verify_source(runner)
        .map_err(BuildError::Source)?;
    let spec = build_spec(&git_flake_ref(source), source, host, gc_root)
        .map_err(BuildError::InvalidHost)?;
    let stdout = execute_build(runner, &spec)?;
    candidate
        .verify_source(runner)
        .map_err(BuildError::Source)?;
    parse_build_output(&stdout)
}

pub fn build_output<R: CommandRunner>(
    runner: &R,
    spec: &CommandSpec,
) -> Result<PathBuf, BuildError> {
    parse_build_output(&execute_build(runner, spec)?)
}

fn execute_build<R: CommandRunner>(runner: &R, spec: &CommandSpec) -> Result<Vec<u8>, BuildError> {
    let output = runner.run_streamed(spec).map_err(BuildError::from_runner)?;
    if output.code != Some(0) {
        return Err(BuildError::Failed {
            status: output.termination(),
            stderr: crate::command::redacted_diagnostics(&output.stderr),
        });
    }
    Ok(output.stdout)
}

fn is_system_closure(path: &Path) -> bool {
    path.is_dir()
        && path.join("nixos-version").is_file()
        && path.join("bin/switch-to-configuration").is_file()
}

pub fn is_rooted_system_closure(closure: &Path, root: &Path) -> bool {
    is_system_closure(closure)
        && fs::symlink_metadata(root).is_ok_and(|meta| meta.is_symlink())
        && fs::canonicalize(root).ok().as_deref() == Some(closure)
}

pub fn verify_rooted_closure<R: CommandRunner>(
    runner: &R,
    closure: &Path,
    root: &Path,
) -> Result<(), BuildError> {
    crate::progress::internal("Verified", "Verify rooted candidate closure", || {
        if !is_rooted_system_closure(closure, root) {
            return Err(BuildError::InvalidClosure);
        }
        verify_registered_closure(runner, closure, None)
    })
}

pub fn verify_registered_closure<R: CommandRunner>(
    runner: &R,
    closure: &Path,
    store: Option<&str>,
) -> Result<(), BuildError> {
    let mut spec = CommandSpec::new("nix").args(["path-info"]);
    if let Some(store) = store {
        spec = spec.args(["--store", store]);
    }
    let result = runner
        .run(&spec.args([closure.as_os_str()]))
        .map_err(BuildError::from_runner)?;
    if result.code != Some(0) || parse_build_output(&result.stdout).ok().as_deref() != Some(closure)
    {
        return Err(BuildError::InvalidClosure);
    }
    Ok(())
}

fn git_flake_ref(path: &Path) -> String {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes()
    };
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().as_bytes();
    let encoded: String = bytes
        .iter()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"/-._~".contains(byte) {
                (*byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect();
    format!("git+file://{encoded}")
}

fn parse_build_output(stdout: &[u8]) -> Result<PathBuf, BuildError> {
    let text = String::from_utf8_lossy(stdout);
    let lines: Vec<_> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() != 1
        || !Path::new(lines[0]).is_absolute()
        || lines[0].chars().any(char::is_whitespace)
    {
        return Err(BuildError::InvalidOutput);
    }
    Ok(PathBuf::from(lines[0]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandOutput, CommandSpec};
    use std::{cell::RefCell, fs};

    struct Fake {
        seen: RefCell<Option<CommandSpec>>,
        candidate: String,
    }
    impl CommandRunner for Fake {
        fn run(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
            if spec.program == "git" {
                return crate::command::SystemRunner.run(spec);
            }
            *self.seen.borrow_mut() = Some(spec.clone());
            let path = PathBuf::from(&spec.args[5]);
            fs::write(path, &self.candidate)?;
            Ok(CommandOutput {
                code: Some(0),
                signal: None,
                stdout: vec![],
                stderr: vec![],
            })
        }
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let output = crate::command::test_git_command()
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    pub(super) fn commit_fixture(root: &Path) -> String {
        git(root, &["init", "-q", "-b", "main", "--template="]);
        git(root, &["config", "user.name", "Test"]);
        git(root, &["config", "user.email", "test@example.invalid"]);
        git(root, &["add", "flake.nix", "flake.lock"]);
        git(root, &["commit", "-qm", "initial"]);
        git(root, &["rev-parse", "HEAD"])
    }

    #[test]
    fn working_source_uses_current_tracked_bytes_and_preserves_staging() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        fs::write(repo.join("flake.nix"), "old").unwrap();
        fs::write(repo.join("flake.lock"), "{}").unwrap();
        commit_fixture(repo);
        for file in ["removed", "missing", "mode"] {
            fs::write(repo.join(file), file).unwrap();
        }
        git(repo, &["add", "."]);
        git(repo, &["commit", "-qm", "files"]);
        git(repo, &["rm", "removed"]);
        fs::remove_file(repo.join("missing")).unwrap();
        fs::write(repo.join("new.nix"), "staged").unwrap();
        git(repo, &["add", "new.nix"]);
        fs::write(repo.join("new.nix"), "working").unwrap();
        fs::write(repo.join("flake.nix"), "edited").unwrap();
        fs::write(repo.join("stray"), "excluded").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(repo.join("mode"), fs::Permissions::from_mode(0o755)).unwrap();
        let runner = crate::command::SystemRunner;
        let baseline = git::safety_snapshot(&runner, repo).unwrap();
        let source = materialize_working(&runner, repo, &baseline).unwrap();
        assert_eq!(source.snapshot.index_hash, baseline.index_hash);
        assert_eq!(fs::read(source.path.join("new.nix")).unwrap(), b"working");
        assert_eq!(fs::read(source.path.join("flake.nix")).unwrap(), b"edited");
        assert_ne!(
            fs::metadata(source.path.join("mode"))
                .unwrap()
                .permissions()
                .mode()
                & 0o100,
            0
        );
        for file in ["removed", "missing", "stray"] {
            assert!(!source.path.join(file).exists());
        }
        assert_eq!(git(repo, &["show", ":new.nix"]), "staged");
        assert_eq!(baseline, git::safety_snapshot(&runner, repo).unwrap());
        fs::write(source.path.join("new.nix"), "tampered").unwrap();
        assert!(source.verify(&runner, true).is_err());
    }

    #[test]
    fn update_uses_isolated_lock_output_and_safe_selective_args() {
        let dir = tempfile::tempdir().unwrap();
        let old = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"nixpkgs"}},"nixpkgs":{"locked":{"rev":"oldrev00"}}}}"#;
        let new = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"nixpkgs"}},"nixpkgs":{"locked":{"rev":"newrev00"}}}}"#;
        fs::write(dir.path().join("flake.lock"), old).unwrap();
        fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        let fake = Fake {
            seen: RefCell::new(None),
            candidate: new.into(),
        };
        let head = commit_fixture(dir.path());
        let source = materialize(&fake, dir.path(), &head).unwrap();
        let result = resolve(&fake, source, &["nixpkgs".into()]).unwrap();
        assert_eq!(result.changes.len(), 1);
        assert_eq!(result.changes[0].summary(), "nixpkgs: oldrev00 -> newrev00");
        let spec = fake.seen.borrow();
        assert_eq!(spec.as_ref().unwrap().args.last().unwrap(), "nixpkgs");
        assert_eq!(
            spec.as_ref().unwrap().cwd.as_ref(),
            Some(&result.source.path)
        );
        assert_eq!(
            fs::read(result.source.path.join("flake.lock")).unwrap(),
            new.as_bytes()
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("flake.lock")).unwrap(),
            old
        );
    }

    #[test]
    fn build_spec_uses_materialized_source_and_suppresses_result_link() {
        let root = Path::new("/tmp/private/root");
        let flake = Path::new("/tmp/a path");
        let spec = build_spec(&git_flake_ref(flake), flake, "db.prod", root).unwrap();
        let args: Vec<_> = spec
            .args
            .iter()
            .map(|v| v.to_string_lossy().into_owned())
            .collect();
        assert!(!args.contains(&"--reference-lock-file".into()));
        assert!(args.contains(&"--no-update-lock-file".into()));
        assert!(args.contains(&"--no-write-lock-file".into()));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--out-link", "/tmp/private/root"])
        );
        assert!(
            args.last()
                .unwrap()
                .contains("git+file:///tmp/a%20path#.nixosConfigurations.\"db.prod\"")
        );
        assert!(build_spec("git+file:///tmp", Path::new("/tmp"), "bad#host", root).is_err());
    }

    #[test]
    fn build_output_requires_single_store_path() {
        assert_eq!(
            parse_build_output(b"/nix/store/abc-system\n").unwrap(),
            PathBuf::from("/nix/store/abc-system")
        );
        assert!(parse_build_output(b"building\n/nix/store/abc\n").is_err());
        assert!(parse_build_output(b"./result\n").is_err());
    }

    #[test]
    fn system_closure_validation_requires_nixos_activation_interface() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_system_closure(dir.path()));
        fs::write(dir.path().join("nixos-version"), "test").unwrap();
        fs::create_dir(dir.path().join("bin")).unwrap();
        fs::write(dir.path().join("bin/switch-to-configuration"), "").unwrap();
        assert!(is_system_closure(dir.path()));
    }
    #[test]
    #[ignore = "requires real Nix and an isolated writable local store"]
    fn private_git_source_preserves_physical_lock_and_dirty_metadata() {
        use crate::command::SystemRunner;
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("source with spaces");
        fs::create_dir(&repo).unwrap();
        let system = format!("{}-linux", std::env::consts::ARCH);
        let other_system = if system == "aarch64-linux" {
            "x86_64-linux"
        } else {
            "aarch64-linux"
        };
        fs::write(
            repo.join("flake.nix"),
            r#"{ outputs = { self }:
        let
          system = "@system@";
          fixture = target: builtins.derivation {
            name = "selected-system";
            system = target;
            builder = "/bin/sh";
            PATH = @fixturePath@;
            provenance = self.rev or (self.dirtyRev or "unknown");
            args = [ "-eu" "-c" ''
              mkdir -p "$out/bin"
              touch "$out/nixos-version" "$out/bin/switch-to-configuration"
            '' ];
          };
        in {
          nixosConfigurations = {
            "db.prod".config.system.build.toplevel = fixture system;
            broken = throw "an unselected host should never be evaluated";
          } // (if (builtins.fromJSON (builtins.readFile ./flake.lock)).marker == "candidate"
                then {
                  added.config.system.build.toplevel = fixture system;
                  foreign.config.system.build.toplevel = fixture "@otherSystem@";
                } else {});
          packages.${system}.nixosConfigurations."db.prod".config.system.build.toplevel =
            builtins.toFile "shadow-system" "package";
          proof = rec {
            lock = (builtins.fromJSON (builtins.readFile ./flake.lock)).marker;
            dirtyRev = self.dirtyRev or null;
            rev = self.rev or null;
            lastModified = self.lastModified or null;
            drvPath = (builtins.derivation {
              name = "source-provenance";
              system = "x86_64-linux";
              builder = "/bin/false";
              inherit lock dirtyRev;
            }).drvPath;
          };
        }; }"#
                .replace("@system@", &system)
                .replace("@otherSystem@", other_system)
                .replace(
                    "@fixturePath@",
                    &serde_json::to_string(&std::env::var("PATH").unwrap()).unwrap(),
                ),
        )
        .unwrap();
        fs::write(
            repo.join("flake.lock"),
            r#"{"version":7,"root":"root","nodes":{"root":{}},"marker":"original"}"#,
        )
        .unwrap();
        let head = commit_fixture(&repo);
        let snapshot = materialize(&SystemRunner, &repo, &head).unwrap();
        struct LocalNix<'a> {
            fixture: &'a Path,
            system: &'a str,
        }
        impl CommandRunner for LocalNix<'_> {
            fn run(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
                if spec.program != "nix" {
                    return SystemRunner.run(spec);
                }
                let store = format!(
                    "local?store={0}/store&state={0}/state&log={0}/log",
                    self.fixture.display()
                );
                let spec = spec
                    .clone()
                    .args(["--store", &store, "--offline", "--system", self.system])
                    .args(["--option", "sandbox", "false"])
                    .args(["--option", "build-users-group", ""])
                    .args(["--option", "builders", ""])
                    .args(["--option", "extra-platforms", ""])
                    .args(["--extra-experimental-features", "nix-command flakes"])
                    .env("XDG_CACHE_HOME", self.fixture.join("cache"));
                SystemRunner.run(&spec)
            }
        }
        let local_nix = LocalNix {
            fixture: fixture.path(),
            system: &system,
        };
        assert_eq!(
            snapshot.list_hosts(&local_nix).unwrap(),
            ["broken", "db.prod"]
        );
        let candidate = r#"{"version":7,"root":"root","nodes":{"root":{}},"marker":"candidate"}"#;
        let candidate = Candidate {
            changes: vec![],
            lock: candidate.as_bytes().to_vec(),
            source: snapshot,
        };
        let snapshot = &candidate.source.path;
        fs::write(snapshot.join("flake.lock"), candidate.lock()).unwrap();
        assert_eq!(
            candidate.list_hosts(&local_nix).unwrap(),
            ["added", "broken", "db.prod", "foreign"]
        );
        fs::write(repo.join("flake.lock"), candidate.lock()).unwrap();
        let evaluate = |source: &Path| {
            let result = local_nix
                .run(
                    &CommandSpec::new("nix")
                        .args(["eval", "--json"])
                        .args(LOCKED_EVALUATION)
                        .args([format!("{}#proof", git_flake_ref(source))]),
                )
                .unwrap();
            assert_eq!(
                result.code,
                Some(0),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()
        };
        let live = evaluate(&repo);
        let isolated = evaluate(snapshot);
        assert_eq!(live, isolated);
        assert_eq!(isolated["lock"], "candidate");
        assert!(isolated["dirtyRev"].is_string());
        assert!(isolated["rev"].is_null());
        assert!(isolated["drvPath"].as_str().unwrap().ends_with(".drv"));

        let first_root = candidate.build_root(0);
        let second_root = candidate.build_root(1);
        let desired = desired_closure(&local_nix, &candidate, "db.prod").unwrap();
        assert!(!desired.exists());
        let first = build_candidate(&local_nix, &candidate, "added", &first_root).unwrap();
        let second = build_candidate(&local_nix, &candidate, "db.prod", &second_root).unwrap();
        assert!(second.to_string_lossy().ends_with("-selected-system"));
        assert_eq!(desired, second);
        assert_eq!(first, second);
        assert!(is_rooted_system_closure(&first, &first_root));
        assert!(is_rooted_system_closure(&second, &second_root));
        verify_registered_closure(&local_nix, &first, None).unwrap();
        assert!(matches!(
            build_candidate(&local_nix, &candidate, "foreign", &candidate.build_root(2)),
            Err(BuildError::Failed { .. })
        ));
        git(&repo, &["add", "flake.lock"]);
        git(&repo, &["commit", "-qm", "publish fixture"]);
        let commit = git(&repo, &["rev-parse", "HEAD"]);
        let clean = materialize_revision(
            &local_nix,
            &repo,
            &commit,
            &crate::transaction::hash(candidate.lock()),
        )
        .unwrap();
        assert_eq!(
            clean.list_revision_hosts(&local_nix).unwrap(),
            ["added", "broken", "db.prod", "foreign"]
        );
        let clean_root = candidate.build_root(3);
        let clean_output = clean
            .build_revision(&local_nix, "db.prod", &clean_root)
            .unwrap();
        verify_rooted_closure(&local_nix, &clean_output, &clean_root).unwrap();
        assert_ne!(clean_output, second);
    }
    #[test]
    #[ignore = "requires real Nix and an isolated writable local store"]
    fn working_flake_matches_native_git_source() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        fs::write(
            repo.join("flake.nix"),
            r#"{
          outputs = { self }: let
            value = import ./tracked.nix;
            added = if builtins.pathExists ./module.nix then import ./module.nix else null;
            revision = self.rev or self.dirtyRev;
          in {
            proof = {
              inherit value added;
              rev = self.rev or null;
              shortRev = self.shortRev or null;
              dirty = self.dirtyRev or null;
              dirtyShort = self.dirtyShortRev or null;
              count = self.revCount or null;
              modified = self.lastModified or null;
              extra = builtins.pathExists ./extra;
              source = self.narHash;
              drvPath = (builtins.derivation {
                name = "working-source";
                system = "x86_64-linux";
                builder = "/bin/false";
                inherit revision;
                config = builtins.toJSON { inherit value added; };
              }).drvPath;
            };
          };
        }"#,
        )
        .unwrap();
        fs::write(
            repo.join("flake.lock"),
            r#"{"version":7,"root":"root","nodes":{"root":{}}}"#,
        )
        .unwrap();
        commit_fixture(&repo);
        let tracked = repo.join("tracked.nix");
        fs::write(&tracked, "0").unwrap();
        git(&repo, &["add", "tracked.nix"]);
        git(&repo, &["commit", "-qm", "tracked module"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        fs::write(repo.join("extra"), "excluded").unwrap();
        let runner = crate::command::SystemRunner;
        let eval = |path: &Path| {
            let result = runner
                .run(
                    &CommandSpec::new("nix")
                        .args([
                            "--extra-experimental-features",
                            "nix-command flakes",
                            "--offline",
                            "--store",
                        ])
                        .args([format!(
                            "local?store={0}/store&state={0}/state&log={0}/log",
                            dir.path().display()
                        )])
                        .args(["eval", "--json"])
                        .args(LOCKED_EVALUATION)
                        .args([format!("{}#proof", git_flake_ref(path))])
                        .env("XDG_CACHE_HOME", dir.path().join("cache")),
                )
                .unwrap();
            assert_eq!(
                result.code,
                Some(0),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()
        };
        let check = |case: &str, value: i32, added: Option<i32>| {
            let baseline = git::safety_snapshot(&runner, &repo).unwrap();
            let source = materialize_working(&runner, &repo, &baseline).unwrap();
            let proof = eval(&source.path);
            assert_eq!(proof, eval(&repo), "{case}");
            assert_eq!(proof["value"], value);
            assert_eq!(proof["added"], serde_json::json!(added));
            assert_eq!(proof["extra"], false);
            assert!(proof["source"].is_string() && proof["modified"].is_number());
            assert_eq!(git::safety_snapshot(&runner, &repo).unwrap(), baseline);
            proof
        };
        let clean = check("clean", 0, None);
        assert_eq!(clean["rev"], head);
        assert!(clean["dirty"].is_null());
        fs::write(&tracked, "1").unwrap();
        git(&repo, &["add", "tracked.nix"]);
        let staged = check("staged tracked edit", 1, None);
        assert!(staged["rev"].is_null());
        assert_eq!(staged["dirty"], format!("{head}-dirty"));
        fs::write(&tracked, "2").unwrap();
        let partial = check("partially staged tracked file", 2, None);
        assert_eq!(git(&repo, &["show", ":tracked.nix"]), "1");
        assert_ne!(staged["drvPath"], partial["drvPath"]);
        fs::write(&tracked, "0").unwrap();
        check("working bytes restored with a staged edit", 0, None);
        git(&repo, &["add", "tracked.nix"]);
        fs::write(repo.join("module.nix"), "3").unwrap();
        assert_eq!(check("untracked addition", 0, None), clean);
        git(&repo, &["add", "module.nix"]);
        let added = check("staged addition only", 0, Some(3));
        assert_eq!(added["dirty"], staged["dirty"]);
        fs::write(repo.join("module.nix"), "4").unwrap();
        let edited = check("partially staged addition", 0, Some(4));
        assert_ne!(edited["drvPath"], added["drvPath"]);
        assert_eq!(git(&repo, &["show", ":module.nix"]), "3");
        git(&repo, &["commit", "-qam", "commit identical working bytes"]);
        let committed = check("same bytes at clean revision", 0, Some(4));
        assert_eq!(edited["source"], committed["source"]);
        assert_ne!(edited["drvPath"], committed["drvPath"]);
    }

    #[test]
    #[ignore = "requires real Nix and an isolated writable local store"]
    fn build_out_link_keeps_the_output_alive_across_gc() {
        use crate::command::SystemRunner;
        let fixture = tempfile::tempdir().unwrap();
        let store = format!("local?root={}", fixture.path().join("store").display());
        let root = fixture.path().join("built-system");
        let nix = |args: &[&str]| {
            let result = SystemRunner
                .run(
                    &CommandSpec::new("nix")
                        .args([
                            "--extra-experimental-features",
                            "nix-command flakes",
                            "--store",
                            &store,
                        ])
                        .args(args.iter().copied())
                        .env("XDG_CACHE_HOME", fixture.path().join("cache")),
                )
                .unwrap();
            assert_eq!(
                result.code,
                Some(0),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            result.stdout
        };
        let built = nix(&[
            "build",
            "--offline",
            "--out-link",
            root.to_str().unwrap(),
            "--print-out-paths",
            "--expr",
            r#"builtins.toFile "gc-fixture" "keep while transaction is active""#,
        ]);
        let closure = String::from_utf8(built).unwrap();
        let closure = closure.trim();
        nix(&["store", "gc"]);
        assert_eq!(
            String::from_utf8(nix(&["path-info", closure]))
                .unwrap()
                .trim(),
            closure
        );
        fs::remove_file(&root).unwrap();
        nix(&["store", "gc"]);
        let relative = Path::new(closure).strip_prefix("/").unwrap();
        assert!(!fixture.path().join("store").join(relative).exists());
    }
}

#[cfg(test)]
mod foreign_builder_test {
    use super::*;
    use crate::command::{CommandOutput, SystemRunner};

    struct RemoteBuildRunner;

    impl CommandRunner for RemoteBuildRunner {
        fn run(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
            if spec.program == "nix" && spec.args.first().is_some_and(|arg| arg == "build") {
                return SystemRunner.run(&spec.clone().args(["--max-jobs", "0"]));
            }
            SystemRunner.run(spec)
        }
    }

    fn nix_text(spec: CommandSpec) -> String {
        let result = SystemRunner.run(&spec).unwrap();
        assert_eq!(
            result.code,
            Some(0),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap().trim().to_owned()
    }

    #[test]
    #[ignore = "requires a configured Nix builder for the foreign NixOS system"]
    fn realizes_foreign_nixos_system_on_configured_builder() {
        let system = std::env::var("NIXOS_UPDATE_TEST_FOREIGN_SYSTEM")
            .expect("select x86_64-linux or aarch64-linux via NIXOS_UPDATE_TEST_FOREIGN_SYSTEM");
        assert_ne!(system, format!("{}-linux", std::env::consts::ARCH));
        let elf_machine = match system.as_str() {
            "aarch64-linux" => [0xb7, 0],
            "x86_64-linux" => [0x3e, 0],
            _ => panic!("unsupported test target {system:?}"),
        };
        let nixpkgs = nix_text(
            CommandSpec::new("nix")
                .args([
                    "eval",
                    "--impure",
                    "--raw",
                    "--expr",
                    "(builtins.getFlake (toString ./.)).inputs.nixpkgs.outPath",
                ])
                .cwd(env!("CARGO_MANIFEST_DIR")),
        );
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("foreign-system");
        fs::create_dir(&repo).unwrap();
        // A per-run marker gives the system a new output path. Dependencies
        // can come from substitutes while the system build needs a builder.
        let marker = fixture.path().file_name().unwrap().to_str().unwrap();
        fs::write(
            repo.join("flake.nix"),
            r#"{
                inputs.nixpkgs.url = "path:@nixpkgs@";
                outputs = { nixpkgs, ... }: {
                    nixosConfigurations.foreign = nixpkgs.lib.nixosSystem {
                        system = "@system@";
                        modules = [{
                            system.stateVersion = "24.11";
                            boot.loader.grub.enable = false;
                            fileSystems."/" = { device = "/dev/vda"; fsType = "ext4"; };
                            environment.etc."nixos-update-foreign-fixture".text = "@marker@";
                        }];
                    };
                };
            }"#
            .replace("@nixpkgs@", &nixpkgs)
            .replace("@system@", &system)
            .replace("@marker@", marker),
        )
        .unwrap();
        nix_text(
            CommandSpec::new("nix")
                .args(["flake", "lock"])
                .args([format!("path:{}", repo.display())])
                .cwd(&repo),
        );
        let commit = super::tests::commit_fixture(&repo);
        let lock = fs::read(repo.join("flake.lock")).unwrap();
        let source = materialize_revision(
            &SystemRunner,
            &repo,
            &commit,
            &crate::transaction::hash(&lock),
        )
        .unwrap();
        let derivation = nix_text(
            CommandSpec::new("nix")
                .args(["eval", "--raw"])
                .args(LOCKED_EVALUATION)
                .args([format!(
                    "{}#.nixosConfigurations.foreign.config.system.build.toplevel.drvPath",
                    source.revision_ref()
                )])
                .cwd(&source.path),
        );
        assert!(derivation.ends_with(".drv"), "{derivation}");
        println!("Evaluated {system} system {derivation}");
        let builders = nix_text(CommandSpec::new("nix").args(["config", "show", "builders"]));
        assert!(
            !builders.is_empty(),
            "Nix has no configured remote builders"
        );
        let root = fixture.path().join("built-system");
        let closure = source
            .build_revision(&RemoteBuildRunner, "foreign", &root)
            .unwrap();
        verify_rooted_closure(&SystemRunner, &closure, &root).unwrap();
        assert_eq!(
            fs::read_to_string(closure.join("etc/nixos-update-foreign-fixture")).unwrap(),
            marker
        );
        let elf = fs::read(closure.join("sw/bin/bash")).unwrap();
        assert_eq!(elf.get(..4), Some(b"\x7fELF".as_slice()));
        assert_eq!(elf.get(18..20), Some(elf_machine.as_slice()));
        println!("Verified {system} closure {}", closure.display());
    }
}
