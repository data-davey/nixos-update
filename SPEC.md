# nixos-update — implementation specification

This contract covers local activation, multi-host build validation and publication. The engineering review records the tested configurations and the remaining release evidence. [Verification scope](ENGINEERING_REVIEW.md#verification-scope)

## 1. Objective

Update the inputs of a Git-managed NixOS flake and build the selected configurations against the same private candidate lock. A local NixOS update activates one verified closure. A Linux coordinator can instead publish a lock-only commit after validating the selected systems, and must validate the exact commit before reporting success or pushing it. The operator controls deployment.

The default checkout is `/etc/nixos` and the default host for local update or build-only is the executing machine’s hostname. Publication requires explicit host selection. Git and Nix handle repository, build and transport operations.

## 2. CLI contract

```text
nixos-update [OPTIONS]
  --flake PATH          Flake directory (default /etc/nixos)
  --host NAME           NixOS configuration (repeatable in build-only and publish)
  --all-hosts           Select every candidate configuration in build-only or publish
  --input NAME          Update only this input; repeatable
  --check               Check for input changes; no live lock mutation
  --dry-run             Preview candidate changes and intended operations
  --list-hosts          List configurations in the tracked working flake with its existing lock
  --build-only          Build selected configurations without activation, commit or push
  --publish             Validate selected configurations and commit the lock without activation
  --no-commit           Activate without committing or pushing
  --push                Push the verified update or publication to a supported upstream
  --no-push             Keep eligible commits local (the default)
  --resume              Complete a recoverable interrupted transaction
  --retire              Archive a manually reconciled or superseded transaction
  --help
  --version
```

By default, refresh inputs when the lock is clean, reconcile the local host and commit a changed lock locally only for an initially clean tracked checkout. `--push` is opt-in in update and publication. It conflicts with `--no-commit` and `--no-push`. The journal retains the operation and push decision on resume. `--check`, `--dry-run`, `--list-hosts`, `--build-only`, `--publish`, `--resume`, and `--retire` are mutually exclusive. Allow repeated `--host` or `--all-hosts` in build-only and publish. The two selectors conflict. Require explicit host selection and a commit for publication. Discovery, check, dry-run and build-only may fetch inputs or populate Nix caches and the store. They leave the live lock, Git index, refs, working tree and profiles intact.

Exit codes: 0 success (including no changes), 2 invalid arguments/configuration, 3 failed preflight, 4 input resolution failure, 5 build failure, 6 activation failure, 7 commit failure, 8 push failure, 9 recovery or concurrency conflict. In check mode report available updates in text; do not treat them as failures.

## 3. Preconditions and safety

- Run the CLI as an ordinary user. Only local activation uses sudo. The CLI refuses root execution.
- Resolve the flake path and verify that it is the Git repository root, with both flake files tracked as regular files. Reject symlinked lock files and unsupported repository layouts explicitly.
- Accept staged, unstaged and partially staged tracked changes for local activation and inspection. Treat them as information. Require a clean tracked checkout for `--push` and `--publish`. Exclude untracked files from the flake and explain how to add new modules. Reject unresolved conflicts. Validate tracked bytes and ordinary file modes independently of porcelain. Reject linked worktrees, redirected common Git directories, sparse or hidden index entries, submodules, in-progress Git operations, unsupported file types and content conversion. Never stash, reset, clean, checkout over changes or force-push.
- Require a named branch for mutating modes. When pushing, require a configured upstream on a supported Git remote. Read the configured upstream branch by its full ref at the bound endpoint, without updating tracking refs, and verify its tip equals local HEAD before modifying anything; refuse ahead, behind or diverged branches. Do not pull, merge or rebase automatically. Without --push, remote connectivity for the configuration repository is not required.
- Use one designated ordinary updater account and one private state root per host. For mutation, acquire the host advisory lock before the repository lock and check the active host slot before Git preflight or network access. Other Git and Nix tools can bypass these advisory locks. Require a maintenance window for the system, checkout and upstream. Revalidate branch, HEAD, logical index, lock, worktree and system identity as appropriate at phase boundaries. Preserve conflicting or displaced data for recovery.
- Support a writable repository and a private state directory on separate local Linux filesystems or subvolumes. Keep the active slot, history, backups, GC roots and both advisory locks in private state. For separate rename domains use a private transaction directory in the verified checkout-local `.git` on the live lock's mount and filesystem. Require no-clobber journal publication, directory sync and a preserving exchange for live lock installation. Refuse unsupported metadata, layout or unsafe state paths.
- Use argv arrays, not shell interpolation. Treat input names, paths, host names and Git output as data. Validate inputs against the actual supported syntax; reject option-like values where unsafe. Never log credentials or environment secrets.
- Record the base HEAD, logical index digest, tracked source digest, initial tracked and lock edit status, effective commit policy, original and candidate lock bytes and hashes, branch, requested flags, intents and observed outcomes. Record the bound upstream for a requested push. For activation, record the host, boot and system/profile generation identity. For publication, record the selection policy, frozen hosts and their candidate and clean-revision outputs. Use durable, versioned state with restrictive permissions. Omit credentials and environment dumps.
- Do not claim cross-system atomicity: Git, Nix activation and remote pushes are independent side effects.

## 4. Workflow

### 4.1 Resolve candidate

If the lock differs between HEAD and index or between index and working tree, preserve both versions. Validate the working lock, skip refresh and report that refresh was skipped. Refuse explicit `--input` requests in this state. Continue local evaluation with the existing lock.

Otherwise use the installed Nix CLI to update inputs into a candidate lock without replacing the live lock. Run `nix flake update --output-lock-file PATH` in the verified private checkout, passing positional input names for selective updates. Parse original and candidate JSON and compare semantic content, not only timestamps or short revisions. Include additions/removals and changes to rev, narHash, and other locked attributes, including transitive inputs. Resolve graph edges/follows correctly; use node IDs where human-friendly names cannot be determined. Never assume every input has a Git revision.

Display old/new revision abbreviations where applicable. If unchanged, local updates still evaluate the selected host and reconcile a differing deployed closure. Preserve the lock and existing HEAD for configuration-only activation. With unchanged inputs, skip publication and skip build-only unless tracked edits exist. Stop after inspection for `--check` and `--dry-run`. Dry-run prints the target and effective activation and commit plan. Remove temporary files.

### 4.2 Build and activate

Local update, build-only and publish evaluate a verified private Git materialisation of the tracked working configuration at the original HEAD with the candidate bytes at the actual `flake.lock` path. Use index paths with working bytes and executable modes. Include staged additions, omit deletions and exclude untracked files. Compare the source digest independently of the logical index, using separate evidence for the lock. Revalidate the private source and live baseline at transaction boundaries. Preserve the supported Git-source metadata and test equivalence against a disposable live candidate. Reject mutable external inputs and unproven relative-input layouts. Use pure locked evaluation with no implicit lock-file updates or flake configuration changes. Build-only leaves the live repository and system untouched.

`--list-hosts` enumerates the keys of the exact top-level `nixosConfigurations` output using the verified working source and its existing lock. Discovery skips input resolution and does not force individual configuration values. For changed inputs or tracked edits, build-only discovers keys in the candidate, validates the complete selection before building, and checks every selected system sequentially using the same source and lock. Treat dotted names as single keys. Reject unknown and unsupported names and empty all-host selections. Verify each rooted output against the configured local Nix store without invoking target binaries. Report verified, failed and unbuilt hosts as applicable. Only report host validation after actually verifying selected builds.

In normal mode, build, verify and root the exact local-store closure before touching the live lock. Revalidate the original Git, lock and system baseline, then install the candidate by preserving exchange on a supported filesystem. Verify both sides and retain the displaced inode until completion. For checkout-local staging, sync its file and directory before the built receipt, then sync both exchange parents before recording installation. After durable completion, archive and sync the verified displaced bytes in private state before unlinking the checkout-local evidence and retiring the journal. A candidate build failure leaves the original live lock untouched. After install intent, conflicting or uncertain state requires reconciliation. There is no automatic restore write.

Immediately before activation, verify the original boot, generation/profile and current-system identity. Use trusted `nixos-rebuild switch --store-path` with the recorded closure and narrow sudo invocation. Persist activation intent before dispatch. Record verified activation only with an observed successful exit and independent confirmation of both system targets at the expected closure. Link equality alone cannot establish successful activation. Service health and reboot are separate observations. On failure or uncertainty, retain the journal and provide manual guidance without switching or rolling back automatically.

### 4.3 Commit

After successful activation and verification, check that HEAD is unchanged, the tracked source and index match the initial snapshot, and the lock still matches the candidate. With pre-existing tracked edits, preserve the index, leave a newly installed lock unstaged and report the skipped commit. Otherwise, when the lock changed and --no-commit was omitted, commit only `flake.lock`, using a message such as `chore(nix): update flake inputs` with a concise input change summary in the body. Respect Git hooks, signing and identity settings. Verify the commit by immutable ID, with exactly the original HEAD as its sole parent and only the expected lock tree entry and bytes changed. Revalidate branch, index, live lock, working tree and system after hooks. If hooks modify state, stop and report. Do not amend or rewrite history.

With --no-commit, leave the updated lock deliberately uncommitted and report that Git does not represent the activated configuration. For a verified local commit without push, report local completion.

### 4.4 Push

With --push, let Git handle SSH, HTTPS or local transport and authentication from the checkout. Require one push destination on a non-mirror remote. Recheck the configured upstream, effective push URL digest and original tip before dispatch. Send only the verified commit ID to the full upstream branch ref without force, tag following or submodule pushes. Record a delivery receipt on Git’s successful exit or observation of the verified transaction commit at the bound upstream ref. On rejection or uncertainty retain the local commit and journal for reconciliation. For a local update, the system has already switched.

### 4.5 Publish

Build and root every selected candidate closure before installing the lock by preserving exchange. Commit only the lock using the same Git verification as a local update. Evaluate and build the selected configurations against the immutable commit ID and its exact lock. With `--all-hosts`, require the clean commit to expose the frozen candidate host set. Record the exact commit and its verified outputs before local completion or push. Preserve the commit and journal on failure. Publication never reads or changes local system profiles and requires no sudo or rebuild executable.

## 5. Recovery and transaction state

Use durable intent and observed outcome for each side effect. The local activation path with commit and push is Prepared, BuildStarted, Built, LockInstallStarted, LockInstalled, ActivationStarted, Activated, CommitStarted, Committed, PushStarted, Pushed and Completed, with branches for Aborted, RecoveryRequired and modes that omit commit or push. See the [operational recovery instructions](README.md#resume-and-manual-recovery).

Record the operation before dispatching a build. For publish, proceed from LockInstalled directly to CommitStarted. Committed permits first clean revision validation. RevisionValidationStarted records its intent, and RevisionValidated permits local completion or the first requested push. A failed or interrupted validation requires inspection. Local activation retains its switch phases and can proceed from Committed to its first requested push. Abort, reconciliation and diagnostics follow the recorded operation.

New journals use schema 6 for state-local staging and 7 for checkout-local staging. Require the original source digest and staging evidence, allowing only the authorised lock and verified commit transitions. Retain the recorded no-commit decision. Schemas 4 and 5 retain their clean or lock-only requirements. Never infer a dirty baseline from a legacy journal.

Resume only when durable evidence and fresh observations justify the next transition. Preserve original, candidate and displaced lock data and root the closures until known completion or manual reconciliation. A missing activation receipt or uncertain hook execution requires a manual stop. For a pending push, including PushStarted without a receipt, query the bound upstream after verifying the transaction. Push from the starting commit, or record delivery if the tip equals the verified transaction commit. A missing or unexpected tip or unavailable remote preserves the journal for subsequent recovery. An explicit process-supervision failure still requires inspection. Pushed permits local completion. Never force-push or create a duplicate commit on resume.

Retirement acquires the same locks and verifies recorded commit, staging,
closure and upstream evidence against the recorded checkout. Allow advanced
tips only with verified historical inclusion and explicit acknowledgement
of manual reconciliation. Persist a distinct Retired outcome before staging
cleanup and atomic archival. Keep all lock evidence and existing receipts.
Retry interrupted archival with `--retire`.

Sync the directories that make the state path reachable, then publish a complete journal before live effects. Retire a complete terminal journal by moving it out of the active slot. Validate phase, operation and required receipts before either continuation or retirement. Interpret supported older journals as local activation only. Incomplete legacy or corrupt active state blocks fresh mutation. Supervise the direct child and Linux-adopted descendants. Bound waits after cancellation or direct-child exit, and preserve the active intent if process ownership is uncertain.

## 6. Architecture

The CLI uses Rust edition 2024 with a minimum Rust version of 1.85 and a committed Cargo lock file. The flake supplies the development shell, native packages and x86_64 VM test. [Cargo manifest](Cargo.toml) · [Flake](flake.nix)

The entry point routes CLI modes. The Git and Nix modules prepare and verify source and outputs, the lockfile module compares input graphs, and the repository lock serialises cooperating invocations. The workflow executes phase-specific effects and the transaction module persists the evidence needed to resume them. The command runner supervises subprocesses and supports deterministic fault injection in tests. [Entry point](src/main.rs) · [Workflow](src/workflow.rs) · [Journal](src/transaction.rs) · [Runner](src/command.rs)

## 7. User-facing output

Discovery prints tracked working host names, one per line. Build-only and publish report the hosts they verified. With unchanged inputs, build-only still validates tracked edits. Publication skips unchanged inputs. A local update compares the desired and deployed closures. After a mutation, report the last verified effect and any retained state that requires inspection. Publish reports candidate builds separately from clean-revision builds.

## 8. Testing and acceptance criteria

Unit tests: CLI conflicts/defaults, input graph changes (including follows, additions/removals and non-Git sources), command argument construction, journal serialization/state transitions, error mapping and output redaction.

Integration tests: temporary Git repositories with local bare remotes; fake Nix/sudo executables or injected command runner. No real host activation in ordinary tests. Cover:

1. Happy path: default update, build, activate and commit only the lock without upstream access; with --push, remote lock equals activated lock.
2. No changes: no build, commit or push.
3. Activate tracked working edits without disturbing staging. Reject detached HEAD for mutation, unresolved conflicts and tracked edits for publication or push. A requested push also requires a configured upstream at the starting commit.
4. Selective update: correct argv and actual candidate diff, including any necessary transitive updates.
5. Check/dry-run/build-only: live lock, Git refs/index and current system unchanged.
6. Candidate build failure leaves the live lock byte-for-byte unchanged, with no activation, commit or push.
7. Activation failure or mismatched closure: no commit/push; durable recovery state.
8. A failed commit retains the candidate and journal. Local activation has already switched. Publication preserves the coordinator’s system.
9. Push rejection/network failure: local commit retained; resume does not rebuild or recommit.
10. Interruptions before/after each side effect: reconcile or stop safely; no duplicate commit.
11. Participating invocations contend for advisory ownership. Inject external edits at observed boundaries and verify refusal or preservation of the exact displaced object followed by a stop.
12. --no-commit, --no-push and --push: exact documented side effects and conflicts.
13. Paths with spaces, option-like malicious inputs, non-default host/branch/remote, hook/signing failures.
14. Discovery uses the tracked working inventory. A changed candidate uses one physical lock for all selected builds. Reject invalid selections before the first build and preserve the live checkout on partial failure.
15. Publish recovery follows the journaled operation. Verify the exact clean commit for all selected hosts before completing locally or pushing. A failed validation retains the commit for inspection. A lost push acknowledgement permits completion after observing the verified commit upstream.
16. The configured-builder test realises a foreign NixOS target and checks its registered, rooted closure and ELF architecture on the coordinator.

Additional acceptance coverage includes partially staged files, new modules, deletions, executable modes, excluded untracked files, protected lock variants, offline configuration remotes, source drift with unchanged porcelain status, index drift, dirty recovery, legacy journal compatibility and repeated activation with no generation change.

The opt-in x86_64 VM exercises actual NixOS activation, publication and interruption recovery. The foreign-builder check runs separately. [Integration test guide](tests/vm/README.md)

## 9. Distribution and release

The flake provides native packages for x86_64 and AArch64 Linux, an AArch64 cross package on x86_64, development shells and package checks. The GitHub and Gitea workflows define formatting, lint, test and package checks and an opt-in x86_64 VM job. The project uses GPL-3.0-or-later. [Flake outputs](flake.nix) · [Testing and CI](README.md#testing-and-ci) · [Licence](COPYING) · [Release follow-up](REMEDIATION_PLAN.md#remaining-release-work)

## 10. Scope limits

No multi-host fleet deployment, automatic scheduling, package-level updates, automatic merge/rebase, unattended privilege escalation, remote builders management, automatic reboot, automatic health-check rollback or GUI in v0.1.

## 11. Definition of done

All acceptance tests pass, actual NixOS integration is demonstrated in a disposable VM, formatting/lint checks pass, documentation matches implemented behavior, and the flake builds the CLI reproducibly. Report any unverified integration behavior and remaining blockers explicitly. Never perform a real update on the maintainer's workstation during development without explicit permission.
