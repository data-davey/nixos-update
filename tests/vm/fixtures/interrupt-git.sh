#!@runtimeShell@

journal="$HOME/.local/state/nixos-update/active/transaction.json"

if [ -n "$NIXOS_UPDATE_VM_INTERRUPT_PHASE" ] &&
   grep -Fq "\"phase\": \"$NIXOS_UPDATE_VM_INTERRUPT_PHASE\"" \
     "$journal" 2>/dev/null; then
  # The same intent covers both sides of renameat2. For this interruption
  # wait until the kernel has actually installed the candidate.
  if [ "$NIXOS_UPDATE_VM_INTERRUPT_PHASE" = lock_install_started ] &&
     ! cmp -s /home/updater/target/flake.lock "${journal%/*}/candidate.lock"; then
    exec @gitPath@ "$@"
  fi
  if [ "$NIXOS_UPDATE_VM_INTERRUPT_PHASE" = committed ]; then
    # The parent still owns the host lock. Exercise another real invocation
    # from a different checkout while that parent waits for this Git child.
    env -u NIXOS_UPDATE_VM_INTERRUPT_PHASE nixos-update \
      --flake /home/updater/input-work --host vm --no-commit \
      > "$HOME/contender.log" 2>&1
    echo "$?" > "$HOME/contender.status"
  fi
  kill -KILL "$PPID"
  exit 0
fi

exec @gitPath@ "$@"
