# Encore

Session save and restore for Hyprland on [Omarchy](https://omarchy.org).

Hyprland has no session restore: after a reboot or a compositor crash every
workspace is empty. Encore records which windows are open, where they live,
and how they were launched, then puts them back.

## Layout

```
crates/encore      daemon + CLI (no GUI deps)
crates/encore-ui   GPUI layout manager window, follows the Omarchy theme
omarchy/           integration pieces: post-boot hook, watcher unit, menu
                   row and picker (encore-menu), bar widget plugin
pkgbuild/          Arch package: PKGBUILD, desktop file, icon
```

## How it works

- **Capture** reads `hyprctl -j clients` and `monitors` over the IPC socket
  and pairs each window with `/proc/<pid>/cmdline`, `exe` and `cwd`.
  Chromium and Electron apps rewrite their cmdline with spaces instead of NUL
  separators; capture detects that and splits using the `exe` path, so an
  executable in a directory with spaces still survives.
- **Restore** launches each window through Hyprland's `exec` dispatcher with
  inline window rules (`exec [workspace 3 silent; float; size …; move …] cmd`),
  so Hyprland places the window itself when it maps. No racing on events.
- **Tiling**: the `workspace` rule only picks the workspace; inside it,
  dwindle splits whichever tile is under the pointer, so tiled windows come
  back in the wrong places (and relaunching one window into an otherwise
  intact workspace can never put it beside a split, only inside a tile).
  After the windows have mapped, restore rebuilds the tiling of each dwindle
  workspace it launched into: it infers the saved split tree from the saved
  rectangles, then, in one Lua eval, floats all windows but one and
  un-floats them in a planned order. For the length of that eval only, it
  sets the runtime values of `dwindle:use_active_for_splits` (off, so an
  un-floated window splits the oldest node of the tree, not the one under
  the pointer), `force_split`, `split_width_multiplier` and
  `default_split_ratio` (side, direction and ratio of each new split), plus
  `preserve_split` on and `smart_split`/`split_bias` off. The values read
  at the start are written back at the end on every path, including a
  failed step; no config file is touched (`hyprctl getoption` will show
  them as `set` until the next reload). On a workspace that is not on
  screen almost every tree of up to five windows is built without the
  pointer; for the rest (three columns of stacks, for example) the
  pointer's position is used, with split ratios steered so the right tile
  is under it. On the workspace being looked at, the last window put back
  would go next to the window under the pointer, so the plan steers split
  ratios to put the right tile there; `--no-arrange-on-screen` leaves that
  workspace alone. It never moves the pointer or
  focus, and leaves alone workspaces that use another layout, hold windows
  that are not in the layout, or have fullscreen or grouped windows.
- **Watch** follows the event socket and keeps the `last` layout current.
  It never writes an empty session, holds back a snapshot that lost windows
  for two minutes (so a logout cannot shrink `last`), stays quiet while a
  restore is running, and keeps rotated backups `last-1` to `last-3`. Only
  one watcher runs at a time. Login restore uses `last`.
- **Terminals** are reopened in the directory of the shell that was running
  in them. The foreground program is recorded and relaunched only if it is
  listed under `relaunch_foreground` in the config.
- **Browsers**: each Chromium web app window gets its own `--app=` command
  and the normal browser window is launched without one. The normal window
  is launched first; each later window of the same browser process waits
  until that browser has shown a window (up to 30 s), since Chromium drops
  a hand-off that arrives while it is still starting, and is launched once
  more if its own window does not appear within 10 s.
- **Hand-off placement**: a window handed to a process that is already
  running (a web app given to the browser launched just before it) is
  mapped by that process, so the `exec` rules miss it. For each such launch
  restore installs a temporary named window rule, through
  `hl.window_rule({ name = "encore-handoff-<slot>-<fields>", match =
  { initial_class = "^<escaped class>$" }, workspace = "N silent", … })`,
  just before launching, and turns it off (`enabled = false`) as soon as the
  window has been found or the 10 s waits have run out, on every path.
  Hyprland then opens the window on its workspace directly, with no flash on
  the workspace being looked at. The rule carries `workspace` (silent),
  `float`, `size`, `move`/`center`, `maximize` and `fullscreen` from the same
  source as the `exec` rules; `monitor` and `pin` are left to the existing
  paths (not verifiable on a single monitor, and a pinned test window would
  show on screen). A one-shot `hl.timer` set in the same eval turns the rule
  off after 30 s in case encore is killed; a generation counter keeps a
  stale timer from cutting short a newer rule of the same name. The slot is
  an `flock` on `$XDG_RUNTIME_DIR/encore/handoff-rule-<n>.lock` (one per
  concurrent restore, up to 8), and since redeclaring a rule by name merges
  into its old fields, each name is only used with one set of fields: at
  most 9 names per slot, which stay declared (off) until Hyprland reloads
  its config. If the rule cannot be installed, the window is moved after it
  maps as before, and the report says so.
- **Environment**: capture records a few variables that browser launchers
  such as Arch's `/usr/bin/chromium` set before running the real binary
  (`CHROME_DESKTOP`, `CHROME_WRAPPER`, `CHROME_VERSION_EXTRA`), and restore
  sets them again; `CHROME_DESKTOP` decides the window class on Wayland
  (`chromium`, not `chromium-browser`). Chromium blanks its own
  `/proc/<pid>/environ`, so they are read from its crash handler. Layouts
  saved before this get `CHROME_DESKTOP` from the saved class.
- **Desktop entries**: AppImages (running from a temporary `/.mount_*`),
  Flatpaks (argv from inside the sandbox) and Steam cannot be relaunched
  from their command line. For these, capture finds the app's `.desktop`
  entry (by the process's `APPIMAGE`, its `FLATPAK_ID` or `/.flatpak-info`,
  then `StartupWMClass` or the file name against the window class) and
  records its `Exec=` with field codes expanded under `launch.desktop`,
  marked `relaunch`. Without an entry it falls back to the AppImage file
  itself, `flatpak run <id>`, or `steam`. Steam games (class
  `steam_app_<id>` or `SteamAppId`) are relaunched with
  `steam steam://rungameid/<id>` (or a shortcut entry that runs it). Other
  windows get their matching entry recorded with `relaunch` off, so their
  command is unchanged, except an app started by D-Bus activation
  (`--gapplication-service`, e.g. Nautilus opened from another app), whose
  command line would show no window; a `command` override still wins over
  everything.
  Flatpak export directories are searched even when they are not in
  `XDG_DATA_DIRS`.
- **Clean exit**: before the first launch of each browser user-data
  directory (`--user-data-dir=` from the recorded command line, or the
  browser's default under `~/.config`), restore sets `profile.exit_type` to
  `Normal` in every profile's `Preferences` (it is `Crashed` after a reboot,
  logout or crash), so the browser reopens its tabs without the "Restore
  pages?" prompt. Only profiles set to "Continue where you left off" are
  marked; with another startup setting the prompt is the way back to the
  tabs and is kept. Nothing is touched while a browser uses that directory
  (a live `SingletonLock`, or a running browser process with that
  directory); files that do not parse are left alone; the write is atomic
  and keeps the file's permissions. `--dry-run` only reports it. Turn it
  off with `mark_browser_clean_exit = false`.
- Hyprland 0.56 routes the IPC command socket through its Lua API, so
  dispatches are sent as `eval return hl.dispatch(hl.dsp.exec_cmd("…"))`.
  JSON queries (`j/clients`) still work as before.

Layouts are JSON files in `~/.local/state/encore/layouts/<name>.json`, mode
0600 because launch commands can carry anything that was on an app's command
line.

Optional settings live in `~/.config/encore/config.toml`: `ignore_classes`,
`capture_special_workspaces`, `terminal_classes`, `relaunch_foreground`,
`mark_browser_clean_exit` (default `true`), `new_window_commands`,
`never_signal`, `signal_anyway`. A list in the file replaces the built-in
default list; `new_window_commands` entries are added to the built-in ones,
and `never_signal` / `signal_anyway` add entries to and drop entries from
the built-in do-not-signal list of `encore prepare-exit` (see
`omarchy/README.md`).

The window (`encore-ui`) can edit a layout: per window, a launch command
override (`launch.command`; empty, or the recorded command left as it is,
means none) and the `disabled` flag. Edits are held in the window, marked
unsaved, and written only by **Save edits**, and only if the file is still
what was loaded (a layout saved from the CLI in the meantime is never
overwritten; the save is refused). Restore is refused while the layout has
unsaved edits, and closing the window with unsaved edits needs a second
close. `last` and its backups are not edited in place: the watcher rewrites
`last` from the live session (without the edits) within a minute, and the
backups are replaced by copies of it. **Keep a copy** saves one under a new
name that can be edited.

Each window's row says how restore brings it back (its recorded command
line, the override, the desktop entry, the app's new-window command, the
browser's own session restore, or not at all: disabled, a later window of a
shared process, no command) and the command that runs. The wording comes
from `restore::method`, which restore's own skip decision is built on.

## CLI

```
encore save [name]              snapshot the live session (default name: last)
encore restore [name] [--dry-run] [--all] [--stagger ms] [--fixup s | --no-fixup]
               [--no-arrange | --no-arrange-on-screen]
                                launches only windows not already open (compared
                                by class), --all launches every window of the layout;
                                after launching, windows that landed on the wrong
                                workspace are moved for up to --fixup seconds, then
                                the tiling of those workspaces is rebuilt (not with
                                --no-arrange or --no-fixup); unless --dry-run, the
                                name is recorded for `encore restored`
encore list
encore restored                 name of the layout restored last; prints nothing if
                                none was, or it has been deleted since
encore show [name]              JSON; with no name, a fresh live snapshot
encore delete <name>
encore watch [--debounce s]     keep `last` current; exits when Hyprland does
encore prepare-exit [--dry-run] [--timeout s]
                                before logout/reboot/shutdown: save `last`, stop
                                autosave for the rest of the session, send SIGTERM
                                to apps owning windows (not terminals, the desktop,
                                or the do-not-signal list) and wait up to --timeout
                                (default 5) for them to exit; does not log out or
                                power off itself. --dry-run prints what would be
                                signalled and skipped, and why, and changes nothing
```

## Status

- [x] capture, store, restore, watch
- [x] live restore verified on Hyprland 0.56.2 (floating window, workspace,
      size and position honoured; quoting with `'` and `"` in args)
- [x] GPUI window: layout list, per-workspace window view, save/restore
- [x] edit launch command / disable a window from the UI (not for `last`
      and its backups, which the watcher rewrites; not yet exercised on a
      live session)
- [x] the UI shows how each window comes back and the command it runs
      (not yet exercised on a live session)
- [x] rename and delete (with a confirmation) layouts from the UI; a rename
      never replaces an existing layout and keeps the name inside the file
      in step (not yet exercised on a live session)
- [x] the UI shows the report of the last restore it started (launched,
      not launched and why, moved, failed, tiling, notes; not yet exercised
      on a live session)
- [x] theme hot-reload on `theme-set`: the window checks the theme's
      `colors.toml` every 2 s and repaints when it changed (not yet
      exercised with a real theme switch)
- [x] Omarchy menu entry and bar widget (`encore-menu`, the `cgranier.encore`
      plugin; see [omarchy/README.md](omarchy/README.md); not yet exercised
      on a live session)
- [x] PKGBUILD + desktop file
- [x] graceful quit before logout, reboot and shutdown: `encore
      prepare-exit`, run from the power menu rows in `omarchy/README.md`,
      asks apps to quit cleanly so they save their own state first (not
      yet exercised across a real logout or reboot)
- [x] mark Chromium-family profiles as cleanly exited before relaunch, so
      the browser restores its tabs without the "restore pages?" prompt
      (verified across a real reboot)
- [x] relaunch through the desktop entry when the command line cannot be
      replayed (Steam, AppImages, Flatpaks; not yet exercised on a live
      session)

The last three are borrowed from
[omarchy-last-session](https://github.com/asmyshlyaev177/omarchy-last-session).

A second normal window of the same browser is recorded but not relaunched;
the browser's own session restore is expected to bring it back.

Other apps that run several windows in one process come back with all of
them only if Encore knows how to ask the app for another window: built in
for Nautilus (`nautilus --new-window`) and Firefox (`firefox --browser`),
and any class can be added under `[new_window_commands]` in the config.
Capture records that command on the second and later windows; restore runs
it once the first window is up, places the window with the same temporary
rule as a hand-off, and skips it if the app has reopened that window by
itself in the meantime. The new window is a plain one: not the folder or
file the window showed, which capture cannot tell (the title holds only a
display name). Later
windows of other apps are recorded but not relaunched, unless given a
launch `command` of their own.

Not yet exercised on a live session: real launches with the new rules, the
placement fallback, special and named workspaces, multi-monitor float
positions, and the watcher across a real logout or reboot.

## Installing

Encore installs as an Arch package, the way Omarchy's own apps do. The
PKGBUILD builds the checkout it sits in (the repository is private, so there
is no tarball to download), with `cargo build --release --locked` so the
pinned `Cargo.lock` is used as is:

```
cd pkgbuild
makepkg -fi          # add -d if Rust comes from rustup rather than pacman
```

The package is called `encore-session`, not `encore`: the AUR has an
unrelated `encore` (a music player with the same `/usr/bin/encore`), and an
AUR helper replaces a local package of that name with it on the next
upgrade. If that has happened (`encore save` complains about playlists),
remove it with `sudo pacman -R encore` and install this package again.

A different name only helps until someone registers it too, so also tell
pacman never to upgrade the package from anywhere. In `/etc/pacman.conf`,
under `[options]`:

```
IgnorePkg = encore-session
```

AUR helpers such as yay and paru respect it, and installing with
`makepkg -i` still works.

The package installs:

```
/usr/bin/encore
/usr/bin/encore-ui
/usr/bin/encore-menu                             layout picker in the Omarchy menu
/usr/share/applications/encore-ui.desktop        "Encore" in the app launcher
/usr/share/icons/hicolor/scalable/apps/encore.svg
/usr/lib/systemd/user/encore-watch.service       ExecStart=/usr/bin/encore watch
/usr/share/encore/omarchy/post-boot-restore.sh   the login hook, to install yourself
/usr/share/encore/omarchy/omarchy-menu.jsonc     Omarchy menu row, to merge yourself
/usr/share/encore/omarchy/cgranier.encore/       bar widget plugin, to copy yourself
/usr/share/doc/encore/                           this README and omarchy/README.md
/usr/share/licenses/encore/LICENSE
```

It does not install the post-boot hook into `~/.config/omarchy/hooks/` and
does not enable the watcher unit; both are per user. After installing the
package, run once:

```
omarchy hook install post-boot /usr/share/encore/omarchy/post-boot-restore.sh
systemctl --user daemon-reload
systemctl --user enable --now encore-watch.service
```

`omarchy hook install` copies the script, so run it again after an upgrade
that changes it. Details in [omarchy/README.md](omarchy/README.md), which
also has the steps for the Omarchy menu row and the bar widget.

### Moving from a manual install to the package

Before the package, `encore` and `encore-ui` were copied into `~/.local/bin`,
the unit into `~/.config/systemd/user/` with
`ExecStart=%h/.local/bin/encore watch`, and the hook installed from the
checkout. A unit in `~/.config/systemd/user/` takes precedence over the
packaged `/usr/lib/systemd/user/encore-watch.service`, so it has to go:

```
cd pkgbuild && makepkg -fdi                   # build and install (-d: Rust from rustup)
systemctl --user disable --now encore-watch.service
rm ~/.config/systemd/user/encore-watch.service
systemctl --user daemon-reload
systemctl --user enable --now encore-watch.service
systemctl --user show -P FragmentPath encore-watch.service   # /usr/lib/systemd/user/...
rm ~/.local/bin/encore ~/.local/bin/encore-ui
hash -r; command -v encore encore-ui           # /usr/bin/encore, /usr/bin/encore-ui
omarchy hook install post-boot /usr/share/encore/omarchy/post-boot-restore.sh
```

The `disable` removes the `graphical-session.target.wants` link to the old
file and `enable` creates one to the packaged unit. Stopping the watcher for
the switch is harmless: it writes nothing on the way out, and the new one
picks up from the same `~/.local/state/encore`. The hook re-install replaces
the old copy of the same name (the script only differs in its header
comment), so the installed copy matches the package. Layouts, config and logs are untouched.

## Building

For development, without the package:

```
cargo build --release -p encore       # fast
cargo build --release -p encore-ui    # pulls in GPUI; several minutes cold
```

The binaries are in `target/release/`. Do not run `cargo update` without
re-pinning libc (see the comment in `Cargo.toml`).

## License

MIT, see [LICENSE](LICENSE).
