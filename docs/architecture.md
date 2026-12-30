# Architecture

[Back to README](../README.md)

## Design principles

nixos-update coordinates native Nix and Git operations rather than introducing a new configuration language or deployment control plane. It separates candidate validation from changes to the live checkout and records durable evidence at transaction boundaries.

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
    A[Snapshot tracked working configuration] --> Q{Lock already edited?}
    Q -- Yes, local update --> N
    Q -- Yes, build-only --> E
    Q -- No --> B[Resolve new inputs privately]
    B --> C{Inputs changed?}
    C -- No, local update --> N[Evaluate selected host toplevel output path]
    N -- Already deployed --> D[Report current deployment]
    N -- Different --> O[Build, root, switch and verify working configuration]
    C -- No, build-only with edits --> E
    C -- No, other modes --> P[Report input result]
    C -- Yes --> E[Build and verify selected candidate outputs]
    E --> F{Mode}
    F -- Build-only --> G[Report verified hosts]
    F -- Local update --> H[Install lock and switch if closure differs]
    H --> I[Verify activation]
    I --> J[Commit lock only if eligible]
    F -- Publish --> K[Install and commit lock]
    K --> L[Validate selected hosts at the exact commit]
    J --> M[Push if requested]
    L --> M
```

The live Git index determines which paths belong to the flake. A private
clone keeps the starting HEAD. For tracked edits, the updater copies only
present tracked regular files to its empty worktree. It imports the recorded
stage-zero entries into the private index with Git’s status-only mode. This
preserves Nix revision metadata even when a staged edit is reversed in the
working tree. Preparation leaves the live index untouched.

Each protected file read feeds the Git blob ID, the SHA-256 snapshot digest
and any private copy from the same bytes. The source digest covers paths,
executable bits, lengths and contents. The lock has a separate SHA-256 digest
and file identity. After reading each file, the updater checks the path again
without following symlinks and rejects identity or metadata changes. The
logical index has its own digest to detect staging changes independently.

The updater checks the private copy against the starting snapshot and
revalidates the live repository before mutation. Input resolution, discovery,
evaluation and builds operate on the private source. A previously edited lock
stays in place and skips refresh. Tracked edits disable automatic commits.
Untracked files do not participate in the build or block a lock commit.

Local updates evaluate `nixosConfigurations.<host>.config.system.build.toplevel.outPath`
in the same private Git source and with the same locked evaluation options used
for the build. Host names containing dots select a single attribute. If both
deployment links already resolve to that output and the lock is unchanged,
the updater finishes before creating a journal. When only the lock changes,
it pins the existing store output and journals the lock exchange and Git
operations. Its deployment receipt records the existing system and has no
switch exit status.

During a normal update, the tool maintains a private transaction journal
and checks for unexpected changes to the repository and system. It
stops rather than blindly repeating an operation whose outcome is uncertain.

The result is a repeatable, build-first update process. It is not an atomic
transaction across NixOS and Git: failures after installation or activation
can still require manual recovery. See [Safety](safety.md) for the boundaries
of these guarantees.

## Candidate validation and publication

For changed inputs or tracked edits, build-only discovers configuration keys in the private
candidate and verifies the selection before starting any build. Names can
contain ASCII letters, digits, underscores, dots and hyphens. The command
reports the hosts it verified and stops at the first failure. Nix chooses
builders and substitutes using its configuration. A clean unchanged-input run reports the input result without validating any host.

Publication follows the same candidate build process, then installs and
commits the exact lock. It builds the selected outputs at the clean commit
before reporting success or pushing. A flake can use Git revision metadata
to produce different outputs between these two builds. With `--all-hosts`,
the committed host set must match the candidate host set. Publication and
its recovery leave the coordinator's system profiles intact and require
no sudo or rebuild executable. Deployment is a separate operator action.

## Transaction evidence and verification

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
outside that check. When creating a commit, the updater verifies its
parent, changed path, and lock contents. With `--push`, it uses a non-forced
push of that commit ID to the full branch ref. The updater checks the upstream
tip before dispatch and records delivery when Git acknowledges the push or the
verified transaction commit is already the upstream tip. Other
writers can change the branch between the check and the push or after it.

The host and repository locks coordinate updater invocations. See [safety boundaries](safety.md#safeguards-and-failure-handling) for external writers and [recovery](recovery.md) for interrupted transactions. Retirement records an operator acknowledgement separately from successful activation and delivery receipts.

## Progress and system reporting

The compact header identifies the host, branch and observed local NixOS release and generation when available. Successful actions use specific labels. Routine internal operations, repeated integrity checks, lock hashes and full closure identities appear in verbose mode. Each changed flake input remains visible by default, with detailed changed lock fields shown in verbose mode. Completion summaries use verified generation, input, kernel, Git and reboot evidence when available, along with elapsed time. An unchanged system gets a separate summary.

Workflow operations report their boundaries to the renderer. During a supervised
command, the existing polling loop advances one stderr line with a Braille spinner in UTF-8 locales (ASCII elsewhere) and
elapsed time. It clears the line before permanent output and yields the terminal
to commands with native prompts. Nested operations share the line. Section and
status colours use the terminal palette. Results retain their stdout destination,
including one configuration per line for `--list-hosts`.

The renderer detects each stream independently. Redirected stderr, CI and
`TERM=dumb` use static operation lines and 20-second waiting notices.
`--color auto|always|never` controls workflow colours. In automatic mode a
nonempty `NO_COLOR` disables colour. Explicit colour never enables animation
on a redirected stream. Quiet mode retains the timed outcome and recovery guidance.

Multi-host bars count previously verified hosts in the current build pass.
When the existing Nix capability check advertises `--log-format internal-json`,
interactive builds can also show completed and expected bytes for one active
file transfer. The observer reads bounded newline-delimited records, associates
numeric progress with a transfer ID and disregards unusable measurements. Nix’s `actBuilds` worker reports completed and running build counts through `resProgress`. Its expected count changes as goals enter and leave the plan, so the renderer displays observed counts without a derivation percentage or ETA. A spinner covers other build activity. Neither build decisions nor closure paths
come from the activity stream.

For local activation, the canonical target of `/run/current-system` identifies
the activated closure. Its store identity distinguishes configurations even
when their version strings agree. Verbose output includes the system profile and booted closure. A generation number requires a matching profile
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
waiting notices so it can keep draining subprocess output. Publication reports candidate and clean-revision validation on
the coordinator. Running systems and generations on remote hosts are unknown.
