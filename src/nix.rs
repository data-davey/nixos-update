use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

use tempfile::TempDir;
use thiserror::Error;

use crate::{
    command::{CommandRunner, CommandSpec},
    lockfile::{LockGraph, LockfileError, NodeChange},
};

#[derive(Debug, Error)]
pub enum CandidateError {
    #[error("cannot create private candidate directory: {0}")]
    Temp(#[from] io::Error),
    #[error("Nix could not resolve flake inputs ({status}): {stderr}")]
    Update { status: String, stderr: String },
    #[error("Nix command could not be started: {0}")]
    Spawn(String),
    #[error("unknown or unsupported input selector {0:?}")]
    Selector(String),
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
    pub path: PathBuf,
    _temp: TempDir,
}

pub fn resolve<R: CommandRunner>(
    runner: &R,
    flake: &Path,
    input_names: &[String],
) -> Result<Candidate, CandidateError> {
    let original = LockGraph::read(&flake.join("flake.lock"))?;
    original.validate_snapshot_inputs()?;
    for name in input_names {
        if !original.has_selector(name) {
            return Err(CandidateError::Selector(name.clone()));
        }
    }
    let temp = tempfile::Builder::new().prefix("nixos-update-").tempdir()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
    }
    let candidate_path = temp.path().join("candidate.lock");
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
            stderr: crate::command::redacted_diagnostics(&output.stderr),
        });
    }
    let graph = LockGraph::read(&candidate_path)?;
    graph.validate_snapshot_inputs()?;
    let changes = original.diff(&graph);
    Ok(Candidate {
        changes,
        path: candidate_path,
        _temp: temp,
    })
}

pub fn materialize<R: CommandRunner>(runner: &R, flake: &Path, head: &str) -> io::Result<TempDir> {
    let temp = tempfile::Builder::new()
        .prefix("nixos-update-source-")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir()?;
    let source = temp.path().join("source");
    for spec in [
        CommandSpec::new("git")
            .args([
                "-c",
                "init.templateDir=/dev/null",
                "clone",
                "--no-local",
                "--no-checkout",
                "--",
            ])
            .args([flake.as_os_str(), source.as_os_str()])
            .isolated_git(),
        CommandSpec::new("git")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "checkout",
                "--detach",
                head,
            ])
            .cwd(&source)
            .isolated_git(),
    ] {
        let result = runner.run(&spec)?;
        if result.code != Some(0) {
            return Err(io::Error::other(
                "could not materialise the recorded Git commit",
            ));
        }
    }
    Ok(temp)
}

pub fn verify_build_capabilities<R: CommandRunner>(runner: &R) -> Result<(), BuildError> {
    let result = runner
        .run(&CommandSpec::new("nix").args(["build", "--no-accept-flake-config", "--help"]))
        .map_err(|err| BuildError::Spawn(err.to_string()))?;
    let help = String::from_utf8_lossy(&result.stdout);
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
}

pub fn build_spec(flake: &Path, host: &str, root: Option<&Path>) -> Result<CommandSpec, String> {
    if host.is_empty()
        || host.contains('#')
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
    {
        return Err(format!("{host:?}"));
    }
    let host_attr = serde_json::to_string(host).map_err(|e| e.to_string())?;
    let installable = format!(
        "{}#nixosConfigurations.{host_attr}.config.system.build.toplevel",
        git_flake_ref(flake)
    );
    let spec = CommandSpec::new("nix")
        .args([
            "build",
            "--print-out-paths",
            "--no-update-lock-file",
            "--no-write-lock-file",
            "--no-accept-flake-config",
            "--option",
            "pure-eval",
            "true",
        ])
        .cwd(flake);
    let spec = if let Some(root) = root {
        spec.args([std::ffi::OsStr::new("--out-link"), root.as_os_str()])
    } else {
        spec.args(["--no-link"])
    };
    Ok(spec.args([installable]))
}

pub fn build_candidate<R: CommandRunner>(
    runner: &R,
    flake: &Path,
    head: &str,
    host: &str,
    lockfile: &Path,
    gc_root: Option<&Path>,
) -> Result<PathBuf, BuildError> {
    let snapshot = materialize(runner, flake, head).map_err(BuildError::from_runner)?;
    let source = snapshot.path().join("source");
    let candidate = fs::read(lockfile).map_err(|e| BuildError::Spawn(e.to_string()))?;
    let live = source.join("flake.lock");
    fs::write(&live, &candidate).map_err(|e| BuildError::Spawn(e.to_string()))?;
    let spec = build_spec(&source, host, gc_root).map_err(BuildError::InvalidHost)?;
    let output = runner
        .run_streamed(&spec)
        .map_err(BuildError::from_runner)?;
    if output.code != Some(0) {
        return Err(BuildError::Failed {
            status: output.termination(),
            stderr: crate::command::redacted_diagnostics(&output.stderr),
        });
    }
    if fs::read(live).ok().as_deref() != Some(candidate.as_slice()) {
        return Err(BuildError::InvalidOutput);
    }
    parse_build_output(&output.stdout)
}

pub fn is_system_closure(path: &Path) -> bool {
    path.is_dir()
        && path.join("nixos-version").is_file()
        && path.join("bin/switch-to-configuration").is_file()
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
        let result = resolve(&fake, dir.path(), &["nixpkgs".into()]).unwrap();
        assert_eq!(result.changes.len(), 1);
        assert_eq!(result.changes[0].summary(), "nixpkgs: oldrev00 -> newrev00");
        let spec = fake.seen.borrow();
        assert_eq!(spec.as_ref().unwrap().args.last().unwrap(), "nixpkgs");
        assert_eq!(
            fs::read_to_string(dir.path().join("flake.lock")).unwrap(),
            old
        );
    }

    #[test]
    fn build_spec_uses_materialized_source_and_suppresses_result_link() {
        let spec = build_spec(Path::new("/tmp/a path"), "nixos", None).unwrap();
        let args: Vec<_> = spec
            .args
            .iter()
            .map(|v| v.to_string_lossy().into_owned())
            .collect();
        assert!(!args.contains(&"--reference-lock-file".into()));
        assert!(args.contains(&"--no-update-lock-file".into()));
        assert!(args.contains(&"--no-write-lock-file".into()));
        assert!(args.contains(&"--no-link".into()));
        assert!(
            args.last()
                .unwrap()
                .contains("git+file:///tmp/a%20path#nixosConfigurations.\"nixos\"")
        );
        assert!(build_spec(Path::new("/tmp"), "bad#host", None).is_err());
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
        let git = |args: &[&str]| {
            let result = SystemRunner
                .run(
                    &CommandSpec::new("git")
                        .cwd(&repo)
                        .args(args.iter().copied())
                        .isolated_git(),
                )
                .unwrap();
            assert_eq!(result.code, Some(0));
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        fs::write(
            repo.join("flake.nix"),
            r#"{ outputs = { self }: {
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
        }; }"#,
        )
        .unwrap();
        fs::write(
            repo.join("flake.lock"),
            r#"{"version":7,"root":"root","nodes":{"root":{}},"marker":"original"}"#,
        )
        .unwrap();
        git(&["add", "flake.nix", "flake.lock"]);
        git(&["commit", "-qm", "initial"]);
        let head = git(&["rev-parse", "HEAD"]);
        let snapshot = materialize(&SystemRunner, &repo, &head).unwrap();
        let candidate = r#"{"version":7,"root":"root","nodes":{"root":{}},"marker":"candidate"}"#;
        let snapshot = snapshot.path().join("source");
        fs::write(snapshot.join("flake.lock"), candidate).unwrap();
        fs::write(repo.join("flake.lock"), candidate).unwrap();
        let evaluate = |source: &Path| {
            let store = format!("local?root={}", fixture.path().join("nix").display());
            let result = SystemRunner
                .run(
                    &CommandSpec::new("nix")
                        .args([
                            "--extra-experimental-features",
                            "nix-command flakes",
                            "--store",
                            &store,
                            "eval",
                            "--offline",
                            "--no-update-lock-file",
                            "--no-write-lock-file",
                            "--json",
                        ])
                        .args([format!("{}#proof", git_flake_ref(source))])
                        .env("XDG_CACHE_HOME", fixture.path().join("cache")),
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
        let isolated = evaluate(&snapshot);
        assert_eq!(live, isolated);
        assert_eq!(isolated["lock"], "candidate");
        assert!(isolated["dirtyRev"].is_string());
        assert!(isolated["rev"].is_null());
        assert!(isolated["drvPath"].as_str().unwrap().ends_with(".drv"));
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
