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

- A NixOS system with Nix flakes enabled.
- A flake directory that is the root of a Git repository and contains tracked
  `flake.nix` and `flake.lock` files.
- Git and `sudo` available to the user running the command.
- For the default update-and-push workflow, a named branch with a configured
  upstream and working Git authentication.

Run the command as an ordinary user. It uses `sudo` only for NixOS activation;
do not run the whole program as root. A full update requires a clean working
tree and the local branch must match its upstream before it changes anything.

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

With Rust and Cargo installed, install from a checkout:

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
configured upstream:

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

Before a new update, the program checks the Git repository, branch, upstream,
working tree, and remote position. It refuses to proceed if it finds local
changes, an unexpected branch or remote state, or an unfinished transaction.
It does not stash or discard changes, merge or rebase branches, force-push, or
automatically reboot. Candidate lock data and transaction state are kept
outside the repository in a private per-user state directory.

Build-only and preview modes do not replace the live lock file or activate the
system. A normal update builds first, then activates the built closure and
checks the system links before committing. If a push fails after activation
and commit, the local commit is retained; use `nixos-update --resume` to retry
the pending push when recovery checks pass.

Some interrupted operations cannot be retried safely. In particular, if an
activation may have partially run or a commit's outcome is uncertain, resume
stops for manual inspection rather than repeating the operation. Review the
reported state, transaction journal, Git history, and NixOS generations before
recovering. The standard system rollback command is:

```sh
sudo nixos-rebuild switch --rollback
```

Do not remove transaction state or restore a lock file until you have checked
that doing so will not overwrite newer repository or system state. See
[IMPLEMENTATION_NOTES.md](IMPLEMENTATION_NOTES.md) for the current recovery
limits and verification record.

## Project status

The project is an early release. Its package, automated tests, and disposable
NixOS VM integration test have been exercised locally. The maintainer's own
NixOS configuration has not been used for testing. Gitea and GitHub CI
workflows are included; remote CI results depend on their respective runners
and have not necessarily been validated. See
[IMPLEMENTATION_NOTES.md](IMPLEMENTATION_NOTES.md) for current status and
known limitations.

## License

This project is licensed under the GNU General Public License, version 3 or
later. See [COPYING](COPYING) for the full license text.
