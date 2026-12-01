# nixos-update

[![GitHub CI](https://github.com/data-davey/nixos-update/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/data-davey/nixos-update/actions/workflows/ci.yml)
[![Releases](https://img.shields.io/badge/Release-GitHub-181717?logo=github)](https://github.com/data-davey/nixos-update/releases)
[![Licence: GPL-3.0-or-later](https://img.shields.io/badge/Licence-GPL--3.0--or--later-blue)](COPYING)

## Overview

`nixos-update` is a recoverable, transactional update utility for a Git-managed NixOS flake on one machine. It resolves
new input revisions, builds the selected system, and switches to the exact
Nix store path it built. After verifying the switch, it commits
`flake.lock` locally by default. Pushing to a supported upstream is opt-in.

**Note:** In current development. I'm still live testing on my systems to make sure its robust for a first release. Feedback welcome.

## Motivation

The usual manual workflow runs `nix flake update`, then
`sudo nixos-rebuild switch --flake .`, then commits and pushes the lock file.
Each command does its part, but you have to keep track of which steps
succeeded and which version each step used. If the build fails after
`nix flake update`, your checkout already contains a new lock. If the
switch succeeds and the commit fails, the running system can be ahead of
Git. If the push fails, the new system and local commit can already be in
place.

`nixos-update` is for when you repeat that workflow and want the same checks
and recovery steps each time. It builds with the proposed lock in a private
copy first, so a failed build leaves the live lock untouched. It activates
that exact build and checks both system links before committing. Its journal
records the points the update actually reached, so a recoverable push
failure can be retried without rebuilding or switching again. The journal
also gives you evidence to inspect when a failed step needs manual
recovery.

## Features

- Update all flake inputs or select individual inputs, including nested
  inputs. See the lock graph changes before deciding whether to proceed.
- Preview an update or build the candidate system while leaving the live
  lock, Git state, and running system intact.
- Switch to the built system and choose whether to leave the lock change
  uncommitted, commit locally, or commit and push to a local bare upstream.
- Resume a recorded update when the checkout, system, and any upstream
  still match the state the journal requires.

## Installation

The flake supplies native packages for x86_64 and AArch64 Linux. On NixOS,
enable the `nix-command` and `flakes` experimental features, then clone the
source and install the default package into your user profile.

```sh
git clone https://github.com/data-davey/nixos-update.git
cd nixos-update
nix profile add .#
nixos-update --version
```

Use `nix build` to produce a local executable or `nix run` to invoke the
flake app directly.

```sh
nix build .#
./result/bin/nixos-update --version
nix run .# -- --help
```

You can also build and install from the checkout with Cargo. `nix develop`
provides Rustup and a linker, and Rustup selects the toolchain pinned in
`rust-toolchain.toml`. If you already have a Rust toolchain (1.85 or newer)
and a linker, you can run `cargo install --path . --locked` directly. Add
Cargo's bin directory to your `PATH` if needed.

```sh
nix develop --command cargo install --path . --locked
```

For an actual update, run the tool as the ordinary user who owns or can
write to the configuration checkout. You need Git, Nix with a local
daemon, and permission to use system sudo to run
`nixos-rebuild switch --store-path`. The updater uses the rebuild executable
from the running NixOS system. Set up your Git commit identity for modes
that commit. See [Safety](#safety) for checkout and filesystem requirements.

## Quick start

Run these from the root of your clean NixOS configuration checkout. The
local hostname must match an entry in `nixosConfigurations`. The preview
prints the candidate input changes and the default plan, without pushing.
Run the second command when you're ready to activate and commit locally. It works with a GitHub or Gitea remote, or with no remote configured.

```sh
nixos-update --flake . --dry-run
nixos-update --flake .
```

## Usage

With no options, `nixos-update` uses `/etc/nixos` and the local hostname.
It updates all inputs, activates the build, and commits the lock locally.
Use `--push` to opt into pushing. Push mode requires a local bare repository
whose branch already points to the starting commit. Run the tool on the
machine you intend to update. `--host` selects a flake output for that machine.

| Option | Behaviour |
| --- | --- |
| `--flake PATH` | Use this Git repository root. Defaults to `/etc/nixos`. |
| `--host NAME` | Select `nixosConfigurations.<NAME>`. Defaults to the local hostname. |
| `--input NAME` | Update a locked input. Repeat to select multiple inputs. Use slash-separated names for nested inputs. Omit to update all inputs. |
| `--check` | Report input changes, if any, without writing the live lock. |
| `--dry-run` | Report input changes and, when there are changes, print the default update plan. It skips build and activation; the default plan does not push. |
| `--build-only` | Build the candidate system without installing the lock, activating, committing, or pushing. The output path has no persistent GC root from this command. |
| `--no-commit` | Activate and leave the updated lock uncommitted. Also skips push. |
| `--push` | Activate, commit, and push to a supported local bare upstream. |
| `--no-push` | Activate and commit locally (explicit compatibility option; the default). |
| `--resume` | Continue a recoverable transaction using its recorded host and options. Use its original checkout and state directory. |
| `-h`, `--help` | Show help. |
| `-V`, `--version` | Show the installed version. |

Choose at most one of `--check`, `--dry-run`, `--build-only`, and
`--resume`. The three Git switches apply only to the normal update mode. `--push` conflicts with `--no-commit` and `--no-push`.
`--host` is unavailable with `--check` and `--resume`, and `--input` is
unavailable with `--resume`. A valid run with no input changes exits
successfully without building, activating, committing, or pushing. A
successful `--check` also exits zero when changes are available. Preview
and check can fetch input metadata and write to Nix caches.

From the configuration checkout, these are independent examples. Use
`--input nixpkgs` when your lock has an input with that name.

```sh
nixos-update --flake . --check
nixos-update --flake . --input nixpkgs --build-only
nixos-update --flake . --no-commit
nixos-update --flake . --resume
```

Run the last command only for an existing interrupted transaction. If you
use an SSH or HTTPS upstream, run the default update and push the verified
local commit through your usual Git workflow. For a supported local bare
upstream, use `nixos-update --flake . --push` to opt into automatic push. After
`--no-commit`, review and commit the modified lock before running another
update.

## Safety

### Supported checkouts and systems

- Use a clean, full Git checkout with tracked regular `flake.nix` and
  `flake.lock` at the repository root. Updates require a checked-out branch.
  The lock graph must be version 7. Mutable local inputs are unsupported.
  Locked paths directly in `/nix/store` are supported.
- Linked worktrees, shallow and sparse checkouts, tracked symlinks,
  submodules, hidden index entries, source filters or Git attributes, and
  in-progress Git operations are unsupported. Inherited `GIT_*` environment
  overrides other than `GIT_PAGER` are refused.
- For activation, the checkout and private state directory must be on the
  same local Linux filesystem with atomic rename exchange and directory
  sync support. The lock must be owned by the updater, have a single hard
  link, and allow inspection of extended attributes. Locks with extended
  attributes, ACLs, or special mode bits are refused. The two system links
  must resolve to the same closure before an update. Trust the flake, its
  inputs, and any local Git hooks.
- Automatic push supports one canonical absolute path to a local bare
  repository, with identical fetch and push addresses and an existing
  upstream branch at the starting commit. URL rewrites, mirror mode,
  custom client push hooks, and transport helpers are unsupported.

### Safeguards and failure handling

The updater snapshots the committed source and builds with the candidate
lock in that snapshot. Before replacing the live lock, it keeps the built
closure alive with a Nix GC root and records the original and candidate locks.
A build failure leaves the live lock in place. Once installation starts,
the exchange can leave the old lock under `displaced.lock` in the journal.

Activation verification requires a successful switch exit, the same boot,
and both `/run/current-system` and `/nix/var/nix/profiles/system` pointing
to the built closure. Service health and booting a new generation are
outside that check. After activation, the updater verifies the commit's
parent, changed path, and lock contents. With `--push`, it uses a non-forced
push and reads the upstream branch tip back to verify the result at that moment.

Use one updater account and state directory, and pause other writers
during an update. The host and repository locks are advisory. Independent
editors, Git clients, rebuilds, or deployments can still race the updater.
The system, checkout, and upstream change in separate steps, so a failure
can leave partial effects. A failed or interrupted switch requires
inspection and may require a manual rollback. Processes handed off to
a separate service manager are outside the updater's child-process
tracking.

Exit status identifies the failed stage. `2` is invalid usage or selection,
`3` is preflight, `4` is input resolution, and `5` through `8` are build,
activation, commit, and push failures respectively. `9` covers
concurrency, transaction state, or recovery errors.

### Resume and manual recovery

The active journal is in `$XDG_STATE_HOME/nixos-update/active`, or
`~/.local/state/nixos-update/active` if `XDG_STATE_HOME` is unset. The state
directory must be private and outside the checkout. A pending journal
blocks new updates in that state directory, even from another checkout.
Use `--resume` with the recorded checkout and the original updater account
and state directory. Completed or aborted records are moved to
`retired-<transaction-id>` under the same state root.

An interrupted switch or commit can have side effects even when the
journal lacks a successful result. An interrupted push is recoverable
only with sufficient recorded evidence, including that the sender and
local receive processes stopped. If recovery is refused, follow these steps.

1. Stop other writers and confirm that the previous updater and its
   children, including switch processes and Git hooks, have stopped.
   If their status is uncertain, leave the journal in place. Keep private
   copies of the active state and live lock. Compare the journal hashes,
   original lock, candidate lock, and any displaced lock against the live
   bytes.
2. Inspect `git status`, the staged and unstaged diffs, and any resulting
   commit by ID. Check both system links, the NixOS generations, logs, and
   affected services. Matching links alone cannot establish that an
   interrupted switch succeeded. If reverting the system, verify the
   intended generation before using the system's rollback procedure,
   then check the active generation and services.
3. Reconcile the lock with the system you intend to keep. Restore the
   saved original lock only after checking the branch, HEAD, index, and
   that the live lock still contains exactly the candidate bytes. Verify
   the restored bytes and permissions. Preserve any unrelated edits or
   third lock version for inspection. If keeping the candidate, verify
   the parent, changed path, and lock blob of any existing commit before
   deciding whether to commit manually.
4. For a pending push, independently verify the destination, full branch
   ref, and its tip. If the verified transaction commit is already the
   tip, record the result. If the tip is still the expected base, push
   the verified commit to that ref without force and check the tip again.
   Resolve a missing or moved branch with the remote owner.
5. Once the system, checkout, and any push are reconciled, record the
   outcome. If you need to keep the built closure, establish a separate
   Nix GC root first. With all updaters stopped, move the whole active
   directory to a new private archive name under the same state root.
   Retain all lock copies. Reconcile and archive legacy or unreadable
   state manually as well.

## Development

From the project source checkout, enter the shell pinned by `flake.lock`.
It provides Git, Rustup, a C toolchain, and the test wrapper. Rustup uses
`rust-toolchain.toml`, and `--locked` uses the dependency versions in
`Cargo.lock`.

```sh
nix develop
cargo build --locked
cargo run --locked -- --help
```

## Testing and CI

[GitHub Actions](.github/workflows/ci.yml) and [Gitea
Actions](.gitea/workflows/ci.yaml) run the same checks on pushes and pull
requests. GitHub uses an Ubuntu runner and Gitea uses a native AArch64
runner. The commands below run the same checks locally.

```sh
nix develop --command cargo fmt --check
nix develop --command with-clean-git-env cargo test --locked
nix develop --command with-clean-git-env cargo +1.85.0 test --locked
nix develop --command cargo clippy --all-targets --locked -- -D warnings
nix flake check --no-build --all-systems
nix develop --command with-clean-git-env cargo test --locked nix::tests -- --ignored
nix build -L --no-link .#
```

The test wrapper drops inherited Git overrides before starting fixtures.
The separate real-Nix tests exercise source and garbage-collection
behaviour using temporary stores.

The opt-in x86_64 NixOS test boots a disposable QEMU guest. It checks
build-only, interruption and resume after build and activation, the
resulting switch and local bare-repository push, and a repeat run with no
changes. To run it on either CI service, manually dispatch the workflow
with `run_vm_test` enabled. On x86_64 Linux, use the following command.

```sh
nix build --no-link .#nixos-vm-test
```

See [IMPLEMENTATION_NOTES.md](IMPLEMENTATION_NOTES.md) for recorded
verification and outstanding release checks.

## Contributing

Describe the workflow or failure your change addresses and include
reproduction steps for bug reports. Run formatting, the locked tests,
and Clippy from the development shell. For changes to lock handling,
activation, or recovery, include a regression test for the affected
failure boundary and use the disposable VM for switches. Keep the README
and CLI help aligned with changes to options or supported behaviour.

## Licence

`nixos-update` is licensed under the GNU General Public License, version 3
or later (GPL-3.0-or-later). See [COPYING](COPYING).
