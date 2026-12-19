{ pkgs, src, doCheck }:

let
  clearGitTestEnvironment = import ./clean-git-env.nix;
in
pkgs.rustPlatform.buildRustPackage {
  pname = "nixos-update";
  version = (builtins.fromTOML (builtins.readFile ../Cargo.toml)).package.version;

  inherit src doCheck;

  cargoLock.lockFile = ../Cargo.lock;

  nativeCheckInputs = [
    pkgs.git
  ];

  preCheck = clearGitTestEnvironment + ''
    # The fixtures compare canonical paths for closures and bare remotes.
    TMPDIR="$(realpath -- "$TMPDIR")"
    export TMPDIR
  '';

  meta = {
    description = "Safely update a Git-managed NixOS flake";
    mainProgram = "nixos-update";
    license = pkgs.lib.licenses.gpl3Plus;
    platforms = [ "x86_64-linux" "aarch64-linux" ];
  };
}
