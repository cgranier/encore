# Encore

Session save and restore for Hyprland on [Omarchy](https://omarchy.org).

Hyprland has no session restore: after a reboot or a compositor crash every
workspace is empty. Encore records which windows are open, where they live,
and how they were launched, then puts them back.

## Layout

```
crates/encore      daemon + CLI (no GUI deps)
crates/encore-ui   GPUI layout manager window, follows the Omarchy theme
omarchy/           integration pieces: post-boot hook, autostart line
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
- **Watch** follows the event socket and rewrites the `last` layout after a
  quiet period. Login restore uses `last`.
- Hyprland 0.56 routes the IPC command socket through its Lua API, so
  dispatches are sent as `eval return hl.dispatch(hl.dsp.exec_cmd("…"))`.
  JSON queries (`j/clients`) still work as before.

Layouts are JSON files in `~/.local/state/encore/layouts/<name>.json`, mode
0600 because launch commands can carry anything that was on an app's command
line.

## CLI

```
encore save [name]              snapshot the live session (default name: last)
encore restore [name] [--dry-run] [--stagger ms]
encore list
encore show [name]              JSON; with no name, a fresh live snapshot
encore delete <name>
encore watch [--debounce s]     keep `last` current; exits when Hyprland does
```

## Status

- [x] capture, store, restore, watch
- [x] live restore verified on Hyprland 0.56.2 (floating window, workspace,
      size and position honoured; quoting with `'` and `"` in args)
- [x] GPUI window: layout list, per-workspace window view, save/restore
- [ ] edit launch command / disable a window from the UI
- [ ] theme hot-reload on `theme-set` (currently read at start and on Refresh)
- [ ] Omarchy menu entry and bar widget
- [ ] PKGBUILD + desktop file

Windows that share a process with an earlier window (a second browser
window) are recorded but not relaunched; the app's own session restore is
expected to bring them back.

## Building

```
cargo build --release -p encore       # fast
cargo build --release -p encore-ui    # pulls in GPUI; several minutes cold
```
