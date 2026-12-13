{ pkgs, ... }:

{
  system.stateVersion = "24.11";

  networking.hostName = "vm";

  services.openssh.enable = true;

  systemd.services.backdoor.restartIfChanged = false;

  nix.settings.experimental-features = [
    "nix-command"
    "flakes"
  ];

  security.sudo.wheelNeedsPassword = false;

  users.users.updater = {
    isNormalUser = true;
    extraGroups = [ "wheel" ];
    initialPassword = "integration-test";
  };

  environment.systemPackages = [
    pkgs.git
    pkgs.nix
  ];
}
