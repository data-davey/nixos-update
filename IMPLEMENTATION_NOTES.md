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

The Nix development shell and Rust toolchain pin are already present. The
latest committed change configures the Gitea checks job for the maintainer's
Raspberry Pi runner labels. The worktree is clean at the time of this update.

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
  suite now has 31 tests, including temporary-remote commit/push, push retry
  without rebuild/recommit, dirty/staged/untracked preflight, missing-upstream
  and remote-advance checks, interrupted pre-activation recovery before and
  after atomic lock replacement, interruption after activation, commit
  reconciliation after the commit was written, and commit-hook failure
  refusal. No host activation or host configuration mutation was performed.
- `nix eval --raw --no-update-lock-file --no-write-lock-file
  .#packages.x86_64-linux.default.drvPath` successfully evaluates the package.
  `nix build --no-link --no-update-lock-file --no-write-lock-file .#` passed
  with the current 31-test suite and ran the Nix package test phase.
  The isolated build requires `pkgs.git` in `nativeCheckInputs` because tests
  spawn Git.
- `nix flake check --no-build --all-systems --no-update-lock-file
  --no-write-lock-file .` passes and evaluates package, app, check, and dev
  shell outputs for both declared Linux systems. This is an evaluation only,
  not evidence that the Rust package builds on either system.
- `nix build --no-link --no-update-lock-file --no-write-lock-file
  .#nixos-vm-test` passed. It booted a disposable QEMU NixOS machine, updated
  a temporary Git-managed flake from a changed local Git input, built and
  activated the candidate using its exact store path, checked the changed
  `/etc` marker and system symlinks, committed only `flake.lock`, pushed to a
  local bare remote, and compared the pushed lock. The host NixOS configuration
  was not accessed or changed. The VM test was rerun after the latest recovery
  changes and passed again.

## Known gaps and limitations

- `--resume` handles the Built, ActivationStarted (only if the recorded
  closure is active), Activated, CommitStarted (only if Git proves the commit
  exists), Committed, PushStarted, and Pushed states. It never reruns build or
  commit hooks when the transaction's outcome is ambiguous. If activation
  began but the recorded closure is not active, or a commit phase has no
  observable commit, it stops for manual inspection. Prepared, lock-install,
  build, and restore interruptions before activation are reconciled only when
  HEAD and working-tree state match the journal and the live lock matches the
  original or candidate hash allowed by that phase; resume restores the
  original lock and clears the transaction without activating.
- Workflow tests cover build failure restoration, `--no-commit` activation,
  successful commit/push, injected activation, commit, and push failures, and
  recovery from prepared, lock-install, and interrupted build phases.
- The build command and `--store-path` behavior are supported by upstream
  documentation and local help, and exercised against a disposable VM target.
  The maintainer's actual NixOS configuration has not been tested.
- The flake exports a default package/app and a package check alongside the
  development shell. The x86_64 Linux package build and test phase pass. The
  `packages.x86_64-linux.aarch64-cross` output cross-compiles successfully;
  `file` confirms it is an ARM aarch64 ELF binary. Cross compilation disables
  the target test phase. Building the native `packages.aarch64-linux.default`
  derivation on this x86_64 host fails with a platform mismatch because no
  aarch64 builder or emulation is configured. The opt-in x86_64 NixOS VM test
  passes.
- `.gitea/workflows/ci.yaml` runs format, test, Clippy, flake evaluation, and
  the package build on pushes and pull requests. It uses a pinned, Node-free
  checkout action (Gitea Runner 6 removed `builtin:checkout`) and targets the
  maintainer's `raspi`, `arm64`, `linux-arm64` runner. That host needs Nix flakes,
  rustup, and Git. Its optional VM job is x86_64-only and targets a separate
  runner labeled `nix`, `x86_64`, and `qemu`. The workflow has not yet run on
  the maintainer's Gitea instance; the maintainer is waiting for the runner.
  Gitea Actions must be enabled there. It does not use GitHub Actions runners.
- `.github/workflows/ci.yml` provides the matching workflow for a future GitHub
  repository, using GitHub-hosted Ubuntu runners and the pinned checkout/Nix
  installer actions. Its VM test is also opt-in. Neither provider's workflow
  has been run remotely yet.
- `Cargo.toml` declares `GPL-3.0-or-later`; `COPYING` contains the complete GPLv3
  text. The README identifies the license and points to the full text.
- The Gitea workflow's checks job requires all three configured runner labels.
  The optional VM job requires a separate x86_64/QEMU-capable runner; the
  current Raspberry Pi runner cannot satisfy that job's labels or architecture.
- Local x86_64 package, test, and disposable VM verification is recorded above.
  Native aarch64 package build and test execution remain unverified locally;
  the Raspberry Pi runner is intended to provide that verification.
- No real update has been run against the maintainer's NixOS configuration.
  Keep development integration tests confined to disposable NixOS guests.

## Outstanding work

1. Obtain and review the first Gitea checks run on the Raspberry Pi runner.
   Resolve any failures from its job logs, then update this note with the
   observed result. Until then, remote ARM CI is pending, not passed.
2. If desired, configure a separate x86_64 runner with Nix and QEMU support to
   run the opt-in `nixos-vm` workflow job. The disposable VM integration test
   has already passed locally, so this is additional CI coverage.
3. Run the GitHub workflow only after the planned move to GitHub; it is present
   for that future use and has not been remotely validated.
4. Retain the documented fail-closed recovery limits: ambiguous activation or
   an unobserved commit outcome require manual inspection. Do not retry an
   uncertain side effect automatically or run a real host update as a test.

No other known implementation blocker is recorded. Revisit the acceptance
criteria in `SPEC.md` if the runner logs expose a new issue or if behavior
changes.

## Upstream references

- Nix 2.34 `nix flake update` and `--output-lock-file`:
  <https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-flake-update>
- Nix common evaluation/lock options:
  <https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-eval>
- NixOS rebuild reference and `--store-path`:
  <https://nixos.org/manual/nixpkgs/unstable/#sec-nixos-rebuild>
- NixOS rebuild overview:
  <https://wiki.nixos.org/wiki/Nixos-rebuild>
