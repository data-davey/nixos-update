set -eux

# Initialise the system profile for the disposable test VM.
nix-env --profile /nix/var/nix/profiles/system \
  --set "$(readlink -f /run/current-system)"

# Verify that the running system and system profile agree.
test "$(readlink -f /run/current-system)" = \
  "$(readlink -f /nix/var/nix/profiles/system)"


# Put the checkout and private state on distinct subvolumes of one real
# Btrfs filesystem. Keep the state mount at its ordinary XDG default.
truncate -s 256M /var/tmp/nixos-update-btrfs.img
mkfs.btrfs -q /var/tmp/nixos-update-btrfs.img
install -d /mnt/nixos-update-storage
mount -o loop /var/tmp/nixos-update-btrfs.img /mnt/nixos-update-storage
btrfs subvolume create /mnt/nixos-update-storage/@
btrfs subvolume create /mnt/nixos-update-storage/@home
install -d -o updater -g users /home/updater/.local/state /home/updater/target
mount --bind /mnt/nixos-update-storage/@ /home/updater/target
mount --bind /mnt/nixos-update-storage/@home /home/updater/.local/state
chown updater:users /home/updater/.local/state
test "$(stat -c %d /home/updater/target)" != "$(stat -c %d /home/updater/.local/state)"

# Create the working directories as root during fixture preparation.
install -d -o root -g root \
  /home/updater/input-work \
  /home/updater/target

# Configure Git for fixture creation.
git config --global user.name Integration
git config --global user.email integration@example.invalid

# Create the simulated upstream dependency.
git init --bare -q /home/updater/input.git
git -C /home/updater/input-work init -q -b main

cp @inputFlake@ /home/updater/input-work/flake.nix

printf 'old generation marker\n' \
  > /home/updater/input-work/marker

git -C /home/updater/input-work add flake.nix marker
git -C /home/updater/input-work commit -qm initial
git -C /home/updater/input-work remote add origin /home/updater/input.git
git -C /home/updater/input-work push -qu origin main

# Create the simulated NixOS configuration repository.
git init --bare -q /home/updater/target.git
git -C /home/updater/target init -q -b main

cp @targetFlake@ /home/updater/target/flake.nix

cp @commonConfiguration@ \
  /home/updater/target/common-configuration.nix

cp @targetConfiguration@ \
  /home/updater/target/target-configuration.nix

# Set repository ownership.
chown -R updater:users \
  /home/updater/input.git \
  /home/updater/input-work \
  /home/updater/target \
  /home/updater/target.git

# Start the local Git server.
systemd-run \
  --unit=nixos-update-fixture-input \
  --property=User=updater \
  @gitPath@ daemon \
  --reuseaddr \
  --base-path=/home/updater \
  --export-all \
  --listen=127.0.0.1 \
  /home/updater/input.git

# Configure Git for the updater user.
su - updater -c 'git config --global user.name Integration'
su - updater -c 'git config --global user.email integration@example.invalid'

# Wait for the local Git server.
timeout 10 sh -c \
  'until git ls-remote git://127.0.0.1/input.git >/dev/null 2>&1; do sleep 0.1; done'

# Track the configuration before generating its lock file.
su - updater -c \
  'git -C /home/updater/target add flake.nix common-configuration.nix target-configuration.nix'

# Generate the lock file.
su - updater -c 'nix flake lock /home/updater/target'

# Track the generated lock file.
su - updater -c \
  'git -C /home/updater/target add flake.lock'

su - updater -c \
  'git -C /home/updater/target commit -qm initial'

su - updater -c \
  'git -C /home/updater/target remote add origin /home/updater/target.git'

su - updater -c \
  'git -C /home/updater/target push -qu -u origin main'

# Publish an upstream dependency change.
su - updater -c \
  "printf 'new generation marker\n' > /home/updater/input-work/marker"

su - updater -c \
  'git -C /home/updater/input-work commit -qam update'

su - updater -c \
  'git -C /home/updater/input-work push -q origin main'

# Record the installed tool versions.
su - updater -c \
  'nix --version; git --version; readlink -f /run/current-system/sw/bin/nixos-rebuild'

# Install the fault-injection Git wrapper.
install -d -o updater -g users /home/updater/interrupt-bin

install -m 755 \
  @interruptGit@ \
  /home/updater/interrupt-bin/git
