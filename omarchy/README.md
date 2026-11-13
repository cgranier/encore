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

## Switching layouts from the Omarchy menu and the bar

Two pieces, both thin wrappers around the CLI, so quick switching does not
need the Encore window:

- `encore-menu` lists the saved layouts in Omarchy's own menu (through
  `omarchy-menu-select`, the picker Omarchy's own menus use) with "Save
  current layout…" on top. Choosing a layout runs `encore restore <name>`
  (only windows not open yet are launched), shows a notification when it is
  done, and appends what it reported to `~/.local/state/encore/restore.log`.
  The layout restored last has a ✓. "Save current layout…" asks for a name
  and runs `encore save <name>`, asking first before it replaces a layout of
  that name. Nothing is saved when the prompt is left empty or dismissed:
  Omarchy's prompt cannot tell the two apart, and an accidental Escape should
  not overwrite `last` (the watcher keeps `last` current anyway; type `last`
  to save it by hand). `encore-menu restore` lists layouts only,
  `encore-menu save` goes straight to the prompt.
- The `cgranier.encore` bar widget shows the name of the layout restored
  last (`encore restored`, read every 5 s), or an icon before any restore.
  Click runs `encore-menu`; right click opens `encore-ui`.

Omarchy has no way to add a list that is filled in at run time to its menu
from user files (the menu's `provider`s are a fixed table in Omarchy's
`Menu.qml`), so the menu gets one row, "Layouts", that runs `encore-menu`,
and the list itself opens in the same menu as a picker.

### Menu row

With the package, `encore-menu` is in `/usr/bin`. From a source checkout:

```
install -Dm755 omarchy/encore-menu ~/.local/bin/encore-menu
```

Then add the row to `~/.config/omarchy/extensions/omarchy-menu.jsonc`, the
file Omarchy reads menu additions from. That file is yours and may already
hold rows, so do not overwrite it: open it

```
omarchy-launch-editor ~/.config/omarchy/extensions/omarchy-menu.jsonc
```

and paste the `"encore": {…}` line from
`/usr/share/encore/omarchy/omarchy-menu.jsonc` (source checkout:
`omarchy/omarchy-menu.jsonc`) inside the outer `{ }`, with a comma after
the row before it. Only if the file does not exist yet, copy it instead:

```
install -Dm644 /usr/share/encore/omarchy/omarchy-menu.jsonc ~/.config/omarchy/extensions/omarchy-menu.jsonc
```

The shell picks up the change on save; `omarchy menu refresh` forces it.
"Layouts" is then on the first page of the Omarchy menu, and these open the
picker directly (the row's id and alias are menu routes):

```
omarchy menu summon encore
encore-menu
```

The row hides itself while `encore-menu` is not on `PATH`. To file it under
Trigger, rename its id to `trigger.encore` (then summon `trigger.encore`
or the alias `layouts`).

### Bar widget

The plugin is a folder that Omarchy loads from `~/.config/omarchy/plugins/`.
Copy it there (a copy, not a symlink: Omarchy refuses symlinks in plugins),
check it, and put it on the bar:

```
cp -r /usr/share/encore/omarchy/cgranier.encore ~/.config/omarchy/plugins/
omarchy plugin validate ~/.config/omarchy/plugins/cgranier.encore
omarchy-shell shell rescanPlugins
omarchy plugin enable cgranier.encore --section right
```

From a source checkout, copy `omarchy/cgranier.encore` instead. Move it with
`omarchy bar move cgranier.encore --section <left|centerBegin|centerEnd|right>`,
and take it off with `omarchy plugin disable cgranier.encore`. Copy it again
after an upgrade that changes it; the shell reloads plugin files on save.

The widget runs `encore restored` itself, without a login shell, so `encore`
must be on the shell's own `PATH` (`/usr/bin` with the package). If it lives
in `~/.local/bin` and the widget shows only its icon after a restore, point
it at the binary; the click command can be changed the same way:

```
omarchy bar set cgranier.encore encoreCommand "$HOME/.local/bin/encore"
omarchy bar set cgranier.encore menuCommand "encore-menu restore"
```

## Keybindings

Example for `~/.config/hypr/bindings.lua`:

```lua
o.bind("SUPER + SHIFT + S", "Save session", "encore save")
o.bind("SUPER + SHIFT + E", "Session manager", { launch = "encore-ui" })
o.bind("SUPER + SHIFT + L", "Switch layout", "encore-menu")
```
