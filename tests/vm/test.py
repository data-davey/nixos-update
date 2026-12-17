def setup_environment():
    machine.succeed(
        "bash /etc/nixos-update-test/setup.sh"
    )


def test_build_only():
    machine.succeed(r"""
        set -eux

        LOCK_BEFORE=$(sha256sum /home/updater/target/flake.lock)
        INDEX_BEFORE=$(sha256sum /home/updater/target/.git/index)
        REFS_BEFORE=$(su - updater -c 'git -C /home/updater/target show-ref')
        SYSTEM_BEFORE=$(readlink /run/current-system)
        PROFILE_BEFORE=$(readlink /nix/var/nix/profiles/system)

        HOSTS=$(su - updater -c 'nixos-update --flake /home/updater/target --list-hosts')
        test "$HOSTS" = "$(printf 'vm\nvm.peer\n')"
        su - updater -c \
          'nixos-update --flake /home/updater/target --build-only --all-hosts --input test-input' \
          | grep -Fx 'Build-only: verified vm, vm.peer.'

        test "$LOCK_BEFORE" = "$(sha256sum /home/updater/target/flake.lock)"
        test "$INDEX_BEFORE" = "$(sha256sum /home/updater/target/.git/index)"
        test "$REFS_BEFORE" = "$(su - updater -c 'git -C /home/updater/target show-ref')"
        test "$SYSTEM_BEFORE" = "$(readlink /run/current-system)"
        test "$PROFILE_BEFORE" = "$(readlink /nix/var/nix/profiles/system)"
    """)


def publish_second_update():
    machine.succeed(r"""
        set -eux

        su - updater -c \
          "printf 'resumed generation marker\n' > /home/updater/input-work/marker"

        su - updater -c \
          "git -C /home/updater/input-work commit -qam 'second input update'"

        su - updater -c \
          'git -C /home/updater/input-work push -q origin main'
    """)


def test_recovery(phase):
    assert phase in ("built", "activated")

    machine.succeed(
        "phase=" + phase + "\n" + r"""
        set -eux

        BASE_COMMIT=$(su - updater -c \
          "git -C /home/updater/target rev-parse HEAD")

        # Interrupt the updater at the requested phase.
        if su - updater -c "exec env PATH=/home/updater/interrupt-bin:\$PATH NIXOS_UPDATE_VM_INTERRUPT_PHASE=$phase nixos-update --flake /home/updater/target --host vm --push"; then
          echo "expected the disposable updater to be interrupted at $phase" >&2
          exit 1
        else
          test "$?" -eq 137
        fi

        # Verify the interrupted transaction.
        grep -F "\"phase\": \"$phase\"" \
          /home/updater/.local/state/nixos-update/active/transaction.json

        test "$BASE_COMMIT" = "$(su - updater -c \
          "git --git-dir=/home/updater/target.git rev-parse refs/heads/main")"

        CURRENT_BEFORE_RESUME=$(readlink -f /run/current-system)

        # Resume the interrupted transaction.
        su - updater -c \
          'nixos-update --resume --flake /home/updater/target' \
          > "/tmp/resumed-$phase"

        grep -F 'pushed to' "/tmp/resumed-$phase"

        # Recovery must not repeat the build.
        if grep -F 'Build:' "/tmp/resumed-$phase"; then
          exit 1
        fi

        # Verify activation behaviour.
        if [ "$phase" = built ]; then
          grep -F 'Activation: verified' "/tmp/resumed-$phase"

          test "$(cat /etc/nixos-update-marker)" = \
            'new generation marker'
        else
          if grep -F 'Activation: verified' "/tmp/resumed-$phase"; then
            exit 1
          fi

          test "$(readlink -f /run/current-system)" = \
            "$CURRENT_BEFORE_RESUME"

          test "$(cat /etc/nixos-update-marker)" = \
            'resumed generation marker'
        fi

        # Verify the active system and system profile agree.
        test "$(readlink -f /run/current-system)" = \
          "$(readlink -f /nix/var/nix/profiles/system)"

        # Verify the Git commit.
        test "$BASE_COMMIT" = "$(su - updater -c \
          "git -C /home/updater/target rev-parse HEAD^")"

        # Verify transaction cleanup.
        test ! -e /home/updater/.local/state/nixos-update/active

        # Verify the pushed lock file matches the live lock file.
        su - updater -c \
          "git --git-dir=/home/updater/target.git show main:flake.lock" \
          > /tmp/pushed.lock

        cmp /home/updater/target/flake.lock /tmp/pushed.lock
    """
    )


def test_no_changes():
    machine.succeed(r"""
        set -eux

        su - updater -c \
          'nixos-update --flake /home/updater/target --host vm' \
          | grep -Fx 'Inputs: no changes'
    """)


# Start the virtual machine.
start_all()
machine.wait_for_unit("multi-user.target")

# Prepare the test environment.
with subtest("Prepare test environment"):
    setup_environment()

# Execute the integration test scenarios.
with subtest("Discovery and multi-host build-only preserve the live system"):
    test_build_only()

with subtest("Recover from interruption after build"):
    test_recovery("built")

with subtest("Publish a second upstream update"):
    publish_second_update()

with subtest("Recover from interruption after activation"):
    test_recovery("activated")

with subtest("No pending updates"):
    test_no_changes()
