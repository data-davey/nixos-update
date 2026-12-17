{
  description = "temporary NixOS update integration target";

  inputs = {
    nixpkgs.url = "path:@nixpkgsPath@";

    test-input.url = "git+git://127.0.0.1/input.git?ref=main";

    cli = {
      url = "path:@cliPath@";
      flake = false;
    };
  };

  outputs = { self, nixpkgs, test-input, cli, ... }:
    let
      system = "x86_64-linux";

      pkgs = import nixpkgs {
        inherit system;
      };

      cliPackage = pkgs.runCommand "nixos-update" {} ''
        mkdir -p "$out/bin"
        ln -s ${cli}/bin/nixos-update "$out/bin/nixos-update"
      '';

    in {
      nixosConfigurations.vm = nixpkgs.lib.nixosSystem {
        inherit system;

        modules = [
          (import ./target-configuration.nix {
            cli = cliPackage;
            marker = test-input.marker;
          })
        ];
      };
      nixosConfigurations."vm.peer" = self.nixosConfigurations.vm;
    };
}
