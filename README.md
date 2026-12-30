# nixos-update

[![GitHub CI](https://github.com/data-davey/nixos-update/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/data-davey/nixos-update/actions/workflows/ci.yml)
[![Releases](https://img.shields.io/badge/Release-GitHub-181717?logo=github)](https://github.com/data-davey/nixos-update/releases)
[![Licence: GPL-3.0-or-later](https://img.shields.io/badge/Licence-GPL--3.0--or--later-blue)](COPYING)

**nixos-update is a single command to update one or more NixOS environments which are managed through flake and git.**

Written in Rust, it coordinates flake input updates, NixOS builds, local activation and Git publication — from a single workstation to shared configurations containing multiple hosts.

## See it in action
### System Update

![nixos-update terminal showing two updated inputs, successful build and activation, generation 175 to 176, and Git push](docs/assets/terminal-update.svg)


### Recovery from a failed update

Resuming an update after an upstream failure is super easy.

```text
$ nixos-update --resume --flake /etc/nixos
nixos-update  nixos  |  NixOS 26.11  |  branch main  |  generation 180

Recovery
Recovering from Committed. Recorded outcomes: activation verified, commit [omitted], push unverified.

  Finished System updated (1s)
           Generation    179 -> 180
           Kernel        6.18.70 -> 6.18.71
           Kernel reboot Required
           Git           Pushed to upstream
```

In this example, the transaction resumes without repeating the build or activation.

## Why nixos-update?

Other distros have a single command to update, why not NixOS?

NixOS provides multiple ways to define and build a system, add in Git and hope the option hasn't been deprecated. Or cobble together different technologies like a CI or custom script as you *choose-your-own-adventure*. Then have fun when a build fails, an activation is interrupted or a shared dependency is problematic.

I built this as I wanted a single command, not half a dozen, no additional infrastructure to manage (yes I know the irony as I need to manage this repo), and something that knows how to recover.

`nixos-update` brings it all together.

For the next major update, I'm investigating support for *npins* so that this is not dependent on flakes. Feedback welcome, raise an Issue.

| Capability | What it does |
| --- | --- |
| Private input resolution | Resolves updates without modifying the live lock file. |
| Build-first validation | Builds candidate configurations before installing the updated lock. |
| Local configuration updates | Build, activate and test configuration changes before committing to Git, even when flake inputs are unchanged. |
| Local activation | Activates and verifies the selected system. |
| Multiple hosts | Validates shared input updates against selected configurations before publication. |
| Git integration | Preserves local changes, automatically commits updated lock files when appropriate and optionally pushes the verified revision. |
| Recovery | Records durable transaction progress so interrupted operations can be resumed. |
| Terminal experience | Shows live progress, input changes and a concise completion summary. |

It complements [native NixOS automatic upgrades](https://wiki.nixos.org/wiki/Automatic_system_upgrades) and existing deployment tools. It does not deploy to remote machines or replace runtime health checks.

## Installation

### Declarative installation (recommended)

Add nixos-update to your existing NixOS flake inputs:

```nix
inputs = {
  # Existing inputs ...

  nixos-update.url = "github:data-davey/nixos-update";
};
```

Make the flake inputs available to your NixOS modules. If your existing
`nixosSystem` configuration does not already pass them, add the following
to its arguments (assuming your flake outputs bind `inputs`):

```nix
specialArgs = { inherit inputs; };
```

Merge this with any existing `specialArgs`. Then add the package to your
system configuration:

```nix
{ pkgs, inputs, ... }:

{
  environment.systemPackages = [
    inputs.nixos-update.packages.${pkgs.stdenv.hostPlatform.system}.default
  ];
}
```

Commit the configuration and updated lock file using your existing NixOS
workflow, rebuild the system, then verify the installation:

```sh
nixos-update --version
```

Once installed, nixos-update can update itself alongside your other flake inputs.

### Try without installing

```sh
nix run github:data-davey/nixos-update -- --check
```

### Install into your user profile

```sh
nix profile add github:data-davey/nixos-update
```

### Requirements

- NixOS with flakes enabled for local system activation.
- A writable Git checkout with tracked `flake.nix` and `flake.lock`.
- A configured Git identity when creating commits.
- Permission to invoke the installed rebuild command through sudo.

Run nixos-update as an ordinary user, not root.

Native packages are available for x86_64 and AArch64 Linux.

Read the [supported environments and prerequisites](docs/safety.md#supported-checkouts-and-systems)
before updating. Alternative installation methods are described in the
[development guide](docs/development.md#alternative-installation-methods).

## Quick start

By default, nixos-update uses `/etc/nixos` and selects the configuration matching the local hostname.

Check for input updates:

```sh
nixos-update --check
```

Preview the update plan or build the candidate without activating it:

```sh
nixos-update --dry-run
nixos-update --build-only
```

When ready, update the system:

```sh
nixos-update
```

The updater compares the selected host’s desired closure with the running
system and system profile. A NixOS or Home Manager edit can trigger activation
even when inputs are unchanged. A matching closure skips the switch.

### Test local changes before committing

Edit tracked files and run `nixos-update`. For a new module, first make it
visible to the Git-backed flake.

```sh
git add modules/networking.nix
nixos-update
git diff --cached
git diff
```

The build uses the current file contents, including edits made after staging.
Untracked files are excluded. The updater preserves your staged and unstaged
changes. Local commits can be ahead of upstream or on a branch with no remote.
A local update never needs the configuration remote. Nix may still fetch inputs.

- With a clean tracked checkout, the updater commits a changed lock locally
  after verification unless you use `--no-commit`.
- With tracked edits, the updater leaves any newly updated lock unstaged.
  Review and commit your changes together when ready.
- With staged or unstaged changes to `flake.lock`, the updater skips input
  refresh and uses the working lock. Both lock versions stay intact. Reconcile
  the lock before refreshing inputs or requesting `--input`. The current lock
  must already support the configuration for locked evaluation to succeed.

Both `--publish` and `--push` require a clean tracked checkout. Pushing also
requires the configured upstream to point at the starting commit.
To request upstream verification and delivery, run:

```sh
nixos-update --push
```

The normal update does not ask for confirmation apart from native authentication prompts. Each invocation resolves its own candidate; a preview or build-only run does not reserve a candidate for a subsequent update.

## Usage

### Common workflows

| Goal | Command |
| --- | --- |
| Update a single input | `nixos-update --input nixpkgs` |
| Use another configuration repository | `nixos-update --flake ~/nixos-config` |
| Select the local configuration explicitly | `nixos-update --host workstation` |
| Test uncommitted configuration changes | `nixos-update` |
| Explicitly prevent automatic commits | `nixos-update --no-commit` |
| Resume an interrupted transaction | `nixos-update --resume` |
| Retire a manually reconciled transaction | `nixos-update --retire` |

Use input and host names that exist in your flake. After `--no-commit`, you can continue testing edits with the modified lock.

### Command reference

| Option | Behaviour |
| --- | --- |
| `--flake PATH` | Use this Git repository root. Defaults to `/etc/nixos`. |
| `--host NAME` | Select `nixosConfigurations.<NAME>`. Defaults to the local hostname for update or build-only. Repeat with `--build-only` or `--publish`. |
| `--all-hosts` | Select every NixOS configuration in the candidate. Use with `--build-only` or `--publish`. Conflicts with `--host`. |
| `--input NAME` | Update a locked input. Repeat to select multiple inputs. Use slash-separated names for nested inputs. Omit to refresh all inputs when the lock is clean. |
| `--check` | Report input changes, if any, without writing the live lock. |
| `--dry-run` | Preview input changes and the local activation and commit plan without building or switching. |
| `--list-hosts` | List configuration names from the tracked working configuration using its existing lock. Skip input updates and builds. |
| `--build-only` | Build selected systems when inputs change or tracked edits exist. Keep the live lock, system profiles and Git state intact. Output roots are temporary. |
| `--publish` | Build the selected systems, commit only `flake.lock`, then validate the exact clean commit. Requires explicit host selection. |
| `--no-commit` | Activate and leave the updated lock uncommitted. Also skips push. |
| `--push` | Push the verified update or publication commit to the configured upstream using Git. |
| `--no-push` | Keep the commit local (the default). |
| `--retire` | Inspect and archive a manually reconciled or superseded update after confirmation. |
| `--resume` | Continue a recoverable transaction using its recorded operation, hosts and options. Use its original checkout and state directory. |
| `--color auto\\|always\\|never` | Control workflow colours. |
| `-v`, `--verbose` | Show full closure paths and durable transaction phases. |
| `-q`, `--quiet` | Suppress progress; retain results, errors and recovery instructions. |
| `-h`, `--help` | Show help. |
| `-V`, `--version` | Show the installed version. |

Choose at most one of `--check`, `--dry-run`, `--list-hosts`, `--build-only`,
`--publish`, `--resume`, and `--retire`. Git options apply only to update or publication; use `--no-commit` only with local activation.
`--push` conflicts with `--no-commit` and `--no-push`.
`--host` is unavailable with `--check`, `--list-hosts`, `--resume`, and `--retire`.
`--input` is unavailable with `--list-hosts`, `--resume`, and `--retire`. Verbose and quiet are mutually exclusive. With unchanged inputs, publication skips builds. Build-only still validates tracked edits. A normal update still checks the selected deployment. A
successful `--check` also exits zero when changes are available. Preview
and check can fetch input metadata and write to Nix caches.

Push mode requires read and write access to the configured push destination and an upstream branch at the starting commit.

### Reading progress

Interactive stderr shows live progress and elapsed time. Redirected stderr and CI retain static waiting notices every 20 seconds. Results remain on stdout. Use `--color auto|always|never` to control workflow colours. A compact header identifies the host, branch and available local system metadata. Local updates summarise inputs, verified generation and kernel changes, Git publication and kernel reboot evidence. Use `--verbose` for operation timings, lock fields and hashes, closure identities and transaction phases. See [progress and system reporting](docs/architecture.md#progress-and-system-reporting).

## Multiple hosts

A shared flake can describe workstations and servers, including machines of different architectures. A successful build for one configuration does not establish that the others will build.

On a Linux coordinator with Nix, Git and suitable builders or substitutes, discover the configurations in a clean checkout:

```sh
nixos-update --flake . --list-hosts
```

Validate selected configurations or all configurations against one candidate lock:

```sh
nixos-update --flake . --build-only --host web --host db
nixos-update --flake . --build-only --all-hosts
```

Prepare and publish a shared update:

```sh
nixos-update --flake . --publish --all-hosts --push
```

Publication builds the selected candidates, commits only the updated lock and validates the selected outputs again at the exact clean commit before pushing. Without `--push`, the commit remains local.

Neither build-only nor publication activates the coordinator or remote hosts. Deploy the published revision using your existing deployment workflow. With unchanged inputs and a clean tracked checkout, no host builds are performed. A selected subset does not establish compatibility for unselected hosts.

## Safety and recovery

A build failure leaves the live lock unchanged. During activation or publication, a durable journal records progress and the updater checks for unexpected changes. NixOS, Git and the remote are not one atomic transaction; partial failures remain possible.

If an update is interrupted, use the original checkout and updater account:

```sh
nixos-update --resume
```

If you have already reconciled the update manually, including any required delivery and system health checks:

```sh
nixos-update --retire
```

Retirement verifies the available evidence and asks for explicit confirmation before archiving it. It does not rebuild, activate, commit or push, and does not record retirement as successful transaction completion.

See the [recovery guide](docs/recovery.md) for prerequisites, failure scenarios and last-resort manual recovery.

## Documentation

| Guide | Contents |
| --- | --- |
| [Architecture](docs/architecture.md) | Update workflows, transaction design and progress reporting. |
| [Safety](docs/safety.md) | Supported environments, guarantees, limitations and exit statuses. |
| [Recovery](docs/recovery.md) | Resume, retirement and manual reconciliation. |
| [Development](docs/development.md) | Building, testing, CI and contributing. |

## Contributing

Bug reports and contributions are welcome. Describe the affected workflow and include reproduction steps where possible. See the [development guide](docs/development.md#contributing) for validation requirements.

## Licence

`nixos-update` is licensed under the GNU General Public License, version 3
or later (GPL-3.0-or-later). See [COPYING](COPYING).
