{
  description = "Development environment for nixos-update";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      mkCli = pkgs: doCheck: pkgs.rustPlatform.buildRustPackage {
        pname = "nixos-update";
        version = "0.1.0";
        src = self;
        cargoLock.lockFile = ./Cargo.lock;
        doCheck = doCheck;
        nativeCheckInputs = [ pkgs.git ];
        meta = {
          description = "Safely update a Git-managed NixOS flake";
          mainProgram = "nixos-update";
          license = pkgs.lib.licenses.gpl3Plus;
          platforms = systems;
        };
      };
      nativePackages = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          cli = mkCli pkgs true;
          vmTest = pkgs.testers.runNixOSTest {
            name = "nixos-update-integration";
            nodes.machine = { pkgs, ... }: {
              system.stateVersion = "24.11";
              networking.hostName = "vm";
              services.openssh.enable = true;
              nix.settings.experimental-features = [ "nix-command" "flakes" ];
              nix.settings.trusted-users = [ "root" "updater" ];
              security.sudo.wheelNeedsPassword = false;
              users.users.updater = {
                isNormalUser = true;
                extraGroups = [ "wheel" ];
                initialPassword = "integration-test";
              };
              environment.systemPackages = [ cli pkgs.git pkgs.nix ];
            };
            testScript = ''
              start_all()
              machine.wait_for_unit("multi-user.target")
              machine.succeed(r"""
                set -eux
                install -d -o updater -g users /home/updater/input-work /home/updater/target
                git config --global user.name Integration
                git config --global user.email integration@example.invalid
                git init --bare -q /home/updater/input.git
                git -C /home/updater/input-work init -q -b main
                cat > /home/updater/input-work/flake.nix <<'INPUT_FLAKE'
                {
                  description = "test input";
                  outputs = { self }: { marker = builtins.readFile ./marker; };
                }
                INPUT_FLAKE
                printf 'old generation marker\n' > /home/updater/input-work/marker
                git -C /home/updater/input-work add flake.nix marker
                git -C /home/updater/input-work commit -qm initial
                git -C /home/updater/input-work remote add origin /home/updater/input.git
                git -C /home/updater/input-work push -qu origin main

                git init --bare -q /home/updater/target.git
                git -C /home/updater/target init -q -b main
                cat > /home/updater/target/flake.nix <<'TARGET_FLAKE'
                {
                  description = "temporary NixOS update integration target";
                  inputs.nixpkgs.url = "path:${pkgs.path}";
                  inputs.test-input.url = "git+file:///home/updater/input.git?ref=main";
                  outputs = { nixpkgs, test-input, ... }: {
                    nixosConfigurations.vm = nixpkgs.lib.nixosSystem {
                      system = "x86_64-linux";
                      modules = [ ({ pkgs, ... }: {
                        system.stateVersion = "24.11";
                        networking.hostName = "vm";
                        boot.loader.grub.enable = false;
                        fileSystems."/" = { device = "/dev/vda"; fsType = "ext4"; };
                        services.openssh.enable = true;
                        nix.settings.experimental-features = [ "nix-command" "flakes" ];
                        nix.settings.trusted-users = [ "root" "updater" ];
                        security.sudo.wheelNeedsPassword = false;
                        users.users.updater = {
                          isNormalUser = true;
                          extraGroups = [ "wheel" ];
                          initialPassword = "integration-test";
                        };
                        environment.systemPackages = [ ${cli} pkgs.git pkgs.nix ];
                        environment.etc."nixos-update-marker".text = test-input.marker;
                      }) ];
                    };
                  };
                }
                TARGET_FLAKE
                chown -R updater:users /home/updater/input.git /home/updater/input-work /home/updater/target /home/updater/target.git
                su - updater -c 'git config --global user.name Integration'
                su - updater -c 'git config --global user.email integration@example.invalid'
                su - updater -c 'nix flake lock /home/updater/target'
                git -C /home/updater/target add flake.nix flake.lock
                git -C /home/updater/target commit -qm initial
                git -C /home/updater/target remote add origin /home/updater/target.git
                git -C /home/updater/target push -qu -u origin main

                printf 'new generation marker\n' > /home/updater/input-work/marker
                git -C /home/updater/input-work commit -qam update
                git -C /home/updater/input-work push -q origin main
                su - updater -c 'nixos-update --flake /home/updater/target --host vm'
                test "$(cat /etc/nixos-update-marker)" = 'new generation marker'
                test "$(readlink -f /run/current-system)" = "$(readlink -f /nix/var/nix/profiles/system)"
                git --git-dir=/home/updater/target.git show main:flake.lock > /tmp/pushed.lock
                cmp /home/updater/target/flake.lock /tmp/pushed.lock
              """)
            '';
          };
        in {
          default = cli;
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          nixos-vm-test = vmTest;
        });
      crossPkgs = import nixpkgs {
        localSystem = "x86_64-linux";
        crossSystem = "aarch64-linux";
      };
    in {
      packages = nativePackages // {
        x86_64-linux = nativePackages.x86_64-linux // {
          aarch64-cross = mkCli crossPkgs false;
        };
      };

      apps = forAllSystems (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.default}/bin/nixos-update";
          meta.description = "Safely update a Git-managed NixOS flake";
        };
      });

      checks = forAllSystems (system: {
        package = self.packages.${system}.default;
      });

      devShells = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
        in {
          default = pkgs.mkShell {
            packages = with pkgs; [
              git
              rustup
              stdenv.cc
            ];
          };
        });
    };
}
