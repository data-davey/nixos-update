{ pkgs, cli, interactive ? false }:

let
  commonConfiguration =
    ../tests/vm/fixtures/common-configuration.nix;

  targetConfiguration =
    ../tests/vm/fixtures/target-configuration.nix;

  targetFlake = pkgs.replaceVars ../tests/vm/fixtures/target-flake.nix {
    nixpkgsPath = "${pkgs.path}";
    cliPath = "${cli}";
  };

  targetSystem = import (pkgs.path + "/nixos") {
    system = "x86_64-linux";

    configuration = import targetConfiguration {
      inherit cli;
      marker = "dependency provisioning\n";
    };
  };

  targetBuildClosure = pkgs.closureInfo {
    rootPaths = [
      targetSystem.config.system.build.toplevel.drvPath
    ];
  };

  interruptGit = pkgs.replaceVars ../tests/vm/fixtures/interrupt-git.sh {
    runtimeShell = pkgs.runtimeShell;
    gitPath = "${pkgs.git}/bin/git";
  };

  setupScript = pkgs.replaceVars ../tests/vm/setup.sh {
    inputFlake = "${../tests/vm/fixtures/input-flake.nix}";
    targetFlake = "${targetFlake}";
    commonConfiguration = "${commonConfiguration}";
    targetConfiguration = "${targetConfiguration}";
    interruptGit = "${interruptGit}";
    gitPath = "${pkgs.git}/bin/git";
  };

in
pkgs.testers.runNixOSTest {
  name = "nixos-update-integration";

  nodes.machine = { pkgs, ... }: {
    imports = [
      commonConfiguration
    ];

    virtualisation.memorySize = 4096;
    boot.supportedFilesystems = [ "btrfs" ];

    system.extraDependencies = [
      targetBuildClosure
    ];

    environment.systemPackages = [
      pkgs.btrfs-progs
      cli
    ];

    environment.etc."nixos-update-test/setup.sh".source =
      setupScript;
  };

  testScript = if interactive then ''
    start_all()
    machine.wait_for_unit("multi-user.target")
    machine.succeed("bash /etc/nixos-update-test/setup.sh")
  '' else builtins.readFile ../tests/vm/test.py;
}
