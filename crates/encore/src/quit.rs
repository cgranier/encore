//! Ask apps to quit cleanly before a logout, reboot or shutdown
//! (`encore prepare-exit`).
//!
//! Omarchy ends a session by closing every window one by one and powering
//! off a couple of seconds later. An app that keeps its own session (a
//! browser's tabs, an editor's open files) does not always get to write it
//! that way. A SIGTERM to the process instead asks the whole app to shut
//! down, which most such apps handle as a normal quit.
//!
//! Who gets the signal is decided by [`plan`], a pure function of the
//! snapshot's windows and a table of their processes, so the selection is
//! tested without Hyprland. Only processes that own a captured window are
//! candidates, and of those never:
//!
//! - this process, or any process it was started from (the terminal or menu
//!   the command was run in);
//! - another user's process, or one that is already gone;
//! - the desktop itself ([`PROTECTED`]: the compositor, Xwayland, the shell
//!   and bar, Encore);
//! - terminal emulators: their own state is nothing, and a SIGTERM would
//!   only hang up the shells in them, as closing their windows does anyway;
//! - apps on the do-not-signal list ([`crate::config::DEFAULT_NEVER_SIGNAL`]
//!   edited by `never_signal` / `signal_anyway`), for which SIGTERM loses
//!   work a window close would at least have asked about.
//!
//! [`send_term`] checks the process is still the one planned (same start
//! time) before signalling it, and [`wait_for_exit`] waits for the signalled
//! processes with a bound. Nothing is ever killed: what is still running
//! when the time is up is left to the logout or power-off that follows.

use crate::config::{class_matches, Config};
use crate::model::WindowEntry;
use crate::terminal::basename;
use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::time::{Duration, Instant};

/// Program names that are part of the desktop and never signalled, matched
/// like the do-not-signal list (class or program file name, trailing `*`).
/// The kernel name (`comm`) is cut to 15 bytes, hence `.quickshell-wra*`.
pub const PROTECTED: &[&str] = &[
    "Hyprland",
    "Xwayland",
    "quickshell",
    "qs",
    ".quickshell-wra*",
    "omarchy-shell",
    "waybar",
    "hyprlock",
    "hypridle",
    "walker",
    "elephant",
    "mako",
    "swayosd-server",
    "uwsm",
    "systemd",
    "encore",
    "encore-ui",
];

/// Default time to wait for signalled apps to exit.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// What is read about one process from `/proc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: i32,
    pub ppid: i32,
    /// Real uid, from `/proc/<pid>/status`. `None` when unreadable.
    pub uid: Option<u32>,
    /// Kernel name (`comm`), at most 15 bytes.
    pub comm: String,
    /// `argv[0]`.
    pub argv0: Option<String>,
    /// Target of `/proc/<pid>/exe`, without a ` (deleted)` suffix.
    pub exe: Option<String>,
    /// Start time in clock ticks since boot: with the pid, identifies the
    /// process across pid reuse.
    pub starttime: u64,
    /// One-letter state; `Z` (zombie) and `X` (dead) count as exited.
    pub state: char,
}

impl ProcInfo {
    /// File names the do-not-signal patterns are matched against.
    pub fn names(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for n in [
            self.argv0.as_deref().map(basename),
            self.exe.as_deref().map(basename),
            Some(self.comm.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if !n.is_empty() && !out.contains(&n) {
                out.push(n);
            }
        }
        out
    }

    /// Short name for reports.
    pub fn name(&self) -> &str {
        self.names().first().copied().unwrap_or("?")
    }

    pub fn exited(&self) -> bool {
        matches!(self.state, 'Z' | 'X')
    }
}

/// The fields of `/proc/<pid>/stat` this module needs: pid, comm, state,
/// ppid and starttime. `comm` may contain spaces and parentheses, so the
/// fields are counted after the last `)`.
pub fn parse_stat(text: &str) -> Option<(i32, String, char, i32, u64)> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let pid = text[..open].trim().parse().ok()?;
    let comm = text.get(open + 1..close)?.to_string();
    let rest: Vec<&str> = text[close + 1..].split_whitespace().collect();
    // rest[0] is field 3 (state), so field N is rest[N - 3].
    let state = rest.first()?.chars().next()?;
    let ppid = rest.get(1)?.parse().ok()?;
    let starttime = rest.get(19)?.parse().ok()?;
    Some((pid, comm, state, ppid, starttime))
}

/// Real uid from the `Uid:` line of `/proc/<pid>/status`.
pub fn parse_status_uid(text: &str) -> Option<u32> {
    text.lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|u| u.parse().ok())
}

/// Read one process from `/proc`. `None` when it is gone.
pub fn read_proc(pid: i32) -> Option<ProcInfo> {
    if pid <= 0 {
        return None;
    }
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (pid, comm, state, ppid, starttime) = parse_stat(&stat)?;
    let uid = fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| parse_status_uid(&s));
    let exe = fs::read_link(format!("/proc/{pid}/exe")).ok().map(|p| {
        p.to_string_lossy()
            .trim_end_matches(" (deleted)")
            .to_string()
    });
    let argv0 = fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .and_then(|raw| {
            crate::capture::split_cmdline(&raw, exe.as_deref())
                .into_iter()
                .next()
        });
    Some(ProcInfo {
        pid,
        ppid,
        uid,
        comm,
        argv0,
        exe,
        starttime,
        state,
    })
}

/// `start` and the chain of its parents up to (not including) pid 1, as
/// `lookup` reports them. Stops at a process it cannot read or a loop.
pub fn ancestors(start: i32, lookup: impl Fn(i32) -> Option<ProcInfo>) -> Vec<i32> {
    let mut out = Vec::new();
    let mut pid = start;
    while pid > 1 && !out.contains(&pid) && out.len() < 256 {
        out.push(pid);
        match lookup(pid) {
            Some(p) => pid = p.ppid,
            None => break,
        }
    }
    out
}

/// Who is running `encore prepare-exit`.
#[derive(Debug, Clone)]
pub struct Context {
    pub self_pid: i32,
    pub uid: u32,
    /// This process and every process it was started from.
    pub ancestors: HashSet<i32>,
}

impl Context {
    /// The real context of this process.
    pub fn current() -> Result<Self> {
        let self_pid = std::process::id() as i32;
        let Some(uid) = fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| parse_status_uid(&s))
        else {
            bail!("cannot read this process's uid from /proc/self/status");
        };
        let ancestors = ancestors_live(self_pid).into_iter().collect();
        Ok(Self {
            self_pid,
            uid,
            ancestors,
        })
    }
}

/// Why a process is not signalled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    NoPid,
    ThisProcess,
    StartedThisCommand,
    Gone,
    OtherUser,
    Desktop(String),
    Terminal,
    NeverSignal(String),
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::NoPid => write!(f, "the window has no usable pid"),
            Reason::ThisProcess => write!(f, "this is Encore itself"),
            Reason::StartedThisCommand => write!(
                f,
                "this command was started from it (its terminal or menu)"
            ),
            Reason::Gone => write!(f, "the process is already gone"),
            Reason::OtherUser => write!(f, "the process belongs to another user"),
            Reason::Desktop(p) => write!(f, "part of the desktop (`{p}`)"),
            Reason::Terminal => write!(
                f,
                "terminal emulator: nothing of its own to save; closing its windows ends its shells the same way"
            ),
            Reason::NeverSignal(p) => write!(
                f,
                "on the do-not-signal list (`{p}`): SIGTERM would skip its save prompt"
            ),
        }
    }
}

/// A process to signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub pid: i32,
    pub starttime: u64,
    pub name: String,
    /// Classes of its captured windows, in snapshot order, without repeats.
    pub classes: Vec<String>,
}

/// A process left alone, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub pid: i32,
    pub name: String,
    pub classes: Vec<String>,
    pub reason: Reason,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub signal: Vec<Target>,
    pub skip: Vec<Skipped>,
}

fn first_match<'a>(patterns: &'a [String], subjects: &[&str]) -> Option<&'a str> {
    patterns
        .iter()
        .find(|p| {
            subjects
                .iter()
                .any(|s| !s.is_empty() && class_matches(p, s))
        })
        .map(String::as_str)
}

/// Decide, per process owning a window in `windows`, whether to signal it.
/// `procs` holds what `/proc` said about those processes (a missing entry
/// means gone); `never` is the effective do-not-signal list
/// ([`Config::never_signal_patterns`]). One entry per process, in the
/// order its first window appears.
pub fn plan(
    windows: &[WindowEntry],
    procs: &HashMap<i32, ProcInfo>,
    ctx: &Context,
    never: &[String],
) -> Plan {
    let protected: Vec<String> = PROTECTED.iter().map(|s| s.to_string()).collect();
    // Group windows by pid, keeping first-seen order.
    let mut order: Vec<i32> = Vec::new();
    let mut by_pid: HashMap<i32, Vec<&WindowEntry>> = HashMap::new();
    for w in windows {
        by_pid
            .entry(w.pid)
            .or_insert_with(|| {
                order.push(w.pid);
                Vec::new()
            })
            .push(w);
    }
    let mut out = Plan::default();
    for pid in order {
        let ws = &by_pid[&pid];
        let mut classes: Vec<String> = Vec::new();
        for w in ws {
            if !classes.contains(&w.class) {
                classes.push(w.class.clone());
            }
        }
        let proc = procs.get(&pid).filter(|p| !p.exited());
        let name = proc
            .map(|p| p.name().to_string())
            .unwrap_or_else(|| classes.first().cloned().unwrap_or_default());
        let mut subjects: Vec<&str> = Vec::new();
        for w in ws {
            subjects.push(&w.class);
            subjects.push(&w.initial_class);
        }
        if let Some(p) = proc {
            subjects.extend(p.names());
        }
        let reason = if pid <= 1 {
            Some(Reason::NoPid)
        } else if pid == ctx.self_pid {
            Some(Reason::ThisProcess)
        } else if ctx.ancestors.contains(&pid) {
            Some(Reason::StartedThisCommand)
        } else if let Some(p) = proc {
            if p.uid != Some(ctx.uid) {
                Some(Reason::OtherUser)
            } else if let Some(pat) = first_match(&protected, &subjects) {
                Some(Reason::Desktop(pat.to_string()))
            } else if ws.iter().any(|w| w.launch.terminal.is_some()) {
                Some(Reason::Terminal)
            } else {
                first_match(never, &subjects).map(|pat| Reason::NeverSignal(pat.to_string()))
            }
        } else {
            Some(Reason::Gone)
        };
        match (reason, proc) {
            (None, Some(p)) => out.signal.push(Target {
                pid,
                starttime: p.starttime,
                name,
                classes,
            }),
            (reason, _) => out.skip.push(Skipped {
                pid,
                name,
                classes,
                reason: reason.unwrap_or(Reason::Gone),
            }),
        }
    }
    out
}

/// Read `/proc` for every process owning a window.
pub fn read_procs(windows: &[WindowEntry]) -> HashMap<i32, ProcInfo> {
    let pids: HashSet<i32> = windows.iter().map(|w| w.pid).collect();
    pids.into_iter()
        .filter_map(|pid| read_proc(pid).map(|p| (pid, p)))
        .collect()
}

/// [`plan`] against the live `/proc` and this process.
pub fn plan_live(windows: &[WindowEntry], cfg: &Config) -> Result<Plan> {
    let ctx = Context::current()?;
    Ok(plan(
        windows,
        &read_procs(windows),
        &ctx,
        &cfg.never_signal_patterns(),
    ))
}

/// `start` and the chain of its parents up to (not including) pid 1, reading
/// only `/proc/<pid>/stat`.
pub fn ancestors_live(start: i32) -> Vec<i32> {
    let mut out = Vec::new();
    let mut pid = start;
    while pid > 1 && !out.contains(&pid) && out.len() < 256 {
        out.push(pid);
        let Some(stat) = fs::read_to_string(format!("/proc/{pid}/stat")).ok() else {
            break;
        };
        match parse_stat(&stat) {
            Some((_, _, _, ppid, _)) => pid = ppid,
            None => break,
        }
    }
    out
}

/// Whether `t` is still running: the same process (pid and start time), not
/// a zombie. Reads only `/proc/<pid>/stat` rather than status/exe/cmdline.
pub fn alive(t: &Target) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{}/stat", t.pid)) else {
        return false;
    };
    parse_stat(&stat)
        .is_some_and(|(_, _, state, _, starttime)| starttime == t.starttime && !matches!(state, 'Z' | 'X'))
}

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

const SIGTERM: i32 = 15;

/// Send SIGTERM to `t`, after checking it is still the process that was
/// planned (same start time, so a reused pid is never hit) and still ours.
pub fn send_term(t: &Target, uid: u32) -> Result<()> {
    // Never 0, -1 or a negative pid (a process group): `plan` never targets
    // pid <= 1, and this keeps it so whatever the caller passes.
    if t.pid <= 1 {
        bail!("refusing to signal pid {}", t.pid);
    }
    let Some(p) = read_proc(t.pid) else {
        bail!("pid {} is gone", t.pid);
    };
    if p.starttime != t.starttime {
        bail!("pid {} is now another process", t.pid);
    }
    if p.uid != Some(uid) {
        bail!("pid {} belongs to another user", t.pid);
    }
    if p.exited() {
        bail!("pid {} has already exited", t.pid);
    }
    // SAFETY: kill(2) takes two integers and touches no memory of ours.
    let rc = unsafe { kill(t.pid, SIGTERM) };
    if rc != 0 {
        bail!(
            "kill({}, SIGTERM): {}",
            t.pid,
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

/// What became of the signalled processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waited {
    pub exited: Vec<i32>,
    pub running: Vec<i32>,
    pub elapsed: Duration,
}

/// Wait until every target has exited or `timeout` has passed, checking
/// every `step`. Never sleeps past the timeout. `alive`, `sleep` and `now`
/// are injected so the timing is tested with a fake clock.
pub fn wait_for_exit(
    targets: &[Target],
    timeout: Duration,
    step: Duration,
    mut alive: impl FnMut(&Target) -> bool,
    mut sleep: impl FnMut(Duration),
    mut now: impl FnMut() -> Instant,
) -> Waited {
    let start = now();
    let mut left: Vec<&Target> = targets.iter().collect();
    let mut exited = Vec::new();
    loop {
        left.retain(|t| {
            let up = alive(t);
            if !up {
                exited.push(t.pid);
            }
            up
        });
        let elapsed = now().saturating_duration_since(start);
        if left.is_empty() || elapsed >= timeout {
            return Waited {
                exited,
                running: left.iter().map(|t| t.pid).collect(),
                elapsed,
            };
        }
        sleep(step.min(timeout - elapsed).max(Duration::from_millis(1)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TerminalHint;
    use crate::store::testutil::window;
    use crate::terminal::TerminalKind;
    use std::cell::Cell;

    const UID: u32 = 1000;

    fn proc(pid: i32, comm: &str, exe: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid: 1,
            uid: Some(UID),
            comm: comm.into(),
            argv0: Some(exe.into()),
            exe: Some(exe.into()),
            starttime: 1000 + pid as u64,
            state: 'S',
        }
    }

    fn ctx() -> Context {
        Context {
            self_pid: 900,
            uid: UID,
            // encore <- bash <- kitty (pid 50)
            ancestors: [900, 901, 50].into_iter().collect(),
        }
    }

    fn terminal(class: &str, pid: i32) -> WindowEntry {
        let mut w = window(class, pid);
        w.launch.terminal = Some(TerminalHint {
            kind: TerminalKind::Kitty,
            shell_cwd: None,
            shell: None,
            foreground: None,
            relaunch_foreground: false,
            multiplexer: None,
        });
        w
    }

    fn table(ps: Vec<ProcInfo>) -> HashMap<i32, ProcInfo> {
        ps.into_iter().map(|p| (p.pid, p)).collect()
    }

    fn reason_of(plan: &Plan, pid: i32) -> Option<&Reason> {
        plan.skip.iter().find(|s| s.pid == pid).map(|s| &s.reason)
    }

    fn signalled(plan: &Plan) -> Vec<i32> {
        plan.signal.iter().map(|t| t.pid).collect()
    }

    #[test]
    fn selection_signals_window_owners_and_skips_the_rest() {
        let mut gimp = window("gimp", 300);
        gimp.initial_class = "gimp".into();
        let mut other_user = proc(600, "firefox", "/usr/lib/firefox/firefox");
        other_user.uid = Some(0);
        let mut zombie = proc(700, "obsidian", "/usr/bin/obsidian");
        zombie.state = 'Z';
        let windows = vec![
            window("chromium", 100),
            // A second window and a web app of the same browser process.
            window("chromium", 100),
            window("chrome-x.com__-Default", 100),
            window("libreoffice-writer", 200),
            gimp,
            terminal("kitty", 50), // the terminal this ran in
            terminal("Alacritty", 400),
            window("org.gnome.Nautilus", 500),
            window("firefox", 600),
            window("obsidian", 700),
            window("signal", 800), // gone
            window("Xwayland-app", 33),
            window("encore-ui", 900),
            window("weird", 0),
            window("code", 1100),
        ];
        let procs = table(vec![
            proc(100, "chromium", "/usr/lib/chromium/chromium"),
            proc(
                200,
                "soffice.bin",
                "/usr/lib/libreoffice/program/soffice.bin",
            ),
            proc(300, "gimp-3.0", "/usr/bin/gimp-3.0"),
            proc(50, "kitty", "/usr/bin/kitty"),
            proc(400, "alacritty", "/usr/bin/alacritty"),
            proc(500, "nautilus", "/usr/bin/nautilus"),
            other_user,
            zombie,
            proc(33, "Xwayland", "/usr/bin/Xwayland"),
            proc(900, "encore", "/usr/bin/encore"),
            proc(1100, "code", "/opt/visual-studio-code/code"),
        ]);
        let never = Config::default().never_signal_patterns();
        let p = plan(&windows, &procs, &ctx(), &never);

        assert_eq!(signalled(&p), vec![100, 500, 1100]);
        let chromium = &p.signal[0];
        assert_eq!(chromium.name, "chromium");
        assert_eq!(chromium.starttime, 1100);
        assert_eq!(
            chromium.classes,
            vec!["chromium", "chrome-x.com__-Default"],
            "one entry per process, classes without repeats"
        );

        assert_eq!(
            reason_of(&p, 200),
            Some(&Reason::NeverSignal("soffice*".into()))
        );
        assert_eq!(
            reason_of(&p, 300),
            Some(&Reason::NeverSignal("gimp*".into()))
        );
        assert_eq!(reason_of(&p, 50), Some(&Reason::StartedThisCommand));
        assert_eq!(reason_of(&p, 400), Some(&Reason::Terminal));
        assert_eq!(reason_of(&p, 600), Some(&Reason::OtherUser));
        assert_eq!(reason_of(&p, 700), Some(&Reason::Gone));
        assert_eq!(reason_of(&p, 800), Some(&Reason::Gone));
        assert_eq!(reason_of(&p, 33), Some(&Reason::Desktop("Xwayland".into())));
        assert_eq!(reason_of(&p, 900), Some(&Reason::ThisProcess));
        assert_eq!(reason_of(&p, 0), Some(&Reason::NoPid));
        assert_eq!(p.signal.len() + p.skip.len(), 13);
    }

    #[test]
    fn desktop_processes_are_never_signalled_whatever_the_config() {
        let windows = vec![
            window("Hyprland", 10),
            window("whatever", 11),
            window("encore-ui", 12),
        ];
        let procs = table(vec![
            proc(10, "Hyprland", "/usr/bin/Hyprland"),
            proc(11, ".quickshell-wra", "/usr/bin/.quickshell-wrapped"),
            proc(12, "encore-ui", "/usr/bin/encore-ui"),
        ]);
        let cfg =
            Config::parse("signal_anyway = [\"soffice*\", \"libreoffice*\", \"gimp*\", \"Gimp*\"]")
                .unwrap();
        let p = plan(&windows, &procs, &ctx(), &cfg.never_signal_patterns());
        assert!(p.signal.is_empty(), "{p:?}");
        assert!(p
            .skip
            .iter()
            .all(|s| matches!(s.reason, Reason::Desktop(_))));
    }

    #[test]
    fn libreoffice_matched_by_class_alone() {
        // Program names unreadable: the class still keeps it off the list.
        let windows = vec![window("libreoffice-calc", 200)];
        let mut p = proc(200, "", "");
        p.argv0 = None;
        p.exe = None;
        let plan = plan(
            &windows,
            &table(vec![p]),
            &ctx(),
            &Config::default().never_signal_patterns(),
        );
        assert_eq!(
            reason_of(&plan, 200),
            Some(&Reason::NeverSignal("libreoffice*".into()))
        );
    }

    #[test]
    fn config_adds_and_removes_do_not_signal_entries() {
        let windows = vec![window("gimp", 300), window("code", 1100)];
        let procs = table(vec![
            proc(300, "gimp", "/usr/bin/gimp"),
            proc(1100, "code", "/opt/visual-studio-code/code"),
        ]);
        let cfg = Config::parse("never_signal = [\"code\"]\nsignal_anyway = [\"gimp*\"]").unwrap();
        let p = plan(&windows, &procs, &ctx(), &cfg.never_signal_patterns());
        assert_eq!(signalled(&p), vec![300]);
        assert_eq!(
            reason_of(&p, 1100),
            Some(&Reason::NeverSignal("code".into()))
        );
    }

    #[test]
    fn ancestors_walk_the_parent_chain() {
        let mut t = HashMap::new();
        for (pid, ppid) in [(900, 901), (901, 50), (50, 2), (2, 1)] {
            let mut p = proc(pid, "x", "/x");
            p.ppid = ppid;
            t.insert(pid, p);
        }
        assert_eq!(
            ancestors(900, |p| t.get(&p).cloned()),
            vec![900, 901, 50, 2]
        );
        // An unreadable parent ends the walk; a loop does not hang.
        assert_eq!(
            ancestors(901, |p| (p != 50).then(|| t[&p].clone())),
            vec![901, 50]
        );
        let mut looped = t.clone();
        looped.get_mut(&2).unwrap().ppid = 900;
        assert_eq!(ancestors(900, |p| looped.get(&p).cloned()).len(), 4);
    }

    #[test]
    fn parses_stat_and_status() {
        let stat = "1234 (Web Content (x)) S 1 1234 1234 0 -1 4194560 100 0 0 0 5 3 0 0 20 0 30 0 987654 0 0";
        assert_eq!(
            parse_stat(stat),
            Some((1234, "Web Content (x)".into(), 'S', 1, 987654))
        );
        assert_eq!(parse_stat("1 (x) S 0"), None);
        assert_eq!(
            parse_status_uid("Name:\tx\nUid:\t1000\t1000\t1000\t1000\n"),
            Some(1000)
        );
        assert_eq!(parse_status_uid("Name:\tx\n"), None);
        // This process, through the real reader.
        let me = read_proc(std::process::id() as i32).unwrap();
        assert_eq!(me.pid, std::process::id() as i32);
        assert!(me.starttime > 0);
        assert!(!me.exited());
        assert!(me.uid.is_some());
    }

    fn target(pid: i32) -> Target {
        Target {
            pid,
            starttime: 0,
            name: format!("p{pid}"),
            classes: Vec::new(),
        }
    }

    /// A fake clock: `sleep` advances it.
    fn clock() -> (Instant, Cell<Duration>) {
        (Instant::now(), Cell::new(Duration::ZERO))
    }

    #[test]
    fn wait_returns_as_soon_as_everything_exited() {
        let (t0, el) = clock();
        let exits = [(1, 1500u64), (2, 2200)];
        let ts = [target(1), target(2)];
        let w = wait_for_exit(
            &ts,
            Duration::from_secs(5),
            Duration::from_millis(100),
            |t| {
                let at = exits.iter().find(|(p, _)| *p == t.pid).unwrap().1;
                el.get() < Duration::from_millis(at)
            },
            |d| el.set(el.get() + d),
            || t0 + el.get(),
        );
        assert_eq!(w.exited, vec![1, 2]);
        assert!(w.running.is_empty());
        assert_eq!(w.elapsed, Duration::from_millis(2200));
    }

    #[test]
    fn wait_is_bounded_by_the_timeout() {
        let (t0, el) = clock();
        let ts = [target(1), target(2)];
        let mut sleeps = Vec::new();
        let w = wait_for_exit(
            &ts,
            Duration::from_millis(1050),
            Duration::from_millis(200),
            |t| t.pid == 2 || el.get() < Duration::from_millis(300),
            |d| {
                sleeps.push(d);
                el.set(el.get() + d)
            },
            || t0 + el.get(),
        );
        assert_eq!(w.exited, vec![1]);
        assert_eq!(w.running, vec![2]);
        // Exactly the timeout: the last sleep is cut short.
        assert_eq!(w.elapsed, Duration::from_millis(1050));
        assert_eq!(sleeps.last(), Some(&Duration::from_millis(50)));

        // A zero timeout checks once and never sleeps.
        let w = wait_for_exit(
            &ts,
            Duration::ZERO,
            Duration::from_millis(200),
            |_| true,
            |_| panic!("must not sleep"),
            Instant::now,
        );
        assert_eq!(w.running, vec![1, 2]);
        // Nothing to wait for: no sleep either.
        let w = wait_for_exit(
            &[],
            Duration::from_secs(5),
            Duration::from_millis(200),
            |_| true,
            |_| panic!("must not sleep"),
            Instant::now,
        );
        assert!(w.exited.is_empty() && w.running.is_empty());
    }

    /// End to end with processes this test starts itself: one quits on
    /// SIGTERM, one ignores it. Only these two children are ever signalled.
    #[test]
    fn signals_own_children_and_waits_with_a_bound() {
        use std::process::{Command, Stdio};
        let mut quits = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        // The ignored disposition survives exec, so `sleep` ignores SIGTERM.
        let mut stubborn = Command::new("sh")
            .args(["-c", "trap '' TERM; exec sleep 30"])
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let (qpid, spid) = (quits.id() as i32, stubborn.id() as i32);
        // Wait until both run `sleep` (the trap is set before the exec).
        let deadline = Instant::now() + Duration::from_secs(5);
        while [qpid, spid]
            .iter()
            .any(|&p| read_proc(p).map(|p| p.comm) != Some("sleep".into()))
        {
            assert!(Instant::now() < deadline, "children did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        let uid = read_proc(qpid).unwrap().uid.unwrap();
        let as_target = |pid: i32| {
            let p = read_proc(pid).unwrap();
            Target {
                pid,
                starttime: p.starttime,
                name: p.name().to_string(),
                classes: Vec::new(),
            }
        };
        let ts = vec![as_target(qpid), as_target(spid)];

        // A stale start time (a reused pid) is refused, and nothing is sent.
        let mut stale = ts[0].clone();
        stale.starttime += 1;
        assert!(send_term(&stale, uid).is_err());
        assert!(alive(&ts[0]));

        for t in &ts {
            send_term(t, uid).unwrap();
        }
        let started = Instant::now();
        let w = wait_for_exit(
            &ts,
            Duration::from_millis(800),
            Duration::from_millis(20),
            alive,
            std::thread::sleep,
            Instant::now,
        );
        let took = started.elapsed();
        // The quitter is a zombie until reaped below: counted as exited.
        assert_eq!(w.exited, vec![qpid]);
        assert_eq!(w.running, vec![spid]);
        assert!(took >= Duration::from_millis(800), "{took:?}");
        assert!(took < Duration::from_secs(3), "{took:?}");

        stubborn.kill().unwrap();
        stubborn.wait().unwrap();
        let status = quits.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(SIGTERM));
        // Gone and reaped: a second signal is refused.
        assert!(send_term(&ts[0], uid).is_err());
    }
}
