# nixos-update — implementation specification

Status: proposed v0.1 MVP. Project name is provisional.

## 1. Objective

Build an open-source Rust CLI that updates a Git-managed NixOS flake, builds and activates the resulting system, commits the exact lock file used, and pushes the commit to its configured upstream. The normal workflow must require only one command. Nix and Git remain the authoritative implementations; do not reimplement either.

Initial target: a local NixOS workstation with `/etc/nixos`, a tracked `flake.nix` and `flake.lock`, and a configuration named `nixos`. Support other paths and configuration names without hard-coding user names, input names, Git hosting providers or branches. No cloud service, telemetry, daemon or scheduled execution.

## 2. CLI contract

```text
nixos-update [OPTIONS]
  --flake PATH          Flake directory (default /etc/nixos)
  --host NAME           NixOS configuration (default local hostname)
  --input NAME          Update only this input; repeatable
  --check               Check for input changes; no live lock mutation
  --dry-run             Preview candidate changes and intended operations
  --build-only          Build candidate without activation, commit or push
  --no-commit           Activate without committing; implies --no-push
  --no-push             Activate and commit locally, without pushing
  --resume              Resume a recorded interrupted transaction
  --help
  --version
```

Default: update all inputs, activate, commit and push. `--check`, `--dry-run`, `--build-only`, and `--resume` are mutually exclusive. Reject options that have no meaningful effect in the selected mode (e.g. --input with --resume). Check and dry-run may fetch upstream metadata and write Nix caches; neither changes the live lock, Git index, refs, working tree or running system. Dry-run is a plan, not proof that a build will succeed. Build-only may populate the Nix store but does not change the live lock, system profile or Git state. No interactive confirmation by default; allow native sudo/Git authentication prompts in a terminal. Never bypass authentication.

Exit codes: 0 success (including no changes), 2 invalid arguments/configuration, 3 failed preflight, 4 input resolution failure, 5 build failure, 6 activation failure, 7 commit failure, 8 push failure, 9 recovery or concurrency conflict. In check mode report available updates in text; do not treat them as failures.

## 3. Preconditions and safety

- Run as an ordinary user; elevate only the NixOS operation that requires it using sudo. Do not run the whole CLI as root. Reject root execution for MVP.
- Resolve the canonical flake path; verify it is a Git repository root for MVP, and both flake files are tracked regular files. Reject symlinked lock files and unsupported repository layouts explicitly.
- Require an entirely clean working tree, including staged and non-ignored untracked files, for a new transaction. Never stash, reset, clean, checkout over changes or force-push.
- Require a named branch for mutating modes. When pushing, require a configured upstream on a supported Git remote. Fetch and verify the local HEAD equals upstream before modifying anything; refuse ahead, behind or diverged branches. Do not pull, merge or rebase automatically. With --no-push or --no-commit, remote connectivity is not required.
- Acquire an exclusive per-repository advisory lock before inspecting/mutating state; hold it through completion. Store it outside the tracked tree in a user-private state directory. Explain that advisory locking cannot prevent unrelated Git/Nix commands; revalidate HEAD, index, lock content and working tree at phase boundaries. Refuse unexpected changes. Never overwrite them during recovery.
- Use argv arrays, not shell interpolation. Treat input names, paths, host names and Git output as data. Validate inputs against the actual supported syntax; reject option-like values where unsafe. Never log credentials or environment secrets.
- Capture original HEAD, original lock bytes/hash, selected host, branch/upstream, candidate lock hash, pre-activation system profile/current system targets, requested flags and phase in a durable transaction journal. Use atomic writes and restrictive permissions. Avoid storing credentials or complete environment dumps.
- Do not claim cross-system atomicity: Git, Nix activation and remote pushes are independent side effects.

## 4. Workflow

### 4.1 Resolve candidate

Use the installed Nix CLI to update inputs into a candidate lock without replacing the live lock. Investigate `nix flake update --output-lock-file PATH` (and positional input names for selective updates) against the supported Nix versions. Use a private temporary directory. Parse original and candidate JSON and compare semantic content, not only timestamps or short revisions. Include additions/removals and changes to rev, narHash, and other locked attributes, including transitive inputs. Resolve graph edges/follows correctly; use node IDs where human-friendly names cannot be determined. Never assume every input has a Git revision.

Display old/new revision abbreviations where applicable. If unchanged, exit successfully with no rebuild, commit or push (unless resuming an existing transaction). --check and --dry-run stop here; remove temporary files. --dry-run additionally prints the intended phases and target configuration.

### 4.2 Build and activate

For normal mode, after revalidation, atomically install the candidate lock into the live flake, preserving appropriate permissions. Build the exact configuration with `nixos-rebuild build --flake PATH#HOST` or an equivalent supported invocation. Keep build artifacts out of the repository (use a private working directory). Require locked evaluation with no implicit lock updates; verify the lock hash afterwards. Capture the built system closure path and verify it exists.

For --build-only, evaluate and build from an isolated snapshot of the tracked repository with the candidate lock, or use a documented alternate lock mechanism supported by the installed Nix version. Preserve relative inputs and Git-source semantics; if equivalence cannot be established, fail explicitly rather than silently building a different configuration. Do not mutate live files.

After successful build, activate via `sudo nixos-rebuild switch --flake PATH#HOST` with the same lock and configuration, disabling implicit lock writes. Prefer activation of the exact previously built closure through a supported NixOS interface where feasible. If using a second evaluation, verify the activated closure matches the built closure and report any mismatch. Verify `/run/current-system` and `/nix/var/nix/profiles/system` against the expected closure. A switch success is not an application health test and does not mean a reboot has occurred. Do not automatically reboot.

On build failure before activation, restore original lock only if the current lock still matches the candidate and Git state is unchanged. On activation failure or ambiguity, retain journal and candidate; report actual profile/current-system state and manual recovery guidance. Never automatically roll back an activation that may have partially succeeded.

### 4.3 Commit

After successful activation and verification, check that HEAD is unchanged, no unrelated changes exist, and the lock still matches the candidate. Unless --no-commit, commit only `flake.lock`, using a message such as `chore(nix): update flake inputs` with a concise input change summary in the body. Respect Git hooks, signing and identity settings. Verify the resulting commit contains the expected lock and no unrelated changes. If hooks modify state, stop and report. Do not amend or rewrite history.

With --no-commit, leave the updated lock deliberately uncommitted and report that Git does not represent the activated configuration. With --no-push, report that the commit exists locally but was not pushed.

### 4.4 Push

Push explicitly to the configured upstream branch using a normal non-force push. Do not push unrelated refs or tags; account for Git configuration that could otherwise do so. Verify remote branch tip equals the transaction commit (or report inability to verify). On failure preserve the local commit and journal; report how to resume. Never undo a successful system update just because pushing failed.

## 5. Recovery and transaction state

Persist intent before each irreversible action, then persist observed outcome. Suggested states: Prepared, LockInstalled, Built, ActivationStarted, Activated, CommitStarted, Committed, PushStarted, Pushed, Completed, RecoveryRequired. Reconcile actual Git and Nix state on resume; never assume an interrupted command failed. A crash after commit or push but before journaling must not create a duplicate commit or force-push. Resume only if observed state matches a safe known transition. A push-only retry must not update inputs or rebuild. If state is ambiguous, stop with precise manual instructions. Retain journal until recovery/completion; archive or remove on clean completion. Block fresh mutation while an incomplete journal exists. Document manual recovery, including standard NixOS generation rollback, restoring a lock only when safe, and retrying Git push. SIGINT should stop child work where feasible and preserve recoverability; never blindly clean up after activation starts.

## 6. Architecture

Rust stable, edition 2024; use Cargo with committed Cargo.lock. Suggested crates: clap (derive), serde, serde_json, thiserror, tempfile, sha2, and a suitable advisory file-lock implementation (standard library if supported by MSRV). Choose and document MSRV after checking dependency requirements. Use standard library process execution; no async runtime needed. Keep dependencies minimal.

Suggested modules: `cli`, `config`, `git`, `nix`, `lockfile`, `transaction`, `workflow`, `output`, `error`. Expose a command-runner abstraction for deterministic tests; production runner streams build/activation output and captures machine-readable Git/Nix results. Preserve subprocess exit status and useful stderr. Use typed phase-specific errors. Keep privileged operations narrowly scoped. Prefer structured state transitions over one large main function.

## 7. User-facing output

Show selected flake, host, mode, input changes, build outcome, generation/closure, commit ID and push destination/status. Clearly distinguish no changes, activated but uncommitted, committed but unpushed, and fully synchronised. Never claim success for an unverified phase. Use plain readable output when redirected; colour optional. Example (illustrative):

```text
$ nixos-update
Flake: /etc/nixos#nixos
Git: clean; upstream matches HEAD
Updates: nixpkgs abc1234 -> def5678
Build: successful
Activation: verified
Commit: 123abcd
Push: verified origin/main
Complete: activated configuration and remote lock file match.
```

## 8. Testing and acceptance criteria

Unit tests: CLI conflicts/defaults, input graph changes (including follows, additions/removals and non-Git sources), command argument construction, journal serialization/state transitions, error mapping and output redaction.

Integration tests: temporary Git repositories with local bare remotes; fake Nix/sudo executables or injected command runner. No real host activation in ordinary tests. Cover:

1. Happy path: update, build, activate, commit only lock, push; remote lock equals activated lock.
2. No changes: no build, commit or push.
3. Dirty/staged/untracked tree, detached HEAD, missing upstream, remote divergence: stop without mutation.
4. Selective update: correct argv and actual candidate diff, including any necessary transitive updates.
5. Check/dry-run/build-only: live lock, Git refs/index and current system unchanged.
6. Build failure: safe restoration of original lock; no activation/commit/push.
7. Activation failure or mismatched closure: no commit/push; durable recovery state.
8. Commit failure: system remains activated; candidate and journal retained.
9. Push rejection/network failure: local commit retained; resume does not rebuild or recommit.
10. Interruptions before/after each side effect: reconcile or stop safely; no duplicate commit.
11. Concurrent invocation or external edits: detect and stop without overwriting edits.
12. --no-commit and --no-push: exact documented side effects.
13. Paths with spaces, option-like malicious inputs, non-default host/branch/remote, hook/signing failures.

Add opt-in NixOS VM tests for actual candidate evaluation, build, activation and generation verification. Document that mock tests alone do not validate NixOS integration. Test with the Nix versions explicitly supported by the project.

## 9. Deliverables and implementation order

- Cargo.toml, Cargo.lock, modular Rust source, unit/integration tests.
- flake.nix and tracked flake.lock exporting package and devShell; checks for formatting, lint and tests as appropriate. No hard-coded personal configuration.
- README with installation, usage, requirements, modes, limitations, permissions, recovery and examples.
- CI running `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --locked`, and Nix package/check builds where available. Keep CI provider choice independent of runtime Git hosting.
- Open-source license: propose MIT OR Apache-2.0; confirm with maintainer before final licensing.

Implement incrementally: CLI/runner and Git preflight; candidate resolution/diff; build and activation; commit/push; recovery and fault-injection tests; packaging/documentation. First verify actual Nix/NixOS CLI behavior against upstream documentation and integration tests, especially alternate lock handling, locked evaluation and activation. Do not invent flags or mark untested behavior as working. If a proposed command cannot meet the safety contract, document the blocker and implement a safe supported alternative or fail closed.

## 10. Non-goals / future work

No multi-host fleet deployment, automatic scheduling, package-level updates, automatic merge/rebase, unattended privilege escalation, remote builders management, automatic reboot, automatic health-check rollback or GUI in v0.1. Future features may include JSON output, configurable health checks and multi-host workflows, but must not expand MVP scope implicitly.

## 11. Definition of done

All acceptance tests pass, actual NixOS integration is demonstrated in a disposable VM, formatting/lint checks pass, documentation matches implemented behavior, and the flake builds the CLI reproducibly. Report any unverified integration behavior and remaining blockers explicitly. Never perform a real update on the maintainer's workstation during development without explicit permission.
