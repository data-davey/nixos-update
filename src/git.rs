use std::{
    fs, io,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::command::{CommandRunner, CommandSpec};
use crate::transaction::Journal;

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
    pub upstream_remote: Option<String>,
    pub upstream_branch: Option<String>,
    pub upstream_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetySnapshot {
    pub head: String,
    pub branch: Option<String>,
    pub index_hash: String,
    pub original_lock_hash: String,
}

#[derive(Debug, Error)]
pub enum RevalidationError {
    #[error("repository state could not be revalidated: {0}")]
    Git(#[from] PreflightError),
    #[error("repository changed during transaction; refusing to overwrite external changes")]
    Conflict,
}

pub fn safety_snapshot<R: CommandRunner>(
    runner: &R,
    root: &Path,
) -> Result<SafetySnapshot, PreflightError> {
    let head = git_text(runner, root, ["rev-parse", "HEAD"])?;
    let branch = optional_git_text(runner, root, ["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    let index = git_bytes(runner, root, ["ls-files", "--stage", "-z"])?;
    let lock = fs::read(root.join("flake.lock"))
        .map_err(|e| PreflightError::Git(format!("cannot read flake.lock: {e}")))?;
    Ok(SafetySnapshot {
        head,
        branch,
        index_hash: hash(&index),
        original_lock_hash: hash(&lock),
    })
}

pub fn revalidate<R: CommandRunner>(
    runner: &R,
    root: &Path,
    snapshot: &SafetySnapshot,
    expected_lock_hash: &str,
    lock_may_be_modified: bool,
) -> Result<(), RevalidationError> {
    let head = git_text(runner, root, ["rev-parse", "HEAD"])?;
    let branch = optional_git_text(runner, root, ["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    let index = git_bytes(runner, root, ["ls-files", "--stage", "-z"])?;
    let staged = git_bytes(
        runner,
        root,
        ["diff-index", "--cached", "--name-only", "-z", &head, "--"],
    )?;
    if !staged.is_empty() {
        return Err(RevalidationError::Conflict);
    }
    verify_source(runner, root, lock_may_be_modified)?;
    let lock = fs::read(root.join("flake.lock"))
        .map_err(|e| PreflightError::Git(format!("cannot read flake.lock: {e}")))?;
    let status = git_bytes(
        runner,
        root,
        [
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ],
    )?;
    let expected_status: &[u8] = if lock_may_be_modified {
        b" M flake.lock\n"
    } else {
        b""
    };
    if head != snapshot.head
        || branch != snapshot.branch
        || hash(&index) != snapshot.index_hash
        || hash(&lock) != expected_lock_hash
        || status != expected_status
    {
        return Err(RevalidationError::Conflict);
    }
    Ok(())
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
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
    if has_git_overrides() {
        return Err(PreflightError::Git(
            "inherited Git environment overrides are unsupported".into(),
        ));
    }
    let git_root = git_path(runner, &root, ["rev-parse", "--show-toplevel"])?;
    let canonical_git_root =
        fs::canonicalize(git_root).map_err(|e| PreflightError::Git(e.to_string()))?;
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
        [
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ],
    )?;
    if !status.is_empty() {
        return Err(PreflightError::Dirty);
    }

    verify_source(runner, &root, false)?;
    let branch = optional_git_text(
        runner,
        &root,
        ["symbolic-ref", "--quiet", "--short", "HEAD"],
    )?;
    if require_branch && branch.is_none() {
        return Err(PreflightError::DetachedHead);
    }
    let head = git_text(runner, &root, ["rev-parse", "HEAD"])?;
    let (upstream_remote, upstream_branch, upstream_url) = if require_upstream {
        let branch_name = branch.as_deref().ok_or(PreflightError::DetachedHead)?;
        let remote = upstream_config_value(runner, &root, &format!("branch.{branch_name}.remote"))?;
        let merge = upstream_config_value(runner, &root, &format!("branch.{branch_name}.merge"))?;
        let branch_name = merge
            .strip_prefix("refs/heads/")
            .ok_or(PreflightError::MissingUpstream)?;
        if remote == "."
            || remote.is_empty()
            || remote.starts_with('-')
            || branch_name.is_empty()
            || branch_name.starts_with('-')
        {
            return Err(PreflightError::MissingUpstream);
        }
        git_text(runner, &root, ["check-ref-format", &merge])?;
        let endpoint = push_endpoint(runner, &root, &remote)?;
        let tip = remote_tip(runner, &root, &endpoint, branch_name)?;
        if tip.as_deref() != Some(head.as_str()) {
            return Err(PreflightError::UpstreamMismatch);
        }
        (Some(remote), Some(branch_name.to_owned()), Some(endpoint))
    } else {
        (None, None, None)
    };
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
    Ok(GitState {
        root,
        head,
        branch,
        upstream,
        upstream_remote,
        upstream_branch,
        upstream_url,
    })
}

pub fn preflight_resume<R: CommandRunner>(
    runner: &R,
    flake: &Path,
    journal: &Journal,
) -> Result<GitState, PreflightError> {
    let root = fs::canonicalize(flake).map_err(|source| PreflightError::Path {
        path: flake.to_path_buf(),
        source,
    })?;
    if root != journal.repository {
        return Err(PreflightError::NotRepositoryRoot(root));
    }
    if has_git_overrides() {
        return Err(PreflightError::Git(
            "inherited Git environment overrides are unsupported".into(),
        ));
    }
    let git_root = git_path(runner, &root, ["rev-parse", "--show-toplevel"])?;
    let canonical_git_root =
        fs::canonicalize(git_root).map_err(|e| PreflightError::Git(e.to_string()))?;
    if canonical_git_root != root {
        return Err(PreflightError::NotRepositoryRoot(root));
    }
    for name in ["flake.nix", "flake.lock"] {
        let path = root.join(name);
        let metadata =
            fs::symlink_metadata(path).map_err(|_| PreflightError::InvalidFlakeFile(name))?;
        if !metadata.file_type().is_file() {
            return Err(PreflightError::InvalidFlakeFile(name));
        }
        git_text(runner, &root, ["ls-files", "--error-unmatch", name])
            .map_err(|_| PreflightError::InvalidFlakeFile(name))?;
    }
    verify_source(runner, &root, true)?;
    let head = git_text(runner, &root, ["rev-parse", "HEAD"])?;
    let branch = optional_git_text(
        runner,
        &root,
        ["symbolic-ref", "--quiet", "--short", "HEAD"],
    )?;
    if branch != journal.branch {
        return Err(PreflightError::Git(
            "current branch does not match the transaction journal".into(),
        ));
    }
    let lock = fs::read(root.join("flake.lock"))
        .map_err(|e| PreflightError::Git(format!("cannot read flake.lock: {e}")))?;
    let lock_hash = hash(&lock);
    let phase = if journal.phase == crate::transaction::Phase::RecoveryRequired {
        journal.recovery_from.ok_or_else(|| {
            PreflightError::Git("recovery journal has no interrupted phase".into())
        })?
    } else {
        journal.phase
    };
    use crate::transaction::Phase;
    let is_pre_activation = matches!(
        phase,
        Phase::Prepared
            | Phase::LockInstallStarted
            | Phase::LockInstalled
            | Phase::BuildStarted
            | Phase::Built
            | Phase::Aborted
            | Phase::RestoreStarted
    );
    let lock_is_original = lock_hash == journal.original_lock_hash;
    let lock_is_candidate = lock_hash == journal.candidate_lock_hash;
    let valid_lock_for_phase = match phase {
        Phase::Prepared | Phase::BuildStarted | Phase::Built | Phase::Aborted => lock_is_original,
        Phase::LockInstallStarted | Phase::RestoreStarted => lock_is_original || lock_is_candidate,
        Phase::LockInstalled => lock_is_candidate,
        _ => lock_is_candidate,
    };
    if !valid_lock_for_phase {
        return Err(PreflightError::Git(
            "live flake.lock does not match a safe state for the recorded transaction phase".into(),
        ));
    }
    let status = git_bytes(
        runner,
        &root,
        [
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ],
    )?;
    let is_original_head = head == journal.original_head;
    let expected_status: &[u8] = if is_pre_activation {
        if !is_original_head {
            return Err(PreflightError::Git(
                "HEAD changed before activation was recorded".into(),
            ));
        }
        if lock_is_original {
            b""
        } else {
            b" M flake.lock\n"
        }
    } else if is_original_head {
        b" M flake.lock\n"
    } else {
        b""
    };
    if status != expected_status {
        return Err(PreflightError::Dirty);
    }
    Ok(GitState {
        root,
        head,
        branch,
        upstream: journal.upstream.clone(),
        upstream_remote: journal.upstream_remote.clone(),
        upstream_branch: journal.upstream_branch.clone(),
        upstream_url: journal.upstream_url.clone(),
    })
}

fn optional_git_text<R: CommandRunner, const N: usize>(
    runner: &R,
    cwd: &Path,
    args: [&str; N],
) -> Result<Option<String>, PreflightError> {
    Ok(optional_git_bytes(runner, cwd, args)?
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_owned()))
}

fn optional_git_bytes<R: CommandRunner, const N: usize>(
    runner: &R,
    cwd: &Path,
    args: [&str; N],
) -> Result<Option<Vec<u8>>, PreflightError> {
    let spec = CommandSpec::new("git").args(args).cwd(cwd);
    let out = runner
        .run(&spec)
        .map_err(|e| PreflightError::Git(e.to_string()))?;
    if out.code == Some(0) {
        Ok(Some(out.stdout))
    } else if out.code == Some(1) || (args[0] == "rev-parse" && out.code == Some(128)) {
        Ok(None)
    } else {
        Err(PreflightError::Git(format!(
            "git {} returned {:?}",
            args[0], out.code
        )))
    }
}

pub fn upstream_config_value<R: CommandRunner>(
    runner: &R,
    root: &Path,
    key: &str,
) -> Result<String, PreflightError> {
    let bytes = optional_git_bytes(runner, root, ["config", "--null", "--get-all", key])?
        .ok_or(PreflightError::MissingUpstream)?;
    git_record(&bytes, '\0')
        .map(str::to_owned)
        .ok_or_else(|| PreflightError::Git("expected exactly one UTF-8 upstream setting".into()))
}

pub fn git_text<R: CommandRunner, const N: usize>(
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
        Err(PreflightError::Git(crate::command::redacted_diagnostics(
            &out.stderr,
        )))
    }
}

fn git_path<R: CommandRunner, const N: usize>(
    runner: &R,
    cwd: &Path,
    args: [&str; N],
) -> Result<String, PreflightError> {
    let bytes = git_bytes(runner, cwd, args)?;
    // A path can end in whitespace. Git adds one newline per path.
    git_record(&bytes, '\n')
        .map(str::to_owned)
        .ok_or_else(|| PreflightError::Git("expected exactly one UTF-8 Git path".into()))
}

fn git_record(bytes: &[u8], terminator: char) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| text.strip_suffix(terminator))
        .filter(|value| !value.is_empty() && !value.contains(['\n', '\r', '\0']))
}

pub fn push_endpoint<R: CommandRunner>(
    runner: &R,
    root: &Path,
    remote: &str,
) -> Result<String, PreflightError> {
    let unsupported = || {
        PreflightError::Git(
        "push requires one canonical local bare repository with identical fetch and push URLs, without rewrites, mirror mode, or custom push hooks or helpers".into(),
    )
    };
    let fetch = git_path(runner, root, ["remote", "get-url", "--all", remote])?;
    let push = git_path(
        runner,
        root,
        ["remote", "get-url", "--push", "--all", remote],
    )?;
    if fetch != push {
        return Err(unsupported());
    }
    if optional_git_text(runner, root, ["config", "--get-regexp", r"^url\."])?.is_some()
        || optional_git_text(
            runner,
            root,
            [
                "config",
                "--bool",
                "--get",
                &format!("remote.{remote}.mirror"),
            ],
        )?
        .as_deref()
            == Some("true")
    {
        return Err(unsupported());
    }
    for key in [
        "core.hooksPath".to_owned(),
        format!("remote.{remote}.receivepack"),
        format!("remote.{remote}.uploadpack"),
    ] {
        if optional_git_text(runner, root, ["config", "--get", &key])?.is_some() {
            return Err(unsupported());
        }
    }
    if root.join(".git/hooks/pre-push").symlink_metadata().is_ok() {
        return Err(unsupported());
    }
    let path = Path::new(&fetch);
    if !path.is_absolute()
        || !fs::canonicalize(path).is_ok_and(|canonical| canonical.as_os_str() == path.as_os_str())
        || git_text(runner, path, ["rev-parse", "--is-bare-repository"])? != "true"
    {
        return Err(unsupported());
    }
    Ok(fetch)
}

pub fn remote_tip<R: CommandRunner>(
    runner: &R,
    _root: &Path,
    endpoint: &str,
    branch: &str,
) -> Result<Option<String>, PreflightError> {
    let full_ref = format!("refs/heads/{branch}");
    let sandbox = tempfile::tempdir().map_err(|err| PreflightError::Git(err.to_string()))?;
    let output = runner
        .run(
            &CommandSpec::new("git")
                .args(["ls-remote", "--refs", "--", endpoint, &full_ref])
                .cwd(sandbox.path())
                .isolated_git(),
        )
        .map_err(|err| PreflightError::Git(err.to_string()))?;
    if output.code != Some(0) {
        return Err(PreflightError::Git(format!(
            "git ls-remote returned {:?}",
            output.code
        )));
    }
    let result = String::from_utf8_lossy(&output.stdout);
    let result = result.trim();
    if result.is_empty() {
        return Ok(None);
    }
    let (id, found) = result
        .split_once('\t')
        .ok_or_else(|| PreflightError::Git("invalid remote ref response".into()))?;
    if found != full_ref
        || !matches!(id.len(), 40 | 64)
        || !id.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(PreflightError::Git("invalid remote ref response".into()));
    }
    Ok(Some(id.to_owned()))
}

fn has_git_overrides() -> bool {
    std::env::vars_os().any(|(key, _)| {
        let key = key.as_encoded_bytes();
        key.starts_with(b"GIT_") && key != b"GIT_PAGER"
    })
}

fn verify_source<R: CommandRunner>(
    runner: &R,
    root: &Path,
    allow_lock: bool,
) -> Result<(), PreflightError> {
    let unsupported = || {
        PreflightError::Git(
            "unsupported Git layout, index entry, operation or source conversion".into(),
        )
    };
    if has_git_overrides() || !fs::symlink_metadata(root.join(".git")).is_ok_and(|m| m.is_dir()) {
        return Err(unsupported());
    }
    for name in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "REBASE_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "BISECT_START",
        "objects/info/alternates",
        "info/attributes",
        "index.lock",
        "shallow",
        "info/grafts",
    ] {
        if root.join(".git").join(name).symlink_metadata().is_ok() {
            return Err(unsupported());
        }
    }
    if optional_git_text(
        runner,
        root,
        [
            "config",
            "--get-regexp",
            r"^(filter\.|core\.(worktree|attributesfile|fsmonitor)|extensions\.)",
        ],
    )?
    .is_some()
        || optional_git_text(
            runner,
            root,
            ["config", "--bool", "--get", "core.sparseCheckout"],
        )?
        .as_deref()
            == Some("true")
        || optional_git_text(runner, root, ["config", "--bool", "--get", "core.autocrlf"])?
            .is_some_and(|v| v != "false")
    {
        return Err(unsupported());
    }
    if !git_bytes(
        runner,
        root,
        ["for-each-ref", "--format=%(refname)", "refs/replace/"],
    )?
    .is_empty()
    {
        return Err(unsupported());
    }
    let tags = git_bytes(runner, root, ["ls-files", "-v", "-z"])?;
    if tags
        .split(|b| *b == 0)
        .filter(|entry| !entry.is_empty())
        .any(|entry| !entry.starts_with(b"H "))
    {
        return Err(unsupported());
    }
    let entries = git_bytes(runner, root, ["ls-files", "--stage", "-z"])?;
    for entry in entries.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let entry = std::str::from_utf8(entry).map_err(|_| unsupported())?;
        let (fields, name) = entry.split_once('\t').ok_or_else(unsupported)?;
        let mut fields = fields.split(' ');
        let mode = fields.next().ok_or_else(unsupported)?;
        let oid = fields.next().ok_or_else(unsupported)?;
        if !matches!(mode, "100644" | "100755")
            || fields.next() != Some("0")
            || name
                .split('/')
                .any(|part| matches!(part, "" | "." | ".." | ".gitattributes"))
        {
            return Err(unsupported());
        }
        let path = root.join(name);
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
            || !fs::canonicalize(&path).is_ok_and(|canonical| canonical == path)
        {
            return Err(unsupported());
        }
        if allow_lock && name == "flake.lock" {
            continue;
        }
        let actual = git_text(runner, root, ["hash-object", "--no-filters", "--", name])?;
        if actual != oid {
            return Err(PreflightError::Dirty);
        }
        use std::os::unix::fs::PermissionsExt;
        let executable = fs::metadata(&path)
            .map_err(|_| unsupported())?
            .permissions()
            .mode()
            & 0o100
            != 0;
        if executable != (mode == "100755") {
            return Err(PreflightError::Dirty);
        }
    }
    Ok(())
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
        let root = format!("{}\n", dir.path().display());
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
            let out = crate::command::test_git_command()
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

    #[test]
    fn real_git_preflight_rejects_modified_staged_and_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = crate::command::test_git_command()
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
        fs::write(dir.path().join("flake.nix"), "original").unwrap();
        fs::write(dir.path().join("flake.lock"), "{}").unwrap();
        run(&["add", "flake.nix", "flake.lock"]);
        run(&["commit", "-qm", "initial"]);

        fs::write(dir.path().join("flake.nix"), "modified").unwrap();
        assert!(matches!(
            preflight(&SystemRunner, dir.path(), false, false),
            Err(PreflightError::Dirty)
        ));

        run(&["add", "flake.nix"]);
        assert!(matches!(
            preflight(&SystemRunner, dir.path(), false, false),
            Err(PreflightError::Dirty)
        ));

        run(&["reset", "--hard", "-q", "HEAD"]);
        fs::write(dir.path().join("stray"), "untracked").unwrap();
        assert!(matches!(
            preflight(&SystemRunner, dir.path(), false, false),
            Err(PreflightError::Dirty)
        ));
    }

    #[test]
    fn mutating_preflight_requires_upstream_when_push_is_requested() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = crate::command::test_git_command()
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

        assert!(matches!(
            preflight(&SystemRunner, dir.path(), true, true),
            Err(PreflightError::MissingUpstream)
        ));
    }

    #[test]
    fn mutating_preflight_rejects_remote_advance_before_transaction() {
        let remote_dir = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let run = |cwd: &Path, args: &[&str]| {
            let out = crate::command::test_git_command()
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(remote_dir.path(), &["init", "--bare", "-q", "remote.git"]);
        run(local.path(), &["init", "-q", "-b", "main"]);
        run(local.path(), &["config", "user.name", "Test"]);
        run(
            local.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        fs::write(local.path().join("flake.nix"), "{}").unwrap();
        fs::write(local.path().join("flake.lock"), "{}").unwrap();
        run(local.path(), &["add", "flake.nix", "flake.lock"]);
        run(local.path(), &["commit", "-qm", "initial"]);
        let remote_path = remote_dir.path().join("remote.git");
        run(
            local.path(),
            &["remote", "add", "origin", remote_path.to_str().unwrap()],
        );
        run(local.path(), &["push", "-u", "origin", "main"]);

        run(
            other.path(),
            &[
                "clone",
                "-q",
                "--branch",
                "main",
                remote_path.to_str().unwrap(),
                ".",
            ],
        );
        run(other.path(), &["config", "user.name", "Other"]);
        run(
            other.path(),
            &["config", "user.email", "other@example.invalid"],
        );
        fs::write(other.path().join("advance"), "remote change").unwrap();
        run(other.path(), &["add", "advance"]);
        run(other.path(), &["commit", "-qm", "advance remote"]);
        run(other.path(), &["push", "origin", "HEAD:main"]);

        assert!(matches!(
            preflight(&SystemRunner, local.path(), true, true),
            Err(PreflightError::UpstreamMismatch)
        ));
        assert!(!local.path().join("advance").exists());
        assert_eq!(
            git_text(&SystemRunner, local.path(), ["rev-parse", "HEAD"]).unwrap(),
            git_text(
                &SystemRunner,
                local.path(),
                ["rev-parse", "HEAD@{upstream}"]
            )
            .unwrap(),
            "checking an upstream must leave the tracking ref untouched"
        );
    }

    #[test]
    fn revalidation_detects_external_worktree_changes_and_allows_only_candidate_lock() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = crate::command::test_git_command()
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
        fs::write(dir.path().join("flake.lock"), "old").unwrap();
        run(&["add", "flake.nix", "flake.lock"]);
        run(&["commit", "-qm", "initial"]);
        let snapshot = safety_snapshot(&SystemRunner, dir.path()).unwrap();
        let candidate_hash = hash(b"candidate");
        fs::write(dir.path().join("flake.lock"), "candidate").unwrap();
        assert!(revalidate(&SystemRunner, dir.path(), &snapshot, &candidate_hash, true).is_ok());
        fs::write(dir.path().join("unrelated"), "external").unwrap();
        assert!(matches!(
            revalidate(&SystemRunner, dir.path(), &snapshot, &candidate_hash, true),
            Err(RevalidationError::Conflict)
        ));
    }

    #[test]
    fn upstream_preflight_preserves_remote_names_containing_slashes() {
        let remote_dir = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let run = |cwd: &Path, args: &[&str]| {
            let out = crate::command::test_git_command()
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(remote_dir.path(), &["init", "--bare", "-q", "remote.git"]);
        run(repo.path(), &["init", "-q", "-b", "main"]);
        run(repo.path(), &["config", "user.name", "Test"]);
        run(
            repo.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        fs::write(repo.path().join("flake.nix"), "{}").unwrap();
        fs::write(repo.path().join("flake.lock"), "{}").unwrap();
        run(repo.path(), &["add", "flake.nix", "flake.lock"]);
        run(repo.path(), &["commit", "-qm", "initial"]);
        let remote_path = remote_dir.path().join("remote.git");
        run(
            repo.path(),
            &[
                "remote",
                "add",
                "team/origin",
                remote_path.to_str().unwrap(),
            ],
        );
        run(repo.path(), &["push", "-u", "team/origin", "main"]);
        let state = preflight(&SystemRunner, repo.path(), true, true).unwrap();
        assert_eq!(state.upstream_remote.as_deref(), Some("team/origin"));
        assert_eq!(state.upstream_branch.as_deref(), Some("main"));
    }
    #[derive(Default)]
    struct FakeQueue(RefCell<VecDeque<String>>);
    impl CommandRunner for FakeQueue {
        fn run(&self, _: &CommandSpec) -> io::Result<CommandOutput> {
            let s = self.0.borrow_mut().pop_front().unwrap();
            Ok(CommandOutput {
                code: Some(0),
                signal: None,
                stdout: s.into_bytes(),
                stderr: vec![],
            })
        }
    }
    #[test]
    fn hidden_index_edit_and_distinct_pushurl_are_rejected() {
        let repo = tempfile::tempdir().unwrap();
        let endpoints = tempfile::tempdir().unwrap();
        let invoke = |cwd: &Path, args: &[&str]| {
            let result = SystemRunner
                .run(
                    &CommandSpec::new("git")
                        .cwd(cwd)
                        .args(args.iter().copied())
                        .isolated_git(),
                )
                .unwrap();
            assert_eq!(result.code, Some(0));
        };
        invoke(repo.path(), &["init", "-q", "-b", "main"]);
        invoke(repo.path(), &["config", "user.name", "Test"]);
        invoke(
            repo.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        fs::write(repo.path().join("flake.nix"), "{}").unwrap();
        fs::write(repo.path().join("flake.lock"), "{}").unwrap();
        invoke(repo.path(), &["add", "flake.nix", "flake.lock"]);
        invoke(repo.path(), &["commit", "-qm", "initial"]);
        invoke(
            repo.path(),
            &["update-index", "--assume-unchanged", "flake.nix"],
        );
        fs::write(repo.path().join("flake.nix"), "hidden").unwrap();
        assert!(
            git_text(&SystemRunner, repo.path(), ["status", "--porcelain"])
                .unwrap()
                .is_empty()
        );
        assert!(preflight(&SystemRunner, repo.path(), true, false).is_err());
        invoke(
            repo.path(),
            &["update-index", "--no-assume-unchanged", "flake.nix"],
        );
        fs::write(repo.path().join("flake.nix"), "{}").unwrap();
        for name in ["read.git", "write.git"] {
            invoke(endpoints.path(), &["init", "-q", "--bare", name]);
        }
        let read = endpoints.path().join("read.git");
        let write = endpoints.path().join("write.git");
        invoke(
            repo.path(),
            &["remote", "add", "origin", read.to_str().unwrap()],
        );
        invoke(repo.path(), &["push", "-qu", "-u", "origin", "main"]);
        invoke(
            repo.path(),
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                write.to_str().unwrap(),
            ],
        );
        assert!(preflight(&SystemRunner, repo.path(), true, true).is_err());
        assert!(
            remote_tip(&SystemRunner, repo.path(), write.to_str().unwrap(), "main")
                .unwrap()
                .is_none()
        );
    }
}
