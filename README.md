# nixos-update

`nixos-update` is a Rust CLI for updating a Git-managed NixOS flake. The
application is under development; see [IMPLEMENTATION_NOTES.md](IMPLEMENTATION_NOTES.md)
for the implemented stages and known limitations.

## Development environment

The repository supports both ordinary Cargo development with rustup and a
reproducible Nix development shell. `rust-toolchain.toml` pins Rust 1.100.1 and
selects the `clippy` and `rustfmt` components. The Nix flake lock pins the
nixpkgs revision used by the shell.

### Nix

With Nix flakes enabled, enter the default shell from the repository root:

```sh
nix develop
```

The shell provides rustup, Git, and the Nix compiler/linker toolchain. Rustup
reads the repository toolchain file and installs the pinned Rust components if
they are not already present. The current Rust dependencies are Rust-only and
need no additional system development libraries; the compiler toolchain
provides the native linker and C runtime needed for compilation.

### Cargo and rustup

Install rustup, then run these commands from the repository root. Rustup uses
`rust-toolchain.toml` automatically:

```sh
cargo test --locked
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
```

To use a different local compiler without changing the project pin, install
that toolchain and invoke it explicitly with `cargo +<version>`.

### Build the application with Nix

The flake exports the CLI as its default package and app:

```sh
nix build .#
nix run .# -- --help
```

From an x86_64 Linux builder, cross-compile the CLI for aarch64 with:

```sh
nix build --no-link .#packages.x86_64-linux.aarch64-cross
```

This produces an aarch64 binary but does not run the aarch64 test executable.
Run the regular Rust and Nix package tests on the native x86_64 package; build
`.#packages.aarch64-linux.default` on a native or configured remote aarch64
builder to test that native derivation.

Git-backed flakes include tracked files in their source snapshot. Track new
source files before using the Nix package output; ordinary Cargo commands use
the working tree directly.

The end-to-end NixOS integration test is opt-in and runs in a disposable QEMU
machine. It updates a temporary flake from a local Git input, activates the
result, and checks the system links and pushed lock file:

```sh
nix build --no-link .#nixos-vm-test
```

The VM test needs QEMU and virtualization support; it does not read, activate,
or modify the machine's `/etc/nixos` configuration.

CI workflows are provided for both hosting targets:

- `.gitea/workflows/ci.yaml` runs under Gitea Actions. It requires Actions to be
  enabled on the Gitea instance/repository and a registered Gitea Runner with a
  `nix` host label, Nix flakes enabled, rustup, and Git available. Host jobs run
  without container isolation, so the runner host must be trusted for this
  repository. Its optional manual QEMU test needs resources to run the
  disposable VM. This path does not use GitHub-hosted runners or their minutes.
- `.github/workflows/ci.yml` runs under GitHub Actions with GitHub-hosted Ubuntu
  runners. It runs the same checks and offers the same optional manual QEMU
  test. GitHub Actions setup is only needed after moving the repository to
  GitHub; account usage limits and charges depend on GitHub's current plan and
  usage.

Neither workflow has yet been run on its hosting service.

## Project status

The implementation includes Git preflight and upstream comparison, candidate
lock generation and graph diffs, isolated candidate builds, and a journaled
update path that activates the exact built closure, verifies system symlinks,
and commits/pushes only `flake.lock`. `--build-only`, `--no-commit`, and
`--no-push` are implemented. `--resume` reconciles a built or already
activated closure, safely restores the original lock after verified
pre-activation interruptions, recognizes a commit written before its journal
update, and retries a pending push after checking the local commit, active
closure, configured remote URL, and remote tip. It does not rebuild or recommit
a commit already observed in Git. Ambiguous activation outcomes and a commit
phase where no commit can be observed remain fail-closed; consult
`IMPLEMENTATION_NOTES.md` for recovery limits.

The package build and its Rust tests pass under Nix, and the opt-in VM test has
passed against a disposable NixOS guest. The maintainer's own NixOS
configuration has not been tested. The Gitea Actions and GitHub Actions
workflows are configured but have not yet run remotely. The Gitea workflow
requires the runner described above. Some interrupted transaction phases
remain fail-closed for manual recovery; see `IMPLEMENTATION_NOTES.md`.

## License

This project is licensed under the GNU General Public License, version 3 or
later. See [COPYING](COPYING) for the full license text.
