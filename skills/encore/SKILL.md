---
name: encore
description: Diagnose, configure, operate, and contribute to Encore (session save, restore, context switching, monitor profiles, sleep/wake reflow, and Herdr pane resume for Hyprland on Omarchy). Activate whenever the user mentions Encore, `encore`, `encore-ui`, `encore-setup`, `encore doctor`, `encore-watch.service`, `cgranier.encore`, saving/restoring Hyprland workspaces, or wants to report an Encore bug or open a PR to cgranier/encore.
---

# Encore — Agent Skill

Encore saves, restores, and context-switches Hyprland sessions on Omarchy (and Arch/Hyprland): workspace layouts, dwindle split trees, tab groups, multi-monitor profiles, sleep/wake reflow, clean Chromium/Chrome multi-window restore, Ghostty/Foot/Kitty/Alacritty working directories, `tmux`/`zellij` reattach, and local Herdr (`hc`) pane resume with exact per-pane agent session IDs.

Repository: `https://github.com/cgranier/encore`

## 1. Always Diagnose First

Before guessing or editing configs, run these read-only checks:

```bash
encore --version
encore doctor
encore status --json
```

When debugging watcher, sleep/wake, or login-restore behavior:

```bash
systemctl --user status encore-watch.service --no-pager
journalctl --user -u encore-watch.service -n 50 --no-pager
tail -n 60 ~/.local/state/encore/restore.log
encore show | jq '{monitors: [.monitors[] | {name, width, height, x, y}], windows: [.windows[] | {class, ws: .workspace_id, mon: .monitor, title}]}'
```

Previewing a restore or context switch safely without modifying the live desktop:

```bash
encore restore last --dry-run
encore switch work --dry-run
encore prepare-exit --dry-run
```

## 2. Common Operations & Safe Configuration

### CLI Quick Reference
- `encore save [name] [--ws [id]]` — save the current session (default: `last`), or save a single workspace as a reusable template (requires a layout name when `--ws` is set).
- `encore restore [name]` — launch missing windows from a layout (pass `--class <REGEX>` repeatable to restore/reposition only matching `class`/`initial_class` windows without touching others, exiting `3` if none match; `--reposition`/`--no-reposition` to control moving already-open matching windows back to saved workspace/geometry; `--all` to relaunch even already-open classes; `--ws [active|empty|id]` to stamp onto the active, first empty, or target workspace; `--background` to keep current focus when stamping; `--dry-run` to preview; `--json` for versioned `schema: 1` privacy-safe per-window outcomes).
- `encore switch <name> [--json]` — snapshot live session to `previous`, close unrelated windows, keep shared apps, and restore `<name>`. Use `encore switch previous` to roll back.
- `encore list [--json]` / `encore status [--json]` (includes `restore_transaction` final disposition) / `encore doctor [--fix] [--json]` / `encore show [name]` / `encore delete <name>`.
- `encore check-busy [--json]` — inspect local Herdr panes (`working`/`blocked`), standalone terminals, and local `tmux` panes for active agents or high-signal running commands (migrations, builds, package updates, transfers); exits `0` when idle and `2` when busy.
- `encore prepare-exit [--dry-run] [--timeout SECS] [--check-busy] [--force]` — pre-logout/reboot hook: saves `last`, holds autosave, parks `herdr-core`, and gracefully SIGTERMs apps (with `--check-busy`, exits `2` before modifying state if busy unless `--force` or `warn_before_exit = false`).
- `encore-menu exit <logout|reboot|shutdown>` — native Omarchy power-menu wrapper that prompts via `omarchy-menu-select` only when busy before running `encore prepare-exit --force` + `omarchy-system`.
- `encore check-update [--force]` / `encore update` — check GitHub Releases and 1-click self-update with SHA256 verification.
- `encore agent [prompt...]` — launch the user's default coding agent with this skill.
- `encore-setup [--no-power-hooks] [--uninstall]` — installs/updates (or cleanly removes) the post-boot hook, `encore-watch.service`, `cgranier.encore` bar widget, floating `encore-ui` rule in `~/.config/hypr/hyprland.lua`, `omarchy-menu.jsonc` entries (with backup), agent skill links, and initial `last` snapshot.

### `~/.config/encore/config.toml`
All keys are optional (missing keys use safe built-in defaults). **Important:** Encore uses strict TOML parsing (`deny_unknown_fields`) — never invent keys. After editing, verify with `encore doctor`.

Valid keys and their built-in defaults:
- `capture_special_workspaces = true` — include `special:*` scratchpads.
- `mark_browser_clean_exit = true` — mark Chromium-family `Preferences` cleanly exited before restore so tabs reopen without the "Restore pages?" prompt.
- `auto_monitor_profiles = true` — maintain `profile-<monitors>` layouts and automatically reflow windows/workspaces on monitor connect/disconnect and wake from sleep.
- `reattach_multiplexers = true` — automatically reattach `tmux` and `zellij` sessions in standalone terminals.
- `restore_herdr_sessions = true` — capture active local Herdr (`hc`) panes, park `herdr-core` on `encore prepare-exit`, and resume idle panes on restore.
- `preserve_dwindle_across_modes = true` — remember each workspace's `dwindle` split tree and ratios when switching to `scrolling`, `master`, `monocle`, or floating workspace mode and rebuild it automatically on return.
- `warn_before_exit = true` — warn and pause before logout/reboot/shutdown (`encore-menu exit` and `encore prepare-exit`) when a local coding agent is mid-turn or a migration/build/package update/transfer is running.
- `busy_commands = []` — optional extra foreground command names (or `prefix*` globs) treated as busy alongside built-in high-signal commands.
- `restore_stagger_ms = 250` — default delay in milliseconds between window launches during restore/switch (overridden by CLI `--stagger`).
- `post_boot_delay_secs = 0` — optional initial delay in seconds before `post-boot-restore.sh` (`encore restore --post-boot`) launches the first window, useful for apps depending on a slow local gateway/daemon.
- `ignore_classes = ["encore-ui", "org.omarchy.screensaver", "org.quickshell", ...]` — exact or trailing `*` globs skipped during capture (setting replaces the built-in list).
- `ignore_titles = ["Picture-in-Picture", "Open File*", "Save File*", ...]` — exact or trailing `*` title globs skipped during capture (setting replaces the built-in list).
- `terminal_classes = [...]` — classes inspected for shell `cwd` and foreground processes (covers Ghostty, Foot, Kitty, Alacritty, WezTerm, Rio, Contour, Konsole by default).
- `relaunch_foreground = []` — optional foreground CLI names to rerun in standalone terminals (not needed for `tmux`, `zellij`, or Herdr panes).
- `capture_env = []` — extra process environment variables to preserve globally.
- `[app_capture_env]` — per-class / per-desktop-ID extra environment variable allowlists (supports trailing `*`), preferred over global `capture_env` for wrapper runtime vars like `LD_LIBRARY_PATH`.
- `desktop_relaunch = []` — window classes or desktop entry IDs (`prefix*`) that should launch via their matched `.desktop` entry instead of raw `/proc/<pid>/cmdline`.
- `desktop_fallback_on_loader_error = false` — opt-in fallback to a distinct, verified `.desktop` entry when raw `argv` fails the ELF dynamic-loader preflight (`library_load_error`) without dropping document arguments.
- `never_signal = []` / `signal_anyway = []` — extend or subtract from `encore prepare-exit`'s built-in do-not-signal list (LibreOffice, GIMP, Inkscape, Krita, Blender, Kdenlive, Audacity, OBS).
- `[new_window_commands]` — per-class secondary window launch overrides, e.g. `"code" = ["code", "--new-window"]` (set `[]` to disable a built-in).

Layouts live in `~/.local/state/encore/layouts/<name>.json` (mode `0600`). Rotated backups are `last-1` .. `last-3`.

### Agent Workspace Workflows
Agents can save, stamp, and verify reusable single-workspace templates without disturbing the user's open workspaces:

```bash
encore save trading --ws                        # capture active workspace as reusable template
encore restore trading --ws empty --json        # open on lowest empty WS, focus it, return target_workspace + per-window outcomes
encore restore trading --ws empty --background --json  # prepare silently on an empty WS without stealing focus
encore status --json | jq '.restore_transaction' # check late-arrival reconciliation disposition
```

## 3. Troubleshooting Playbook

- **Multi-window Chrome / Chromium opens empty or on the wrong workspace**:
  1. Ensure *"Continue where you left off"* is enabled in Chrome/Chromium Settings → On startup.
  2. Verify `mark_browser_clean_exit = true` in `config.toml` (or default).
  3. On reboot/logout, use the Omarchy System menu entries wired with `encore prepare-exit` so Chromium exits via `SIGTERM` and flushes all open windows cleanly.
- **Ghostty / Kitty / Foot single-instance windows lose working directory or flash onto the active workspace**:
  - Encore forces `--gtk-single-instance=false` on Ghostty relaunch, installs a temporary `hl.window_rule` for single-instance client terminals, and tracks claimed shell PIDs across shared-PID windows. Verify the user is on Encore `>= 0.2.0` (`encore --version`).
- **Workspaces shuffle across monitors after sleep/wake or docking**:
  - Run `encore doctor` and confirm `Watcher & sleep monitor` reports `PrepareForSleep via gdbus` (or `dbus-monitor`). If missing, install `glib2` (`gdbus`) or `dbus`.
  - Check `journalctl --user -u encore-watch.service -n 50` for `system suspending` / `system resumed from sleep` / reflow lines.
- **Herdr panes don't resume after reboot**:
  - Verify `hc server status` reports running, `restore_herdr_sessions = true`, and panes are local (`hc ls --json` addresses without `/`). Encore intentionally never touches remote machine panes.
  - For `agy`, `claude`, `codex`, `grok`, and `cursor-agent`, Encore reads live process state (`/proc/<pid>/fd` locks/rollouts/events, `/proc/locks` for `cursor-agent`, and session files, respecting Omarchy account homes) so each pane resumes with its exact `--resume <id>` / `codex resume <id>`.
- **Agent windows reopen without their prompt**: expected. Encore drops the one-off prompt an agent was launched with and resumes the live conversation when it can identify one. To run a prompt on every login, use `omarchy agent resume set --every-login --prompt "…"`, or set a custom launch `command` on the window.
- **Bar widget or menu entry missing**:
  - Run `encore-setup` (idempotent; backs up `~/.config/omarchy/extensions/omarchy-menu.jsonc` before merging), then re-run `encore doctor`.

## 4. Reporting Bugs Upstream (`cgranier/encore`)

Before filing a GitHub issue:
1. **Search for duplicates first**:
   ```bash
   gh issue list --repo cgranier/encore --state all --search "<keywords>"
   ```
2. **Gather and sanitize diagnostics** — NEVER include private hostnames, Tailscale domains, `/home/<username>` paths, personal browser URLs, or private window titles. Replace usernames with `<user>` and redact private URLs/titles.
   Include:
   - `encore --version`
   - Sanitized output of `encore doctor`
   - Hyprland version (`hyprctl version | head -n1`) and monitor count/setup
   - Steps to reproduce + relevant sanitized lines from `restore.log` or `journalctl --user -u encore-watch.service`
3. **Ask the user for confirmation** before calling `gh issue create --repo cgranier/encore ...`.

## 5. Contributing Fixes & Pull Requests

Repository structure:
- `crates/encore/` — CLI, Hyprland IPC (`hypr.rs`), capture (`capture.rs`), restore/reflow/switch (`restore.rs`), watcher & sleep monitor (`watch.rs`), browser handling (`browser.rs`), terminal/mux handling (`terminal.rs`), Herdr integration (`herdr.rs`), diagnostics (`doctor.rs`).
- `crates/encore-ui/` — GPUI desktop layout manager with live Omarchy theme sync.
- `omarchy/` — `encore-setup`, `encore-menu`, `post-boot-restore.sh`, `encore-watch.service`, `omarchy-menu.jsonc`, and `cgranier.encore/` Quickshell bar widget.
- `pkgbuild/` — Arch `PKGBUILD`, desktop entry, icon, and `aur-bin/PKGBUILD`.
- `skills/encore/SKILL.md` — this agent skill.

Before opening a PR to `cgranier/encore`:
- Run `cargo test --workspace --locked` (must pass with zero warnings).
- Run `bash -n omarchy/encore-setup omarchy/encore-menu omarchy/post-boot-restore.sh` if shell scripts changed.
- **Lockfile rule**: `Cargo.lock` pins `libc 0.2.188` because `gpui 0.2.2` → `xattr 0.2.3` fails on `libc >= 0.2.189`. Do not unpin `libc` unless `gpui` / `xattr` has been upgraded.
- Never hardcode user paths, hostnames, or personal app URLs in code or tests.
- Keep PRs focused, include unit tests for pure logic changes, and ask the user before pushing or opening the PR (`gh pr create --repo cgranier/encore`).
