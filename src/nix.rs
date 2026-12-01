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
    #[error("Nix could not resolve flake inputs (exit {code:?}): {stderr}")]
    Update { code: Option<i32>, stderr: String },
    #[error("Nix command could not be started: {0}")]
    Spawn(String),
    #[error(transparent)]
    Lockfile(#[from] LockfileError),
}

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("Nix system build failed (exit {code:?}): {stderr}")]
    Failed { code: Option<i32>, stderr: String },
    #[error("Nix command could not be started: {0}")]
    Spawn(String),
    #[error("unsupported host name: {0}")]
    InvalidHost(String),
    #[error("Nix did not return exactly one system store path")]
    InvalidOutput,
}

pub struct Candidate {
    pub changes: Vec<NodeChange>,
    #[allow(dead_code)]
    pub path: PathBuf,
    _temp: TempDir,
}

pub fn resolve<R: CommandRunner>(
    runner: &R,
    flake: &Path,
    input_names: &[String],
) -> Result<Candidate, CandidateError> {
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
    args.extend(input_names.iter().map(OsString::from));
    let output = runner
        .run_streamed(&CommandSpec {
            program: "nix".into(),
            args,
            cwd: Some(flake.to_path_buf()),
        })
        .map_err(|e| CandidateError::Spawn(e.to_string()))?;
    if output.code != Some(0) {
        return Err(CandidateError::Update {
            code: output.code,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    let original = LockGraph::read(&flake.join("flake.lock"))?;
    let graph = LockGraph::read(&candidate_path)?;
    let changes = original.diff(&graph);
    Ok(Candidate {
        changes,
        path: candidate_path,
        _temp: temp,
    })
}

pub fn build_spec(flake: &Path, host: &str, lockfile: &Path) -> Result<CommandSpec, String> {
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
    Ok(CommandSpec {
        program: "nix".into(),
        args: vec![
            "build".into(),
            "--no-link".into(),
            "--print-out-paths".into(),
            "--no-update-lock-file".into(),
            "--no-write-lock-file".into(),
            "--reference-lock-file".into(),
            lockfile.as_os_str().to_owned(),
            installable.into(),
        ],
        cwd: Some(flake.to_path_buf()),
    })
}

pub fn build_candidate<R: CommandRunner>(
    runner: &R,
    flake: &Path,
    host: &str,
    lockfile: &Path,
) -> Result<PathBuf, BuildError> {
    let spec = build_spec(flake, host, lockfile).map_err(BuildError::InvalidHost)?;
    let output = runner
        .run_streamed(&spec)
        .map_err(|e| BuildError::Spawn(e.to_string()))?;
    if output.code != Some(0) {
        return Err(BuildError::Failed {
            code: output.code,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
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
                stdout: vec![],
                stderr: vec![],
            })
        }
    }

    #[test]
    fn update_uses_isolated_lock_output_and_safe_selective_args() {
        let dir = tempfile::tempdir().unwrap();
        let old = r#"{"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"nixpkgs"}},"nixpkgs":{"locked":{"rev":"oldrev00"}}}}"#;
        let new = r#"{"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"nixpkgs"}},"nixpkgs":{"locked":{"rev":"newrev00"}}}}"#;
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
    fn build_spec_uses_candidate_lock_and_suppresses_result_link() {
        let spec = build_spec(
            Path::new("/tmp/a path"),
            "nixos",
            Path::new("/tmp/candidate.lock"),
        )
        .unwrap();
        let args: Vec<_> = spec
            .args
            .iter()
            .map(|v| v.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--reference-lock-file".into()));
        assert!(args.contains(&"--no-update-lock-file".into()));
        assert!(args.contains(&"--no-write-lock-file".into()));
        assert!(args.contains(&"--no-link".into()));
        assert!(
            args.last()
                .unwrap()
                .contains("git+file:///tmp/a%20path#nixosConfigurations.\"nixos\"")
        );
        assert!(build_spec(Path::new("/tmp"), "bad#host", Path::new("/tmp/lock")).is_err());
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
}
