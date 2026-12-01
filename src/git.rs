use std::{
    fs, io,
    path::{Path, PathBuf},
};

use thiserror::Error;

use crate::command::{CommandRunner, CommandSpec};

#[derive(Debug, Error)]
pub enum PreflightError {
    #[error("cannot resolve flake directory {path}: {source}")]
    Path { path: PathBuf, source: io::Error },
    #[error("flake path is not a Git repository root: {0}")]
    NotRepositoryRoot(PathBuf),
    #[error("{0} must be a tracked regular file")]
    InvalidFlakeFile(&'static str),
    #[error("working tree is not clean (staged, modified, or non-ignored untracked files exist)")]
    Dirty,
    #[error("Git preflight failed: {0}")]
    Git(String),
    #[error("mutating operation requires a named branch")]
    DetachedHead,
    #[error("push requires a configured upstream")]
    MissingUpstream,
    #[error("local HEAD does not match upstream; refusing to modify anything")]
    UpstreamMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitState {
    pub root: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub upstream: Option<String>,
}

pub fn preflight<R: CommandRunner>(
    runner: &R,
    flake: &Path,
    require_branch: bool,
    require_upstream: bool,
) -> Result<GitState, PreflightError> {
    let root = fs::canonicalize(flake).map_err(|source| PreflightError::Path {
        path: flake.to_path_buf(),
        source,
    })?;
    let git_root = git_text(runner, &root, ["rev-parse", "--show-toplevel"])?;
    let canonical_git_root =
        fs::canonicalize(git_root.trim()).map_err(|e| PreflightError::Git(e.to_string()))?;
    if canonical_git_root != root {
        return Err(PreflightError::NotRepositoryRoot(root));
    }

    for (name, path) in [
        ("flake.nix", root.join("flake.nix")),
        ("flake.lock", root.join("flake.lock")),
    ] {
        let metadata =
            fs::symlink_metadata(&path).map_err(|_| PreflightError::InvalidFlakeFile(name))?;
        if !metadata.file_type().is_file() {
            return Err(PreflightError::InvalidFlakeFile(name));
        }
        git_text(runner, &root, ["ls-files", "--error-unmatch", name])
            .map_err(|_| PreflightError::InvalidFlakeFile(name))?;
    }

    let status = git_bytes(
        runner,
        &root,
        ["status", "--porcelain=v1", "--untracked-files=all"],
    )?;
    if !status.is_empty() {
        return Err(PreflightError::Dirty);
    }

    let branch = optional_git_text(
        runner,
        &root,
        ["symbolic-ref", "--quiet", "--short", "HEAD"],
    )?;
    if require_branch && branch.is_none() {
        return Err(PreflightError::DetachedHead);
    }
    let upstream = optional_git_text(
        runner,
        &root,
        [
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    )?;
    let head = git_text(runner, &root, ["rev-parse", "HEAD"])?;
    if require_upstream {
        let upstream_ref = upstream.as_ref().ok_or(PreflightError::MissingUpstream)?;
        let (remote, branch_name) = upstream_ref
            .split_once('/')
            .ok_or_else(|| PreflightError::Git("unsupported upstream ref format".into()))?;
        if remote.starts_with('-')
            || branch_name.starts_with('-')
            || remote.is_empty()
            || branch_name.is_empty()
        {
            return Err(PreflightError::Git(
                "unsupported upstream ref format".into(),
            ));
        }
        checked_git(
            runner,
            &root,
            ["fetch", "--quiet", "--no-tags", "--", remote, branch_name],
        )?;
        let fetched = git_text(runner, &root, ["rev-parse", upstream_ref])?;
        if head != fetched {
            return Err(PreflightError::UpstreamMismatch);
        }
    }
    Ok(GitState {
        root,
        head,
        branch,
        upstream,
    })
}

fn optional_git_text<R: CommandRunner, const N: usize>(
    runner: &R,
    cwd: &Path,
    args: [&str; N],
) -> Result<Option<String>, PreflightError> {
    let spec = CommandSpec::new("git").args(args).cwd(cwd);
    let out = runner
        .run(&spec)
        .map_err(|e| PreflightError::Git(e.to_string()))?;
    if out.code == Some(0) {
        Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned()))
    } else {
        Ok(None)
    }
}
fn git_text<R: CommandRunner, const N: usize>(
    runner: &R,
    cwd: &Path,
    args: [&str; N],
) -> Result<String, PreflightError> {
    let bytes = git_bytes(runner, cwd, args)?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
}
fn git_bytes<R: CommandRunner, const N: usize>(
    runner: &R,
    cwd: &Path,
    args: [&str; N],
) -> Result<Vec<u8>, PreflightError> {
    let spec = CommandSpec::new("git").args(args).cwd(cwd);
    let out = runner
        .run(&spec)
        .map_err(|e| PreflightError::Git(e.to_string()))?;
    if out.code == Some(0) {
        Ok(out.stdout)
    } else {
        Err(PreflightError::Git(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ))
    }
}
fn checked_git<R: CommandRunner, const N: usize>(
    runner: &R,
    cwd: &Path,
    args: [&str; N],
) -> Result<(), PreflightError> {
    git_bytes(runner, cwd, args).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandOutput, CommandSpec, SystemRunner};
    use std::{cell::RefCell, collections::VecDeque};

    #[test]
    fn preflight_rejects_dirty_tree_before_branch_checks() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        fs::write(dir.path().join("flake.lock"), "{}").unwrap();
        // The first response emulates a repository root; status reports an untracked file.
        let root = dir.path().to_str().unwrap().to_owned();
        let fake = FakeQueue(RefCell::new(VecDeque::from([
            root,
            "flake.nix".into(),
            "flake.lock".into(),
            "?? stray\n".into(),
        ])));
        assert!(matches!(
            preflight(&fake, dir.path(), false, false),
            Err(PreflightError::Dirty)
        ));
    }

    #[test]
    fn real_git_preflight_accepts_clean_repo_and_rejects_detached_head() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.invalid"]);
        fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        fs::write(dir.path().join("flake.lock"), "{}").unwrap();
        run(&["add", "flake.nix", "flake.lock"]);
        run(&["commit", "-qm", "initial"]);

        let state = preflight(&SystemRunner, dir.path(), true, false).unwrap();
        assert_eq!(state.branch.as_deref(), Some("main"));
        assert!(state.upstream.is_none());

        run(&["checkout", "--detach", "-q"]);
        assert!(matches!(
            preflight(&SystemRunner, dir.path(), true, false),
            Err(PreflightError::DetachedHead)
        ));
    }
    #[derive(Default)]
    struct FakeQueue(RefCell<VecDeque<String>>);
    impl CommandRunner for FakeQueue {
        fn run(&self, _: &CommandSpec) -> io::Result<CommandOutput> {
            let s = self.0.borrow_mut().pop_front().unwrap();
            Ok(CommandOutput {
                code: Some(0),
                stdout: s.into_bytes(),
                stderr: vec![],
            })
        }
    }
}
