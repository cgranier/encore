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
- Not after `encore prepare-exit` (below) has saved the session, until the
  session ends. If the logout or power-off is cancelled instead, autosave
  resumes by itself 5 minutes later; apps that quit by then count as
  windows gone (the 2-minute wait above starts afresh), and a session left
  with no window open is still never saved. The hold is a
  `session-ending` file in `~/.local/state/encore/` naming the Hyprland
  instance, so it never applies to the next login, and the watcher
  deletes it when it starts.

## Quitting apps cleanly before logout, reboot and shutdown

Omarchy's Logout, Reboot and Shutdown close every window one by one and
end the session about 2 seconds later. Apps that keep their own session
(browser tabs, editor windows) do not always get to save it that way.
`encore prepare-exit` runs before that and:

1. saves the session to `last` (through the normal path, so `last-1..3`
   rotate as usual). It skips this if no window worth restoring is open,
   a restore is running, or it already ran in this session;
2. stops the watcher from writing `last` for the rest of the session (see
   above);
3. sends SIGTERM to each app that owns a saved window, so the whole app
   quits as if you had quit it, then waits for them to exit, at most
   5 seconds (`--timeout SECS`). Nothing is killed: whatever is still
   running is left to the logout or power-off.

It does not log out, reboot or power off itself. Never signalled: Encore,
the processes it was started from (the terminal or menu it ran in),
another user's processes, the desktop itself (Hyprland, Xwayland, the
Omarchy shell and bar, the lock screen and the like), terminal emulators
(closing their windows ends their shells just the same) and the
do-not-signal list: apps that on SIGTERM quit without the save prompt a
window close would show. Built in are LibreOffice (`soffice*`,
`libreoffice*`) and GIMP (`gimp*`, `Gimp*`). Edit the list in
`~/.config/encore/config.toml`; patterns match the window class or the
program's file name, and a trailing `*` matches any rest:

```toml
never_signal = ["blender", "krita"]   # added to the built-in list
signal_anyway = ["gimp*"]             # built-in entries to drop
```

See what it would do first; this sends nothing and writes nothing:

```
encore prepare-exit --dry-run
```

A Chromium-family browser that quits on SIGTERM writes its session and
marks its profile itself, so the clean-exit marking restore does before a
relaunch then has nothing to change; the two do not get in each other's
way (restore only touches a profile while no browser uses it).

### Omarchy power menu entries

In Omarchy 4.0.0.alpha (installed under `/usr/share/omarchy`), the System
menu (`omarchy menu system`, also opened by the power key) is defined in
`/usr/share/omarchy/default/omarchy/omarchy-menu.jsonc`:

```jsonc
"system.logout":   {"icon":"󰍃","label":"Logout","action":"omarchy-system logout"},
"system.reboot":   {"icon":"󰜉","label":"Reboot","action":"omarchy-system reboot"},
"system.shutdown": {"icon":"󰐥","label":"Shutdown","action":"omarchy-system shutdown"},
```

`omarchy-system` shows the OSD, runs
`timeout 2s omarchy-hyprland-window-close-all --wait`, then `uwsm stop`,
`systemctl reboot` or `systemctl poweroff`. There is no pre-logout or
pre-shutdown hook (the hooks are `post-boot`, `post-update`, `theme-set`,
`font-set`, `battery-low` and `pre-refresh-pacman`). The supported way to
change a menu row is the user extension file
`~/.config/omarchy/extensions/omarchy-menu.jsonc`. Include `icon`, `label`
(and `alt` on `system.reboot`), because Omarchy normalizes each user entry
before merging it over the default, and the shell picks up the change
without a restart. Add, inside its outer `{ }`:

```jsonc
"system.logout":   {"icon":"󰍃","label":"Logout","action":"timeout 20 encore prepare-exit; omarchy-system logout"},
"system.reboot":   {"icon":"󰜉","label":"Reboot","alt":"system.firmware","action":"timeout 20 encore prepare-exit; omarchy-system reboot"},
"system.shutdown": {"icon":"󰐥","label":"Shutdown","action":"timeout 20 encore prepare-exit; omarchy-system shutdown"},
```

The `;` runs Omarchy's own action whatever happens before it: `encore`
missing, failing, or stopped by `timeout`. Suspend and Hibernate are left
as they are. The menu runs each action with `bash -lc`, so `encore` is
found in `/usr/bin` or `~/.local/bin`. Remove the three rows to go back.

Not covered, because they call `omarchy-system` directly instead of the
menu: `omarchy logout`, `omarchy reboot` and `omarchy shutdown` on the
command line, and the reboot offered after an update
(`omarchy-update-restart`). Run `encore prepare-exit` before those by
hand if you want it.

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
- The `cgranier.encore` bar widget puts the Encore icon on the bar and
  shows the active layout (`encore restored`), latest autosave, and saved
  layout counts (`encore list`) on hover. Click runs `encore-menu`; right
  click opens `encore-ui`.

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
