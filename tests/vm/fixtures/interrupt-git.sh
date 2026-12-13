#!@runtimeShell@

journal="$HOME/.local/state/nixos-update/active/transaction.json"

if [ -n "$NIXOS_UPDATE_VM_INTERRUPT_PHASE" ] &&
   grep -Fq "\"phase\": \"$NIXOS_UPDATE_VM_INTERRUPT_PHASE\"" \
     "$journal" 2>/dev/null; then
  kill -KILL "$PPID"
  exit 0
fi

exec @gitPath@ "$@"
