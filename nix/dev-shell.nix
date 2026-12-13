{ pkgs }:

let
  clearGitTestEnvironment = import ./clean-git-env.nix;
in
pkgs.mkShell {
  packages = with pkgs; [
    git
    rustup
    stdenv.cc

    (writeShellScriptBin "with-clean-git-env" ''
      ${clearGitTestEnvironment}
      exec "$@"
    '')
  ];
}
