# VM integration testing

The opt-in integration test exercises real NixOS builds, live activation,
multi-host publication, local Git pushes and recovery from interrupted transactions in a disposable
QEMU guest. It also removes the upstream binding, activates unstaged,
staged and partially staged modules with unchanged inputs, checks the live
index and lock, rejects drift on resume and verifies a repeated run creates
no generation. It does not switch the host system.

## Running the test

From the project checkout on x86_64 Linux with Nix and flakes enabled:

```sh
nix build .#nixos-vm-test --no-link -L
```

The guest is configured with 4096 MiB of RAM. Allow additional host memory
and Nix store space for the target build dependencies. The host may need
network access to obtain dependencies; the guest test is designed to run
without external network access. Nix may reuse a previously successful
test result. To repeat an already successful test, run
`nix build .#nixos-vm-test --no-link -L --rebuild`.

The GitHub and Gitea CI workflows expose this test through the opt-in
`run_vm_test` workflow dispatch input. The Gitea VM job requires a runner
labelled `nix`, `x86_64` and `qemu`.

## Foreign-system builder check

On a Linux coordinator with a Nix builder configured for the other architecture,
run the opt-in check using that target system. For an x86_64 coordinator with an
AArch64 builder, use:

```sh
NIXOS_UPDATE_TEST_FOREIGN_SYSTEM=aarch64-linux \
  nix develop --command with-clean-git-env cargo test --locked \
  nix::foreign_builder_test -- --ignored --nocapture
```

The coordinator evaluates a fresh NixOS system from an immutable fixture
revision using the project’s pinned Nixpkgs. The test sets `--max-jobs 0`
for the build, so configure a builder that advertises the target platform
and is reachable by the coordinator’s Nix daemon. Substitutes can supply
dependencies. A per-run marker makes the final system unique.

Physical AArch64 hardware is optional. The passing run at `24f1ac7` used
two x86_64 Linux guests with separate stores. The coordinator delegated
over SSH to the builder, where QEMU user-mode emulation provided
`aarch64-linux`. The test verified the registered closure, its GC root,
the marker and the ELF architecture of Bash. It exercises building a
foreign system. The activation scenarios below run on x86_64.
[Recorded results](../../ENGINEERING_REVIEW.md#verification-scope)

## Architecture

| File | Responsibility |
| --- | --- |
| [nix/vm-test.nix](../../nix/vm-test.nix) | Defines the VM, prepares fixture templates and provisions target build dependencies. |
| [test.py](test.py) | Runs discovery, build-only, activation recovery and publication recovery in the guest. |
| [setup.sh](setup.sh) | Initialises the system profile, local repositories and fault-injection wrapper. |
| [fixtures/common-configuration.nix](fixtures/common-configuration.nix) | Shared user, hostname, tools and system settings. |
| [fixtures/target-configuration.nix](fixtures/target-configuration.nix) | Target VM configuration and generation marker. |
| [fixtures/target-flake.nix](fixtures/target-flake.nix) | Connects the pinned Nixpkgs, CLI and simulated upstream inputs to the target configuration. |
| [fixtures/input-flake.nix](fixtures/input-flake.nix) | Exposes the upstream generation marker. |
| [fixtures/interrupt-git.sh](fixtures/interrupt-git.sh) | Injects process termination at selected journal phases. |

## Design constraints

- **Offline guest builds:** the host evaluates the target configuration
  with a placeholder marker and uses `pkgs.closureInfo` on its system
  derivation path. The resulting closure is included through
  `system.extraDependencies`. This provisions dependencies for the target
  rather than relying on the initial VM's dependencies alone. The actual
  candidate generations are built by the updater in the guest.
- **Pure evaluation:** the target flake declares the CLI as a locked
  non-flake path input and wraps its executable in a derivation. This
  avoids embedding an undeclared store path as a system package.
- **Local Git:** a loopback Git daemon serves the simulated upstream
  input; a separate local bare repository receives the target's commits.
  Fixture files are tracked before generating the target lock.
- **System identity:** setup creates the initial system profile using
  `nix-env --profile ... --set` and checks that it agrees with
  `/run/current-system`. This preserves the updater's normal safety checks.
- **Live switching:** the target imports NixOS test instrumentation and
  QEMU modules, enables a writable store and prevents the backdoor service
  from restarting on configuration changes. These settings preserve the
  test driver's communication and VM infrastructure across activation.
- **No bootloader installation:** GRUB is disabled in the target because
  the test exercises live activation, not installing a bootloader or
  booting a new generation.

These are disposable test settings, not recommendations for production
NixOS installations.

## Test scenarios

| Subtest | Assertions |
| --- | --- |
| Prepare test environment | Initialise the profile and repositories, publish the first upstream change and install the wrapper. |
| Discovery and multi-host build-only preserve the live system | List both committed keys and build both candidate targets. Verify the live lock, index, refs and system links stay intact. |
| Recover from interruption after build | Resume the built transaction, verify activation and push, and check the first updated marker. |
| Publish a second upstream update | Commit and publish a distinct marker for the next transaction. |
| Recover from interruption after activation | Resume without reporting another build or activation; verify the active closure remains unchanged and the second marker is present. |
| Committed configuration and rollback | Interrupt a configuration-only update at `Built`, resume with the existing pushed HEAD, verify the deployed marker and both links, then roll back and reconcile again. |
| Unaffected local output | Documentation and peer-only commits preserve the local generation. An input-only change with the same selected output commits the new lock without switching. |
| Recover publication after its local commit | Interrupt `--publish --all-hosts --push` before clean-revision validation. Resume validates both targets and pushes the existing commit while preserving the coordinator's current system and raw profile link. |
| Activate working configurations | With no upstream, activate unstaged, staged and partially staged modules. Verify drift rejection on resume, staging preservation, lock identity and a final no-op. |

The fixture bind-mounts separate `@` and `@home` subvolumes of a disposable
Btrfs image at the checkout and default XDG state location. Setup checks the
actual device IDs. Interrupted runs inspect the private exchange slot and
verify its contents, mount and removal. The Rust cross-filesystem regressions
also accept `NIXOS_UPDATE_TEST_STATE_PARENT` to require a real second rename
domain. They check that a direct exchange across the fixture boundary returns
`EXDEV`.

The built transaction is interrupted again after the live exchange while its
install intent is still the last durable receipt. The VM checks that the two
inode identities have exchanged names before resuming. The publication case
also runs a second checkout while the first updater holds its host lock, then
retries that checkout after the kill against the occupied active slot.

The Git wrapper checks the active transaction journal for the requested
`built`, `lock_install_started`, `activated`, or `committed` phase and sends SIGKILL to its parent updater
process. The test expects exit status 137 and checks that the remote branch
has not advanced before resuming. The activation cases verify commit ancestry,
matching current-system and system-profile closures, journal retirement and
agreement between the pushed and live lock files. They also check that resume
skips rebuilding. The publication case verifies that resume builds the clean
revision for both selected hosts and keeps the local commit and system links intact.

## Maintenance and limits

Keep the shared configuration and host-side dependency evaluation aligned
with the target flake when changing the fixtures. Missing dependencies can
otherwise cause guest builds to attempt external downloads. Keep the
test instrumentation in every activated target so the driver remains
connected. Do not bypass the updater's system identity checks to make
the fixture pass.

The VM covers the listed recovery boundaries with local bare Git
repositories. Its two host names refer to the same x86_64 configuration.
Service health, reboot success, power loss, SSH/HTTPS Git push and native
AArch64 activation remain outside these scenarios.
