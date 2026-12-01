# Implementation notes

## Transaction implementation

The remediation replaces separate fresh and resumed switch, commit and push
logic with shared phase checks. The private candidate source is based on the
recorded Git commit. It has the candidate at the physical lock path for both
build modes. The normal path builds and roots the closure before replacing the
live lock through Linux rename exchange. The exchanged-out file stays in
transaction state for inspection.

The host-scoped active journal uses a versioned manifest, private files,
no-clobber publication, durable phase writes and whole-directory retirement.
Recovery checks the original or installed lock identity, logical Git index and
original or activated system identity at the relevant boundaries. The switch
receipt records the successful process exit and both system observations.
A pending activation or an uncertain hook outcome requires manual
reconciliation. A local push may be retried after an observed receiver
rejection and a fresh upstream check. An expected remote tip can verify a
previous push effect without repeating it once local process quiescence is
recorded. Unknown work with an unchanged upstream stops for inspection.

The initial operating model uses one ordinary updater account, a stable state
root, a maintenance window, a supported local filesystem and a canonical local
bare push destination. Git push runs from a private source with isolated Git
configuration. Custom client push hooks and transport helpers require manual
push. Relative or mutable local flake inputs are outside the supported model.
Locked paths directly in the Nix store are accepted. Standard external
processes can act between observations and bypass both advisory locks. See
[README.md](README.md) for the supported operation and manual procedure.

## Verification

- The reference runtime is x86_64 Linux with Git 2.56.1, Nix 2.34.9 and the
  installed nixos-rebuild-ng 26.05 interface. The real-Nix source fixture uses
  a temporary store and cache, and checks the candidate's physical lock bytes,
  dirty Git metadata and derivation identity against a disposable live checkout.
- Cargo checks run against temporary repositories, fake NixOS operations and
  local bare remotes. Added coverage includes hidden index edits, a distinct
  push URL, a displaced external lock edit, changed system identity before
  switch, a failed switch with matching links, an uncertain commit, and
  one-invocation resume from verified activation and an actual local
  receiver rejection followed by a push-only retry. The executable test
  covers no-change, unknown selectors, redacted failure diagnostics and
  parent-only SIGINT. Formatting, strict Clippy and the locked test suite
  passed on the development toolchain. The locked suite also passed on
  Rust 1.85.0.
- Both declared flake architectures, package checks, cross package, dev shells
  and the VM test evaluated in an isolated Nix store. The x86_64 package and
  disposable VM passed from a copied source tree. A clean x86_64 Nix package
  rebuild matched the previous output. The guest exercised the exact switch
  with ordinary Nix trust, owner-run Git, selective build-only, a lock-only
  commit, an observed local push and a repeat run. No host activation was used.
- The maintainer reported a successful Gitea `nix-arm64` checks job after the
  CI fixture fixes. The job covers native aarch64 tests and package build.
  Fault tests cover representative transition boundaries. Exhaustive
  power-loss and filesystem fault coverage remains pending.

## Recovery follow-up

Journal tests inject errors immediately before manifest file sync, rename and
directory sync, and around publication and retirement. Separate subprocess
tests send SIGKILL after publication, intent replacement and retirement
renames, then reopen the on-disk record. The executable test exercises host
lock contention across two checkout paths. The real Nix GC test uses an
isolated store and verifies that an output built with a transaction out-link
survives GC while the link exists and is collected after its removal.

Workflow regressions cover a switch that exits zero with mismatched system
targets, actual Git hook failures and edits, signing and identity failures,
and a push whose observed result is lost after the receiver advances. Resume
checks the bound endpoint and ref again, including a changed push URL and a
deleted branch, before accepting the already-delivered commit. The journal
validates the switch receipt and commit evidence on write and load, and the
command runner reports subprocess signals separately from exit status.

The runner now uses Linux child-subreaper supervision, keeps the interactive
foreground group, and bounds output draining after the direct child exits.
It reports uncertainty if adopted descendants survive the grace period,
output pipes remain open, or the direct child fails to exit after cancellation.
Processes delegated to an unrelated service manager can still outlive the
command and require manual inspection. An interrupted push keeps a durable
blocker until the runner has observed local process quiescence. Recovery
keeps the active journal when build subprocess ownership is uncertain.

An executable regression creates a detached session both with and without
inherited output pipes. Workflow regressions verify that a surviving build
descendant preserves the journal and that a delivered push with unconfirmed
processes requires manual reconciliation. The 50 regular tests passed on the
development toolchain and Rust 1.85. The isolated x86_64 Nix package and
disposable NixOS VM also passed with the new runner.

Physical power-loss behavior across filesystem types and the broader
runtime-version matrix remain unverified.

## Resume through push

The updater can reuse an intact private candidate if it was staged before the
lock-install intent became durable. Once an exchange is recorded as started,
resume verifies both recorded identities and hashes before continuing. A
missing or ambiguous exchange still requires manual recovery. Push intent is
written immediately before dispatch so interruption during preparation leaves
the verified local commit eligible for resume.

A workflow matrix injects journal write failures across the live lock exchange,
switch, commit, push, and completion boundaries. It checks one build, switch,
commit and push on successful recovery, along with lock bytes and identity,
both system targets, local history, the remote ref and journal retirement.
Uncertain activation and commit keep the active journal for manual recovery.

The disposable x86_64 VM kills the updater at durable `Built` and
`Activated` checkpoints on separate updates. For each checkpoint, one real
`--resume` invocation commits and pushes the lock without rebuilding. The
`Activated` case also verifies that it skips a second switch. Both VM cases,
the x86_64 package, and all 51 regular tests on both Rust toolchains passed.

## CI and release evidence

The developer shell uses rustup and the repository toolchain pin. The Nix
package uses the Rust toolchain from pinned nixpkgs. Both CI definitions run
the project toolchain and a separate Rust 1.85.0 test. The native Gitea
checks job targets `nix-arm64`, and the opt-in VM job targets
`[nix, x86_64, qemu]`. The maintainer reported the native Gitea checks job
passed, including the package build. The maintainer also reported a passing
GitHub Actions checks job after the executable fixture fix. Remote runs of
the opt-in NixOS VM jobs remain unverified.

The main Gitea checkout uses a read-only token through a per-command Git config
environment variable, with no token in the Git argument list or saved config.
Use an isolated runner because other processes under its account can inspect
its environment. The Gitea VM checkout and both GitHub action references are
pinned to commits. GitHub checkout disables credential persistence.
[GitHub checkout revision](https://github.com/actions/checkout/commit/3d3c42e5aac5ba805825da76410c181273ba90b1) · [Nix installer action revision](https://github.com/DeterminateSystems/nix-installer-action/commit/3138316df39ed29be04236d7ffc686fa525866aa)

The reported Gitea test run inherited Git environment settings and hit the
CLI's preflight guard before reaching the intended repository assertions.
Both workflows run Cargo tests through the dev-shell `with-clean-git-env`
command. The Nix package check uses the same cleanup before its tests. The
runtime guard remains in effect, and an executable regression verifies that
an explicit `GIT_DIR` override is still rejected.

The next Gitea run passed the 48 Rust unit tests and reached the executable
tests, where the runner's root UID triggered the intended CLI rejection. When
Cargo runs as root, the executable fixtures now re-run under an ordinary UID
using private temporary copies of the binaries. A separate assertion checks
the production root rejection. All four executable tests passed locally from
a root test process in an isolated user namespace.

The subsequent Gitea run reached the native package build and reported
workflow test failures. Locally, a symlinked `TMPDIR` reproduced a rejected
mock closure and downstream missing-journal errors. The Nix package check
now canonicalises `TMPDIR`, and the workflow fixtures use canonical system
paths and a fixture-owned boot ID. The push-retry assertion reports the
original workflow error if it fails before creating the journal. The full
suite passed locally with a symlinked `TMPDIR`, and the x86_64 Nix package
build passed.

A later native package run failed with the same 16 workflow tests. A local
run with an inherited default ACL on `TMPDIR` reproduced that exact failure
set and the push-retry exit status of 9. The workflow fixtures now clear the
default ACL only on the temporary checkout and state directories they create.
The production lock check still rejects extended attributes and ACLs, with a
local regression that verifies the original bytes remain intact on a
filesystem with writable user extended attributes. Both CI package
steps stream builder logs so the primary failure is visible in future runs.

The ARM builder's streamed log identified an additional constraint. Listing
the fixture lock's extended attributes returned `EOPNOTSUPP`. Forcing that
result locally reproduced all 17 failures. The private workflow fixtures now
model an ordinary lock when their test filesystem returns that specific error.
The fixture mode is compiled only into unit tests. The production updater
still requires successful attribute inspection, with a separate regression
covering rejection and preservation when inspection fails.

The first reported GitHub Actions run passed the unit tests and failed two
executable fixtures during Git preflight. An ambient Git LFS filter reproduced
the error locally. The executable fixtures now use a private home and a Git
wrapper that ignores machine and user configuration while preserving
repository-local configuration. The fixture verifies that an ambient filter
has no effect and that a filter configured in the checkout still causes the
CLI to refuse it.

The maintainer confirmed GPLv3 as the project licence. The specification
records that decision using the existing `GPL-3.0-or-later` designation in
the Cargo manifest, Nix package and README. This resolves the licence-choice
portion of review finding M10.

The distribution-specific third-party notice review remains a release gate.
Offline x86_64 Cargo metadata listed 45 external packages, with declared terms
including MIT, Apache-2.0, the LLVM exception, Unicode-3.0 and Unlicense. The
notice review still needs to cover the published package and its runtime
components.
