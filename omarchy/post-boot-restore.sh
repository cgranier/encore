#!/bin/bash
# Omarchy post-boot hook: restore the last session, then keep tracking it.
# Install with:  omarchy hook install post-boot /usr/share/encore/omarchy/post-boot-restore.sh
# (from a source checkout: omarchy/post-boot-restore.sh). `encore` is found
# on PATH, so /usr/bin and ~/.local/bin both work.
# Opt out of restore for one boot by creating ~/.local/state/encore/skip-restore.
set -u

# Same directory encore itself uses.
STATE="${XDG_STATE_HOME:-$HOME/.local/state}/encore"
LAYOUTS="$STATE/layouts"
LOG="$STATE/watch.log"
# What each login restore reported: launched, skipped, moved, failed, ...
RESTORE_LOG="$STATE/restore.log"
# Restores started whose Hyprland session did not survive STABLE_AFTER s.
ATTEMPTS="$STATE/restore-attempts"
STABLE_AFTER=60
MAX_UNSTABLE=2

mkdir -p -m 700 "$STATE"

# Keep a log from growing without bound: past 1 MiB, keep its last 256 KiB.
trim_log() {
  if [[ -f $1 ]] && (( $(stat -c %s "$1") > 1048576 )); then
    tail -c 262144 "$1" >"$1.tmp" && mv -f "$1.tmp" "$1"
  fi
}

notify() {
  command -v notify-send >/dev/null && notify-send -a Encore "$@" >/dev/null 2>&1
}

# Keep the layout that was not restored, so the watcher replacing `last`
# with the new session later cannot lose it.
keep_skipped() {
  install -m 600 "$LAYOUTS/last.json" "$LAYOUTS/last-skipped.json"
}

if [[ -e "$STATE/skip-restore" ]]; then
  rm -f "$STATE/skip-restore" "$ATTEMPTS"
  [[ -f "$LAYOUTS/last.json" ]] && keep_skipped
elif [[ -f "$LAYOUTS/last.json" ]]; then
  unstable=$(cat "$ATTEMPTS" 2>/dev/null)
  [[ $unstable =~ ^[0-9]+$ ]] || unstable=0
  if (( unstable >= MAX_UNSTABLE )); then
    # Each of the last restores was followed by the session dying within a
    # minute: probably a restored app crashing Hyprland. Break the loop.
    rm -f "$ATTEMPTS"
    keep_skipped
    notify -u critical "Session not restored" \
      "The last $unstable restores ended within a minute. The layout is kept as last-skipped; run 'encore restore last-skipped' to try again."
  else
    echo $((unstable + 1)) >"$ATTEMPTS"
    trim_log "$RESTORE_LOG"
    {
      echo "=== $(date '+%F %T %z') encore restore last"
      encore restore last
      echo "=== exit status $?"
    } >>"$RESTORE_LOG" 2>&1
    # Clear the counter once this session has survived. If Hyprland dies
    # first, hyprctl fails (or this is killed with it) and the count stays.
    setsid -f bash -c 'sleep "$1"; hyprctl -j version >/dev/null 2>&1 && rm -f "$2"' \
      _ "$STABLE_AFTER" "$ATTEMPTS" </dev/null >/dev/null 2>&1
  fi
fi

# The watcher holds off while a restore runs and for a settle period after
# it, and never writes a layout that lost windows without a grace period,
# so it can start right away. Prefer the systemd user unit when installed.
if systemctl --user is-enabled --quiet encore-watch.service 2>/dev/null; then
  systemctl --user start encore-watch.service
else
  # Fallback without the unit.
  trim_log "$LOG"
  # A second watcher exits on its own (single-instance lock).
  setsid -f encore watch </dev/null >>"$LOG" 2>&1
fi
