# Encore

[![CI](https://github.com/cgranier/encore/actions/workflows/ci.yml/badge.svg)](https://github.com/cgranier/encore/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/cgranier/encore?display_name=tag&color=38c8e8&labelColor=0b0f14)](https://github.com/cgranier/encore/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-aab3bc?labelColor=0b0f14)](LICENSE)
![Omarchy 4 / Hyprland 0.56+](https://img.shields.io/badge/Omarchy-4%20%7C%20Hyprland%200.56%2B-fda52b?labelColor=0b0f14)

**Session save, restore, and context switching for Hyprland (and [Omarchy](https://omarchy.org)).**

```bash
curl -fsSL https://raw.githubusercontent.com/cgranier/encore/main/install.sh | bash
```

Hyprland does not persist sessions across reboots, logouts, or compositor crashes. Encore watches your live session, restores every window to its exact workspace, monitor, floating geometry, split tree, and tab group — and lets you switch between named layouts or spin up reusable workspace templates on the fly.

![Encore overview](docs/images/encore-promo.gif)

## Highlights

- **Automatic crash & reboot recovery** — `encore watch` tracks window events over Hyprland's event socket, keeps `last` current without ever overwriting a good session with a half-closed shutdown, and maintains time-spaced rolling backups (`last-1` .. `last-3`).
- **True context switching (`encore switch`)** — Snapshot your current session to `previous`, gracefully close windows not in the target layout, keep shared apps running in place, launch what's missing, and toggle back in one click (`encore switch previous`).
- **Reusable workspace templates (`--ws empty`)** — Arrange any single workspace once (e.g. `coding` or `trading`), save it via **`+ Save… → Current workspace`** (`encore save trading --ws active`), and launch it anytime onto the first empty workspace without touching existing apps (`encore restore trading --ws empty`, **New WS** in the bar widget, or **Open on empty WS** in `encore-ui`).
- **Busy Guard safety checks** — Detects mid-turn coding agents (`agy`, `claude`, `codex`, `opencode`, `pi`) and high-signal running commands (`pacman`, `cargo`, `docker`, migrations) before logout, reboot, shutdown, or context switch so active work is never silently killed.
- **Redesigned desktop manager (`encore-ui`)** — Native GPUI window synced live to your active Omarchy theme: calm sidebar with live filter (`Ctrl+F`), **Latest autosave**, **Previous session**, collapsible **Backups**, **`+ New`** (*Full session* vs *Current WS* template), responsive workspace grid (`Grid | List`), docked Window Inspector, structured restore outcome diagnostics with 1-click **`✦ Fix with AI`**, and a pinned 4-tab **Settings** workspace (`Ctrl+,`: *Health & Updates*, *Behavior*, *Apps & Safety*, *Advanced*).
- **Redesigned Omarchy top-bar switcher (`cgranier.encore`)** — Monochrome 3-tile Encore bar mark (with an opt-in **Bar icon: Colored** toggle inside `•••`), built on Omarchy's `KeyboardPanel` for full Wayland keyboard navigation (`↑/↓`, `j/k`, `Enter`, `S`, `E`, `B`, `A`, `/`, `?`, `Esc`), and **Inline Switch & Backup Review** showing real `Keep / Open / Close` counts, closing apps, and Busy Guard warnings before changing your session.
- **Monitor-topology profiles** — Automatically maintains `profile-<monitors>` layouts (e.g. `profile-eDP-1` vs `profile-DP-1_eDP-1`) and smoothly reflows open windows back to their saved monitors, workspaces, and tiling on dock/undock.
- **Deep app & layout fidelity**:
  - **Tiling & tabs**: Rebuilds `dwindle` split trees atomically (and preserves your `dwindle` split tree & ratios automatically across workspace mode switches like `dwindle ↔ scrolling / master / floating`), reconciles late-mapping tiled windows via `encore watch`, restores `master` primary windows, restores `scrolling` column widths, and re-stacks Hyprland tabbed window groups (`Client.grouped`).
  - **Browsers & web apps**: Handles Chromium-family browsers (Chrome, Chromium, Brave, Vivaldi, Opera, Edge, Helium) + Firefox/Zen/LibreWolf, per-window `--app=` web apps, multi-window floating browser geometry, multi-profile `--profile-directory=`, and automatic clean-exit marking so tabs reopen without the *"Restore pages?"* prompt.
  - **Terminals & multiplexers**: Reopens Alacritty, kitty, Ghostty, foot/footclient, WezTerm, Rio, Contour, Ptyxis, Konsole, and GNOME Console in each shell's active working directory, and auto-reattaches `tmux` and `zellij` sessions.
  - **Coding agents**: Terminals opened straight into an agent, such as Omarchy's `org.omarchy.agent` windows, resume the same `agy`, `claude`, `codex`, `grok`, or `cursor-agent` conversation. The one-off prompt an agent was started with is dropped on restore, so it never runs a second time.
  - **Herdr sessions**: Captures active local `herdr-core` (`hc`) panes (`agy`, `claude`, `codex`, `grok`, `cursor-agent`, `pi`, `opencode`, `tmux`, `zellij`) with exact per-pane session IDs, cleanly parks `herdr-core` on `encore prepare-exit`, and resumes idle panes after reboot.
  - **Packaged apps & preflight**: Resolves Flatpak, AppImage, Snap, Steam games, D-Bus-activated apps, Nix wrappers, per-app `desktop_relaunch` / `[app_capture_env]`, zero-execution ELF/loader preflight, and multi-window apps (`--new-window`).

### Desktop Manager & Top-Bar Switcher

![Encore desktop manager and top-bar switcher](docs/images/encore-ui.png)

![Encore Omarchy taskbar widget states](docs/images/encore-widget.png)

## Quick Install (Arch Linux / Omarchy)

### One-command install (`x86_64`, ~3 seconds, no Rust needed)

Install and forget about it — downloads the latest release, verifies `SHA256SUMS`, installs the Arch package, wires up Omarchy integration, and captures your first session snapshot immediately:

```bash
curl -fsSL https://raw.githubusercontent.com/cgranier/encore/main/install.sh | bash
```

Once installed, upgrade anytime in one command (or click the update dot on the top-bar icon):

```bash
encore update
```

Cleanly uninstall integration anytime (`~/.local/state/encore` layouts are kept safe):

```bash
encore-setup --uninstall && sudo pacman -R encore-session
```

### Build from source

Encore builds directly from this checkout with `--locked` so `Cargo.lock` stays pinned:

```bash
git clone https://github.com/cgranier/encore.git
cd encore/pkgbuild
makepkg -fi          # use `makepkg -fdi` if Rust is installed via rustup
encore-setup
```

`encore-setup` handles all per-user Omarchy integration automatically:
1. Installs the `post-boot` login restore hook (`~/.config/omarchy/hooks/post-boot.d/post-boot-restore.sh`)
2. Enables and starts `encore-watch.service` (`systemd --user`)
3. Installs, validates, and enables the `cgranier.encore` bar widget plugin and restarts `omarchy-shell`
4. Adds a floating/centered window rule for `encore-ui` (`1080×720`) to `~/.config/hypr/hyprland.lua`
5. Installs `~/.config/omarchy/extensions/omarchy-menu.jsonc` (if absent)

> **Why `encore-session`?** The AUR has an unrelated package named `encore` (a music player also installing `/usr/bin/encore`). To prevent AUR helpers (`yay`/`paru`) from trying to replace this local package, add `IgnorePkg = encore-session` under `[options]` in `/etc/pacman.conf`.

### Standalone Hyprland (without Omarchy)

The `encore` CLI/daemon and `encore-ui` work on any **Hyprland 0.56+** system without Omarchy (the UI falls back cleanly to its built-in dark theme when Omarchy's `colors.toml` is absent). After `makepkg -fi`, enable the watcher unit and trigger `encore restore` from your Hyprland `exec-once`:

```bash
systemctl --user enable --now encore-watch.service
```

For full Omarchy integration details (bar widget settings, menu rows, power-menu `prepare-exit` hooks, crash recovery, and keybindings), see [omarchy/README.md](omarchy/README.md).

## CLI

```bash
encore save [name] [--ws [id]]    # Snapshot live session (or one workspace template)
encore restore [name] [flags]     # Launch missing windows from a saved layout
  --ws [active|empty|id]          #   Stamp template onto active, first empty, or target workspace
  --background                    #   Keep current workspace focus when stamping with --ws empty/id
  --class <REGEX>                 #   Restore only windows whose class/initial_class matches (repeatable; exit 3 if none match)
  --reposition | --no-reposition  #   Move already-open matching windows back to saved WS/position (default on with --class)
  --all                           #   Launch every window, even those already open
  --dry-run                       #   Print rules & commands without executing
  --stagger <ms>                  #   Delay between launches (default: restore_stagger_ms or 250)
  --delay <secs>                  #   Initial wait before launching the first window
  --post-boot                     #   Apply post_boot_delay_secs from config.toml before launching
  --fixup <secs> | --no-fixup     #   Placement fallback window (default: 20s)
  --no-arrange                    #   Skip rebuilding workspace tiling
  --no-arrange-on-screen          #   Skip rebuilding the currently visible workspace
  --no-hooks                      #   Skip running per-layout on_enter / on_leave hooks
  --json                          #   Output versioned, privacy-safe JSON outcomes

encore switch <name> [flags]      # Context-switch: save "previous", close unrelated
  --no-save-previous              #   windows, move shared apps, launch missing ones
  --no-hooks                      #   Skip running outgoing on_leave / incoming on_enter hooks
  --dry-run                       #   Preview closes, moves, and launches
  --json                          #   Output versioned, privacy-safe JSON outcomes

encore list [--json]              # List saved layouts (human table or JSON)
encore status [--json]            # Watcher, restore, monitor profile & layout status
encore doctor [--fix] [--json]    # Self-check (and auto-repair) Hyprland, watcher,
                                  #   hooks, browser tab restore, Herdr & logs
encore check-update [--force]     # Check GitHub Releases for updates (cached 6h)
encore update                     # Download, verify SHA256, and install latest Arch release
encore agent [prompt...]          # Launch your default coding agent with the Encore skill
encore restored                   # Print the name of the last restored layout
encore show [name]                # Print layout JSON (or a fresh live snapshot)
encore delete <name>              # Delete a saved layout
encore watch [--debounce <secs>]  # Keep "last" & monitor profiles current
encore check-busy [--json]        # Check for working agents or active migrations/builds (exit 2 if busy)
encore prepare-exit [flags]       # Pre-logout/reboot: save "last", pause autosave,
  --dry-run                       #   park herdr-core, gracefully SIGTERM apps
  --timeout <secs>                #   Max wait for apps to exit (default: 5s)
  --check-busy                    #   Abort with exit 2 if agents or migrations/builds are busy
  --force                         #   Skip the busy check even when --check-busy is set
```

## Configuration

Settings live in `~/.config/encore/config.toml` (every key is optional) and can be configured visually inside `encore-ui` under **Settings (`Ctrl+,`)** — complete with embedded `encore doctor` diagnostics, tactile switches, a live desktop app Capture/Ignore checklist, and a live `config.toml` preview:

```toml
# Window classes (exact or trailing `*`) never captured.
# Specifying a list replaces the built-in defaults.
ignore_classes = ["encore-ui", "org.omarchy.screensaver", "org.quickshell"]

# Window titles (exact or trailing `*`) never captured.
ignore_titles = ["Picture-in-Picture"]

# Capture windows on special:* scratchpad workspaces (default: true).
capture_special_workspaces = true

# Classes treated as terminal emulators for shell cwd & foreground detection.
terminal_classes = ["Alacritty", "kitty", "com.mitchellh.ghostty", "foot"]

# Foreground terminal programs relaunched on restore (matched by binary/comm name).
relaunch_foreground = ["nvim", "btop"]

# Extra environment variable names preserved on capture and re-applied on restore.
capture_env = []

# Per-app extra environment variable names (keyed by class or desktop entry ID
# pattern, supporting trailing `*`). Prefer this over global `capture_env` for
# wrapper runtime vars like `LD_LIBRARY_PATH`.
# [app_capture_env]
# "calibre-ebook-viewer" = ["CALIBRE_QT_PREFIX", "LD_LIBRARY_PATH", "OPENSSL_MODULES"]

# Window classes or desktop entry IDs (`prefix*`) that should launch through
# their matched `.desktop` entry instead of replaying raw `/proc/<pid>/cmdline`.
desktop_relaunch = []

# Opt-in fallback: if raw `argv` fails the ELF dynamic-loader preflight
# (`library_load_error`) and an unambiguous, distinct `.desktop` entry exists
# without dropping document arguments, fall back to that desktop entry once.
desktop_fallback_on_loader_error = false

# Mark Chromium-family profiles cleanly exited before restore so tabs reopen
# without the "Restore pages?" prompt (default: true).
mark_browser_clean_exit = true

# Automatically maintain `profile-<monitors>` layouts and reflow open windows
# when monitors are connected or disconnected (default: true).
auto_monitor_profiles = true

# Automatically reattach `tmux` and `zellij` sessions inside terminals (default: true).
reattach_multiplexers = true

# Capture and resume active local Herdr (`hc`) panes, and park herdr-core on
# `encore prepare-exit` (default: true).
restore_herdr_sessions = true

# Preserve each workspace's `dwindle` split tree and ratios across workspace
# layout mode switches (`dwindle` <-> `scrolling`/`master`/`floating`) (default: true).
preserve_dwindle_across_modes = true

# Warn before logout/reboot/shutdown when a local coding agent is mid-turn or
# a high-signal command (migration, build, package update, transfer) is running (default: true).
warn_before_exit = true

# Optional extra foreground command names (or `prefix*` patterns) treated as busy
# by `encore check-busy` / `encore prepare-exit`.
busy_commands = []

# Default milliseconds to wait between window launches during restore/switch
# when `--stagger` is not passed on the CLI (default: 250).
restore_stagger_ms = 250

# Optional delay in seconds before the post-boot hook launches the first window
# (helpful for apps waiting on a local backend/gateway service after login; default: 0).
post_boot_delay_secs = 0

# Multi-window app commands merged over built-ins (Nautilus, Firefox, Folio, etc.).
# Set an empty list `[]` to disable a built-in entry.
[new_window_commands]
"code" = ["code", "--new-window"]

# Extend or subtract from `encore prepare-exit`'s built-in do-not-signal list
# (LibreOffice, GIMP, Inkscape, Krita, Blender, Kdenlive, Audacity, OBS).
never_signal = ["my-editor"]
signal_anyway = ["gimp*"]
```

Layouts are stored in `~/.local/state/encore/layouts/<name>.json` with mode `0600` (written atomically via private temp files).

## How It Works

- **Capture** reads Hyprland's IPC command socket (`j/clients`, `j/monitors`, `j/workspaces`) and pairs each window with `/proc/<pid>/cmdline`, `exe`, `cwd`, and allowlisted environment variables (including Chromium's crashpad handler env and space-joined cmdline splitting). Screensavers (`--screensaver`), shell overlays (`org.quickshell`), and nested agent-desktop compositors (`aquamarine`) are filtered automatically.
- **Placement & hand-off** launches apps via Hyprland 0.56+ Lua `exec` rules (`[workspace 3 silent; float; size …; move …]`). When `omarchy-launch-app` is available, restore wraps the launch with it so the app gets its own systemd scope; otherwise, if `app-graphical.slice` exists, it falls back to `systemd-run --user --scope`. For apps that hand off to an existing process (browsers, web apps, secondary windows), Encore installs a temporary named `hl.window_rule` with a self-expiring `hl.timer` and event-driven `WindowWaiter` on `.socket2.sock`, falling back to full window-state fixup (`apply_window_state`) if needed.
- **Tiling & grouping** infers saved `dwindle` binary split trees and rebuilds them atomically inside a single Hyprland Lua `eval` (restoring every runtime `dwindle:*` option on every exit path), restores `master` primary windows, restores `scrolling` column widths, and re-stacks Hyprland tab groups via `hl.dsp.group`.
- **Safe autosave & sleep/wake reflow** (`encore watch`) sleeps dynamically until its next deadline, ignores title-only churn, never writes an empty session, holds shrinking snapshots for a 2-minute grace period, pauses during restores and `prepare-exit`, subscribes to systemd-logind `PrepareForSleep` (pausing across sleep and reflowing workspaces/monitors on wake), and rotates JSON-validated backups (`last-1` .. `last-3` spaced at 15 min, 4 h, and 24 h).
- **Multi-window browsers (Chromium & Gecko)**: enable *"Continue where you left off"* in Chrome/Chromium/Brave or *"Open previous windows and tabs"* (`browser.startup.page = 3`) in Firefox/Zen/LibreWolf so reopened windows restore their tab sets while Encore cleans relaunch flags, preserves multi-profile `--profile <dir>`, and routes each window and workspace back to its saved monitor after tab titles settle.
- **IDE / editor project folders**: automatically matches window titles against Zed's SQLite workspace DB (`~/.local/share/zed/db/`) and VS Code / Cursor / VSCodium / Windsurf `storage.json` (plus Neovide `cwd`) so multi-window editor sessions reopen each exact project folder on its saved workspace.
- **Herdr & coding agents**: local Herdr (`hc`) panes capture exact per-pane session IDs for `agy` (via `/proc/<pid>/fd` presence locks), Claude Code (`~/.claude/sessions/<pid>.json`), and `cursor-agent` (via the SQLite lock on `~/.cursor/chats/*/<id>/store.db` in `/proc/locks`, since that CLI hides its `/proc/<pid>/fd`) so each pane resumes with `--resume <id>`, alongside `codex`, `opencode`, `tmux`, and `zellij`. `cursor-agent` chats reopen in the directory recorded in their `meta.json`.
- **One-off agent prompts**: capture and restore both strip the initial prompt from a coding agent's command line (`-- "…"`, `--prompt`, `--prompt-interactive`, and the other forms `omarchy-agent` uses). When no conversation ID is known, the agent reopens on a fresh session with its other flags intact. A custom launch `command` set on a window is run as written.

## Project Layout

```text
crates/encore      CLI + background watcher daemon (zero GUI dependencies)
crates/encore-ui   GPUI layout manager window with live Omarchy theme sync
omarchy/           encore-setup, encore-menu, post-boot hook, systemd unit,
                   menu extension row, and cgranier.encore Quickshell bar widget
pkgbuild/          Arch Linux PKGBUILD, desktop entry, and SVG icon
skills/encore/     Bundled Agent Skill (SKILL.md) for AI coding assistants
docs/images/       README screenshots
```

## Agent Skill

Encore ships an open-standard Agent Skill ([`skills/encore/SKILL.md`](skills/encore/SKILL.md)) installed automatically by `encore-setup` into `~/.agents/skills/encore` (and `~/.gemini/config/skills/encore` when present). It teaches Antigravity (`agy`), Claude Code, Codex, OpenCode, and Cursor how to run `encore doctor`, safely edit `config.toml`, troubleshoot multi-monitor/browser/Herdr setups, and file sanitized bug reports or pull requests to this repo.

## Development

```bash
cargo test --workspace --locked
cargo build --release --locked -p encore
cargo build --release --locked -p encore-ui
```

> **Note:** `Cargo.lock` pins `libc 0.2.188` because `gpui 0.2.2` → `xattr 0.2.3` breaks on `libc >= 0.2.189` (removed `ENOATTR`). After any `cargo update`, re-pin with `cargo update -p libc --precise 0.2.188`.

## Acknowledgments

Clean-exit browser profile marking, desktop-entry relaunch heuristics, and graceful pre-exit signalling were inspired by [omarchy-last-session](https://github.com/asmyshlyaev177/omarchy-last-session).

## License

MIT — see [LICENSE](LICENSE).
