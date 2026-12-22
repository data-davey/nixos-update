# nixos-update

[![GitHub CI](https://github.com/data-davey/nixos-update/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/data-davey/nixos-update/actions/workflows/ci.yml)
[![Releases](https://img.shields.io/badge/Release-GitHub-181717?logo=github)](https://github.com/data-davey/nixos-update/releases)
[![Licence: GPL-3.0-or-later](https://img.shields.io/badge/Licence-GPL--3.0--or--later-blue)](COPYING)

**nixos-update is a single command to safely update complex NixOS environments managed through flakes and Git.**

Written in Rust, nixos-update coordinates dependency updates, build validation
and Git publication for individual NixOS machines and shared fleet flakes.
It builds candidate configurations before changing the live `flake.lock`.

### Update an individual system

```sh
nixos-update
```

Build the candidate, activate the exact built system, verify the switch
and commit the updated lock locally.

### Prepare updates for multiple systems

From the configuration repository on a Linux coordinator:

```sh
nixos-update --flake . --list-hosts
nixos-update --flake . --build-only --all-hosts
nixos-update --flake . --publish --all-hosts --push
```

Discover configurations, preview build compatibility without changing the
live lock, or prepare and publish a validated Git revision. Each invocation
resolves its own candidate; publication does not reuse a previous build-only
transaction. When inputs change, every selected host is built against the
same candidate lock, and publication validates the exact clean commit
before pushing it. With unchanged inputs, no host builds are performed.

Publication does not activate the coordinator or deploy to remote hosts.
Machines can consume the published revision using their existing deployment
workflow.

## Reading update progress

The default display writes timed operation messages to stderr. Ordinary command
results remain on stdout, including one configuration per line for
`--list-hosts`. Terminals, CI logs and redirected files use plain lines without
colour or cursor controls. Every 20 seconds during a supervised command, a
waiting message identifies the operation and elapsed time. A waiting message
can also mean Nix is evaluating, fetching substitutes or waiting for a builder.

In the two-host VM publication fixture, the second configuration produced
these lines during candidate and committed-revision validation (excerpt):

```text
[2/2] Candidate validation for vm.peer...
[2/2] Candidate validation for vm.peer completed (11s)
Validated vm.peer: h472b5bsb4fg9b7xjq0qkdq4w59bgng6-nixos-system-vm-27.05.19700101.dirty | NixOS 27.05.19700101.dirty | configured kernel 6.18.65
[2/2] Clean revision validation for vm.peer...
[2/2] Clean revision validation for vm.peer completed (10s)
```

A terminal check with delayed input resolution produced:

```text
Waiting for Resolve flake inputs — elapsed 20s
```

A resolution failure in the CLI fixture ended before the build:

```text
Resolve flake inputs failed (0s)
input resolution failed: Nix could not resolve flake inputs (exit status 1): subprocess diagnostics withheld because they may contain credentials
Check failed (0s)
```

For local activation, the canonical target of `/run/current-system` identifies
the activated closure. Its store identity distinguishes configurations even
when their version strings agree. The display also identifies the system
profile and booted closure. A generation number requires a matching profile
closure and an identifiable system generation link. The comparison uses the
verified build output before installing the candidate lock.

NixOS version comes from the closure's `nixos-version`. A single kernel module
release directory identifies its configured kernel release. The running
release comes from the kernel. After a verified activation, the updater
compares the running release and, where identifiable, the canonical booted
and configured kernel images. A reboot message concerns the kernel only.
Missing or ambiguous metadata appears as unavailable. Runtime health,
service health and the next boot require separate verification.

Use `-v` or `--verbose` for full Nix store paths and durable journal phases.
Use `-q` or `--quiet` for command results, errors, recovery instructions and
the final timed outcome. Choose one output level per invocation. All levels
use classified subprocess errors, including the GitHub rate-limit diagnostic.
Raw build events, package diffs, authentication diagnostics and command
environments are excluded. A full log pipe can drop progress messages. On inherited terminals that
deny nonblocking access, the updater reports operation boundaries and omits
waiting notices so it can keep draining subprocess output. Live package counts and percentage estimates are
unavailable. Publication reports candidate and clean-revision validation on
the coordinator. Running systems and generations on remote hosts are unknown.

## Why nixos-update?

NixOS already provides [automatic system upgrades](https://wiki.nixos.org/wiki/Automatic_system_upgrades)
through `system.autoUpgrade`, and native Nix and Git commands can perform
dependency updates, builds and commits independently.

nixos-update coordinates those operations into a controlled, recoverable
workflow for environments where flakes and Git are the source of truth.
For a shared flake, it provides a central validation step before an update
is distributed to multiple machines, without requiring a new configuration
language, deployment agent or dedicated control plane.

It complements native NixOS upgrades and existing deployment tools rather
than replacing them. It prepares fleet updates; deployment and runtime
health verification remain separate responsibilities.

## The problem

A flake lock file pins shared dependencies, but a successful build for one
machine does not establish that other configurations will build. A shared
update can affect workstations, servers and machines of different
architectures. Independently updating each machine can also produce
different dependency revisions.

For an individual machine, a typical manual update is:

```sh
nix flake update
sudo nixos-rebuild switch --flake .
git add flake.lock
git commit -m 'Update flake inputs'
```

The commands work well individually. Coordinating them across a shared
configuration and handling partial failures requires additional work:

| What happens | What you are left with |
| --- | --- |
| A candidate fails to build | A conventional update may already have changed the live lock. |
| One host builds but another fails | The shared update is not validated for every intended host. |
| Activation succeeds but the commit fails | The running system uses inputs not recorded in Git. |
| An optional push fails | The local commit may exist while the remote remains behind. |
| An update is interrupted | Completed operations must be established before proceeding. |

nixos-update builds before installing the candidate lock, validates selected
hosts together and records progress during activation or publication.
NixOS generations remain useful for rollback, but rolling back a system
does not automatically reconcile the lock file or Git history.

## How it works

```mermaid
flowchart TD
    A[Validate configuration and Git state] --> B[Resolve new inputs privately]
    B --> C{Inputs changed?}
    C -- No --> D[Exit without an update]
    C -- Yes --> E[Build and verify selected candidate outputs]
    E --> F{Mode}
    F -- Build-only --> G[Report verified hosts]
    F -- Local update --> H[Install lock and switch local system]
    H --> I[Verify activation]
    I --> J[Commit lock by default]
    F -- Publish --> K[Install and commit lock]
    K --> L[Validate selected hosts at the exact commit]
    J --> M[Push if requested]
    L --> M
```

During a normal update, the tool maintains a private transaction journal
and checks for unexpected changes to the repository and system. It
stops rather than blindly repeating an operation whose outcome is uncertain.

The result is a repeatable, build-first update process. It is not an atomic
transaction across NixOS and Git: failures after installation or activation
can still require manual recovery. See [Safety](#safety) for the boundaries
of these guarantees.

## What you can do

| Goal | Command |
| --- | --- |
| Check whether input updates are available | `nixos-update --check` |
| Preview the changes and update plan | `nixos-update --dry-run` |
| List configuration names from the committed flake | `nixos-update --list-hosts` |
| Test whether the new system builds, without activating it | `nixos-update --build-only` |
| Validate an input update across selected configurations | `nixos-update --build-only --host web --host db` |
| Validate and commit a lock update for selected configurations | `nixos-update --publish --host web --host db` |
| Validate all candidate configurations | `nixos-update --build-only --all-hosts` |
| Validate, commit and push a shared update | `nixos-update --publish --all-hosts --push` |
| Update, activate and commit locally | `nixos-update` |
| Update just one input | `nixos-update --input nixpkgs` |
| Activate but leave the lock uncommitted | `nixos-update --no-commit` |
| Archive an update you already reconciled | `nixos-update --retire` |
| Resume a recoverable interrupted update | `nixos-update --resume` |

By default, the tool uses `/etc/nixos` and the local hostname and commits
locally. Add `--push` to send the verified commit to the current branch’s
configured upstream over SSH, HTTPS or a local Git transport.

## Is it right for you?

Local activation runs on a NixOS machine with a clean, writable,
Git-managed flake configuration. Discovery, build-only and publication can
run on a Linux coordinator with Nix and Git. Run as an
ordinary user. System activation uses the installed `nixos-rebuild` and sudo.

It is not a package-by-package updater, a fleet deployment tool, an
unattended update service or an automatic rollback/health-check system.
The initial release deliberately supports a restricted set of Git and
filesystem layouts. Read the [requirements](#supported-checkouts-and-systems)
before performing a real update.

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

Run as an ordinary user with Git and Nix. Activation and publication need
write access to the checkout. Local activation also requires permission
to run the executing NixOS system’s `nixos-rebuild switch --store-path`
via sudo. Set up your Git commit identity for modes
that commit. See [Safety](#safety) for checkout and filesystem requirements.

## Quick start

### Individual system

After [installation](#installation), start by checking your NixOS
configuration without changing the live lock or running system:

```sh
nixos-update --check
nixos-update --dry-run
```

If you want to test the new configuration before activating it:

```sh
nixos-update --build-only
```

When you are ready to update the system:

```sh
nixos-update
```

The normal update does not ask for confirmation (apart from native
authentication prompts). It builds again as needed, activates the new
system and commits `flake.lock` locally if successful. It does not push.

These commands default to `/etc/nixos`. For another configuration checkout
or a flake output whose name differs from your hostname:

```sh
nixos-update --flake ~/nixos-config --host workstation --dry-run
```

For local activation, run the command on the machine you intend to switch.
For build-only or publication, run it on the coordinator with access to
builders or substitutes for the selected systems.

### Shared flake and fleet update preparation

On a Linux coordinator with Nix, Git and suitable builders or substitutes,
run the following from a clean configuration checkout:

```sh
nixos-update --flake . --list-hosts
nixos-update --flake . --build-only --host web --host db
nixos-update --flake . --publish --all-hosts --push
```

Replace the example host names with your actual configuration names.
Use repeated `--host` options to validate or publish a subset, or
`--all-hosts` to select every candidate configuration. Publication commits
only the lock file and validates the selected outputs at that exact commit.
Without `--push`, the commit remains local. Neither build-only nor
publication switches the coordinator's system. Deploy the resulting
revision separately using your existing deployment workflow.

Build validation is not a runtime health check. A selected subset does
not establish build compatibility for unselected hosts.

## Usage

With no options, `nixos-update` uses `/etc/nixos` and the local hostname.
It updates all inputs, activates the build, and commits the lock locally.
Use `--push` to opt into pushing. Push mode requires an upstream
branch at the starting commit and read and write access to its push destination.
During local activation, `--host` selects the flake output for the executing machine.

| Option | Behaviour |
| --- | --- |
| `--flake PATH` | Use this Git repository root. Defaults to `/etc/nixos`. |
| `--host NAME` | Select `nixosConfigurations.<NAME>`. Defaults to the local hostname for update or build-only. Repeat with `--build-only` or `--publish`. |
| `--all-hosts` | Select every NixOS configuration in the candidate. Use with `--build-only` or `--publish`. Conflicts with `--host`. |
| `--input NAME` | Update a locked input. Repeat to select multiple inputs. Use slash-separated names for nested inputs. Omit to update all inputs. |
| `--check` | Report input changes, if any, without writing the live lock. |
| `--dry-run` | Report input changes and, when there are changes, print the default update plan. It skips build and activation; the default plan does not push. |
| `--list-hosts` | List configuration names from the committed checkout using its existing lock. Skip input updates and builds. |
| `--build-only` | Build the selected systems against one private candidate lock. Keep the live lock, system profiles and Git state intact. Output roots are temporary. |
| `--publish` | Build the selected systems, commit only `flake.lock`, then validate the exact clean commit. Requires explicit host selection. |
| `--no-commit` | Activate and leave the updated lock uncommitted. Also skips push. |
| `--push` | Push the verified update or publication commit to the configured upstream using Git. |
| `--no-push` | Keep the commit local (the default). |
| `--retire` | Inspect and archive a manually reconciled or superseded update after confirmation. |
| `--resume` | Continue a recoverable transaction using its recorded operation, hosts and options. Use its original checkout and state directory. |
| `-h`, `--help` | Show help. |
| `-V`, `--version` | Show the installed version. |

Choose at most one of `--check`, `--dry-run`, `--list-hosts`, `--build-only`,
`--publish`, `--resume`, and `--retire`. Use `--no-commit` only with local activation.
`--push` conflicts with `--no-commit` and `--no-push`.
`--host` is unavailable with `--check`, `--list-hosts`, `--resume`, and `--retire`.
`--input` is unavailable with `--list-hosts`, `--resume`, and `--retire`. A valid run with no input changes exits
successfully without building, activating, committing, or pushing. A
successful `--check` also exits zero when changes are available. Preview
and check can fetch input metadata and write to Nix caches.

For changed inputs, build-only discovers configuration keys in the private
candidate and verifies the selection before starting any build. Names can
contain ASCII letters, digits, underscores, dots and hyphens. The command
reports the hosts it verified and stops at the first failure. Nix chooses
builders and substitutes using its configuration. An unchanged-input run
reports the input result without validating any host.

Publication follows the same candidate build process, then installs and
commits the exact lock. It builds the selected outputs at the clean commit
before reporting success or pushing. A flake can use Git revision metadata
to produce different outputs between these two builds. With `--all-hosts`,
the committed host set must match the candidate host set. Publication and
its recovery leave the coordinator's system profiles intact and require
no sudo or rebuild executable. Deployment is a separate operator action.

Additional examples (run independently from your configuration checkout):
use `--input nixpkgs` only if your lock contains that input.

```sh
nixos-update --flake . --input nixpkgs --build-only
nixos-update --flake . --list-hosts
nixos-update --flake . --build-only --all-hosts
nixos-update --flake . --publish --host web --host db
nixos-update --flake . --publish --all-hosts --push
nixos-update --flake . --resume
```

Use `--resume` for an existing interrupted transaction. To include
a push, use `nixos-update --flake . --push`. After `--no-commit`, review
and commit the modified lock before running another update.

## Safety

### Supported checkouts and systems

- Use a clean, full Git checkout with tracked regular `flake.nix` and
  `flake.lock` at the repository root. Updates require a checked-out branch.
  The lock graph must be version 7. Mutable local inputs are unsupported.
  Locked paths directly in `/nix/store` are supported.
- Linked worktrees, redirected Git common directories, shallow and sparse checkouts, tracked symlinks,
  submodules, hidden index entries, source filters or Git attributes, and
  in-progress Git operations are unsupported. Inherited `GIT_*` environment
  overrides other than `GIT_PAGER` are refused. Push transactions also
  accept `GIT_SSH`, `GIT_SSH_COMMAND`, `GIT_SSH_VARIANT`, `GIT_ASKPASS`
  and `GIT_TERMINAL_PROMPT`.
- The checkout and private state can occupy separate local Linux filesystems,
  mounts or Btrfs subvolumes. Both must support file and directory sync.
  Recovery across a reboot requires persistent storage that honors those
  syncs at both locations.
  State must support atomic journal replacement and no-clobber rename.
  The checkout must support atomic rename exchange, and `flake.lock` must
  be on the checkout directory's mount and filesystem. The updater needs
  write and search access to the checkout and, when committing, to `.git`.
  Linux procfs must expose mount IDs in `/proc/self/fdinfo`.
- When state is across a rename boundary, `.git` must also be writable and
  share the checkout's mount and filesystem, including for `--no-commit`.
  The checkout root and `.git` must be owned by the updater or root, with
  group and other write permission disabled. Keep both filesystems mounted
  at their recorded paths throughout the transaction and recovery. Restoring
  one side from a snapshot requires manual reconciliation with the other.
- The lock must be owned by the updater, have a single hard link, and allow
  inspection of extended attributes. Files created in the exchange directory
  must receive the live lock's owner and group. Locks with extended attributes, ACLs, or special
  mode bits are refused. For activation, the two system links must resolve
  to the same closure before an update. Trust the flake, its inputs, and any local Git
  hooks.
- Push uses the checked-out branch’s configured remote and merge ref.
  Git resolves the push URL and handles transport, credential helpers,
  SSH configuration and hooks as the updater account. Configure one push
  destination on a non-mirror remote. Its full upstream branch ref must
  be readable there, including when a separate push URL is configured.
  Keep the remote configuration and upstream branch stable during the update.

### Safeguards and failure handling

Before activation or publication, the updater checks checkout permissions
and tests rename exchange in the selected staging directory. Local activation also checks
system identity and the installed rebuild executable. The updater builds
from a private snapshot containing the candidate lock. Before replacing the
live lock, it roots the built closures and records the original and candidate
locks. A build failure leaves the live lock in place.

On a shared mount and filesystem, installation exchanges the candidate at
`active/displaced.lock` with the live lock. Across a rename boundary, it
uses `.git/nixos-update-<transaction-id>/displaced.lock` for the exchange.
This mode-0700 directory is outside the worktree seen by Git and the flake
build. The exchange preserves the original inode there throughout activation,
commit, push and any uncertain outcome. After durable completion the updater
archives its verified bytes in private state, syncs the archive, then removes
the staging file and directory. Both layouts retain `original.lock`,
`candidate.lock` and the completed transaction's `displaced.lock` in history.

Activation verification requires a successful switch exit, the same boot,
and both `/run/current-system` and `/nix/var/nix/profiles/system` pointing
to the built closure. Service health and booting a new generation are
outside that check. After activation, the updater verifies the commit's
parent, changed path, and lock contents. With `--push`, it uses a non-forced
push of that commit ID to the full branch ref. The updater checks the upstream
tip before dispatch and records delivery when Git acknowledges the push or the
verified transaction commit is already the upstream tip. Other
writers can change the branch between the check and the push or after it.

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
blocks new activations and publications in that state directory, even from
another checkout.
Use `--resume` with the recorded checkout and the original updater account
and state directory. Completed or aborted records are moved to
`retired-<transaction-id>` under the same state root.

An interrupted switch or commit can have side effects even when the
journal lacks a successful result. During publication, a durable
`Committed` record lets resume start clean revision validation without
repeating the commit. A failed or interrupted validation keeps the
commit, build roots and journal for inspection. A durable
`RevisionValidated` record lets a requested push proceed after revalidation.
Local activation can proceed from its verified commit.

A durable `Pushed` receipt lets resume finish locally. For a pending push,
including `PushStarted` after a lost acknowledgement, `--resume` verifies
the local transaction evidence and queries the recorded branch at the bound
push destination.

| Upstream observation | Recovery action |
| --- | --- |
| Starting commit | Push the verified transaction commit using the normal non-forced push. |
| Recorded transaction commit | Record delivery and retire the journal. A manual push of that exact commit also qualifies. Recovery skips build, activation, commit and push. |
| Different commit or missing branch | Preserve the journal and resolve the discrepancy with the remote owner. |
| Remote unavailable | Preserve the journal. Restore connectivity or credentials and run `--resume` again. |

#### Archive a manually reconciled update

If you already delivered the commit and checked the resulting system, run
`nixos-update --retire` from the same account, using `--flake PATH` for a
non-default checkout. This also works after a later update has changed the
live lock, system generation, local HEAD or upstream tip.

Retirement requires a clean recorded branch, intact transaction evidence
and a verified commit in local history. If a push was requested, the
recorded destination must be reachable. Both tips must contain the
verified transaction commit and lie on the same line of history. The
observed commits must be available locally. For local activation, both
system links must resolve to the same closure. Publication requires its
recorded clean revision validation. Divergent history, unavailable evidence
and uncertain child processes leave the transaction pending.

Review the commit, tips, lock and system summary. Git history establishes
delivery only. Check the running system and affected services yourself.
Type `RETIRE` to acknowledge reconciliation and archive the evidence.
Any other answer cancels. The archive records your acknowledgement and
the observed state separately from activation and push receipts. Retirement
only inspects the live checkout, system and destination. A subsequent
update can start once archival releases the pending slot. If interrupted,
rerun `--retire` to finish. A durable acknowledgement survives a retry.

#### Last-resort manual recovery

If the updater reported that push subprocesses may still be running, manual
inspection is required. Git transport errors include recognized reasons
from stderr while withholding URLs and arbitrary helper or hook output.

Journal schemas 4 and 5 record the operation and, when applicable, the
frozen host selection, rooted candidate and clean revision outputs,
upstream binding and push receipt. Schema 5 selects checkout-local staging
and records its directory identity. Its `Built` receipt binds the staged
candidate and live original by identity and hash. Schema 4 and supported
older journals continue using their original state-local exchange path.
Fully evidenced schema 3 records and
schema 2 local-only records are interpreted as local activation.
Incomplete legacy records, version 2 pushes and legacy push-enabled
terminal records without a durable push receipt require manual recovery.

1. Stop other writers and confirm that the previous updater and its
   children, including switch processes and Git hooks, have stopped.
   If their status is uncertain, leave the journal in place. Keep private
   copies of the active state and live lock. For schema 5, preserve the
   recorded checkout's `.git/nixos-update-<transaction-id>` directory too.
   Compare both exchange names with the journal's identities and hashes.
   Before exchange, the staged file contains the candidate. After exchange,
   it holds the original. Missing or substituted pre-completion evidence
   requires inspection. Leave an unidentified staging directory intact.
2. Inspect `git status`, the staged and unstaged diffs, and any resulting
   commit by ID. For local activation, check both system links, the NixOS
   generations, logs, and affected services. Matching links alone cannot establish that an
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
4. For publication, verify the intended immutable commit and validate
   its selected NixOS outputs before pushing it manually. With `--all-hosts`,
   compare its host inventory with the journaled selection. For a pending
   push, independently verify the destination, full branch
   ref, and its tip. If the verified transaction commit is already the
   tip, run `--resume` to record delivery when the journal has a verified commit. If the tip is still the expected base, push
   the verified commit to that ref without force and check the tip again.
   Resolve a missing or moved branch with the remote owner.
5. Once the system, checkout, and any push are reconciled, record the
   outcome. If you need to keep the built closure, establish a separate
   Nix GC root first. With all updaters stopped, move the whole active
   directory to a new private archive name under the same state root.
   For schema 5, also archive the verified checkout-local staging evidence
   privately before removing its directory. Retain all lock copies. Reconcile and archive legacy or unreadable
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
Actions](.gitea/workflows/ci.yaml) define the same validation checks for
pushes and pull requests. GitHub uses an Ubuntu runner and the Gitea
workflow targets a native AArch64 runner. On a mirror, execution also
requires Actions to be enabled and the relevant mirror event to be delivered.
The commands below run the same checks locally.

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

The opt-in x86_64 VM suite covers discovery, multi-host build-only, local
activation recovery and publication recovery. It interrupts publication
after the lock commit and checks that resume validates both selected hosts
and pushes the existing commit while preserving the coordinator’s system
and profile links. Run it locally, or dispatch either CI workflow with
`run_vm_test` enabled.

```sh
nix build .#nixos-vm-test --no-link -L
```

A separate opt-in check builds a foreign NixOS target through a configured
Nix builder. Both the x86_64 VM suite and the x86_64-to-AArch64 build
passed at `24f1ac7`. The AArch64 builder used QEMU emulation.
[VM and builder test instructions](tests/vm/README.md) ·
[Recorded results and coverage](ENGINEERING_REVIEW.md#verification-scope)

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
