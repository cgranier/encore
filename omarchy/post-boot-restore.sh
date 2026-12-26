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
ENDING="$STATE/session-ending"
STABLE_AFTER=60
MAX_UNSTABLE=2

mkdir -p -m 700 "$STATE"

# Keep a log from growing without bound: past 1 MiB, keep its last 256 KiB.
trim_log() {
  if [[ -f $1 ]] && (( $(stat -c %s "$1") > 1048576 )); then
    local tmp
    tmp=$(mktemp "$1.XXXXXX") && tail -c 262144 "$1" >"$tmp" && mv -f "$tmp" "$1"
  fi
}

write_atomic() {
  local target=$1 value=$2 tmp
  tmp=$(mktemp "${target}.XXXXXX") && printf '%s\n' "$value" >"$tmp" && mv -f "$tmp" "$target"
}

notify() {
  command -v notify-send >/dev/null && notify-send -a Encore "$@" >/dev/null 2>&1
}

# Keep the layout that was not restored, so the watcher replacing `last`
# with the new session later cannot lose it.
keep_skipped() {
  install -m 600 "$LAYOUTS/last.json" "$LAYOUTS/last-skipped.json"
}

# If the previous session ended cleanly through `encore prepare-exit`, clear
# any leftover instability counter so quick intentional reboots do not trip
# the crash-loop guard.
if [[ -f "$ENDING" ]] && [[ "$(cat "$ENDING" 2>/dev/null)" != "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]]; then
  rm -f "$ATTEMPTS"
fi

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
    write_atomic "$ATTEMPTS" "$((unstable + 1))"
    # Account for `post_boot_delay_secs` from config.toml so a >=60s initial
    # delay does not clear the crash-loop counter before apps even launch.
    delay_secs=0
    cfg_file="${XDG_CONFIG_HOME:-$HOME/.config}/encore/config.toml"
    if [[ -f "$cfg_file" ]]; then
      parsed_delay=$(sed -n 's/^[[:space:]]*post_boot_delay_secs[[:space:]]*=[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$cfg_file" | tail -n1)
      if [[ $parsed_delay =~ ^[0-9]+$ ]]; then
        delay_secs=$parsed_delay
        (( delay_secs > 300 )) && delay_secs=300
      fi
    fi
    stable_wait=$(( STABLE_AFTER + delay_secs ))
    # Clear the counter once this session has survived STABLE_AFTER s past the
    # post-boot delay (start immediately so slow launches don't double-count).
    setsid -f bash -c 'sleep "$1"; hyprctl -j version >/dev/null 2>&1 && rm -f "$2"' \
      _ "$stable_wait" "$ATTEMPTS" </dev/null >/dev/null 2>&1

    # Omarchy's browser prewarm service starts at the same time as post-boot
    # hooks (`sleep 2` in autostart.lua). If `last` contains a Chromium-family
    # browser, stop prewarm first so Encore can mark profiles cleanly exited
    # and start the browser without racing on SingletonLock.
    if grep -q '"browser":' "$LAYOUTS/last.json" 2>/dev/null; then
      systemctl --user stop omarchy-browser-prewarm.service 2>/dev/null || true
    fi

    trim_log "$RESTORE_LOG"
    {
      echo "=== $(date '+%F %T %z') encore restore last --post-boot"
      encore restore last --post-boot
      rc=$?
      echo "=== exit status $rc"
    } >>"$RESTORE_LOG" 2>&1
    if (( rc != 0 )); then
      notify -u critical "Session restore had problems" \
        "Run 'encore doctor --fix' or inspect ~/.local/state/encore/restore.log for details."
    fi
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
