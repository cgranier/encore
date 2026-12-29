# Omarchy Integration

## Quick Setup (Recommended)

After installing the `encore-session` Arch package (see the top-level [README.md](../README.md)), run the one-command setup script:

```bash
encore-setup
```

`encore-setup` is idempotent (re-run it after any upgrade) and configures:
1. The `post-boot` login restore hook (`~/.config/omarchy/hooks/post-boot.d/post-boot-restore.sh`)
2. The `encore-watch.service` systemd user unit (enabled and restarted)
3. The `cgranier.encore` Quickshell top-bar widget (copied, validated, enabled on the right section, and `omarchy-shell` restarted)
4. A floating/centered Hyprland window rule (`1080×720`) for `encore-ui` in `~/.config/hypr/hyprland.lua`
5. `~/.config/omarchy/extensions/omarchy-menu.jsonc` with the Encore menu row (if the file does not already exist)

---

## Top-Bar Widget (`cgranier.encore`)

The widget sits cleanly on your bar as an icon-only button (`󰕮`):
- **Hover**: shows the active restored layout, latest autosave time & window count, saved/backup counts, and watcher status.
- **Left-click**: opens the `PopupCard` showing:
  - Live watcher/restore status & active monitor profile (`󰍹 eDP-1`, etc.)
  - Crash-recovery banner when `last-skipped` exists
  - Consolidated **Latest autosave** row (with explicit restore button) and **`󰕌 Switch back`** (`B`) whenever a `previous` snapshot exists
  - Saved layouts with mini app-icon badges, **Restore**, **Switch →** (with inline `Keep / Open / Close` & Busy Guard review), and **New WS** (`E`) on single-workspace templates
  - Collapsible **Backups** (`last-1..3`) with inline restore preview
  - Quick **`+ Save…`**, **`✦ Agent`**, and **`Open Encore ↗`** footer + **`•••`** overflow menu (Settings, Bar icon Monochrome/Colored toggle, Keyboard shortcuts `?`, Update check, and two-step Delete previous snapshot)
- **Right-click**: opens `encore-ui`.
- **Keyboard summon (IPC)**: bind `omarchy-shell encore toggle` (or `open` / `close`) in Hyprland to open the quick switcher without clicking the bar.

Widget settings can be customized via `omarchy bar set`:

```bash
omarchy bar set cgranier.encore clickBehavior menu        # left-click opens encore-menu instead of KeyboardPanel
omarchy bar set cgranier.encore coloredIcon true          # use two-tone Encore brand mark instead of monochrome bar icon
omarchy bar set cgranier.encore uiCommand encore-ui       # command run on right-click
omarchy bar set cgranier.encore menuCommand encore-menu   # menu wrapper command
omarchy bar set cgranier.encore refreshIntervalSec 15     # polling interval in seconds
```

Move or disable the widget with standard Omarchy commands:

```bash
omarchy bar move cgranier.encore --section left           # left | centerBegin | centerEnd | right
omarchy plugin disable cgranier.encore
```

---

## Omarchy Menu & Picker (`encore-menu`)

`encore-menu` wraps `encore` in Omarchy's native menu (`omarchy-menu-select` / `omarchy-menu-input`), shows desktop notifications, and logs to `~/.local/state/encore/restore.log`:

```bash
encore-menu                  # Pick a layout to restore, save current, or open encore-ui
encore-menu restore [name]   # List layouts to restore, or restore <name> directly
encore-menu switch [name]    # Pick a layout to context-switch to, or switch directly
encore-menu save             # Jump straight to the "Save layout as" name prompt
```

If `~/.config/omarchy/extensions/omarchy-menu.jsonc` already existed before you ran `encore-setup`, add this row inside its outer `{ }`:

```jsonc
"encore": {"icon":"󰕮","label":"Layouts","description":"Restore or save an Encore session layout","aliases":["layouts"],"when":"command -v encore-menu >/dev/null && command -v encore >/dev/null","action":"encore-menu"},
```

Then run `omarchy menu refresh`. You can summon it anytime with `omarchy menu summon encore` (or alias `layouts`).

---

## Clean Quit Before Logout, Reboot & Shutdown (`encore prepare-exit`)

Omarchy's Logout, Reboot, and Shutdown close windows one by one and end the session ~2 seconds later, which does not always give browsers, editors, or `herdr-core` enough time to save state cleanly. `encore prepare-exit` runs ahead of that and:

1. Saves a final snapshot to `last` (rotating `last-1..3` as usual, skipping if a restore is active or no launchable window is open).
2. Pauses `encore watch` for the rest of the session (via a self-expiring `session-ending` marker tied to `HYPRLAND_INSTANCE_SIGNATURE`) so windows closing during logout cannot shrink `last`.
3. Parks `herdr-core` cleanly (`hc server stop`, when running and `restore_herdr_sessions = true`) so kept Herdr panes shut down cleanly instead of dying unexpectedly.
4. Sends `SIGTERM` to apps owning windows (never signalling terminals, desktop infrastructure, or creative/office apps on the do-not-signal list such as LibreOffice, GIMP, Inkscape, Krita, Blender, Kdenlive, Audacity, OBS) and waits up to `--timeout` (default 5s).

Preview what it would do without changing anything:

```bash
encore prepare-exit --dry-run
```

### Wiring into Omarchy's System / Power Menu

Add these four rows inside `~/.config/omarchy/extensions/omarchy-menu.jsonc` (include `icon`, `label`, and `alt` on `system.reboot`, since Omarchy normalizes each user row before merging):

```jsonc
"system.logout":   {"icon":"󰍃","label":"Logout","action":"encore-menu exit logout"},
"system.reboot":   {"icon":"󰜉","label":"Reboot","alt":"system.firmware","action":"encore-menu exit reboot"},
"system.firmware": {"icon":"󰜉","label":"Firmware","action":"encore-menu exit firmware"},
"system.shutdown": {"icon":"󰐥","label":"Shutdown","action":"encore-menu exit shutdown"},
```

Then run `omarchy menu refresh`. `encore-menu exit` checks for active coding agents or high-signal running commands (`encore check-busy`) and prompts via Omarchy's menu only when busy, then runs `timeout 20 encore prepare-exit --force` and `omarchy-system <action>` so power actions still succeed even if `encore` is unavailable.

> **Note on direct `omarchy-system` reboots:** Paths that call `omarchy-system reboot` directly — such as `omarchy update`'s *"Reboot now"* prompt or CLI `omarchy reboot` — currently bypass `omarchy-menu.jsonc` because Omarchy does not yet expose a `pre-exit` hook inside `omarchy-system`. Until Omarchy adds one, run `encore prepare-exit` before CLI reboots (or see [Issue #13](https://github.com/cgranier/encore/issues/13) for an optional user-space `omarchy-system` PATH shim).

---

## Login Restore, Watcher & Crash Recovery

- **Post-boot hook**: `post-boot-restore.sh` stops `omarchy-browser-prewarm.service` (preventing prewarm flags from racing Chromium hand-offs), restores `last`, and appends output to `~/.local/state/encore/restore.log` (auto-trimmed once over 1 MiB).
- **Skip restore once**: `touch ~/.local/state/encore/skip-restore` before rebooting; the skipped layout is kept as `last-skipped`.
- **Crash-loop protection**: if two logins in a row die within 60 seconds of restore, the next login automatically skips restore, preserves the layout as `last-skipped`, and shows a notification + banner in the bar popup.
- **Rolling backups**: `last-1`, `last-2`, and `last-3` are rotated with 15 min / 4 h / 24 h spacing (and validated as valid JSON before promotion), so a burst of bad writes can never wipe out every good snapshot.
- **Monitor profiles**: when `auto_monitor_profiles = true`, `encore watch` also maintains `profile-<monitors>` layouts and automatically reflows open windows on `monitoradded`/`monitorremoved` after a 3-second dock settle.
- **Logs**: `journalctl --user -u encore-watch -f` and `~/.local/state/encore/restore.log`.

---

## Example Keybindings (`~/.config/hypr/bindings.lua`)

```lua
o.bind("SUPER + SHIFT + S", "Save session", "encore save")
o.bind("SUPER + SHIFT + E", "Session manager", { launch = "encore-ui" })
o.bind("SUPER + SHIFT + L", "Layouts menu", "encore-menu")
o.bind("SUPER + ALT + L", "Switch layout", "encore-menu switch")
```

---

## Manual Setup (Without `encore-setup`)

```bash
omarchy hook install post-boot /usr/share/encore/omarchy/post-boot-restore.sh
systemctl --user daemon-reload
systemctl --user enable --now encore-watch.service
cp -r /usr/share/encore/omarchy/cgranier.encore ~/.config/omarchy/plugins/
omarchy plugin validate ~/.config/omarchy/plugins/cgranier.encore
omarchy-shell shell rescanPlugins
omarchy plugin enable cgranier.encore --section right
omarchy restart shell
```
