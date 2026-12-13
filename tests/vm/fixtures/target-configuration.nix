{ cli, marker }:

{ modulesPath, ... }:

{
  imports = [
    ./common-configuration.nix
    (modulesPath + "/testing/test-instrumentation.nix")
    (modulesPath + "/virtualisation/qemu-vm.nix")
  ];

  virtualisation.memorySize = 4096;
  virtualisation.writableStore = true;

  boot.loader.grub.enable = false;

  environment.systemPackages = [
    cli
  ];

  environment.etc."nixos-update-marker".text = marker;
}
