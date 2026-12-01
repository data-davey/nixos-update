# Implementation notes

## Current state

The project now has its CLI contract, command runner, Git preflight and
revalidation, semantic lock graph diff, private candidate resolution, build
only mode, and a journaled normal update workflow. A normal update installs a
candidate `flake.lock`, builds the exact selected system closure, activates it
through sudo, verifies both system symlinks, then commits only the lock and
optionally pushes an explicit refspec. `--no-commit` and `--no-push` are
supported. The journal and lock backups live under the user-private state
directory, keyed by canonical repository path.

The Nix development shell and Rust toolchain pin are already present. Continue
from the current files; do not recreate or discard application work.

## Verification performed

- The installed Nix 2.34.9 docs and local `nixos-rebuild --help` were checked
  before selecting the candidate build route. `nix build` accepts
  `--reference-lock-file`, `--no-update-lock-file`, `--no-write-lock-file`,
  `--no-link`, and `--print-out-paths`; NixOS rebuild accepts `--store-path`
  for activating an already-built closure. This avoids a second evaluation at
  activation. The local rebuild tool is the newer NixOS rebuild interface, so
  the implementation does not depend on `nixos-rebuild --no-link`.
- Git upstream identity is read from `branch.<name>.remote` and
  `branch.<name>.merge`, rather than parsing `remote/branch`; a temporary bare
  remote test covers remote names containing `/`.
- `cargo fmt --check`, `cargo test --locked --offline`, and
  `cargo clippy --all-targets --locked --offline -- -D warnings` pass. The
  suite now has 23 tests, including temporary-remote commit/push, push retry
  without rebuild/recommit, and activation/commit failure injection. No host
  activation or host configuration mutation was performed.
- `nix eval --raw --no-update-lock-file --no-write-lock-file
  .#packages.x86_64-linux.default.drvPath` successfully evaluates the new
  package output. A build was not run because `src/transaction.rs` and
  `src/workflow.rs` are untracked and, as confirmed by `nix flake metadata`, are
  absent from the Git flake source snapshot. The Nix package build requires
  new source files to be tracked; conventional Cargo builds include them from
  the working tree.
- `nix flake check --no-build --all-systems --no-update-lock-file
  --no-write-lock-file .` passes and evaluates package, app, check, and dev
  shell outputs for both declared Linux systems. This is an evaluation only,
  not evidence that the Rust package builds on either system.

## Known gaps and limitations

- `--resume` currently handles only a pending/interrupted push. It verifies
  the local commit and clean worktree, active closure, unchanged remote URL,
  and remote tip. It recognizes an already completed push and retries only if
  the remote still points to the original HEAD. Other recovery phases are
  intentionally rejected and require manual reconciliation.
- Workflow tests cover build failure restoration, `--no-commit` activation,
  and successful commit/push. Add fault injection around activation, commit,
  and push failures.
- The build command and `--store-path` behavior are supported by upstream
  documentation and local help, but have not yet been exercised against an
  actual project NixOS configuration. A disposable-VM integration test remains
  required by the spec.
- The flake now exports a default package/app and a package check alongside the
  development shell. A Nix package build has not yet been verified; CI and the
  NixOS VM test remain outstanding.
- The selected project license is `GPL-3.0-or-later`; add the full license
  text before release.
- The worktree contains uncommitted application changes. Preserve them.

## Next implementation steps

1. Rerun format, test, and Clippy checks after the current edits.
2. Add interruption reconciliation for activation and commit phases, plus
   failure injection for those phases. Never retry a side effect until
   observed state proves it is pending.
3. Build the Nix package after the new source modules are tracked; add CI while
   keeping rustup as the shell's Rust manager and preserving Cargo usage.
4. Add opt-in disposable NixOS VM coverage. Do not run a real host update as a
   development test.

## Upstream references

- Nix 2.34 `nix flake update` and `--output-lock-file`:
  <https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-flake-update>
- Nix common evaluation/lock options:
  <https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-eval>
- NixOS rebuild reference and `--store-path`:
  <https://nixos.org/manual/nixpkgs/unstable/#sec-nixos-rebuild>
- NixOS rebuild overview:
  <https://wiki.nixos.org/wiki/Nixos-rebuild>
