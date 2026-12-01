# Implementation notes

## Current milestone

The CLI contract, argv-based command runner, private per-repository advisory
lock, Git preflight, temporary candidate lock generation, and lock graph diff
are implemented. `--check` and `--dry-run` use candidate resolution. The normal
update and build-only workflows stop before touching the live lock or running
a build. No activation command has been run.

## Development environment milestone

- Added a default `devShells.<system>.default` in `flake.nix` for `x86_64-linux`
  and `aarch64-linux`. It provides rustup, Git, and the Nix C compiler/linker
  toolchain. Current Cargo dependencies require no additional native libraries.
- `flake.lock` pins nixpkgs revision
  `e713fda5ec9fad59317d86214b1ee646a11896ea` from `nixos-unstable`.
- `rust-toolchain.toml` pins Rust `1.100.1` with `clippy` and `rustfmt`.
- `README.md` documents Nix-shell and conventional Cargo/rustup workflows.
- Verified with `nix flake check --no-build --all-systems`,
  `nix develop --command sh -c 'rustup show active-toolchain && git --version && cc --version'`,
  `cargo fmt --check`, `cargo test --locked --offline`, and
  `cargo clippy --all-targets --locked --offline -- -D warnings`. The shell
  smoke check installed and selected the pinned Rust toolchain. No NixOS
  configuration was read for activation or modified.

## Restart / continuation point

Continue application work from the current implementation; do not recreate or
discard the development shell or existing Rust modules. The next substantive
work is the transaction journal and safe phase-boundary revalidation, followed
by candidate lock installation, locked build, activation and verification,
commit/push, and recovery. Build-only must fail closed unless an isolated
snapshot can preserve Git flake semantics. Add fault-injection tests while
implementing; do not run an activation against the host.

The working tree is intentionally not clean. `flake.nix` and `flake.lock` are
staged so Nix can resolve the flake. The application files, `Cargo.lock`,
`rust-toolchain.toml`, README and these notes are not committed; preserve these
changes when continuing.

## Verified upstream behavior

- The installed-version Nix 2.34.9 reference documents `nix flake update
  [inputs…]`, including selective positional input names and
  `--output-lock-file PATH`:
  <https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-flake-update>.
- Nix’s common flake options document `--no-update-lock-file` and
  `--no-write-lock-file`:
  <https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-eval>.
- The NixOS Wiki documents `nixos-rebuild switch --flake PATH#HOST` and its
  build, profile-generation, and activation sequence:
  <https://wiki.nixos.org/wiki/Nixos-rebuild>.
- The local installed Nix reports version 2.34.9. No update, build, or
  activation command has been invoked against the user’s configuration.

## Unverified behavior and limitations

- Alternate lock-file behavior, locked builds, exact built-closure activation,
  and system profile verification still need command-level tests against the
  supported Nix versions. The CLI intentionally does not claim these work yet.
- NixOS VM integration has not been run; no VM test infrastructure is present
  in this initial repository.
- Git upstream parsing currently expects the usual `remote/branch` spelling;
  unusual remote names containing `/` need explicit support or rejection
  before push is implemented.
- The package metadata declares `GPL-3.0-or-later` as selected by the
  maintainer. A corresponding full license text has not yet been added.
- `nix flake check` evaluated both declared Linux dev shells, and `nix develop`
  built the x86_64 shell. The aarch64 shell was evaluated but not built on this
  host.
- Later milestones must add safe lock installation, exact build and activation,
  commit/push, journal recovery, packaging, and integration tests before the
  project is usable.
