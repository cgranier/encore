//! Build a `Layout` from the live Hyprland state.
//!
//! The `/proc` and file reading lives in the small `read_*` helpers here;
//! the decisions are pure functions (here, in `terminal` and in `browser`)
//! so they can be tested without live processes.

use crate::browser::{self, BrowserWindow};
use crate::config::Config;
use crate::desktop::{self, DesktopEntry, WindowFacts};
use crate::hypr;
use crate::model::{
    ForegroundProcess, Launch, Layout, MonitorInfo, TerminalHint, WindowEntry, SCHEMA,
};
use crate::terminal::{self, Proc, TerminalKind};
use anyhow::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;

/// Split a space-joined Chromium/Electron argument tail into tokens while
/// keeping spaces inside `--flag=value with spaces` (e.g.
/// `--profile-directory=Profile 1`, `--user-data-dir=/my dir/chrome`) intact
/// when followed by another flag or end of string.
fn split_space_args(rest: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in rest.split_whitespace() {
        if let Some(prev) = out.last_mut() {
            // Re-attach words that belong to a preceding `--flag=val` value
            // unless this token starts a new flag or looks like a URL/path
            // argument of its own (e.g. `https://...`, `/usr/...`).
            let is_flag_val = prev.starts_with("--") && prev.contains('=');
            let starts_new = tok.starts_with('-') || tok.contains("://");
            if is_flag_val && !starts_new {
                prev.push(' ');
                prev.push_str(tok);
                continue;
            }
        }
        out.push(tok.to_string());
    }
    out
}

/// Split raw `/proc/<pid>/cmdline` bytes into argv.
///
/// Chromium and Electron rewrite their cmdline with spaces instead of NUL
/// separators, so the whole command arrives as one argument. Split it, using
/// the executable path (`/proc/<pid>/exe`) to keep a path that itself has
/// spaces in one piece.
pub fn split_cmdline(raw: &[u8], exe: Option<&str>) -> Vec<String> {
    let mut argv: Vec<String> = raw
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    if let [single] = argv.as_slice() {
        if single.contains(' ') {
            // A binary replaced while running reads as "<path> (deleted)".
            let exe = exe.map(|p| p.trim_end_matches(" (deleted)"));
            argv = match exe {
                Some(exe)
                    if !exe.is_empty()
                        && single.starts_with(exe)
                        && single[exe.len()..]
                            .chars()
                            .next()
                            .is_none_or(char::is_whitespace) =>
                {
                    let mut out = vec![exe.to_string()];
                    out.extend(split_space_args(&single[exe.len()..]));
                    out
                }
                _ => split_space_args(single),
            };
        }
    }
    argv
}

fn read_exe(pid: i32) -> Option<String> {
    fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

fn read_argv_with_exe(pid: i32, exe: Option<&str>) -> Vec<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    split_cmdline(&raw, exe)
}

fn read_argv(pid: i32) -> Vec<String> {
    read_argv_with_exe(pid, read_exe(pid).as_deref())
}

fn read_cwd(pid: i32) -> Option<String> {
    fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

pub(crate) fn read_proc(pid: i32) -> Option<Proc> {
    let stat = terminal::parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
    Some(Proc {
        stat,
        argv: read_argv(pid),
        cwd: read_cwd(pid),
    })
}

/// Direct child PIDs of `pid`, across all of its threads.
pub(crate) fn read_child_pids(pid: i32) -> Vec<i32> {
    let mut pids: Vec<i32> = Vec::new();
    if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
        for task in tasks.flatten() {
            let text = fs::read_to_string(task.path().join("children")).unwrap_or_default();
            pids.extend(
                text.split_whitespace()
                    .filter_map(|p| p.parse::<i32>().ok()),
            );
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// Direct children of `pid`, across all of its threads (a terminal may spawn
/// its shells from a thread other than the main one).
pub(crate) fn read_children(pid: i32) -> Vec<Proc> {
    read_child_pids(pid).into_iter().filter_map(read_proc).collect()
}

/// Processes that may be in the foreground group `tpgid`: its leader, or,
/// when the leader has exited, every process in that group.
pub(crate) fn read_foreground_candidates(shell: &terminal::ProcStat) -> Vec<Proc> {
    if shell.tpgid <= 0 || shell.tpgid == shell.pgrp {
        return Vec::new();
    }
    if let Some(leader) = read_proc(shell.tpgid) {
        if leader.stat.pgrp == shell.tpgid && leader.stat.tty_nr == shell.tty_nr {
            return vec![leader];
        }
    }
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(|pid| {
            let stat =
                terminal::parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
            (stat.pgrp == shell.tpgid).then(|| Proc {
                stat,
                argv: read_argv(pid),
                cwd: read_cwd(pid),
            })
        })
        .collect()
}

/// Query `tmux list-clients` once to map tmux client PIDs to session names.
fn read_tmux_clients() -> Vec<(i32, String)> {
    std::process::Command::new("tmux")
        .args(["list-clients", "-F", "#{client_pid}\t#{session_name}"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| terminal::parse_tmux_clients(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

/// Read `ZELLIJ_SESSION_NAME` from a process's `/proc/<pid>/environ`.
fn read_zellij_env(pid: i32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/environ")).ok()?;
    pick_vars(&raw, &["ZELLIJ_SESSION_NAME"])
        .remove("ZELLIJ_SESSION_NAME")
        .filter(|s| !s.is_empty())
}

/// The coding agent running in a terminal.
#[derive(Debug, Default)]
struct LiveAgent {
    /// `(agent_name, session_id)` of its open conversation.
    session: Option<(String, String)>,
    /// Directory the conversation has to be reopened in.
    cwd: Option<String>,
    /// Whether the process is the Cursor CLI, whatever name it runs under.
    cursor: bool,
}

impl LiveAgent {
    fn detect(proc: &Proc) -> Self {
        if crate::agent::is_cursor_process(&proc.argv) {
            let chat = crate::herdr::detect_cursor_chat(proc.stat.pid);
            return Self {
                cwd: chat.as_ref().and_then(|c| c.cwd.clone()),
                session: chat.map(|c| ("cursor-agent".to_string(), c.id)),
                cursor: true,
            };
        }
        Self {
            session: proc.names().iter().find_map(|n| {
                crate::herdr::detect_agent_session_id(n, None, proc.stat.pid)
                    .map(|sid| ((*n).to_string(), sid))
            }),
            ..Self::default()
        }
    }

    fn live(&self) -> Option<crate::agent::LiveSession<'_>> {
        self.session
            .as_ref()
            .map(|(agent, id)| crate::agent::LiveSession { agent, id })
    }
}

/// Build the terminal hint for one window of terminal process `pid`, plus
/// the coding agent found in it if the terminal was launched directly
/// into one (e.g. via Omarchy's Agents widget / `omarchy-agent`).
fn terminal_hint(
    pid: i32,
    kind: TerminalKind,
    title: &str,
    cfg: &Config,
    tmux_cache: &mut Option<Vec<(i32, String)>>,
    claimed: &mut HashSet<i32>,
    runs_direct_cmd: bool,
) -> (TerminalHint, LiveAgent) {
    let children = read_children(pid);
    let shells = terminal::shells(&children);
    let candidates: Vec<Vec<Proc>> = shells
        .iter()
        .map(|s| read_foreground_candidates(&s.stat))
        .collect();
    let foregrounds: Vec<Option<&Proc>> = shells
        .iter()
        .zip(&candidates)
        .map(|(s, c)| terminal::pick_foreground(&s.stat, c))
        .collect();
    let home = std::env::var("HOME").ok();
    let shell = terminal::pick_shell_excluding(
        &shells,
        title,
        &foregrounds,
        home.as_deref(),
        Some(claimed),
    );
    if let Some(s) = shell {
        claimed.insert(s.stat.pid);
    }
    let foreground = shell
        .and_then(|s| shells.iter().position(|c| c.stat.pid == s.stat.pid))
        .and_then(|i| foregrounds[i]);
    let mut tmux_slice: &[(i32, String)] = &[];
    let mut zellij_env: Option<String> = None;
    let mut agent = LiveAgent::default();
    if let Some(fg) = foreground {
        let names = fg.names();
        if names
            .iter()
            .any(|n| terminal::unwrap_program_name(n) == "tmux" || n.starts_with("tmux:"))
        {
            tmux_slice = tmux_cache.get_or_insert_with(read_tmux_clients).as_slice();
        } else if names
            .iter()
            .any(|n| terminal::unwrap_program_name(n) == "zellij")
        {
            zellij_env = read_zellij_env(fg.stat.pid);
        } else if cfg.may_relaunch(&names) {
            agent = LiveAgent::detect(fg);
        }
    }
    // When a terminal was launched directly into a coding agent (such as
    // `omarchy-launch-tui --app-id=org.omarchy.agent agy`), the agent itself
    // is the PTY session leader (`shell`) or its direct foreground child.
    let mut direct_agent = LiveAgent::default();
    if runs_direct_cmd {
        for proc in shell.into_iter().chain(foreground.into_iter()) {
            let found = LiveAgent::detect(proc);
            direct_agent.cursor |= found.cursor;
            if found.session.is_some() {
                direct_agent.session = found.session;
                direct_agent.cwd = found.cwd;
                break;
            }
        }
    }
    let mut hint = build_hint_with_mux(kind, shell, foreground, cfg, tmux_slice, zellij_env.as_deref());
    if direct_agent.cwd.is_some() {
        hint.shell_cwd = direct_agent.cwd.clone();
    }
    let agent_session = agent.session.clone().map(|(_, sid)| sid);
    if hint.relaunch_foreground && (agent.cursor || agent_session.is_none()) {
        if let Some(fg) = hint.foreground.as_mut() {
            if let Some(argv) = crate::agent::rewrite_process_argv(&fg.argv, agent.live()) {
                fg.argv = argv;
            }
        }
        if !runs_direct_cmd && agent.cwd.is_some() {
            hint.shell_cwd = agent.cwd;
        }
    } else if let (Some(sid), Some(fg)) = (agent_session, hint.foreground.as_mut()) {
        if hint.relaunch_foreground {
            let norm = terminal::unwrap_program_name(&fg.name).to_ascii_lowercase();
            if norm == "agy" {
                fg.argv = vec!["agy".into(), "--resume".into(), sid];
            } else if norm == "claude" {
                fg.argv = vec!["claude".into(), "--resume".into(), sid];
            } else if norm == "codex" {
                fg.argv = vec!["codex".into(), "resume".into(), sid];
            } else if norm == "grok" || norm == "grok-cli" {
                fg.argv = vec!["grok".into(), "--resume".into(), sid];
            }
        }
    }
    (hint, direct_agent)
}

/// Pure part of `terminal_hint`.
pub fn build_hint(
    kind: TerminalKind,
    shell: Option<&Proc>,
    foreground: Option<&Proc>,
    cfg: &Config,
) -> TerminalHint {
    build_hint_with_mux(kind, shell, foreground, cfg, &[], None)
}

/// Pure part of `terminal_hint` with multiplexer metadata injected.
pub fn build_hint_with_mux(
    kind: TerminalKind,
    shell: Option<&Proc>,
    foreground: Option<&Proc>,
    cfg: &Config,
    tmux_clients: &[(i32, String)],
    zellij_env: Option<&str>,
) -> TerminalHint {
    let mut multiplexer: Option<String> = None;
    let foreground = foreground.map(|f| {
        let [argv0, comm] = f.names();
        let mut argv = f.argv.clone();
        let mut relaunch = cfg.may_relaunch(&f.names());
        if let Some((label, mux_argv)) =
            terminal::multiplexer_reattach(&f.names(), &f.argv, f.stat.pid, tmux_clients, zellij_env)
        {
            multiplexer = Some(label);
            if cfg.reattach_multiplexers || relaunch {
                argv = mux_argv;
                relaunch = true;
            }
        }
        (
            ForegroundProcess {
                name: if argv0.is_empty() { comm } else { argv0 }.to_string(),
                argv,
                cwd: f.cwd.clone(),
            },
            relaunch,
        )
    });
    TerminalHint {
        kind,
        shell_cwd: shell.and_then(|s| s.cwd.clone()),
        shell: shell.map(|s| {
            let [argv0, comm] = s.names();
            if argv0.is_empty() { comm } else { argv0 }
                .trim_start_matches('-')
                .to_string()
        }),
        relaunch_foreground: foreground
            .as_ref()
            .is_some_and(|(f, ok)| *ok && !f.argv.is_empty()),
        foreground: foreground.map(|(f, _)| f),
        multiplexer,
    }
}

/// Environment variables recorded per window and set again on relaunch.
/// A short allowlist: the rest of a process's environment is either
/// session-specific (sockets, display, Hyprland's exec token) or may hold
/// secrets. These are what browser launchers such as Arch's
/// `/usr/bin/chromium` set before running the real binary, which is what
/// capture records and restore runs; `CHROME_DESKTOP` decides the class of
/// the browser's windows on Wayland.
pub const CAPTURED_ENV: &[&str] = &["CHROME_DESKTOP", "CHROME_WRAPPER", "CHROME_VERSION_EXTRA"];

/// Environment variables read only to find a window's desktop entry (see
/// [`crate::desktop::resolve`]); never set on relaunch.
pub const DESKTOP_ENV: &[&str] = &[
    "APPIMAGE",
    "FLATPAK_ID",
    "SNAP_INSTANCE_NAME",
    "SNAP_NAME",
    "SteamAppId",
    "SteamGameId",
];

/// The [`CAPTURED_ENV`] variables in raw `/proc/<pid>/environ` bytes.
pub fn pick_env(raw: &[u8]) -> BTreeMap<String, String> {
    pick_vars(raw, CAPTURED_ENV)
}

/// [`CAPTURED_ENV`] plus any user-configured `extra` variable names.
pub fn pick_env_with_extra(raw: &[u8], extra: &[String]) -> BTreeMap<String, String> {
    if extra.is_empty() {
        return pick_env(raw);
    }
    let mut names: Vec<&str> = CAPTURED_ENV.to_vec();
    for k in extra {
        if !k.is_empty() && !names.contains(&k.as_str()) {
            names.push(k.as_str());
        }
    }
    pick_vars(raw, &names)
}

/// The variables named in `names` in raw `/proc/<pid>/environ` bytes.
pub fn pick_vars(raw: &[u8], names: &[&str]) -> BTreeMap<String, String> {
    raw.split(|b| *b == 0)
        .filter_map(|kv| {
            let kv = std::str::from_utf8(kv).ok()?;
            let (k, v) = kv.split_once('=')?;
            names.contains(&k).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// Whether `/proc/<pid>/environ` holds nothing readable. Chromium and
/// Electron move their environment elsewhere and reuse its memory for the
/// rewritten command line, which leaves the file full of NULs.
pub fn environ_blank(raw: &[u8]) -> bool {
    raw.iter().all(|b| *b == 0)
}

/// The crash handler a Chromium-family browser started, from its child
/// processes' `--crashpad-handler-pid=<pid>` argument. The handler is its
/// own executable, so it keeps the environment the browser started with.
pub fn crashpad_handler_pid<'a>(children: impl IntoIterator<Item = &'a [String]>) -> Option<i32> {
    children.into_iter().flatten().find_map(|a| {
        a.strip_prefix("--crashpad-handler-pid=")?
            .parse()
            .ok()
            .filter(|p| *p > 0)
    })
}

/// Raw `/proc/<pid>/environ` of process `pid`; for a process whose
/// environment is blank, that of its crash handler (found by scanning child
/// cmdlines only, stopping at the first match).
fn read_environ(pid: i32) -> Vec<u8> {
    let raw = fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
    if !environ_blank(&raw) {
        return raw;
    }
    for child in read_child_pids(pid) {
        let Ok(raw_cmd) = fs::read(format!("/proc/{child}/cmdline")) else {
            continue;
        };
        let argv = split_cmdline(&raw_cmd, None);
        if let Some(h) = crashpad_handler_pid([argv.as_slice()]) {
            if let Ok(env) = fs::read(format!("/proc/{h}/environ")) {
                return env;
            }
        }
    }
    Vec::new()
}

/// The Flatpak app a process runs in, from its sandbox's `/.flatpak-info` or
/// (when `/proc/<pid>/root` is unreadable) `/proc/<pid>/cgroup`.
fn read_flatpak_app(pid: i32) -> Option<String> {
    if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/root/.flatpak-info")) {
        if let Some(id) = desktop::flatpak_info_app(&text) {
            return Some(id);
        }
    }
    fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .ok()
        .and_then(|c| desktop::flatpak_id_from_cgroup(&c))
}

/// Whether a workspace is a special (scratchpad) one: `special` or
/// `special:<name>`. Named workspaces (`name:foo`, ids from -1337 down) and
/// numbered ones are ordinary.
pub fn is_special_workspace(name: &str) -> bool {
    name == "special" || name.starts_with("special:")
}

/// Whether a process command line belongs to a screensaver (such as Omarchy's
/// arcade QML screensaver launched with `--screensaver`). Screensavers are
/// transient idle overlays and must never pollute saved layouts.
pub fn is_screensaver_argv(argv: &[String]) -> bool {
    argv.iter().any(|a| {
        a == "--screensaver"
            || a.contains("omarchy-arcade-screensavers")
            || a.contains("omarchy-launch-screensaver")
    })
}

/// Nested Hyprland class used by Omarchy's agent desktop window.
pub fn is_agent_desktop_class(class: &str) -> bool {
    class.eq_ignore_ascii_case("aquamarine")
}

fn agent_desktop_config_path(path: &str) -> bool {
    let p = path.replace('\\', "/");
    p.ends_with("/desktop.lua")
        && (p.contains("/omarchy_computer/")
            || p.contains("/computer/desktop.lua")
            || p.ends_with("computer/desktop.lua"))
}

/// Whether argv starts Omarchy's nested agent compositor (`Hyprland -c
/// …/desktop.lua`). Replaying that command line skips the private D-Bus
/// and `NOTIFY_SOCKET` unset that Omarchy uses when it starts the desktop.
pub fn is_agent_desktop_argv(argv: &[String]) -> bool {
    let Some(prog) = argv.first() else {
        return false;
    };
    let base = prog.rsplit(['/', '\\']).next().unwrap_or(prog);
    if !base.eq_ignore_ascii_case("Hyprland") && !base.eq_ignore_ascii_case("start-hyprland") {
        return false;
    }
    argv.iter().any(|a| agent_desktop_config_path(a))
        || argv
            .windows(2)
            .any(|w| (w[0] == "-c" || w[0] == "--config") && agent_desktop_config_path(&w[1]))
}

/// Windows that belong to Omarchy's nested agent desktop. Never captured
/// or restored: Omarchy starts that compositor on demand.
pub fn is_agent_desktop_window(w: &WindowEntry) -> bool {
    is_agent_desktop_class(&w.class)
        || is_agent_desktop_class(&w.initial_class)
        || is_agent_desktop_argv(&w.launch.argv)
}

/// Assign sequential 1-based group IDs and 0-based tab indices from Hyprland's
/// `Client.grouped` address lists. Only groups with ≥2 captured windows are
/// recorded.
pub fn assign_groups(addresses: &[String], grouped: &[Vec<String>], windows: &mut [WindowEntry]) {
    let mut next_id: u32 = 1;
    let mut by_key: HashMap<Vec<String>, u32> = HashMap::new();
    let mut member_counts: HashMap<u32, usize> = HashMap::new();
    let mut assigned: Vec<Option<(u32, usize)>> = Vec::with_capacity(windows.len());
    for (addr, grp) in addresses.iter().zip(grouped.iter()) {
        if grp.len() < 2 {
            assigned.push(None);
            continue;
        }
        let mut key = grp.clone();
        key.sort();
        let gid = *by_key.entry(key).or_insert_with(|| {
            let id = next_id;
            next_id += 1;
            id
        });
        let idx = grp.iter().position(|a| a == addr).unwrap_or(0);
        *member_counts.entry(gid).or_default() += 1;
        assigned.push(Some((gid, idx)));
    }
    for (w, info) in windows.iter_mut().zip(assigned) {
        if let Some((gid, idx)) = info {
            if member_counts.get(&gid).copied().unwrap_or(0) >= 2 {
                w.group = Some(gid);
                w.group_index = Some(idx);
            }
        }
    }
}

/// Whether a window is captured at all.
pub fn should_capture(c: &hypr::Client, cfg: &Config) -> bool {
    c.mapped
        && !c.hidden
        && !cfg.is_ignored(&c.class)
        && !cfg.is_title_ignored(&c.title)
        && !is_agent_desktop_class(&c.class)
        && !is_agent_desktop_class(&c.initial_class)
        && (cfg.capture_special_workspaces || !is_special_workspace(&c.workspace.name))
}

#[derive(Hash, PartialEq, Eq)]
enum LaunchGroup {
    Process(i32),
    BrowserNormal(i32),
}

fn launch_group(w: &WindowEntry) -> Option<LaunchGroup> {
    if w.launch.terminal.is_some() {
        return None;
    }
    match &w.launch.browser {
        Some(BrowserWindow::Normal) => Some(LaunchGroup::BrowserNormal(w.pid)),
        Some(_) => None,
        None => Some(LaunchGroup::Process(w.pid)),
    }
}

/// Mark windows another entry already relaunches. Terminal windows and
/// browser web app windows are each relaunched on their own. Of the normal
/// windows of a browser process only the first is launched (the browser's
/// session restore brings back the rest), and for any other process only its
/// first window is by its command line; the rest come back only through an
/// app's new-window command (see [`crate::new_window::assign`]). Independent
/// of where web app and normal windows sit in the list.
pub fn mark_secondary(windows: &mut [WindowEntry]) {
    let mut seen = HashSet::new();
    for w in windows.iter_mut() {
        w.secondary = launch_group(w).is_some_and(|k| !seen.insert(k));
    }
}

pub fn snapshot(name: &str) -> Result<Layout> {
    snapshot_with(name, &Config::load()?)
}

pub fn snapshot_with(name: &str, cfg: &Config) -> Result<Layout> {
    let monitors = hypr::monitors()?;
    let clients = hypr::clients()?;
    // Older Hyprland has no `tiledLayout`; leave it unrecorded then.
    let layouts: Vec<(i32, String)> = hypr::workspaces()
        .map(|ws| {
            ws.into_iter()
                .filter(|w| !w.tiled_layout.is_empty())
                .map(|w| (w.id, w.tiled_layout))
                .collect()
        })
        .unwrap_or_default();

    let monitor_name = |id: i32| {
        monitors
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.name.clone())
            .unwrap_or_default()
    };

    let mut desktop_urls: Option<Vec<String>> = None;
    let mut desktop_entries: Option<Vec<DesktopEntry>> = None;
    let mut tmux_cache: Option<Vec<(i32, String)>> = None;
    let mut gecko_profiles: HashMap<i32, Option<std::path::PathBuf>> = HashMap::new();
    let mut herdr_captured = false;
    let mut envs: HashMap<i32, Vec<u8>> = HashMap::new();
    let mut exes: HashMap<i32, Option<String>> = HashMap::new();
    let mut argvs: HashMap<i32, Vec<String>> = HashMap::new();
    let mut cwds: HashMap<i32, Option<String>> = HashMap::new();
    let mut claimed_shells: HashMap<i32, HashSet<i32>> = HashMap::new();
    let mut windows = Vec::new();
    let mut captured_addrs: Vec<String> = Vec::new();
    let mut captured_groups: Vec<Vec<String>> = Vec::new();
    for c in clients {
        if !should_capture(&c, cfg) {
            continue;
        }
        let exe = exes.entry(c.pid).or_insert_with(|| read_exe(c.pid)).clone();
        let argv = argvs
            .entry(c.pid)
            .or_insert_with(|| read_argv_with_exe(c.pid, exe.as_deref()))
            .clone();
        if is_screensaver_argv(&argv) || is_agent_desktop_argv(&argv) {
            continue;
        }
        let cwd = cwds.entry(c.pid).or_insert_with(|| read_cwd(c.pid)).clone();
        let environ = envs.entry(c.pid).or_insert_with(|| read_environ(c.pid));
        let mut launch = Launch {
            argv,
            cwd,
            env: BTreeMap::new(),
            ..Default::default()
        };
        let program_names: Vec<&str> = launch
            .argv
            .first()
            .map(String::as_str)
            .into_iter()
            .chain(exe.as_deref())
            .collect();
        let vars = pick_vars(environ, DESKTOP_ENV);
        let flatpak_id = vars
            .get("FLATPAK_ID")
            .cloned()
            .or_else(|| read_flatpak_app(c.pid));
        let snap_name = vars
            .get("SNAP_INSTANCE_NAME")
            .or_else(|| vars.get("SNAP_NAME"))
            .map(String::as_str);
        let is_packaged = flatpak_id.is_some()
            || snap_name.is_some()
            || program_names.iter().any(|p| desktop::in_appimage_mount(p));

        let mut gecko_cleaned: Option<Vec<String>> = None;
        let mut terminal_rewritten: Option<Vec<String>> = None;
        if !is_packaged && (cfg.is_terminal(&c.class) || cfg.is_terminal(&c.initial_class)) {
            let kind = TerminalKind::from_program(&program_names);
            let runs_direct_cmd = terminal::has_command(kind, &launch.argv);
            let claimed = claimed_shells.entry(c.pid).or_default();
            let (hint, direct_agent) = terminal_hint(
                c.pid,
                kind,
                &c.title,
                cfg,
                &mut tmux_cache,
                claimed,
                runs_direct_cmd,
            );
            if runs_direct_cmd {
                terminal_rewritten = terminal::rewrite_agent_argv(
                    kind,
                    &launch.argv,
                    direct_agent.live(),
                    direct_agent.cursor,
                );
            }
            launch.terminal = Some(hint);
        } else if !is_packaged && browser::is_chromium_browser(&program_names) {
            let entries = desktop_entries.get_or_insert_with(desktop::load_entries);
            let urls = desktop_urls.get_or_insert_with(|| desktop::webapp_urls(entries));
            launch.browser = Some(browser::classify(&c.class, &launch.argv, urls));
        } else if !is_packaged && crate::gecko::is_gecko_browser(&program_names) {
            let profile_dir = gecko_profiles
                .entry(c.pid)
                .or_insert_with(|| crate::gecko::detect_profile_dir(c.pid, &launch.argv))
                .clone();
            let explicit_profile = crate::gecko::profile_from_argv(&launch.argv);
            gecko_cleaned = Some(crate::gecko::relaunch_argv(
                &launch.argv,
                explicit_profile.as_deref(),
            ));
            if profile_dir
                .as_deref()
                .is_some_and(crate::gecko::session_restore_enabled)
            {
                launch.browser = Some(BrowserWindow::Normal);
            }
        } else {
            let steam_app_id = vars
                .get("SteamAppId")
                .filter(|v| !v.is_empty() && v.as_str() != "0")
                .or_else(|| vars.get("SteamGameId"))
                .map(String::as_str);
            let facts = WindowFacts {
                class: &c.class,
                initial_class: &c.initial_class,
                programs: &program_names,
                appimage: vars.get("APPIMAGE").map(String::as_str),
                flatpak_id: flatpak_id.as_deref(),
                snap_name,
                steam_app_id,
                dbus_service: launch.argv.iter().any(|a| a == "--gapplication-service"),
            };
            let entries = desktop_entries.get_or_insert_with(desktop::load_entries);
            launch.desktop = desktop::resolve(&facts, entries);
            if let Some(d) = launch.desktop.as_mut() {
                if cfg.prefers_desktop_relaunch(&c.class, &c.initial_class, d.id.as_deref()) {
                    d.relaunch = true;
                }
            }
        }
        let desktop_id = launch.desktop.as_ref().and_then(|d| d.id.as_deref());
        let extra_env = cfg.extra_capture_env_for(&c.class, &c.initial_class, desktop_id);
        launch.env = pick_env_with_extra(environ, &extra_env);
        if !herdr_captured
            && cfg.restore_herdr_sessions
            && crate::herdr::is_herdr_window(&c.class, &c.initial_class, &program_names)
        {
            launch.herdr =
                crate::herdr::capture_panes(cfg, &mut tmux_cache, read_tmux_clients, read_zellij_env);
            herdr_captured = true;
        }
        if let Some(cleaned) = gecko_cleaned {
            launch.argv = cleaned;
        } else if let Some(rewritten) = terminal_rewritten {
            launch.argv = rewritten;
        }
        let tiled_layout = layouts
            .iter()
            .find(|(id, _)| *id == c.workspace.id)
            .map(|(_, l)| l.clone());
        captured_addrs.push(c.address);
        captured_groups.push(c.grouped);
        windows.push(WindowEntry {
            class: c.class,
            initial_class: c.initial_class,
            title: c.title,
            workspace_id: c.workspace.id,
            workspace_name: c.workspace.name,
            monitor: monitor_name(c.monitor),
            floating: c.floating,
            pinned: c.pinned,
            fullscreen: c.fullscreen,
            at: c.at,
            size: c.size,
            pid: c.pid,
            launch,
            secondary: false,
            disabled: false,
            tiled_layout,
            group: None,
            group_index: None,
        });
    }
    assign_groups(&captured_addrs, &captured_groups, &mut windows);
    mark_secondary(&mut windows);
    enrich_gecko_multi_profiles(&mut windows, &gecko_profiles);
    enrich_editor_projects(&mut windows);
    crate::new_window::assign(&mut windows, cfg);
    windows.sort_by_key(|w| (w.workspace_id, w.at, w.group_index.unwrap_or(0)));

    Ok(Layout {
        schema: SCHEMA,
        name: name.to_string(),
        saved_at: chrono::Utc::now(),
        monitors: monitors
            .into_iter()
            .map(|m| MonitorInfo {
                id: m.id,
                name: m.name,
                width: m.width,
                height: m.height,
                x: m.x,
                y: m.y,
                scale: m.scale,
                transform: m.transform,
                active_workspace_id: Some(m.active_workspace.id),
                active_workspace_name: (!m.active_workspace.name.is_empty())
                    .then_some(m.active_workspace.name),
                focused: m.focused,
            })
            .collect(),
        windows,
        on_enter: None,
        on_leave: None,
    })
}

/// When two or more distinct Gecko profile directories are open in the same
/// session, ensure each Gecko process's launch argv carries `--profile <dir>`
/// and `--new-instance` so they reopen into separate instances/profiles
/// instead of colliding over Gecko's remote protocol.
fn enrich_gecko_multi_profiles(
    windows: &mut [WindowEntry],
    gecko_profiles: &HashMap<i32, Option<std::path::PathBuf>>,
) {
    let distinct: HashSet<&std::path::Path> = gecko_profiles
        .values()
        .filter_map(|p| p.as_deref())
        .collect();
    if distinct.len() < 2 {
        return;
    }
    for w in windows.iter_mut() {
        if let Some(Some(prof)) = gecko_profiles.get(&w.pid) {
            w.launch.argv = crate::gecko::relaunch_argv_with_options(&w.launch.argv, Some(prof), true);
        }
    }
}

/// Enrich IDE / editor windows (Zed, VS Code, Cursor, VSCodium, Windsurf,
/// Neovide) with their open project folder so multi-window editor sessions
/// reopen each project on its saved workspace.
fn enrich_editor_projects(windows: &mut [WindowEntry]) {
    let mut zed_paths: Option<Vec<String>> = None;
    let mut vscode_cache: HashMap<&'static str, Vec<String>> = HashMap::new();
    let home = std::env::var("HOME").ok();

    for w in windows.iter_mut() {
        let prog_slice: Vec<&str> = w.launch.argv.first().map(String::as_str).into_iter().collect();
        let Some(kind) =
            crate::editor::EditorKind::detect(&w.class, &w.initial_class, &prog_slice)
        else {
            continue;
        };
        if kind == crate::editor::EditorKind::Zed {
            w.launch.argv = crate::editor::clean_zed_argv(&w.launch.argv);
        }
        if kind == crate::editor::EditorKind::Neovide {
            if !w.secondary && !crate::editor::argv_has_path_arg(&w.launch.argv) {
                if let Some(cwd) = w.launch.cwd.as_deref() {
                    if home.as_deref() != Some(cwd) && std::path::Path::new(cwd).is_dir() {
                        w.launch.argv = crate::editor::launch_argv_for_project(
                            kind,
                            &w.launch.argv,
                            cwd,
                            false,
                        );
                    }
                }
            }
            continue;
        }
        let candidates: &[String] = match kind {
            crate::editor::EditorKind::Zed => zed_paths
                .get_or_insert_with(|| {
                    crate::editor::zed_recent_paths()
                        .into_iter()
                        .filter(|p| std::path::Path::new(p).exists())
                        .collect()
                })
                .as_slice(),
            crate::editor::EditorKind::VsCode => vscode_cache
                .entry("Code")
                .or_insert_with(|| {
                    crate::editor::vscode_open_paths(kind)
                        .into_iter()
                        .filter(|p| std::path::Path::new(p).exists())
                        .collect()
                })
                .as_slice(),
            crate::editor::EditorKind::VsCodeOss => vscode_cache
                .entry("Code - OSS")
                .or_insert_with(|| {
                    crate::editor::vscode_open_paths(kind)
                        .into_iter()
                        .filter(|p| std::path::Path::new(p).exists())
                        .collect()
                })
                .as_slice(),
            crate::editor::EditorKind::Cursor => vscode_cache
                .entry("Cursor")
                .or_insert_with(|| {
                    crate::editor::vscode_open_paths(kind)
                        .into_iter()
                        .filter(|p| std::path::Path::new(p).exists())
                        .collect()
                })
                .as_slice(),
            crate::editor::EditorKind::VsCodium => vscode_cache
                .entry("VSCodium")
                .or_insert_with(|| {
                    crate::editor::vscode_open_paths(kind)
                        .into_iter()
                        .filter(|p| std::path::Path::new(p).exists())
                        .collect()
                })
                .as_slice(),
            crate::editor::EditorKind::Windsurf => vscode_cache
                .entry("Windsurf")
                .or_insert_with(|| {
                    crate::editor::vscode_open_paths(kind)
                        .into_iter()
                        .filter(|p| std::path::Path::new(p).exists())
                        .collect()
                })
                .as_slice(),
            crate::editor::EditorKind::Neovide => &[],
        };
        let Some(project) = crate::editor::match_project_for_title(&w.title, candidates) else {
            continue;
        };
        if !w.secondary {
            if !crate::editor::argv_has_path_arg(&w.launch.argv) {
                w.launch.argv =
                    crate::editor::launch_argv_for_project(kind, &w.launch.argv, &project, false);
            }
        } else if w.launch.new_window.is_none() {
            w.launch.new_window = Some(crate::model::NewWindow {
                argv: crate::editor::launch_argv_for_project(kind, &w.launch.argv, &project, true),
            });
        }
    }
}

/// Filter a full session snapshot down to a single workspace (a "workspace
/// template") keeping only its windows and referenced monitor(s).
pub fn filter_to_workspace(mut layout: Layout, ws_id: i32) -> Result<Layout> {
    layout.windows.retain(|w| w.workspace_id == ws_id);
    if layout.windows.is_empty() {
        anyhow::bail!("workspace {ws_id} has no capturable windows");
    }
    // The window responsible for launching a process may be on another
    // workspace. Keep existing leaders even if sorting put them last, then
    // promote one retained window per group that lost its leader.
    let mut leaders: HashSet<_> = layout
        .windows
        .iter()
        .filter(|w| !w.secondary)
        .filter_map(launch_group)
        .collect();
    for w in &mut layout.windows {
        if w.secondary && launch_group(w).is_some_and(|key| leaders.insert(key)) {
            w.secondary = false;
            // Clear any secondary new-window helper so the promoted leader
            // replays its primary argv (e.g. an editor's captured project dir).
            w.launch.new_window = None;
        }
    }
    let used_mons: HashSet<String> = layout
        .windows
        .iter()
        .map(|w| w.monitor.clone())
        .filter(|m| !m.is_empty())
        .collect();
    if !used_mons.is_empty() {
        layout.monitors.retain(|m| used_mons.contains(&m.name));
    }
    Ok(layout)
}

/// Capture a single workspace as a reusable template. When `ws_id` is `None`,
/// captures the focused monitor's active workspace.
pub fn snapshot_workspace(name: &str, ws_id: Option<i32>, cfg: &Config) -> Result<Layout> {
    let full = snapshot_with(name, cfg)?;
    let target_ws = match ws_id {
        Some(id) => id,
        None => full
            .monitors
            .iter()
            .find(|m| m.focused)
            .or_else(|| full.monitors.first())
            .and_then(|m| m.active_workspace_id)
            .ok_or_else(|| anyhow::anyhow!("could not determine the focused workspace"))?,
    };
    filter_to_workspace(full, target_ws)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_cmdline_preserves_flag_spaces_and_exe_boundary() {
        assert_eq!(
            split_cmdline(
                b"/opt/google/chrome/chrome --profile-directory=Profile 1 --user-data-dir=/home/u/My Chrome --no-first-run\0",
                Some("/opt/google/chrome/chrome"),
            ),
            vec![
                "/opt/google/chrome/chrome",
                "--profile-directory=Profile 1",
                "--user-data-dir=/home/u/My Chrome",
                "--no-first-run",
            ]
        );
        // `/opt/app` must not match `/opt/app-v2`.
        assert_eq!(
            split_cmdline(b"/opt/app-v2 --flag\0", Some("/opt/app")),
            vec!["/opt/app-v2", "--flag"]
        );
    }
    use crate::browser::UrlSource;
    use crate::terminal::ProcStat;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn cmdline_nul_separated() {
        assert_eq!(
            split_cmdline(
                b"alacritty\0--working-directory=/home/u\0",
                Some("/usr/bin/alacritty")
            ),
            v(&["alacritty", "--working-directory=/home/u"])
        );
        // A single NUL-separated argument with a space in it, no exe match.
        assert_eq!(
            split_cmdline(b"bash\0-c\0echo hi\0", None),
            v(&["bash", "-c", "echo hi"])
        );
        assert!(split_cmdline(b"", None).is_empty());
    }

    #[test]
    fn cmdline_chromium_space_joined() {
        let raw = b"/usr/lib/chromium/chromium --ozone-platform=wayland --app=https://x.com/\0";
        assert_eq!(
            split_cmdline(raw, Some("/usr/lib/chromium/chromium")),
            v(&[
                "/usr/lib/chromium/chromium",
                "--ozone-platform=wayland",
                "--app=https://x.com/"
            ])
        );
        // Without the exe, plain whitespace splitting.
        assert_eq!(split_cmdline(raw, None).len(), 3);
    }

    #[test]
    fn env_allowlist() {
        let raw = b"HOME=/home/u\0CHROME_DESKTOP=chromium.desktop\0SECRET=x\0CHROME_VERSION_EXTRA=Arch Linux\0CHROME_WRAPPER=/usr/bin/chromium\0HL_EXEC_RULE_TOKEN=1\0junk\0";
        let env = pick_env(raw);
        assert_eq!(
            env.into_iter().collect::<Vec<_>>(),
            vec![
                ("CHROME_DESKTOP".to_string(), "chromium.desktop".to_string()),
                ("CHROME_VERSION_EXTRA".into(), "Arch Linux".into()),
                ("CHROME_WRAPPER".into(), "/usr/bin/chromium".into()),
            ]
        );
        assert!(pick_env(b"").is_empty());
    }

    #[test]
    fn blank_environ_and_crash_handler() {
        assert!(environ_blank(&[0; 64]));
        assert!(environ_blank(b""));
        assert!(!environ_blank(b"A=b\0"));
        // What /proc shows for a Chromium browser's children.
        let zygote = v(&[
            "/usr/lib/chromium/chromium",
            "--type=zygote",
            "--crashpad-handler-pid=4245",
            "--enable-crash-reporter=,Arch Linux",
        ]);
        let other = v(&["/usr/lib/chromium/chromium", "--type=utility"]);
        assert_eq!(
            crashpad_handler_pid([other.as_slice(), zygote.as_slice()]),
            Some(4245)
        );
        assert_eq!(crashpad_handler_pid([other.as_slice()]), None);
        let bad = v(&["x", "--crashpad-handler-pid=0", "--crashpad-handler-pid=z"]);
        assert_eq!(crashpad_handler_pid([bad.as_slice()]), None);
    }

    #[test]
    fn cmdline_exe_with_spaces() {
        let raw = b"/opt/Grok Bot/grok-bot --ozone-platform=wayland --enable-wayland-ime\0";
        assert_eq!(
            split_cmdline(raw, Some("/opt/Grok Bot/grok-bot (deleted)")),
            v(&[
                "/opt/Grok Bot/grok-bot",
                "--ozone-platform=wayland",
                "--enable-wayland-ime"
            ])
        );
        // No arguments at all: the path stays whole.
        assert_eq!(
            split_cmdline(b"/opt/Grok Bot/grok-bot\0", Some("/opt/Grok Bot/grok-bot")),
            v(&["/opt/Grok Bot/grok-bot"])
        );
    }

    fn client(class: &str, ws_id: i32, ws_name: &str) -> hypr::Client {
        serde_json::from_value(serde_json::json!({
            "address": "0x1", "mapped": true, "hidden": false, "at": [0, 0], "size": [10, 10],
            "workspace": {"id": ws_id, "name": ws_name}, "floating": false, "monitor": 0,
            "class": class, "title": "", "initialClass": class, "initialTitle": "", "pid": 1,
        }))
        .unwrap()
    }

    #[test]
    fn workspaces_and_ignore_list() {
        let cfg = Config::default();
        assert!(should_capture(&client("kitty", 3, "3"), &cfg));
        // Named workspaces have ids from -1337 down; special ones from -99.
        assert!(should_capture(&client("kitty", -1337, "name:mail"), &cfg));
        assert!(should_capture(&client("kitty", -98, "special:magic"), &cfg));
        assert!(should_capture(&client("kitty", -99, "special"), &cfg));
        assert!(!should_capture(&client("encore-ui", 1, "1"), &cfg));
        assert!(!should_capture(
            &client("org.omarchy.screensaver", -97, "special:screensaver"),
            &cfg
        ));
        assert!(!should_capture(
            &client("aquamarine", -96, "special:agent"),
            &cfg
        ));
        let replaced = Config {
            ignore_classes: vec!["steam*".into()],
            ..Config::default()
        };
        assert!(!should_capture(
            &client("aquamarine", -96, "special:agent"),
            &replaced
        ));
        let no_special = Config {
            capture_special_workspaces: false,
            ..Config::default()
        };
        assert!(!should_capture(
            &client("kitty", -98, "special:magic"),
            &no_special
        ));
        assert!(should_capture(
            &client("kitty", -1337, "name:mail"),
            &no_special
        ));
        assert!(!is_special_workspace("specialist"));
    }

    fn window(class: &str, pid: i32, browser: Option<BrowserWindow>) -> WindowEntry {
        WindowEntry {
            class: class.into(),
            pid,
            launch: Launch {
                argv: v(&["/usr/lib/chromium/chromium", "--app=https://x.com/"]),
                browser,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn x_app() -> Option<BrowserWindow> {
        Some(BrowserWindow::WebApp {
            url: "https://x.com/".into(),
            url_source: UrlSource::Process,
            profile: None,
        })
    }

    #[test]
    fn workspace_template_can_launch_the_windows_it_keeps() {
        use crate::restore::Method;

        let mut full = crate::store::testutil::layout("work", &[]);
        full.windows = vec![
            window("chromium", 7, Some(BrowserWindow::Normal)),
            window("notes", 8, None),
            window("chrome-x.com__-Default", 7, x_app()),
            window("chromium", 7, Some(BrowserWindow::Normal)),
            window("chromium", 7, Some(BrowserWindow::Normal)),
            window("notes", 8, None),
        ];
        for (i, w) in full.windows.iter_mut().enumerate() {
            w.workspace_id = if i < 2 { 1 } else { 2 };
        }
        mark_secondary(&mut full.windows);
        let template = filter_to_workspace(full, 2).unwrap();
        let methods: Vec<_> = template
            .windows
            .iter()
            .map(crate::restore::method)
            .collect();
        assert_eq!(
            methods,
            [
                Method::WebApp,
                Method::Browser,
                Method::BrowserSession,
                Method::Replay
            ]
        );
    }

    #[test]
    fn workspace_template_keeps_the_original_leader_even_when_sorted_last() {
        let mut full = crate::store::testutil::layout("work", &["code", "code"]);
        full.windows[1].pid = full.windows[0].pid;
        mark_secondary(&mut full.windows);
        crate::new_window::assign(&mut full.windows, &Config::default());
        full.windows.reverse();
        let template = filter_to_workspace(full, 1).unwrap();
        assert!(template.windows[0].secondary);
        assert!(template.windows[0].launch.new_window.is_some());
        assert!(!template.windows[1].secondary);

        // When the original leader lives on another workspace and a secondary
        // editor window is promoted, its `new_window` helper is cleared so the
        // promoted leader replays its primary argv (captured project folder).
        let mut split = crate::store::testutil::layout("work", &["code", "code"]);
        split.windows[1].pid = split.windows[0].pid;
        split.windows[0].workspace_id = 1;
        split.windows[1].workspace_id = 2;
        mark_secondary(&mut split.windows);
        crate::new_window::assign(&mut split.windows, &Config::default());
        assert!(split.windows[1].launch.new_window.is_some());
        let ws2 = filter_to_workspace(split, 2).unwrap();
        assert!(!ws2.windows[0].secondary);
        assert!(ws2.windows[0].launch.new_window.is_none());
    }

    #[test]
    fn secondary_with_web_app_first_or_last() {
        let orders = [
            vec![
                window("chrome-x.com__-Default", 7, x_app()),
                window("chromium", 7, Some(BrowserWindow::Normal)),
            ],
            vec![
                window("chromium", 7, Some(BrowserWindow::Normal)),
                window("chrome-x.com__-Default", 7, x_app()),
            ],
        ];
        for mut ws in orders {
            mark_secondary(&mut ws);
            assert!(
                ws.iter().all(|w| !w.secondary),
                "{:?}",
                ws.iter().map(|w| &w.class).collect::<Vec<_>>()
            );
            let cmds: HashSet<String> = ws
                .iter()
                .map(|w| w.launch.shell_command().unwrap())
                .collect();
            assert_eq!(cmds.len(), 2);
            assert!(cmds.contains("/usr/lib/chromium/chromium"));
            assert!(cmds.contains("/usr/lib/chromium/chromium --app=https://x.com/"));
        }
    }

    #[test]
    fn secondary_only_for_redundant_windows() {
        let mut ws = vec![
            window("chromium", 7, Some(BrowserWindow::Normal)),
            window("chrome-x.com__-Default", 7, x_app()),
            window("chromium", 7, Some(BrowserWindow::Normal)),
            window("chrome-x.com__-Default", 7, x_app()),
            window("chromium", 8, Some(BrowserWindow::Normal)),
            window("com.anthropic.Claude", 9, None),
            window("com.anthropic.Claude", 9, None),
            WindowEntry {
                pid: 10,
                launch: Launch {
                    argv: v(&["kitty"]),
                    terminal: Some(build_hint(
                        TerminalKind::Kitty,
                        None,
                        None,
                        &Config::default(),
                    )),
                    ..Default::default()
                },
                ..Default::default()
            },
            WindowEntry {
                pid: 10,
                launch: Launch {
                    argv: v(&["kitty"]),
                    terminal: Some(build_hint(
                        TerminalKind::Kitty,
                        None,
                        None,
                        &Config::default(),
                    )),
                    ..Default::default()
                },
                ..Default::default()
            },
        ];
        mark_secondary(&mut ws);
        let flags: Vec<bool> = ws.iter().map(|w| w.secondary).collect();
        assert_eq!(
            flags,
            vec![false, false, true, false, false, false, true, false, false]
        );
    }

    #[test]
    fn later_windows_of_a_known_app_get_its_new_window_command() {
        let plain = |class: &str, pid: i32| WindowEntry {
            class: class.into(),
            initial_class: class.into(),
            pid,
            launch: Launch {
                argv: v(&["nautilus", "--gapplication-service"]),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ws = vec![
            plain("org.gnome.Nautilus", 3),
            plain("org.gnome.Nautilus", 3),
            plain("org.gnome.Nautilus", 3),
            plain("com.anthropic.Claude", 9),
            plain("com.anthropic.Claude", 9),
        ];
        mark_secondary(&mut ws);
        crate::new_window::assign(&mut ws, &Config::default());
        let cmds: Vec<Option<String>> = ws.iter().map(|w| w.shell_command()).collect();
        assert_eq!(
            cmds,
            vec![
                Some("nautilus --gapplication-service".into()),
                Some("nautilus --new-window".into()),
                Some("nautilus --new-window".into()),
                Some("nautilus --gapplication-service".into()),
                Some("nautilus --gapplication-service".into()),
            ]
        );
        assert_eq!(
            ws.iter()
                .map(crate::new_window::relaunched)
                .collect::<Vec<_>>(),
            vec![true, true, true, true, false]
        );
    }

    fn proc(pid: i32, comm: &str, argv: &[&str], cwd: &str) -> Proc {
        Proc {
            stat: ProcStat {
                pid,
                comm: comm.into(),
                ppid: 1,
                pgrp: pid,
                session: pid,
                tty_nr: 1,
                tpgid: pid,
            },
            argv: v(argv),
            cwd: Some(cwd.into()),
        }
    }

    #[test]
    fn terminal_hint_and_relaunch() {
        let shell = proc(5128, "bash", &["-bash"], "/home/u/Projects/encore");
        let fg = proc(
            900,
            "claude",
            &["/home/u/.local/bin/claude", "--resume"],
            "/home/u/Projects/encore",
        );

        // Default config: hint recorded, foreground not relaunched.
        let hint = build_hint(
            TerminalKind::Alacritty,
            Some(&shell),
            Some(&fg),
            &Config::default(),
        );
        assert_eq!(hint.shell.as_deref(), Some("bash"));
        assert_eq!(
            hint.foreground.as_ref().map(|f| f.name.as_str()),
            Some("claude")
        );
        assert!(!hint.relaunch_foreground);
        let launch = Launch {
            argv: v(&["alacritty", "--working-directory=/home/u"]),
            cwd: Some("/home/u".into()),
            terminal: Some(hint),
            ..Default::default()
        };
        assert_eq!(
            launch.shell_command().unwrap(),
            "cd /home/u/Projects/encore && exec alacritty --working-directory=/home/u/Projects/encore"
        );

        // Allowlisted: relaunched with the terminal's run flag.
        let cfg = Config {
            relaunch_foreground: v(&["claude"]),
            ..Config::default()
        };
        let hint = build_hint(TerminalKind::Alacritty, Some(&shell), Some(&fg), &cfg);
        assert!(hint.relaunch_foreground);
        let launch = Launch {
            terminal: Some(hint),
            ..launch
        };
        assert_eq!(
            launch.shell_command().unwrap(),
            "cd /home/u/Projects/encore && exec alacritty --working-directory=/home/u/Projects/encore -e /home/u/.local/bin/claude --resume"
        );

        // No shell found: the terminal's own argv and cwd, as before.
        let hint = build_hint(TerminalKind::Alacritty, None, None, &cfg);
        let launch = Launch {
            terminal: Some(hint),
            ..launch
        };
        assert_eq!(
            launch.shell_command().unwrap(),
            "cd /home/u && exec alacritty --working-directory=/home/u"
        );
    }

    #[test]
    fn screensaver_argv_is_filtered() {
        assert!(is_screensaver_argv(&v(&[
            "qml6",
            "/home/u/.local/share/omarchy-arcade-screensavers/shared/WindowPreview.qml",
            "--screensaver",
            "--fullscreen"
        ])));
        assert!(is_screensaver_argv(&v(&["omarchy-launch-screensaver"])));
        assert!(!is_screensaver_argv(&v(&["qml6", "/home/u/app/Main.qml"])));
    }

    #[test]
    fn agent_desktop_is_never_captured_or_relaunched() {
        assert!(is_agent_desktop_class("aquamarine"));
        assert!(is_agent_desktop_argv(&v(&[
            "Hyprland",
            "-c",
            "/usr/share/omarchy/default/computer/omarchy_computer/desktop.lua"
        ])));
        assert!(is_agent_desktop_argv(&v(&[
            "/usr/bin/Hyprland",
            "--config",
            "/home/u/omarchy/default/computer/desktop.lua"
        ])));
        assert!(!is_agent_desktop_argv(&v(&[
            "Hyprland",
            "-c",
            "/home/u/.config/hypr/hyprland.lua"
        ])));
        assert!(!is_agent_desktop_argv(&v(&["kitty"])));
        let mut w = WindowEntry {
            class: "aquamarine".into(),
            initial_class: "aquamarine".into(),
            launch: Launch {
                argv: v(&[
                    "Hyprland",
                    "-c",
                    "/usr/share/omarchy/default/computer/omarchy_computer/desktop.lua",
                ]),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(is_agent_desktop_window(&w));
        w.class = "kitty".into();
        w.initial_class = "kitty".into();
        w.launch.argv = v(&["kitty"]);
        assert!(!is_agent_desktop_window(&w));
    }

    #[test]
    fn groups_are_assigned_in_tab_order() {
        let mut ws = vec![
            WindowEntry { class: "foot".into(), ..Default::default() },
            WindowEntry { class: "firefox".into(), ..Default::default() },
            WindowEntry { class: "foot".into(), ..Default::default() },
        ];
        let addrs = v(&["0x1", "0x2", "0x3"]);
        let grouped = vec![
            v(&["0x3", "0x1"]),
            Vec::new(),
            v(&["0x3", "0x1"]),
        ];
        assign_groups(&addrs, &grouped, &mut ws);
        assert_eq!(ws[0].group, Some(1));
        assert_eq!(ws[0].group_index, Some(1));
        assert_eq!(ws[1].group, None);
        assert_eq!(ws[2].group, Some(1));
        assert_eq!(ws[2].group_index, Some(0));
    }

    #[test]
    fn multiplexer_reattach_for_tmux_and_zellij() {
        let shell = proc(5128, "bash", &["-bash"], "/home/u/proj");
        let tmux_fg = proc(901, "tmux: client", &["tmux"], "/home/u/proj");
        let clients = vec![(901, "work".to_string())];
        let hint = build_hint_with_mux(
            TerminalKind::Foot,
            Some(&shell),
            Some(&tmux_fg),
            &Config::default(),
            &clients,
            None,
        );
        assert_eq!(hint.multiplexer.as_deref(), Some("tmux:work"));
        assert!(hint.relaunch_foreground);
        assert_eq!(
            hint.foreground.as_ref().unwrap().argv,
            v(&["tmux", "new-session", "-A", "-s", "work"])
        );

        let zellij_fg = proc(902, "zellij", &["zellij", "attach", "dev"], "/home/u/proj");
        let hint = build_hint_with_mux(
            TerminalKind::Foot,
            Some(&shell),
            Some(&zellij_fg),
            &Config::default(),
            &[],
            None,
        );
        assert_eq!(hint.multiplexer.as_deref(), Some("zellij:dev"));
        assert!(hint.relaunch_foreground);
        assert_eq!(
            hint.foreground.as_ref().unwrap().argv,
            v(&["zellij", "attach", "-c", "dev"])
        );
    }
}
