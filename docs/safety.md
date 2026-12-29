# Safety

[Back to README](../README.md)

## Scope

Local activation runs on a NixOS machine with a writable,
Git-managed flake configuration. Discovery, build-only and publication can
run on a Linux coordinator with Nix and Git. Run as an
ordinary user. System activation uses the installed `nixos-rebuild` and sudo.

It is not a package-by-package updater, a fleet deployment tool, an
unattended update service or an automatic rollback/health-check system.
The updater deliberately supports a restricted set of Git and
filesystem layouts. Read the [requirements](#supported-checkouts-and-systems)
before performing a real update.

## Supported checkouts and systems

- Use a full Git checkout with tracked regular `flake.nix` and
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

## Safeguards and failure handling

Local changes are supported. The updater checks the branch, base HEAD,
logical index, tracked paths, executable bits and working bytes against the
starting snapshot. It checks lock bytes, metadata and identity separately.
Changing an already modified file or staging a change during the transaction
can stop it. Untracked files are excluded. Use `git add` for new modules.
The working source must be readable through Linux `openat2` without traversing
symlinks. Unresolved conflicts and in-progress Git operations remain unsafe.

A configuration-only update holds both updater locks and leaves the lock
inode intact. Local lock edits disable refresh, and tracked edits disable
automatic commits. A clean tracked start permits a lock-only commit after
verification. Local updates require no upstream. Both publication and explicit
push reject tracked edits. Push requires the upstream tip to match the starting
HEAD even if the local branch is ahead. Configuration-only push verifies that
existing commit again before completion.

Candidate builds precede installation of the live lock. Activation checks the switch result, boot identity and both system links. Publication validates selected outputs at the clean commit. Push is non-forced and bound to the configured destination. See [transaction evidence and verification](architecture.md#transaction-evidence-and-verification) for details.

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

See [recovery](recovery.md) for pending transactions. Build validation is not a runtime health check, and NixOS generation rollback does not reconcile Git history or the lock automatically.
