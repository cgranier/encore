//! Terminal emulators: which shell belongs to a terminal window, what runs in
//! its foreground, and how to relaunch the terminal in the shell's directory.
//!
//! Everything here is pure; `capture` reads `/proc` and feeds the results in.

use serde::{Deserialize, Serialize};

/// Terminal emulators whose command-line flags Encore knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalKind {
    Alacritty,
    Kitty,
    Ghostty,
    Foot,
    WezTerm,
    Rio,
    Contour,
    Ptyxis,
    Konsole,
    GnomeConsole,
    /// A window configured as a terminal whose flags are unknown. Only the
    /// working directory of the relaunch (`cd`) is adjusted.
    Other,
}

/// Strip Nix `.foo-wrapped` wrapper prefix/suffix so program detection works
/// on NixOS / Nix home-manager installs too.
pub fn unwrap_program_name(name: &str) -> &str {
    let base = basename(name);
    if let Some(inner) = base.strip_prefix('.').and_then(|s| s.strip_suffix("-wrapped")) {
        inner
    } else {
        base
    }
}

impl TerminalKind {
    /// Identify the emulator from the file name of its argv[0] or exe.
    pub fn from_program(names: &[&str]) -> Self {
        for name in names {
            match unwrap_program_name(name) {
                "alacritty" => return Self::Alacritty,
                "kitty" => return Self::Kitty,
                "ghostty" => return Self::Ghostty,
                "foot" | "footclient" => return Self::Foot,
                "wezterm" | "wezterm-gui" => return Self::WezTerm,
                "rio" => return Self::Rio,
                "contour" => return Self::Contour,
                "ptyxis" => return Self::Ptyxis,
                "konsole" => return Self::Konsole,
                "kgx" | "gnome-console" => return Self::GnomeConsole,
                _ => {}
            }
        }
        Self::Other
    }

    /// Long and short options that set the working directory.
    fn dir_flags(self) -> &'static [&'static str] {
        match self {
            Self::Alacritty => &["--working-directory"],
            Self::Kitty => &["--directory", "--working-directory", "-d"],
            Self::Ghostty => &["--working-directory"],
            Self::Foot => &["--working-directory", "-D"],
            Self::WezTerm => &["--cwd"],
            Self::Rio => &["--working-dir"],
            Self::Contour => &["--working-directory"],
            Self::Ptyxis => &["--working-directory", "-d"],
            Self::Konsole => &["--workdir"],
            Self::GnomeConsole => &["--working-directory"],
            Self::Other => &[],
        }
    }

    /// Options that take a separate value, so the value is not mistaken for
    /// the start of a command (only matters for terminals with positional
    /// command arguments: kitty and foot).
    fn value_flags(self) -> &'static [&'static str] {
        match self {
            Self::Kitty => &[
                "-c",
                "--config",
                "-o",
                "--override",
                "--class",
                "--app-id",
                "--name",
                "-T",
                "--title",
                "-d",
                "--directory",
                "--working-directory",
                "--session",
                "--listen-on",
                "--start-as",
                "--instance-group",
                "--watcher",
                "--logo",
                "--logo-position",
                "--logo-alpha",
                "--detached-log",
                "--position",
                "--os-window-tag",
            ],
            Self::Foot => &[
                "-c",
                "--config",
                "-o",
                "--override",
                "-f",
                "--font",
                "-a",
                "--app-id",
                "-T",
                "--title",
                "-w",
                "--window-size-pixels",
                "-W",
                "--window-size-chars",
                "-t",
                "--term",
                "-D",
                "--working-directory",
                "-d",
                "--log-level",
                "--toplevel-tag",
            ],
            Self::Alacritty => &[
                "--working-directory",
                "--config-file",
                "--class",
                "-T",
                "--title",
                "-o",
                "--option",
                "--socket",
                "--embed",
            ],
            Self::Ghostty
            | Self::WezTerm
            | Self::Rio
            | Self::Contour
            | Self::Ptyxis
            | Self::Konsole
            | Self::GnomeConsole
            | Self::Other => &[],
        }
    }

    /// Whether a non-option argument starts the command to run.
    fn positional_command(self) -> bool {
        matches!(self, Self::Kitty | Self::Foot)
    }
}

pub fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A terminal's argv split into its own options and the command it runs
/// (the command part includes its marker, e.g. `-e`).
#[derive(Debug, PartialEq, Eq)]
struct Split<'a> {
    options: Vec<&'a str>,
    command: Vec<&'a str>,
}

/// Split `args` (argv without argv[0]) and drop every working-directory option.
fn split_args(kind: TerminalKind, args: &[String], strip_dir: bool) -> Split<'_> {
    let dir_flags = if strip_dir { kind.dir_flags() } else { &[] };
    let value_flags = kind.value_flags();
    let mut options = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let is_marker = match kind {
            TerminalKind::Alacritty => a == "-e" || a == "--command",
            TerminalKind::Ghostty => a == "-e" || a.starts_with("--command="),
            TerminalKind::Kitty => a == "--",
            TerminalKind::Foot => a == "-e" || a == "--",
            TerminalKind::WezTerm | TerminalKind::Ptyxis | TerminalKind::GnomeConsole => {
                a == "--"
            }
            TerminalKind::Rio | TerminalKind::Konsole => a == "-e",
            TerminalKind::Contour => a == "-e" || a == "--",
            TerminalKind::Other => false,
        };
        if is_marker || (kind.positional_command() && !a.starts_with('-')) {
            return Split {
                options,
                command: args[i..].iter().map(String::as_str).collect(),
            };
        }
        // `--flag=value`, `-Xvalue` and `--flag value` / `-X value`.
        if let Some(flag) = dir_flags.iter().find(|f| {
            a == **f
                || (a.starts_with(**f) && (a[f.len()..].starts_with('=') || !f.starts_with("--")))
        }) {
            i += if a == *flag { 2 } else { 1 };
            continue;
        }
        options.push(a);
        if value_flags.contains(&a) {
            if let Some(v) = args.get(i + 1) {
                options.push(v.as_str());
                i += 1;
            }
        }
        i += 1;
    }
    Split {
        options,
        command: Vec::new(),
    }
}

/// Whether the terminal was started with a command of its own (`-e btop`).
pub fn runs_command(kind: TerminalKind, argv: &[String]) -> bool {
    argv.len() > 1 && !split_args(kind, &argv[1..], false).command.is_empty()
}

/// Index in `argv` of the command a terminal was started with, after any
/// `-e` or `--` marker.
fn command_start(kind: TerminalKind, argv: &[String]) -> Option<usize> {
    if argv.len() < 2 {
        return None;
    }
    if kind == TerminalKind::Other {
        return argv[1..]
            .iter()
            .position(|a| a == "-e" || a == "--")
            .map(|i| i + 2)
            .filter(|&i| i < argv.len());
    }
    let command = split_args(kind, &argv[1..], false).command;
    let first = *command.first()?;
    let mut start = argv.len() - command.len();
    if first.starts_with("--command=") {
        return None;
    }
    if first.starts_with('-') {
        start += 1;
    }
    (start < argv.len()).then_some(start)
}

/// Whether `argv` starts a command, including terminals of unknown kind
/// that take one after `-e` or `--`.
pub fn has_command(kind: TerminalKind, argv: &[String]) -> bool {
    command_start(kind, argv).is_some()
}

/// Rewrite a terminal's direct-launch `argv` (such as Omarchy's
/// `omarchy-launch-tui --app-id=org.omarchy.agent -e sh -c '... exec "$@"' _ "◆ Antigravity" agy`
/// or `ghostty -e claude`) so restoring the window resumes the live coding agent
/// conversation (`session_id`) instead of starting a blank session.
pub fn rewrite_direct_agent_resume_argv(
    argv: &[String],
    agent_name: &str,
    session_id: &str,
) -> Option<Vec<String>> {
    if argv.len() < 2 || session_id.trim().is_empty() {
        return None;
    }
    let kind = TerminalKind::from_program(&[&argv[0]]);
    let live = crate::agent::LiveSession {
        agent: agent_name,
        id: session_id,
    };
    rewrite_agent_argv(kind, argv, Some(live), false)
}

/// Rewrite the coding agent a terminal was started with so that relaunching
/// it drops the initial prompt and reopens `live` when known (see
/// [`crate::agent`]). `None` when there is nothing to change.
pub fn rewrite_agent_argv(
    kind: TerminalKind,
    argv: &[String],
    live: Option<crate::agent::LiveSession<'_>>,
    cursor_alias: bool,
) -> Option<Vec<String>> {
    let start = command_start(kind, argv)?;
    crate::agent::rewrite_with(argv, start, live, cursor_alias)
}

/// The argv that reopens a terminal in `dir`, optionally running `run` inside
/// it. Any working-directory option in `argv` is replaced by `dir`; with no
/// `dir` the original option is kept. `run` is ignored when the terminal was
/// already started with a command, since relaunching that command reproduces
/// it.
pub fn relaunch_argv(
    kind: TerminalKind,
    argv: &[String],
    dir: Option<&str>,
    run: Option<&[String]>,
) -> Vec<String> {
    if argv.is_empty() || kind == TerminalKind::Other {
        return argv.to_vec();
    }
    let split = split_args(kind, &argv[1..], dir.is_some());
    let mut program = argv[0].clone();
    let mut options: Vec<String> = split.options.iter().map(|s| s.to_string()).collect();
    // A foot server hosts every window of its clients; reopen one window
    // through footclient instead of starting a second server.
    if kind == TerminalKind::Foot
        && options
            .iter()
            .any(|o| o == "--server" || o == "-s" || o.starts_with("--server="))
    {
        program = match argv[0].rsplit_once('/') {
            Some((dir, _)) => format!("{dir}/footclient"),
            None => "footclient".to_string(),
        };
        options.clear();
    }
    // Ghostty's `gtk-single-instance=true` (whether passed on CLI or set in
    // `~/.config/ghostty/config`) hands off over D-Bus, ignoring per-window
    // `--working-directory` and bypassing Hyprland's inline exec workspace rules.
    // Its systemd/D-Bus service also passes `--initial-window=false` so the
    // background daemon starts headless. Force a dedicated instance with
    // `--initial-window=true` on restore so every window opens and honors its
    // saved cwd, command, and target workspace/monitor.
    if kind == TerminalKind::Ghostty {
        let mut stripped = Vec::with_capacity(options.len());
        let mut i = 0;
        while i < options.len() {
            let o = options[i].as_str();
            if o == "--gtk-single-instance" || o == "--initial-window" {
                let has_sep_value = options.get(i + 1).is_some_and(|v| !v.starts_with('-'));
                i += if has_sep_value { 2 } else { 1 };
                continue;
            }
            if o.starts_with("--gtk-single-instance=") || o.starts_with("--initial-window=") {
                i += 1;
                continue;
            }
            stripped.push(options[i].clone());
            i += 1;
        }
        options = stripped;
        options.push("--gtk-single-instance=false".into());
        options.push("--initial-window=true".into());
    }
    let mut out = vec![program];
    if kind == TerminalKind::WezTerm
        && !options.iter().any(|o| o == "start")
        && (dir.is_some() || run.is_some_and(|r| !r.is_empty()))
    {
        out.extend(options);
        out.push("start".into());
    } else {
        out.extend(options);
    }
    if let Some(dir) = dir {
        let flag = kind.dir_flags()[0];
        out.push(format!("{flag}={dir}"));
    }
    if !split.command.is_empty() {
        out.extend(split.command.iter().map(|s| s.to_string()));
    } else if let Some(run) = run.filter(|r| !r.is_empty()) {
        match kind {
            TerminalKind::Alacritty
            | TerminalKind::Ghostty
            | TerminalKind::Rio
            | TerminalKind::Contour
            | TerminalKind::Konsole => out.push("-e".into()),
            TerminalKind::WezTerm | TerminalKind::Ptyxis | TerminalKind::GnomeConsole => {
                out.push("--".into())
            }
            // kitty and foot take the command as trailing arguments.
            _ => {}
        }
        out.extend(run.iter().cloned());
    }
    out
}

/// Parse `tmux list-clients -F "#{client_pid}\t#{session_name}"` output.
pub fn parse_tmux_clients(output: &str) -> Vec<(i32, String)> {
    output
        .lines()
        .filter_map(|line| {
            let (pid, session) = line.split_once('\t')?;
            let pid = pid.trim().parse::<i32>().ok()?;
            let session = session.trim();
            (!session.is_empty()).then(|| (pid, session.to_string()))
        })
        .collect()
}

/// Extract a Zellij session name from client argv (e.g. `zellij attach work`,
/// `zellij -s dev`, `zellij --session=dev`).
pub fn zellij_session_from_argv(argv: &[String]) -> Option<String> {
    let mut i = 1;
    while i < argv.len() {
        let a = argv[i].as_str();
        if let Some(val) = a.strip_prefix("--session=") {
            if !val.is_empty() {
                return Some(val.to_string());
            }
        } else if matches!(a, "-s" | "--session") {
            if let Some(val) = argv.get(i + 1).filter(|v| !v.is_empty() && !v.starts_with('-')) {
                return Some(val.clone());
            }
            i += 1;
        } else if matches!(a, "attach" | "a") {
            let mut j = i + 1;
            while j < argv.len() {
                let b = argv[j].as_str();
                if matches!(b, "-c" | "--create" | "-b" | "--create-background" | "-f" | "--force-run-commands") {
                    j += 1;
                    continue;
                }
                if !b.starts_with('-') && !b.is_empty() {
                    return Some(b.to_string());
                }
                break;
            }
        }
        i += 1;
    }
    None
}

/// Extract a tmux target session from client argv (e.g. `tmux attach -t work`,
/// `tmux new -s work`, `tmux new-session -As work`).
pub fn tmux_session_from_argv(argv: &[String]) -> Option<String> {
    let mut i = 1;
    while i < argv.len() {
        let a = argv[i].as_str();
        if matches!(a, "-t" | "-s") {
            if let Some(val) = argv.get(i + 1).filter(|v| !v.is_empty() && !v.starts_with('-')) {
                return Some(val.clone());
            }
            i += 1;
        } else if let Some(val) = a.strip_prefix("-t").or_else(|| a.strip_prefix("-s")) {
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
        i += 1;
    }
    None
}

/// If the foreground process is a `tmux` or `zellij` client, return
/// `(label, idempotent_reattach_argv)` such as
/// `("tmux:work", ["tmux", "new-session", "-A", "-s", "work"])` or
/// `("zellij:dev", ["zellij", "attach", "-c", "dev"])`.
pub fn multiplexer_reattach(
    fg_names: &[&str],
    fg_argv: &[String],
    fg_pid: i32,
    tmux_clients: &[(i32, String)],
    zellij_env: Option<&str>,
) -> Option<(String, Vec<String>)> {
    let is_tmux = fg_names
        .iter()
        .any(|n| unwrap_program_name(n) == "tmux" || n.starts_with("tmux:"));
    if is_tmux {
        let session = tmux_clients
            .iter()
            .find(|(pid, _)| *pid == fg_pid)
            .map(|(_, s)| s.clone())
            .or_else(|| tmux_session_from_argv(fg_argv))?;
        return Some((
            format!("tmux:{session}"),
            vec![
                "tmux".into(),
                "new-session".into(),
                "-A".into(),
                "-s".into(),
                session,
            ],
        ));
    }
    let is_zellij = fg_names.iter().any(|n| unwrap_program_name(n) == "zellij");
    if is_zellij {
        let session = zellij_session_from_argv(fg_argv)
            .or_else(|| zellij_env.filter(|s| !s.is_empty()).map(str::to_string))?;
        return Some((
            format!("zellij:{session}"),
            vec!["zellij".into(), "attach".into(), "-c".into(), session],
        ));
    }
    None
}

/// The fields of `/proc/<pid>/stat` that capture needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcStat {
    pub pid: i32,
    pub comm: String,
    pub ppid: i32,
    pub pgrp: i32,
    pub session: i32,
    pub tty_nr: i32,
    /// Foreground process group of the controlling terminal, -1 if none.
    pub tpgid: i32,
}

/// Parse `/proc/<pid>/stat`. `comm` is in parentheses and may itself contain
/// spaces and parentheses, so split after the last `)`.
pub fn parse_stat(text: &str) -> Option<ProcStat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let pid = text[..open].trim().parse().ok()?;
    let comm = text.get(open + 1..close)?.to_string();
    let rest: Vec<&str> = text[close + 1..].split_whitespace().collect();
    // rest[0] is the state; then ppid, pgrp, session, tty_nr, tpgid.
    let field = |i: usize| rest.get(i).and_then(|s| s.parse().ok());
    Some(ProcStat {
        pid,
        comm,
        ppid: field(1)?,
        pgrp: field(2)?,
        session: field(3)?,
        tty_nr: field(4)?,
        tpgid: field(5)?,
    })
}

/// A process as read from `/proc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub stat: ProcStat,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
}

impl Proc {
    /// Names to match against the relaunch allowlist.
    pub fn names(&self) -> [&str; 2] {
        [
            self.argv.first().map(|a| basename(a)).unwrap_or(""),
            self.stat.comm.as_str(),
        ]
    }

    fn name(&self) -> String {
        let [argv0, comm] = self.names();
        if argv0.is_empty() { comm } else { argv0 }.to_string()
    }
}

/// The shells (pty session leaders) among a terminal's child processes.
pub fn shells(children: &[Proc]) -> Vec<&Proc> {
    children
        .iter()
        .filter(|p| p.stat.tty_nr != 0 && p.stat.session == p.stat.pid)
        .collect()
}

fn tilde(path: &str, home: Option<&str>) -> Option<String> {
    let home = home?.trim_end_matches('/');
    if home.is_empty() {
        return None;
    }
    if path == home {
        Some("~".into())
    } else {
        path.strip_prefix(home)
            .filter(|r| r.starts_with('/'))
            .map(|r| format!("~{r}"))
    }
}

fn title_matches_home(title: &str) -> bool {
    let t = title.trim();
    t == "~"
        || t.ends_with(":~")
        || t.ends_with(": ~")
        || t.ends_with(" ~")
        || t.ends_with(" — ~")
}

/// Pick the shell that belongs to a window. A terminal process with a single
/// shell is unambiguous. When one process hosts several windows (kitty
/// `--single-instance`, ghostty `gtk-single-instance=true`, a foot server),
/// fall back to the window title: the one shell whose directory or foreground
/// program name appears in it.
pub fn pick_shell<'a>(
    shells: &[&'a Proc],
    title: &str,
    foregrounds: &[Option<&Proc>],
    home: Option<&str>,
) -> Option<&'a Proc> {
    pick_shell_excluding(shells, title, foregrounds, home, None)
}

/// Like [`pick_shell`], skipping shell PIDs already claimed by earlier windows
/// of the same shared-PID terminal process, and falling back to the next
/// unclaimed shell when custom/pathless titles prevent title disambiguation.
pub fn pick_shell_excluding<'a>(
    shells: &[&'a Proc],
    title: &str,
    foregrounds: &[Option<&Proc>],
    home: Option<&str>,
    claimed: Option<&std::collections::HashSet<i32>>,
) -> Option<&'a Proc> {
    if shells.len() == 1 {
        return Some(shells[0]);
    }
    let is_claimed = |p: &Proc| claimed.is_some_and(|set| set.contains(&p.stat.pid));
    let matches: Vec<&Proc> = shells
        .iter()
        .zip(foregrounds.iter().chain(std::iter::repeat(&None)))
        .filter(|(shell, _)| !is_claimed(shell))
        .filter(|(shell, fg)| {
            let by_dir = shell.cwd.as_deref().is_some_and(|cwd| {
                title.contains(cwd)
                    || tilde(cwd, home).is_some_and(|t| {
                        if t == "~" {
                            title_matches_home(title)
                        } else {
                            title.contains(&t)
                        }
                    })
            });
            let by_fg = fg.is_some_and(|fg| {
                let name = fg.name();
                name.len() > 1
                    && title
                        .split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_' && c != '.')
                        .any(|w| w == name)
            });
            by_dir || by_fg
        })
        .map(|(shell, _)| *shell)
        .collect();
    match matches.as_slice() {
        [one] => Some(one),
        // When multiple shells match the title (e.g. two shells in the same
        // directory), they agree on `cwd`, so picking the first still restores
        // the right working directory.
        [first, rest @ ..] if first.cwd.is_some() && rest.iter().all(|s| s.cwd == first.cwd) => {
            Some(first)
        }
        // When tracking claimed shells across windows of a single-instance
        // terminal and custom titles hide paths, assign the next unclaimed
        // shell in PID order rather than dropping every window's cwd.
        [] if claimed.is_some() => shells
            .iter()
            .copied()
            .filter(|s| !is_claimed(s))
            .min_by_key(|s| s.stat.pid),
        _ => None,
    }
}

/// The process in the foreground of `shell`'s terminal, if it is not the
/// shell itself. `candidates` are processes that may lead the foreground
/// group (normally just `/proc/<tpgid>`); the group leader is preferred, else
/// any member of the group on the same terminal.
pub fn pick_foreground<'a>(shell: &ProcStat, candidates: &'a [Proc]) -> Option<&'a Proc> {
    if shell.tpgid <= 0 || shell.tpgid == shell.pgrp {
        return None;
    }
    let on_tty = |p: &&Proc| p.stat.tty_nr == shell.tty_nr && p.stat.pgrp == shell.tpgid;
    candidates
        .iter()
        .filter(on_tty)
        .find(|p| p.stat.pid == shell.tpgid)
        .or_else(|| candidates.iter().filter(on_tty).min_by_key(|p| p.stat.pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn proc(
        pid: i32,
        comm: &str,
        argv: &[&str],
        cwd: &str,
        tty: i32,
        session: i32,
        pgrp: i32,
        tpgid: i32,
    ) -> Proc {
        Proc {
            stat: ProcStat {
                pid,
                comm: comm.into(),
                ppid: 1,
                pgrp,
                session,
                tty_nr: tty,
                tpgid,
            },
            argv: v(argv),
            cwd: Some(cwd.into()),
        }
    }

    #[test]
    fn kind_from_program() {
        assert_eq!(
            TerminalKind::from_program(&["alacritty"]),
            TerminalKind::Alacritty
        );
        assert_eq!(
            TerminalKind::from_program(&["/usr/bin/kitty"]),
            TerminalKind::Kitty
        );
        assert_eq!(
            TerminalKind::from_program(&["xdg-terminal-exec", "/usr/bin/ghostty"]),
            TerminalKind::Ghostty
        );
        assert_eq!(
            TerminalKind::from_program(&["/usr/bin/footclient"]),
            TerminalKind::Foot
        );
        assert_eq!(
            TerminalKind::from_program(&["/usr/bin/wezterm-gui"]),
            TerminalKind::WezTerm
        );
        assert_eq!(
            TerminalKind::from_program(&["/nix/store/abc/.rio-wrapped"]),
            TerminalKind::Rio
        );
        assert_eq!(
            TerminalKind::from_program(&["/usr/bin/xterm"]),
            TerminalKind::Other
        );
        assert_eq!(
            relaunch_argv(
                TerminalKind::WezTerm,
                &v(&["wezterm-gui"]),
                Some("/home/u/proj"),
                Some(&v(&["nvim"]))
            ),
            v(&["wezterm-gui", "start", "--cwd=/home/u/proj", "--", "nvim"])
        );
        assert!(runs_command(
            TerminalKind::Ghostty,
            &v(&["ghostty", "--command=btop"])
        ));
    }

    #[test]
    fn alacritty_replaces_stale_directory() {
        let dir = Some("/home/u/Projects/encore");
        for stale in [
            &["alacritty", "--working-directory=/home/u"][..],
            &["alacritty", "--working-directory", "/home/u"],
        ] {
            assert_eq!(
                relaunch_argv(TerminalKind::Alacritty, &v(stale), dir, None),
                v(&["alacritty", "--working-directory=/home/u/Projects/encore"])
            );
        }
        // Other options survive, the command after -e is untouched.
        assert_eq!(
            relaunch_argv(
                TerminalKind::Alacritty,
                &v(&[
                    "alacritty",
                    "--class=TUI.float",
                    "--working-directory=/a",
                    "-e",
                    "btop",
                    "--working-directory=/x"
                ]),
                dir,
                Some(&v(&["nvim"])),
            ),
            v(&[
                "alacritty",
                "--class=TUI.float",
                "--working-directory=/home/u/Projects/encore",
                "-e",
                "btop",
                "--working-directory=/x"
            ])
        );
        // Opt-in foreground relaunch.
        assert_eq!(
            relaunch_argv(
                TerminalKind::Alacritty,
                &v(&["alacritty", "--title", "T"]),
                dir,
                Some(&v(&["nvim", "x.rs"]))
            ),
            v(&[
                "alacritty",
                "--title",
                "T",
                "--working-directory=/home/u/Projects/encore",
                "-e",
                "nvim",
                "x.rs"
            ])
        );
        assert!(runs_command(
            TerminalKind::Alacritty,
            &v(&["alacritty", "--command", "htop"])
        ));
        assert!(!runs_command(
            TerminalKind::Alacritty,
            &v(&["alacritty", "--class", "x"])
        ));
    }

    #[test]
    fn kitty_spellings() {
        let dir = Some("/w");
        for stale in [
            &["kitty", "-d", "/old"][..],
            &["kitty", "-d/old"],
            &["kitty", "--directory", "/old"],
            &["kitty", "--directory=/old"],
            &["kitty", "--working-directory=/old"],
        ] {
            assert_eq!(
                relaunch_argv(TerminalKind::Kitty, &v(stale), dir, None),
                v(&["kitty", "--directory=/w"])
            );
        }
        // A value-taking option is not mistaken for the command.
        let argv = v(&["kitty", "--class", "work", "-1", "--directory", "/old"]);
        assert!(!runs_command(TerminalKind::Kitty, &argv));
        assert_eq!(
            relaunch_argv(TerminalKind::Kitty, &argv, dir, Some(&v(&["htop"]))),
            v(&["kitty", "--class", "work", "-1", "--directory=/w", "htop"])
        );
        // Positional command: kept, the -d inside it untouched, run ignored.
        let argv = v(&["kitty", "-d", "/old", "ls", "-d", "/tmp"]);
        assert!(runs_command(TerminalKind::Kitty, &argv));
        assert_eq!(
            relaunch_argv(TerminalKind::Kitty, &argv, dir, Some(&v(&["htop"]))),
            v(&["kitty", "--directory=/w", "ls", "-d", "/tmp"])
        );
    }

    #[test]
    fn ghostty_spellings() {
        assert_eq!(
            relaunch_argv(
                TerminalKind::Ghostty,
                &v(&[
                    "ghostty",
                    "--gtk-single-instance=true",
                    "--working-directory=/old",
                    "--font-size=12"
                ]),
                Some("/w"),
                Some(&v(&["nvim"])),
            ),
            v(&[
                "ghostty",
                "--font-size=12",
                "--gtk-single-instance=false",
                "--initial-window=true",
                "--working-directory=/w",
                "-e",
                "nvim"
            ])
        );
        assert_eq!(
            relaunch_argv(
                TerminalKind::Ghostty,
                &v(&["ghostty", "-e", "top"]),
                Some("/w"),
                Some(&v(&["nvim"]))
            ),
            v(&[
                "ghostty",
                "--gtk-single-instance=false",
                "--initial-window=true",
                "--working-directory=/w",
                "-e",
                "top"
            ])
        );
        // Ghostty's systemd / D-Bus background service passes
        // `--gtk-single-instance=true --initial-window=false`; restored
        // standalone windows must drop `--initial-window=false` and force
        // `--initial-window=true` so the window actually opens (#26).
        for service_argv in [
            &[
                "/usr/bin/ghostty",
                "--gtk-single-instance=true",
                "--initial-window=false",
            ][..],
            &[
                "/usr/bin/ghostty",
                "--gtk-single-instance",
                "true",
                "--initial-window",
                "false",
            ],
            &[
                "/usr/bin/ghostty",
                "--gtk-single-instance",
                "--initial-window",
            ],
        ] {
            assert_eq!(
                relaunch_argv(TerminalKind::Ghostty, &v(service_argv), Some("/w"), None),
                v(&[
                    "/usr/bin/ghostty",
                    "--gtk-single-instance=false",
                    "--initial-window=true",
                    "--working-directory=/w",
                ])
            );
        }
        // Bare boolean `--initial-window` must not swallow the next `--flag`.
        assert_eq!(
            relaunch_argv(
                TerminalKind::Ghostty,
                &v(&["ghostty", "--initial-window", "--font-size=14"]),
                Some("/w"),
                None,
            ),
            v(&[
                "ghostty",
                "--font-size=14",
                "--gtk-single-instance=false",
                "--initial-window=true",
                "--working-directory=/w",
            ])
        );
    }

    #[test]
    fn foot_spellings() {
        for stale in [
            &["foot", "-D", "/old"][..],
            &["foot", "-D/old"],
            &["foot", "--working-directory", "/old"],
            &["foot", "--working-directory=/old"],
        ] {
            assert_eq!(
                relaunch_argv(TerminalKind::Foot, &v(stale), Some("/w"), None),
                v(&["foot", "--working-directory=/w"])
            );
        }
        assert_eq!(
            relaunch_argv(
                TerminalKind::Foot,
                &v(&["foot", "-a", "notes", "-D", "/old"]),
                Some("/w"),
                Some(&v(&["nvim"]))
            ),
            v(&["foot", "-a", "notes", "--working-directory=/w", "nvim"])
        );
        assert_eq!(
            relaunch_argv(
                TerminalKind::Foot,
                &v(&["foot", "-T", "x", "btop"]),
                Some("/w"),
                Some(&v(&["nvim"]))
            ),
            v(&["foot", "-T", "x", "--working-directory=/w", "btop"])
        );
        // A foot server is reopened as a client window.
        assert_eq!(
            relaunch_argv(
                TerminalKind::Foot,
                &v(&["/usr/bin/foot", "--server", "--log-level=error"]),
                Some("/w"),
                None
            ),
            v(&["/usr/bin/footclient", "--working-directory=/w"])
        );
    }

    #[test]
    fn no_directory_keeps_argv_options() {
        assert_eq!(
            relaunch_argv(
                TerminalKind::Alacritty,
                &v(&["alacritty", "--working-directory=/old"]),
                None,
                None
            ),
            v(&["alacritty", "--working-directory=/old"])
        );
        assert_eq!(
            relaunch_argv(
                TerminalKind::Kitty,
                &v(&["kitty", "-d", "/old"]),
                None,
                Some(&v(&["htop"]))
            ),
            v(&["kitty", "-d", "/old", "htop"])
        );
        assert_eq!(
            relaunch_argv(
                TerminalKind::Other,
                &v(&["wezterm", "start", "--cwd", "/old"]),
                Some("/w"),
                None
            ),
            v(&["wezterm", "start", "--cwd", "/old"])
        );
    }

    #[test]
    fn stat_parsing() {
        let s = parse_stat("5128 (bash) S 5102 5128 5128 34818 3585293 4194560 1 2 3").unwrap();
        assert_eq!(
            s,
            ProcStat {
                pid: 5128,
                comm: "bash".into(),
                ppid: 5102,
                pgrp: 5128,
                session: 5128,
                tty_nr: 34818,
                tpgid: 3585293
            }
        );
        let s = parse_stat("42 (a) (b c) R 1 42 42 0 -1 0").unwrap();
        assert_eq!(s.comm, "a) (b c");
        assert_eq!(s.tpgid, -1);
        assert!(parse_stat("garbage").is_none());
    }

    #[test]
    fn shell_and_foreground() {
        let shell = proc(
            5128,
            "bash",
            &["/usr/bin/bash"],
            "/home/u/p",
            34818,
            5128,
            5128,
            900,
        );
        let helper = proc(5130, "helper", &["helper"], "/", 0, 5102, 5102, -1);
        let children = vec![shell.clone(), helper];
        let found = shells(&children);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].stat.pid, 5128);

        let fg = proc(
            900,
            "claude",
            &["/home/u/.local/bin/claude"],
            "/home/u/p",
            34818,
            5128,
            900,
            900,
        );
        let other_tty = proc(901, "x", &["x"], "/", 1, 1, 900, 900);
        let cands = vec![other_tty.clone(), fg.clone()];
        assert_eq!(pick_foreground(&shell.stat, &cands), Some(&fg));
        assert_eq!(fg.names(), ["claude", "claude"]);
        // Group leader gone: another member of the group on the same tty.
        let member = proc(950, "less", &["less"], "/", 34818, 5128, 900, 900);
        let cands = vec![other_tty, member.clone()];
        assert_eq!(pick_foreground(&shell.stat, &cands), Some(&member));
        // Idle shell.
        let idle = ProcStat {
            tpgid: 5128,
            ..shell.stat.clone()
        };
        assert_eq!(pick_foreground(&idle, &[fg]), None);
    }

    #[test]
    fn shell_by_title_when_shared() {
        let a = proc(
            10,
            "bash",
            &["bash"],
            "/home/u/Projects/encore",
            1,
            10,
            10,
            10,
        );
        let b = proc(11, "bash", &["bash"], "/home/u/notes", 2, 11, 11, 20);
        let fg_b = proc(
            20,
            "nvim",
            &["nvim", "todo.md"],
            "/home/u/notes",
            2,
            11,
            20,
            20,
        );
        let all = vec![&a, &b];
        let fgs = vec![None, Some(&fg_b)];
        let home = Some("/home/u");
        assert_eq!(
            pick_shell(&all, "~/Projects/encore", &fgs, home).map(|p| p.stat.pid),
            Some(10)
        );
        assert_eq!(
            pick_shell(&all, "u@host:/home/u/Projects/encore", &fgs, home).map(|p| p.stat.pid),
            Some(10)
        );
        assert_eq!(
            pick_shell(&all, "todo.md - nvim", &fgs, home).map(|p| p.stat.pid),
            Some(11)
        );
        // Ambiguous or unrelated titles give no answer rather than a wrong one.
        assert_eq!(pick_shell(&all, "Alacritty", &fgs, home), None);
        assert_eq!(pick_shell(&all, "~", &fgs, home), None);
        // A single shell needs no title.
        assert_eq!(
            pick_shell(&[&a], "whatever", &[], home).map(|p| p.stat.pid),
            Some(10)
        );
    }

    #[test]
    fn shared_terminal_home_matching_and_claimed_dedup() {
        assert!(title_matches_home("~"));
        assert!(title_matches_home("u@host:~"));
        assert!(title_matches_home("u@host: ~"));
        assert!(title_matches_home("zsh ~"));
        assert!(title_matches_home("Ghostty — ~"));
        assert!(!title_matches_home("~/Projects/encore"));
        assert!(!title_matches_home("u@host:~/Projects/encore"));

        let s_home = proc(10, "bash", &["bash"], "/home/u", 1, 10, 10, 10);
        let s_work = proc(
            11,
            "bash",
            &["bash"],
            "/home/u/Projects/encore",
            2,
            11,
            11,
            11,
        );
        let all = vec![&s_home, &s_work];
        let fgs = vec![None, None];
        let home = Some("/home/u");

        // Home `~` must not falsely match `~/Projects/encore`.
        assert_eq!(
            pick_shell(&all, "~/Projects/encore", &fgs, home).map(|p| p.stat.pid),
            Some(11)
        );
        assert_eq!(
            pick_shell(&all, "u@host:~", &fgs, home).map(|p| p.stat.pid),
            Some(10)
        );

        // Claimed-shell tracking disambiguates pathless/custom titles across windows.
        let mut claimed = std::collections::HashSet::new();
        let first = pick_shell_excluding(&all, "Ghostty", &fgs, home, Some(&claimed))
            .map(|p| p.stat.pid);
        assert_eq!(first, Some(10));
        claimed.insert(first.unwrap());
        let second = pick_shell_excluding(&all, "Ghostty", &fgs, home, Some(&claimed))
            .map(|p| p.stat.pid);
        assert_eq!(second, Some(11));
        claimed.insert(second.unwrap());
        assert_eq!(
            pick_shell_excluding(&all, "Ghostty", &fgs, home, Some(&claimed)),
            None
        );
    }

    #[test]
    fn rewrites_omarchy_agent_tui_argv_with_live_session_id() {
        let argv = v(&[
            "ghostty",
            "--working-directory=/home/u",
            "--class=org.omarchy.agent",
            "-e",
            "sh",
            "-c",
            "printf \"\\033]2;%s\\007\" \"$1\"; shift; exec \"$@\"",
            "_",
            "◆ Antigravity",
            "agy",
            "--continue",
        ]);
        let rewritten =
            rewrite_direct_agent_resume_argv(&argv, "agy", "11111111-2222-3333-4444-555555555555")
                .expect("should rewrite agy inside omarchy-launch-tui");
        assert_eq!(
            rewritten,
            v(&[
                "ghostty",
                "--working-directory=/home/u",
                "--class=org.omarchy.agent",
                "-e",
                "sh",
                "-c",
                "printf \"\\033]2;%s\\007\" \"$1\"; shift; exec \"$@\"",
                "_",
                "◆ Antigravity",
                "agy",
                "--resume",
                "11111111-2222-3333-4444-555555555555",
            ])
        );

        let codex_argv = v(&["foot", "-e", "codex", "resume", "old-id"]);
        assert_eq!(
            rewrite_direct_agent_resume_argv(&codex_argv, "codex", "new-id"),
            Some(v(&["foot", "-e", "codex", "resume", "new-id"]))
        );

        let omarchy_inline = v(&[
            "ghostty",
            "--class=org.omarchy.agent",
            "-e",
            "omarchy-agent",
            "--inline",
            "--agent",
            "claude",
            "--session",
            "old-sid",
        ]);
        assert_eq!(
            rewrite_direct_agent_resume_argv(&omarchy_inline, "claude", "new-sid"),
            Some(v(&[
                "ghostty",
                "--class=org.omarchy.agent",
                "-e",
                "omarchy-agent",
                "--inline",
                "--agent",
                "claude",
                "--session",
                "new-sid",
            ]))
        );
    }

    #[test]
    fn agent_resume_skips_the_window_title_and_the_original_prompt() {
        // The command lines `omarchy agent` builds on Omarchy 4.6.3.
        let tui = |title: &str, cmd: &[&str]| {
            let mut argv = v(&[
                "foot",
                "--app-id=org.omarchy.agent",
                "-e",
                "sh",
                "-c",
                "printf \"\\033]2;%s\\007\" \"$1\"; shift; exec \"$@\"",
                "_",
                title,
            ]);
            argv.extend(v(cmd));
            argv
        };
        for (agent, title, cmd, want) in [
            (
                "codex",
                "codex",
                &["env", "CODEX_HOME=/x/codex", "codex", "--approve-for-me"][..],
                &["env", "CODEX_HOME=/x/codex", "codex", "resume", "sid", "--approve-for-me"][..],
            ),
            (
                "claude",
                "claude",
                &["claude", "--permission-mode", "auto", "--", "Make a theme"],
                &["claude", "--permission-mode", "auto", "--resume", "sid"],
            ),
            (
                "agy",
                "◆ Antigravity",
                &["agy", "--conversation", "old", "--prompt-interactive", "Make a theme"],
                &["agy", "--resume", "sid"],
            ),
            (
                "claude",
                "omarchy-agent",
                &["omarchy-agent", "--inline", "--prompt", "Make a theme"],
                &["omarchy-agent", "--inline", "--session", "sid"],
            ),
        ] {
            assert_eq!(
                rewrite_direct_agent_resume_argv(&tui(title, cmd), agent, "sid"),
                Some(tui(title, want))
            );
        }
    }
}
