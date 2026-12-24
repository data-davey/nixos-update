{
  description = "Development environment for nixos-update";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];

      forAllSystems = nixpkgs.lib.genAttrs systems;

      # Shared package definition
      mkCli = pkgs: doCheck: import ./nix/package.nix {
        inherit pkgs doCheck;
        src = self;
      };

      # Native packages
      nativePackages = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          cli = mkCli pkgs true;
        in {
          default = cli;
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          nixos-vm-test = import ./nix/vm-test.nix {
            inherit pkgs cli;
          };
          nixos-ui-vm = (import ./nix/vm-test.nix {
            inherit pkgs cli;
            interactive = true;
          }).driverInteractive;
        });

      # Cross-compilation from x86_64 to aarch64
      crossPkgs = import nixpkgs {
        localSystem = "x86_64-linux";
        crossSystem = "aarch64-linux";
      };

    in {
      # Buildable packages
      packages = nativePackages // {
        x86_64-linux = nativePackages.x86_64-linux // {
          aarch64-cross = mkCli crossPkgs false;
        };
      };

      # Application entry points
      apps = forAllSystems (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.default}/bin/nixos-update";
          meta.description = "Safely update a Git-managed NixOS flake";
        };
      });

      # Automated package checks
      checks = forAllSystems (system: {
        package = self.packages.${system}.default;
      });

      # Development environments
      devShells = forAllSystems (system: {
        default = import ./nix/dev-shell.nix {
          pkgs = import nixpkgs { inherit system; };
        };
      });
    };
}
