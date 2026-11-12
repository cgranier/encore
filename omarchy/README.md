# Omarchy integration

Neither the package nor a source build installs anything here on its own:
the hook and the watcher unit are turned on by you. With the package
installed (see the top-level README), the hook script is in
`/usr/share/encore/omarchy/`:

```
omarchy hook install post-boot /usr/share/encore/omarchy/post-boot-restore.sh
```

From a source checkout, with `encore` on `PATH` (for example in
`~/.local/bin`):

```
omarchy hook install post-boot omarchy/post-boot-restore.sh
```

`omarchy hook install` copies the script to
`~/.config/omarchy/hooks/post-boot.d/post-boot-restore.sh`, so run it again
after an upgrade that changes the script. The script calls `encore` through
`PATH`; the hook runs from Hyprland's autostart with the login `PATH`,
which includes `/usr/bin` (and `~/.local/bin`, after it). Leftover copies
in `~/.local/bin` are therefore not used once the package is installed, but
remove them anyway so `encore` means one thing in every shell.

That restores the `last` layout at login and starts `encore watch`. What the
restore reported (windows launched, skipped, moved, failed, workspaces
arranged) is appended to `~/.local/state/encore/restore.log`, which is cut
back to its last 256 KiB once it passes 1 MiB. To skip
restore once (for example after a bad crash), run:

```
touch ~/.local/state/encore/skip-restore
```

## Running the watcher as a systemd user unit (recommended)

`encore-watch.service` runs `encore watch` with the graphical session:
started when `graphical-session.target` is reached, stopped at logout,
restarted if it fails, and logging to the journal instead of a file.
Omarchy starts Hyprland through UWSM, which puts
`HYPRLAND_INSTANCE_SIGNATURE` into the systemd user environment before that
target is reached, so the unit can find Hyprland's sockets. Check with:

```
systemctl --user show-environment | grep HYPRLAND_INSTANCE_SIGNATURE
```

With the package, the unit is `/usr/lib/systemd/user/encore-watch.service`
(`ExecStart=/usr/bin/encore watch`). It is installed but not enabled:

```
systemctl --user daemon-reload
systemctl --user enable --now encore-watch.service
journalctl --user -u encore-watch -f      # what it writes, and why it waits
```

From a source checkout with `encore` in `~/.local/bin`, install a copy with
`ExecStart` pointed there, then enable it the same way:

```
sed 's|^ExecStart=/usr/bin/encore |ExecStart=%h/.local/bin/encore |' omarchy/encore-watch.service \
  | install -Dm644 /dev/stdin ~/.config/systemd/user/encore-watch.service
systemctl --user daemon-reload
systemctl --user enable --now encore-watch.service
```

A unit in `~/.config/systemd/user/` takes precedence over the packaged one
of the same name, so remove that copy when moving to the package (see the
top-level README).

The post-boot hook sees the unit is enabled and does not start a second
watcher. Without the unit, the hook starts the watcher itself and logs to
`~/.local/state/encore/watch.log`. Only one watcher can run at a time
either way (a lock in the state directory).

## When `last` is written

The watcher keeps `last` current, but it is careful not to replace a good
session with a broken one:

- Not while `encore restore` (CLI or UI) is launching windows, nor for 20 s
  after it finishes, so login restore is not overwritten by half-started apps.
- After 2 s without window events, at most 30 s after the first unsaved
  change however busy the events are, and every 60 s anyway (moving or
  resizing a floating window sends no event).
- Never when no window is open (logout and close-all close everything).
- If windows that `last` would bring back are gone, only after they have
  stayed gone for 2 minutes. Logging out or a Hyprland crash ends the
  watcher well before that, so a session closing down is never saved;
  a window you close on purpose drops out of `last` 2 minutes later.
- Not when nothing changed but the time and window titles.
- Never on the way out when Hyprland exits.

## Backups and recovery

Before `last` is replaced, it is copied into `last-1`, `last-2` and
`last-3`, which are refreshed at most every 15 minutes, 4 hours and day
respectively. They are ordinary layouts:

```
encore list
encore restore last-1
```

If a restored app crashes Hyprland at login, the hook notices: after two
logins in a row whose session died within a minute of the restore, it skips
the restore, keeps the layout as `last-skipped`, and shows a notification.
Skipping with `skip-restore` also keeps `last-skipped`.

## Keybindings

Example for `~/.config/hypr/bindings.lua`:

```lua
o.bind("SUPER + SHIFT + S", "Save session", "encore save")
o.bind("SUPER + SHIFT + E", "Session manager", { launch = "encore-ui" })
```
