{
  description = "Development environment for nixos-update";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      clearGitTestEnvironment = ''
        # The CLI rejects Git overrides. Keep checkout settings out of test fixtures.
        for gitVariable in "''${!GIT_@}"; do
          unset "$gitVariable"
        done
      '';
      mkCli = pkgs: doCheck: pkgs.rustPlatform.buildRustPackage {
        pname = "nixos-update";
        version = "0.1.0";
        src = self;
        cargoLock.lockFile = ./Cargo.lock;
        doCheck = doCheck;
        nativeCheckInputs = [ pkgs.git ];
        preCheck = clearGitTestEnvironment + ''
          # The fixtures compare canonical paths for closures and bare remotes.
          TMPDIR="$(realpath -- "$TMPDIR")"
          export TMPDIR
        '';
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
                  inputs.test-input.url = "git+git://127.0.0.1/input.git?ref=main";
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
                systemd-run --unit=nixos-update-fixture-input --property=User=updater \
                  ${pkgs.git}/bin/git daemon --reuseaddr --base-path=/home/updater --export-all --listen=127.0.0.1 /home/updater/input.git
                su - updater -c 'git config --global user.name Integration'
                su - updater -c 'git config --global user.email integration@example.invalid'
                timeout 10 sh -c 'until git ls-remote git://127.0.0.1/input.git >/dev/null 2>&1; do sleep 0.1; done'
                su - updater -c 'nix flake lock /home/updater/target'
                su - updater -c "git -C /home/updater/target add flake.nix flake.lock"
                su - updater -c "git -C /home/updater/target commit -qm initial"
                su - updater -c "git -C /home/updater/target remote add origin /home/updater/target.git"
                su - updater -c "git -C /home/updater/target push -qu -u origin main"

                su - updater -c "printf 'new generation marker\n' > /home/updater/input-work/marker"
                su - updater -c "git -C /home/updater/input-work commit -qam update"
                su - updater -c "git -C /home/updater/input-work push -q origin main"
                su - updater -c 'nix --version; git --version; readlink -f /run/current-system/sw/bin/nixos-rebuild'
                LOCK_BEFORE=$(sha256sum /home/updater/target/flake.lock)
                SYSTEM_BEFORE=$(readlink /run/current-system)
                su - updater -c 'nixos-update --flake /home/updater/target --host vm --build-only --input test-input'
                test "$LOCK_BEFORE" = "$(sha256sum /home/updater/target/flake.lock)"
                test "$SYSTEM_BEFORE" = "$(readlink /run/current-system)"
                install -d -o updater -g users /home/updater/interrupt-bin
                cat > /home/updater/interrupt-bin/git <<'INTERRUPT_GIT'
                #!${pkgs.runtimeShell}
                journal="$HOME/.local/state/nixos-update/active/transaction.json"
                if [ -n "$NIXOS_UPDATE_VM_INTERRUPT_PHASE" ] &&
                   grep -Fq "\"phase\": \"$NIXOS_UPDATE_VM_INTERRUPT_PHASE\"" "$journal" 2>/dev/null; then
                  kill -KILL "$PPID"
                  exit 0
                fi
                exec ${pkgs.git}/bin/git "$@"
                INTERRUPT_GIT
                chmod 755 /home/updater/interrupt-bin/git

                for phase in built activated; do
                  if [ "$phase" = activated ]; then
                    su - updater -c "printf 'resumed generation marker\n' > /home/updater/input-work/marker"
                    su - updater -c "git -C /home/updater/input-work commit -qam 'second input update'"
                    su - updater -c "git -C /home/updater/input-work push -q origin main"
                  fi
                  BASE_COMMIT=$(su - updater -c "git -C /home/updater/target rev-parse HEAD")
                  if su - updater -c "exec env PATH=/home/updater/interrupt-bin:\$PATH NIXOS_UPDATE_VM_INTERRUPT_PHASE=$phase nixos-update --flake /home/updater/target --host vm --push"; then
                    echo "expected the disposable updater to be interrupted at $phase" >&2
                    exit 1
                  else
                    test "$?" -eq 137
                  fi
                  grep -F "\"phase\": \"$phase\"" /home/updater/.local/state/nixos-update/active/transaction.json
                  test "$BASE_COMMIT" = "$(su - updater -c "git --git-dir=/home/updater/target.git rev-parse refs/heads/main")"
                  CURRENT_BEFORE_RESUME=$(readlink -f /run/current-system)

                  su - updater -c 'nixos-update --resume --flake /home/updater/target' > "/tmp/resumed-$phase"
                  grep -F 'verified push' "/tmp/resumed-$phase"
                  if grep -F 'Build:' "/tmp/resumed-$phase"; then exit 1; fi
                  if [ "$phase" = built ]; then
                    grep -F 'Activation: verified' "/tmp/resumed-$phase"
                    test "$(cat /etc/nixos-update-marker)" = 'new generation marker'
                  else
                    if grep -F 'Activation: verified' "/tmp/resumed-$phase"; then exit 1; fi
                    test "$(readlink -f /run/current-system)" = "$CURRENT_BEFORE_RESUME"
                    test "$(cat /etc/nixos-update-marker)" = 'resumed generation marker'
                  fi
                  test "$(readlink -f /run/current-system)" = "$(readlink -f /nix/var/nix/profiles/system)"
                  test "$BASE_COMMIT" = "$(su - updater -c "git -C /home/updater/target rev-parse HEAD^")"
                  test ! -e /home/updater/.local/state/nixos-update/active
                  su - updater -c "git --git-dir=/home/updater/target.git show main:flake.lock" > /tmp/pushed.lock
                  cmp /home/updater/target/flake.lock /tmp/pushed.lock
                done
                su - updater -c 'nixos-update --flake /home/updater/target --host vm' | grep -Fx 'Inputs: no changes'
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
              (writeShellScriptBin "with-clean-git-env" ''
                ${clearGitTestEnvironment}
                exec "$@"
              '')
            ];
          };
        });
    };
}
