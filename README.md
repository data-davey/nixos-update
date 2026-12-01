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

## Project status

The current implementation includes the CLI contract, Git preflight, candidate
lock generation, and `--check`/`--dry-run`. Build, activation, commit, push,
recovery, packaging, and NixOS VM integration are not implemented yet. No
development command in this README activates or modifies a host NixOS
configuration.
