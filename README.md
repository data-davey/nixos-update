# nixos-update

`nixos-update` updates a Git-managed NixOS flake and keeps the running system,
`flake.lock`, and Git history in step. Its normal workflow resolves updated
flake inputs, builds the selected NixOS configuration, activates the exact
closure it built, verifies activation, commits only `flake.lock`, and pushes
that commit to the branch's configured upstream.

It is a local command line tool: it has no daemon, scheduler, cloud service, or
telemetry. Nix and Git perform the update, build, activation, and version
control operations; the program coordinates them and records enough state to
handle interruptions safely.

## Requirements

- A NixOS system with flakes enabled, the local Nix daemon and a
  `nixos-rebuild` that can switch an already-built system with `--store-path`.
  The initial verification targets are Nix 2.34.9, Git 2.56.1 and
  nixos-rebuild-ng 26.05. See the implementation notes for evidence and gaps.
- A clean, ordinary Git checkout with tracked regular `flake.nix` and
  `flake.lock` files and a version 7 lock graph. Sparse checkouts, linked
  worktrees, submodules, files with Git content filters, hidden index entries
  and ongoing Git operations are outside the supported subset. Mutable local
  flake inputs are rejected. Locked paths directly in the Nix store are allowed.
- An ordinary user who can replace the lock in the checkout and invoke the
  system's trusted `nixos-rebuild` through sudo. The checkout and private state
  directory must share a local Linux filesystem with rename exchange and directory
  sync support. The updater must be able to list extended attributes on the lock
  file and refuses locks with extended attributes or ACLs. Use a writable
  checkout if `/etc/nixos` is root-owned.
- Push mode requires an existing upstream branch on a canonical local bare
  repository, with the same single fetch and push path. For SSH or HTTPS
  upstreams, custom push hooks or custom transport helpers, use `--no-push` and
  push manually. `--no-commit` and `--no-push`
  work without a remote.

Use one designated updater account and the same state directory for updates
and recovery. The flake, its inputs and local Git commit hooks must be trusted.

## Install

### From a Nix flake checkout

Clone the project and install its default package into your user profile:

```sh
git clone https://git.example.org/OWNER/nixos-update.git
cd nixos-update
nix profile install .#
```

The executable is then available as `nixos-update`. To try it without adding
it to the profile, run it directly from the checkout:

```sh
nix run .# -- --help
```

### With Cargo

With Rust 1.85 or newer and Cargo installed, install from a checkout:

```sh
git clone https://git.example.org/OWNER/nixos-update.git
cd nixos-update
cargo install --path . --locked
```

Replace the example repository address with the project's current clone URL.

## Use

By default, `nixos-update` uses `/etc/nixos` and the local hostname as the
NixOS configuration name. It updates all flake inputs, builds and activates
that configuration, commits `flake.lock`, and pushes the commit to the
configured local upstream:

```sh
nixos-update
```

Start with a preview to see the candidate input changes and planned operations
without changing the live lock file, Git state, or running system:

```sh
nixos-update --dry-run
```

Common options:

```text
--flake PATH       Flake directory (default: /etc/nixos)
--host NAME        NixOS configuration (default: local hostname)
--input NAME       Update only this input; repeat to select multiple inputs
--check            Report available input changes without changing the live lock
--dry-run          Preview changes and planned operations
--build-only       Build the candidate without activation or Git changes
--no-commit        Activate without committing or pushing
--no-push          Activate and commit locally without pushing
--resume           Resume a safely recoverable interrupted transaction
--help             Show command help
--version          Show the installed version
```

Examples:

```sh
# Use a different flake directory and host configuration
nixos-update --flake /srv/nixos --host workstation

# Check all inputs, or selectively update one or more inputs
nixos-update --flake /srv/nixos --check
nixos-update --input nixpkgs --input home-manager --dry-run

# Build an update without activating it
nixos-update --build-only --host workstation

# Activate but leave the lock change uncommitted
nixos-update --no-commit

# Activate and commit locally, leaving the push for later
nixos-update --no-push

# Continue an interrupted transaction when its state is unambiguous
nixos-update --resume
```

`--check`, `--dry-run`, `--build-only`, and `--resume` are separate modes and
cannot be combined. `--no-commit` also disables pushing. A no-change result
exits successfully without building, committing, or pushing.

## Safety and recovery

Both build modes evaluate a private Git snapshot with the candidate at
`flake.lock`. A normal update builds and roots that closure before installing
the candidate in the live checkout. The old lock is retained during
installation. A build failure leaves the live lock intact. Activation is
verified only after a successful switch exit and independent checks of both
system targets. Activation verification does not report service health or reboot.

Use a maintenance window for the checkout, system and upstream branch. Pause
independent editors, Git clients, rebuilds and scheduled deployments. Advisory
host and repository locks coordinate participating invocations under the same
updater account and state directory. Other processes can change state between
checks. The lock exchange preserves the displaced object for inspection, and
Git push verifies the branch tip at the time of the read. The system, repository
and upstream have separate side effects.

The active journal is under `$XDG_STATE_HOME/nixos-update/active` or
`~/.local/state/nixos-update/active`. It includes the original and candidate
locks and may include `displaced.lock` and a build GC root. Completed or aborted
records are moved to `retired-<transaction-id>` under the same state root.
A pending record blocks new mutating work, including from another checkout.
Use the recorded checkout with `nixos-update --resume --flake PATH`. A safe
push-only resume preserves the commit and skips build, switch and commit.

The updater tracks the direct child and Linux-adopted descendants. It allows a
short grace period for descendants and output pipes to close after a command
exits. If they remain open, or the direct child stays alive after cancellation,
the command outcome is uncertain. The updater keeps the active transaction
for manual inspection. An interrupted push also requires recorded process
quiescence before resume can accept the expected remote tip. Processes handed
off to a separate service manager are outside this check.

### Manual recovery

1. Pause other writers. Confirm that the previous updater and any switch or
   hook children have stopped, including local receive hooks from a push. If
   their status is unknown, keep the journal active and seek administrator
   assistance. Copy the active state and current
   `flake.lock` into private storage before making changes. Compare the journal
   hashes, original, candidate, displaced file and actual live bytes.
2. Inspect `git status`, the staged and unstaged diffs, and any existing commit
   by immutable ID. Inspect both `/run/current-system` and
   `/nix/var/nix/profiles/system`, the system generation list, logs and affected
   services. Matching links alone cannot prove that a failed or interrupted switch
   completed. If the previous generation is the intended recovery target,
   confirm the target first, then use the system's supported rollback procedure
   such as `sudo nixos-rebuild switch --rollback`. Verify the generation and
   services afterwards.
3. If retaining the previous system, restore the saved original lock only
   under exclusive access, after confirming original branch, HEAD and index
   and that the live lock still has exactly the transaction's candidate
   bytes. Verify the original hash and permissions after restoring. If there
   are unrelated changes or a third lock version, keep and compare all
   versions. If retaining the candidate, verify any existing commit's parent,
   paths and lock blob before deciding whether to commit `flake.lock` manually.
4. Verify the intended push endpoint, full branch ref and tip independently.
   If the intended commit is already the tip, record the result. If the
   original ref still points at the expected base and the commit is verified,
   push the exact commit ID to that full ref without force and re-read the tip.
   Resolve missing or moved refs with the remote owner.
5. When the system and repository have been reconciled and any remote work is
   resolved, record the outcome. If you still need the built closure, establish
   and verify a separate Nix GC root before moving the journal. Move the complete
   active directory to a new private archive name under the same state root
   while all updaters are stopped. Retain the original, candidate and displaced
   files. Legacy or
   unreadable state is also archived manually after reconciliation.

## Project status

See [IMPLEMENTATION_NOTES.md](IMPLEMENTATION_NOTES.md) for the test
record and release gates. Keep activation testing in disposable NixOS guests.

## License

This project is licensed under the GNU General Public License, version 3 or
later. See [COPYING](COPYING) for the full license text.
