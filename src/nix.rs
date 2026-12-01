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
        .run(&CommandSpec {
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
}
