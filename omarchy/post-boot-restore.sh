#!/bin/bash
# Omarchy post-boot hook: restore the last session, then keep tracking it.
# Install with:  omarchy hook install post-boot omarchy/post-boot-restore.sh
# Opt out of restore for one boot by creating ~/.local/state/encore/skip-restore.
set -u
STATE="$HOME/.local/state/encore"
if [[ -e "$STATE/skip-restore" ]]; then
  rm -f "$STATE/skip-restore"
elif [[ -f "$STATE/layouts/last.json" ]]; then
  encore restore last
fi
# The watcher exits when Hyprland does; start it last so the restore above
# is not immediately overwritten by an empty snapshot.
sleep 3
setsid -f encore watch >>"$STATE/watch.log" 2>&1
