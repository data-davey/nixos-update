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

Git-backed flakes include tracked files in their source snapshot. Track new
source files before using the Nix package output; ordinary Cargo commands use
the working tree directly.

## Project status

The implementation includes Git preflight and upstream comparison, candidate
lock generation and graph diffs, isolated candidate builds, and a journaled
update path that activates the exact built closure, verifies system symlinks,
and commits/pushes only `flake.lock`. `--build-only`, `--no-commit`, and
`--no-push` are implemented. `--resume` supports a pending or interrupted push
after the local commit. It verifies the local commit, active closure,
configured remote URL, and remote tip; it retries only the explicit push and
never rebuilds or recommits. Other interrupted phases remain fail-closed and
require manual reconciliation using `IMPLEMENTATION_NOTES.md`.

Mocked workflow tests use temporary repositories, closures, and system-profile
symlinks. They do not change the host NixOS configuration. Alternate-lock
build behavior has been checked against the installed Nix CLI documentation,
but the complete NixOS workflow has not been demonstrated in a disposable VM.
The flake currently provides a development shell; reproducible package output,
CI, and VM integration remain to be added.
