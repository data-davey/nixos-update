# Development

[Back to README](../README.md)

## Development environment

From the project source checkout, enter the shell pinned by `flake.lock`.
It provides Git, Rustup, a C toolchain, and the test wrapper. Rustup uses
`rust-toolchain.toml`, and `--locked` uses the dependency versions in
`Cargo.lock`.

```sh
nix develop
cargo build --locked
cargo run --locked -- --help
```

## Alternative installation methods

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

## Testing and CI

[GitHub Actions](../.github/workflows/ci.yml) and [Gitea
Actions](../.gitea/workflows/ci.yaml) define the same validation checks for
pushes and pull requests. GitHub uses an Ubuntu runner and the Gitea
workflow targets a native AArch64 runner. On a mirror, execution also
requires Actions to be enabled and the relevant mirror event to be delivered.
The commands below run the same checks locally.

```sh
nix develop --command cargo fmt --check
nix develop --command with-clean-git-env cargo test --locked
nix develop --command with-clean-git-env cargo +1.85.0 test --locked
nix develop --command cargo clippy --all-targets --locked -- -D warnings
nix eval --raw .#packages.x86_64-linux.nixos-vm-test.drvPath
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
[VM and builder test instructions](../tests/vm/README.md)

## Contributing

Describe the workflow or failure your change addresses and include
reproduction steps for bug reports. Run formatting, the locked tests,
and Clippy from the development shell. For changes to lock handling,
activation, or recovery, include a regression test for the affected
failure boundary and use the disposable VM for switches. Keep the README, supporting guides
and CLI help aligned with changes to options or supported behaviour.

The foreign-builder check and historical VM results are described in the [VM integration guide](../tests/vm/README.md).
