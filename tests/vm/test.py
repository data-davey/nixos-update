from shlex import quote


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
        su - updater -c 'nixos-update --verbose --flake /home/updater/target --list-hosts' 2>&1 \
          | grep -F 'Discover configurations completed'
        test "$HOSTS" = "$(printf 'vm\nvm.peer\n')"
        su - updater -c \
          'nixos-update --verbose --flake /home/updater/target --build-only --all-hosts --input test-input' \
          2>/tmp/build-progress | grep -Fx 'Build-only: verified vm, vm.peer.'
        grep -F '[2/2] Build candidate system vm.peer completed' /tmp/build-progress
        grep -E 'Validated vm.peer: .+ \| NixOS [0-9]+.*configured kernel [0-9]+' /tmp/build-progress

        test "$LOCK_BEFORE" = "$(sha256sum /home/updater/target/flake.lock)"
        test "$INDEX_BEFORE" = "$(sha256sum /home/updater/target/.git/index)"
        test "$REFS_BEFORE" = "$(su - updater -c 'git -C /home/updater/target show-ref')"
        test "$SYSTEM_BEFORE" = "$(readlink /run/current-system)"
        test "$PROFILE_BEFORE" = "$(readlink /nix/var/nix/profiles/system)"
    """)


def advance_input(marker):
    machine.succeed("marker=" + quote(marker) + "\n" + r"""
        set -eux

        printf '%s\n' "$marker" | runuser -u updater -- tee /home/updater/input-work/marker >/dev/null

        runuser -u updater -- git -C /home/updater/input-work commit -qam "$marker"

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

        # Both the transaction and the candidate have durable receipts.
        journal=/home/updater/.local/state/nixos-update/active/transaction.json
        grep -F '"schema_version": 7' "$journal"
        stage=$(find /home/updater/target/.git -maxdepth 1 -name 'nixos-update-*')
        test "$(stat -c %a "$stage")" = 700
        test "$(stat -c %d "$stage/displaced.lock")" = "$(stat -c %d /home/updater/target/flake.lock)"
        if [ "$phase" = built ]; then
          cmp "$stage/displaced.lock" /home/updater/.local/state/nixos-update/active/candidate.lock
        else
          cmp "$stage/displaced.lock" /home/updater/.local/state/nixos-update/active/original.lock
        fi

        # Verify the interrupted transaction.
        grep -F "\"phase\": \"$phase\"" \
          /home/updater/.local/state/nixos-update/active/transaction.json

        test "$BASE_COMMIT" = "$(su - updater -c \
          "git --git-dir=/home/updater/target.git rev-parse refs/heads/main")"

        CURRENT_BEFORE_RESUME=$(readlink -f /run/current-system)

        # Interrupt the built transaction again after the exchange, before
        # LockInstalled. Both inode identities must have traded names.
        if [ "$phase" = built ]; then
          original_id=$(stat -c '%d:%i' /home/updater/target/flake.lock)
          candidate_id=$(stat -c '%d:%i' "$stage/displaced.lock")
          if su - updater -c 'exec env PATH=/home/updater/interrupt-bin:$PATH NIXOS_UPDATE_VM_INTERRUPT_PHASE=lock_install_started nixos-update --resume --flake /home/updater/target'; then
            exit 1
          else
            test "$?" -eq 137
          fi
          grep -F '"phase": "lock_install_started"' "$journal"
          test "$(stat -c '%d:%i' "$stage/displaced.lock")" = "$original_id"
          test "$(stat -c '%d:%i' /home/updater/target/flake.lock)" = "$candidate_id"
        fi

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
        retired=/home/updater/.local/state/nixos-update/retired-${stage##*/nixos-update-}
        cmp "$retired/original.lock" "$retired/displaced.lock"
        test ! -e "$stage"
        test ! -e /home/updater/.local/state/nixos-update/active

        # Verify the pushed lock file matches the live lock file.
        su - updater -c \
          "git --git-dir=/home/updater/target.git show main:flake.lock" \
          > /tmp/pushed.lock

        cmp /home/updater/target/flake.lock /tmp/pushed.lock
    """
    )


def test_configuration_reconciliation():
    machine.succeed(r"""
        set -eu
        cd /home/updater/target
        git_target() { runuser -u updater -- git "$@"; }
        update() { su - updater -c 'nixos-update --flake /home/updater/target --host vm --push'; }
        profile=/nix/var/nix/profiles/system
        journal=/home/updater/.local/state/nixos-update/active/transaction.json
        previous=$(readlink -f /run/current-system)
        generation=$(readlink "$profile")
        lock=$(stat -c '%d:%i' flake.lock)
        before=$(sha256sum flake.lock)

        # A documentation commit and a peer-only configuration change.
        runuser -u updater -- touch README
        git_target add README
        git_target commit -qm documentation
        git_target push
        update | grep -F 'already deployed'
        test "$(readlink "$profile")" = "$generation"
        runuser -u updater -- sed -i 's/= self.nixosConfigurations.vm;/= self.nixosConfigurations.vm.extendModules { modules = [{ environment.etc.peer.text = "peer"; }]; };/' flake.nix
        git_target commit -qam peer
        git_target push
        update | grep -F 'already deployed'
        test "$(readlink "$profile")" = "$generation"

        # Only the committed module changes. Interrupt after the rooted build.
        runuser -u updater -- sed -i 's/\.text = marker;/.text = "configured " + marker;/' target-configuration.nix
        git_target commit -qam configuration
        git_target push
        head=$(git_target rev-parse HEAD)
        if su - updater -c 'exec env PATH=/home/updater/interrupt-bin:$PATH NIXOS_UPDATE_VM_INTERRUPT_PHASE=built nixos-update --flake /home/updater/target --host vm --push'; then
            exit 1
        else
            test "$?" -eq 137
        fi
        grep -F '"operation": "configuration_only"' "$journal"
        test "$(readlink -f /run/current-system)" = "$previous"
        su - updater -c 'nixos-update --resume --flake /home/updater/target'
        desired=$(readlink -f /run/current-system)
        test "$desired" != "$previous"
        test "$(cat /etc/nixos-update-marker)" = 'configured resumed generation marker'
        test "$(readlink -f "$profile")" = "$desired"
        test ! -e "$journal"
        test "$(git_target rev-parse HEAD)" = "$head"
        test "$(git_target rev-parse origin/main)" = "$head"
        test "$(stat -c '%d:%i' flake.lock)" = "$lock"
        test "$(sha256sum flake.lock)" = "$before"

        # Reconciliation after rollback, followed by a true no-op.
        nixos-rebuild switch --store-path "$previous"
        update
        test "$(readlink -f "$profile")" = "$desired"
        test "$(readlink -f /run/current-system)" = "$desired"
        generation=$(readlink "$profile")
        update | grep -F 'already deployed'
        test "$(readlink "$profile")" = "$generation"

        # A new dependency revision with the same marker changes only the lock.
        runuser -u updater -- git -C /home/updater/input-work commit --allow-empty -qm metadata
        runuser -u updater -- git -C /home/updater/input-work push origin main
        update
        test "$(git_target rev-parse HEAD^)" = "$head"
        test "$(git_target diff-tree --no-commit-id --name-only -r HEAD)" = flake.lock
        test "$(readlink "$profile")" = "$generation"
    """)


def test_publish_recovery():
    machine.succeed(r"""
        set -eu

        target_git() {
            runuser -u updater -- git -C /home/updater/target "$@"
        }

        remote_tip() {
            su - updater -c 'git --git-dir=/home/updater/target.git rev-parse refs/heads/main'
        }

        BASE_COMMIT=$(target_git rev-parse HEAD)
        SYSTEM_BEFORE=$(readlink /run/current-system)
        PROFILE_BEFORE=$(readlink /nix/var/nix/profiles/system)
        MARKER_BEFORE=$(cat /etc/nixos-update-marker)
        JOURNAL=/home/updater/.local/state/nixos-update/active/transaction.json

        if su - updater -c 'exec env PATH=/home/updater/interrupt-bin:$PATH NIXOS_UPDATE_VM_INTERRUPT_PHASE=committed nixos-update --flake /home/updater/target --publish --all-hosts --push'; then
            echo 'expected interruption after the local publication commit' >&2
            exit 1
        else
            test "$?" -eq 137
        fi

        test "$(cat /home/updater/contender.status)" = 9
        grep -F 'host transaction lock' /home/updater/contender.log
        if su - updater -c 'nixos-update --flake /home/updater/input-work --host vm --no-commit' > /tmp/pending-checkout 2>&1; then
            exit 1
        else
            test "$?" -eq 9
        fi
        grep -F 'A transaction is pending' /tmp/pending-checkout

        COMMIT=$(target_git rev-parse HEAD)
        test "$COMMIT" != "$BASE_COMMIT"
        test "$(target_git rev-parse HEAD^)" = "$BASE_COMMIT"
        test "$(target_git diff-tree --no-commit-id --name-only -r HEAD)" = flake.lock
        test "$(remote_tip)" = "$BASE_COMMIT"
        grep -F '"phase": "committed"' "$JOURNAL"
        grep -F '"publish": {' "$JOURNAL"
        grep -F "\"commit\": \"$COMMIT\"" "$JOURNAL"

        su - updater -c 'nixos-update --resume --flake /home/updater/target' > /tmp/resumed-publish
        grep -F 'Clean revision build: verified vm' /tmp/resumed-publish
        grep -F 'Clean revision build: verified vm.peer' /tmp/resumed-publish
        grep -F "Validated $COMMIT and pushed to" /tmp/resumed-publish
        if grep -Eq 'Candidate build:|Activation:' /tmp/resumed-publish; then
            exit 1
        fi

        test "$(target_git rev-parse HEAD)" = "$COMMIT"
        test "$(remote_tip)" = "$COMMIT"
        test -z "$(target_git status --porcelain)"
        test "$(readlink /run/current-system)" = "$SYSTEM_BEFORE"
        test "$(readlink /nix/var/nix/profiles/system)" = "$PROFILE_BEFORE"
        test "$(cat /etc/nixos-update-marker)" = "$MARKER_BEFORE"
        test ! -e "$JOURNAL"
        test -z "$(find /home/updater/target/.git -maxdepth 1 -name 'nixos-update-*')"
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
    machine.succeed(r"""
        set -eu
        cd /home/updater/target
        runuser -u updater -- sed -i '/boot.loader.grub.enable/a\  environment.etc.combined.text = "combined";' target-configuration.nix
        runuser -u updater -- git commit -qam combined
        runuser -u updater -- git push
    """)
    advance_input("resumed generation marker")

with subtest("Recover from interruption after activation"):
    test_recovery("activated")
    machine.succeed('test "$(cat /etc/combined)" = combined')

with subtest("Reconcile the selected deployment independently of lock changes"):
    test_configuration_reconciliation()

with subtest("Recover publication after its local commit"):
    advance_input("publication marker")
    test_publish_recovery()

with subtest("Activate unstaged, staged and partially staged working configurations"):
    machine.succeed(r"""
        set -eu
        cd /home/updater/target
        git_target() { runuser -u updater -- git "$@"; }
        local_update() { su - updater -c 'nixos-update --flake /home/updater/target --host vm'; }
        profile=/nix/var/nix/profiles/system
        journal=/home/updater/.local/state/nixos-update/active/transaction.json
        file=target-configuration.nix
        head=$(git_target rev-parse HEAD)
        before=$(sha256sum flake.lock)
        lock=$(stat -c '%d:%i' flake.lock)
        git_target branch --unset-upstream
        for change in unstaged staged partial; do
            previous=$(readlink -f /run/current-system)
            runuser -u updater -- sed -i "s/\.text = .* + marker;/.text = \"$change \" + marker;/" "$file"
            if [ "$change" = staged ]; then git_target add "$file"; fi
            index=$(git_target ls-files --stage | sha256sum)
            working=$(sha256sum "$file")
            if [ "$change" = partial ]; then
                if su - updater -c 'exec env PATH=/home/updater/interrupt-bin:$PATH NIXOS_UPDATE_VM_INTERRUPT_PHASE=built nixos-update --flake /home/updater/target --host vm'; then
                    exit 1
                else
                    test "$?" -eq 137
                fi
                grep -F '"operation": "configuration_only"' "$journal"
                grep -F '"tracked_dirty": true' "$journal"
                test "$(readlink -f /run/current-system)" = "$previous"
                runuser -u updater -- sed -i 's/"partial "/"changed "/' "$file"
                if su - updater -c 'nixos-update --resume --flake /home/updater/target'; then exit 1; fi
                test -e "$journal"
                test "$(readlink -f /run/current-system)" = "$previous"
                runuser -u updater -- sed -i 's/"changed "/"partial "/' "$file"
                su - updater -c 'nixos-update --resume --flake /home/updater/target'
                git_target show ":$file" | grep -F '"staged "'
            else
                local_update
            fi
            test "$(cat /etc/nixos-update-marker)" = "$change publication marker"
            test "$(readlink -f /run/current-system)" != "$previous"
            test "$(readlink -f "$profile")" = "$(readlink -f /run/current-system)"
            test "$(git_target rev-parse HEAD)" = "$head"
            test "$(git_target ls-files --stage | sha256sum)" = "$index"
            test "$(sha256sum "$file")" = "$working"
            test "$(stat -c '%d:%i' flake.lock)" = "$lock"
            test "$(sha256sum flake.lock)" = "$before"
            test ! -e "$journal"
        done
        generation=$(readlink "$profile")
        local_update | grep -F 'already deployed'
        test "$(readlink "$profile")" = "$generation"
    """)
