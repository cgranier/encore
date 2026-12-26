//! Pre-exit busy detection for active coding agents and high-signal running
//! foreground commands (migrations, builds, package updates, transfers).
//!
//! Used by `encore check-busy`, `encore prepare-exit`, and `encore-menu exit`
//! to warn before logging out, rebooting, or shutting down in the middle of
//! active work instead of silently cutting off a migration or an agent's
//! in-flight tool call.

use crate::capture;
use crate::config::{class_matches, Config};
use crate::herdr::{self, HcListEntry, HcTerminalDetail};
use crate::hypr;
use crate::quit;
use crate::terminal;
use serde::Serialize;
use std::collections::HashSet;

/// Category of active work detected before session exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BusyKind {
    /// A local coding agent is actively mid-turn / mid-tool-call.
    AgentWorking,
    /// A local coding agent is paused mid-turn waiting for user approval.
    AgentBlocked,
    /// A high-signal foreground command (migration, build, package manager,
    /// file transfer, deploy) is running in a local terminal or Herdr pane.
    RunningCommand,
}

impl BusyKind {
    pub fn short_label(self) -> &'static str {
        match self {
            BusyKind::AgentWorking => "agent working",
            BusyKind::AgentBlocked => "agent waiting for approval",
            BusyKind::RunningCommand => "running command",
        }
    }
}

/// One active task that could be disrupted by logout, reboot, or shutdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BusyItem {
    pub kind: BusyKind,
    /// Human-readable location (e.g. `"herdr t12 (encore / 1)"` or `"WS 3 · Foot"`).
    pub source: String,
    /// Short agent or program name (e.g. `"antigravity"`, `"claude-code"`, `"cargo"`).
    pub program: String,
    /// Concise detail (task title, approval state, or command preview).
    pub detail: String,
    /// Process ID when known, used for deduplication.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
}

/// Result of inspecting the live session for active work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BusyReport {
    /// Mirrors `config.warn_before_exit` so wrappers (`encore-menu exit`) know
    /// whether the user wants automatic pre-exit prompts.
    pub enabled: bool,
    pub items: Vec<BusyItem>,
}

impl BusyReport {
    pub fn is_busy(&self) -> bool {
        !self.items.is_empty()
    }
}

/// Curated high-signal commands that almost always represent active mutating
/// or long-running work (package updates, DB migrations/dumps, builds, tests,
/// file transfers, backups, deploys). Interactive tools people leave open all
/// day (`nvim`, `btop`, `lazygit`, `tmux`, `ssh`, `less`) are deliberately
/// excluded so the warning stays high-signal and never causes alert fatigue.
const ALWAYS_BUSY_COMMANDS: &[&str] = &[
    // Package managers & OS/kernel updates
    "pacman",
    "yay",
    "paru",
    "makepkg",
    "apt",
    "apt-get",
    "dpkg",
    "dnf",
    "zypper",
    "flatpak",
    "fwupdmgr",
    "mkinitcpio",
    "dracut",
    "limine-update",
    "limine-snapper-sync",
    // Database migrations & dumps
    "alembic",
    "prisma",
    "drizzle-kit",
    "diesel",
    "sqlx",
    "flyway",
    "liquibase",
    "pg_dump",
    "pg_restore",
    "mysqldump",
    "mariadb-dump",
    "mongodump",
    "mongorestore",
    // Builds & test suites
    "cargo",
    "rustc",
    "make",
    "cmake",
    "ninja",
    "meson",
    "go",
    "mvn",
    "gradle",
    "gradlew",
    "pytest",
    "rspec",
    "vitest",
    "jest",
    // Transfers, backups, archives, disk & media encoding
    "rsync",
    "scp",
    "sftp",
    "rclone",
    "restic",
    "borg",
    "tar",
    "dd",
    "ffmpeg",
    "yt-dlp",
    // Infrastructure & deployments
    "terraform",
    "tofu",
    "ansible-playbook",
    "helm",
    "pulumi",
    "flyctl",
    "kamal",
];

const ALWAYS_BUSY_PREFIXES: &[&str] = &["omarchy-update"];

/// Map a `herdr-core` status string (`"working"`, `"blocked"`, `"done"`,
/// `"idle"`) to a [`BusyKind`], returning `None` when the agent is at rest.
pub fn herdr_busy_status(status: Option<&str>) -> Option<BusyKind> {
    match status.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("working") => Some(BusyKind::AgentWorking),
        Some("blocked") => Some(BusyKind::AgentBlocked),
        _ => None,
    }
}

/// Whether `program` is a known CLI coding agent.
pub fn is_coding_agent(program: &str) -> bool {
    let norm = terminal::unwrap_program_name(program).to_ascii_lowercase();
    matches!(
        norm.as_str(),
        "agy"
            | "antigravity"
            | "claude"
            | "claude-code"
            | "codex"
            | "grok"
            | "grok-cli"
            | "opencode"
            | "pi"
            | "aider"
    )
}

/// Whether a foreground command (`program` + `argv`) looks like an active
/// mutating or long-running operation worth warning about before exit.
pub fn is_busy_command(program: &str, argv: &[String], extra_patterns: &[String]) -> bool {
    let norm = terminal::unwrap_program_name(program).to_ascii_lowercase();
    if norm.is_empty() || herdr::is_shell_name(&norm) {
        return false;
    }

    // User-configured extra patterns (`busy_commands` in config.toml).
    if extra_patterns
        .iter()
        .any(|pat| class_matches(&pat.to_ascii_lowercase(), &norm))
    {
        return true;
    }

    if ALWAYS_BUSY_COMMANDS.contains(&norm.as_str())
        || ALWAYS_BUSY_PREFIXES.iter().any(|p| norm.starts_with(p))
    {
        return true;
    }

    // Subcommand-aware checks for multi-purpose CLIs so read-only / REPL usage
    // (`git status`, `docker ps`, `python3`) does not trigger false warnings.
    let args_lower: Vec<String> = argv
        .iter()
        .skip(1)
        .map(|a| a.to_ascii_lowercase())
        .collect();
    let has_any = |needles: &[&str]| {
        args_lower
            .iter()
            .any(|a| needles.iter().any(|n| a == n || a.contains(n)))
    };
    let first_non_flag = args_lower
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(String::as_str);

    match norm.as_str() {
        "rails" | "rake" | "bundle" | "ruby" => has_any(&[
            "db:migrate",
            "db:seed",
            "db:reset",
            "db:prepare",
            "db:rollback",
            "db:setup",
            "kamal",
            "deploy",
            "rspec",
            "test",
        ]),
        "npm" | "pnpm" | "yarn" | "bun" | "npx" | "pnpx" => has_any(&[
            "install",
            "ci",
            "build",
            "migrate",
            "deploy",
            "publish",
            "upgrade",
            "update",
            "prisma",
            "drizzle",
            "test",
        ]),
        "pip" | "pip3" => matches!(
            first_non_flag,
            Some("install" | "uninstall" | "wheel" | "download")
        ),
        "uv" | "poetry" => {
            matches!(
                first_non_flag,
                Some("sync" | "install" | "build" | "publish" | "pip")
            ) || has_any(&["migrate", "alembic", "pytest"])
        }
        "python" | "python3" => has_any(&["migrate", "makemigrations", "alembic", "pytest"]),
        "git" => matches!(
            first_non_flag,
            Some("push" | "pull" | "fetch" | "rebase" | "merge" | "cherry-pick" | "clone" | "gc" | "fsck")
        ),
        "docker" | "podman" => {
            matches!(
                first_non_flag,
                Some("build" | "push" | "pull" | "load" | "save")
            ) || (first_non_flag == Some("compose")
                && has_any(&["up", "build", "pull", "down", "restart"]))
        }
        "kubectl" => matches!(
            first_non_flag,
            Some("apply" | "delete" | "rollout" | "drain" | "cordon" | "replace")
        ),
        "sudo" | "doas" | "pkexec" => {
            // Inspect the wrapped command after privilege elevation flags.
            let rest: Vec<String> = argv
                .iter()
                .skip(1)
                .skip_while(|a| a.starts_with('-'))
                .cloned()
                .collect();
            if let Some(inner) = rest.first() {
                is_busy_command(inner, &rest, extra_patterns)
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Format a concise, single-line command preview capped at ~64 chars.
pub fn format_command_preview(program: &str, argv: &[String]) -> String {
    let raw = if argv.is_empty() {
        terminal::unwrap_program_name(program).to_string()
    } else {
        let mut parts = Vec::with_capacity(argv.len());
        parts.push(terminal::unwrap_program_name(&argv[0]).to_string());
        for a in argv.iter().skip(1) {
            parts.push(a.clone());
        }
        parts.join(" ")
    };
    truncate_chars(&raw, 64)
}

fn truncate_chars(s: &str, max: usize) -> String {
    let clean: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = clean.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_string()
    } else {
        let cut: String = trimmed.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

fn format_herdr_source(address: &str, where_label: Option<&str>) -> String {
    match where_label
        .map(|s| truncate_chars(s, 48))
        .filter(|s| !s.is_empty())
    {
        Some(w) => format!("herdr {address} ({w})"),
        None => format!("herdr {address}"),
    }
}

/// Pure core of Herdr busy detection: takes parsed local `hc ls` entries and a
/// detail lookup (`hc get <addr> --json`).
pub fn detect_herdr_busy(
    entries: &[HcListEntry],
    extra_patterns: &[String],
    self_ancestors: &HashSet<i32>,
    mut fetch_detail: impl FnMut(&str) -> Option<HcTerminalDetail>,
) -> Vec<BusyItem> {
    let mut out = Vec::new();
    for entry in entries {
        if entry.address.is_empty() || entry.address.contains('/') || entry.state != "live" {
            continue;
        }

        if let Some(kind) = herdr_busy_status(entry.status.as_deref()) {
            let detail = fetch_detail(&entry.address);
            let where_lbl = detail
                .as_ref()
                .and_then(|d| d.labels.where_label.as_deref())
                .or(entry.where_label.as_deref());
            let title = detail
                .as_ref()
                .and_then(|d| d.status.as_ref())
                .and_then(|s| s.title.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let pid = detail
                .as_ref()
                .and_then(|d| d.foreground.as_ref())
                .map(|fg| fg.pid)
                .filter(|&p| p > 0);
            let program = detail
                .as_ref()
                .and_then(|d| d.status.as_ref())
                .and_then(|s| s.app.as_deref())
                .filter(|s| !s.is_empty())
                .unwrap_or(&entry.agent)
                .to_string();
            let detail_text = match (kind, title) {
                (BusyKind::AgentWorking, Some(t)) => {
                    format!("working — {}", truncate_chars(t, 56))
                }
                (BusyKind::AgentWorking, None) => "working (mid-turn)".into(),
                (BusyKind::AgentBlocked, Some(t)) => {
                    format!("waiting for approval — {}", truncate_chars(t, 44))
                }
                (BusyKind::AgentBlocked, None) => "waiting for approval".into(),
                (BusyKind::RunningCommand, _) => unreachable!(),
            };
            out.push(BusyItem {
                kind,
                source: format_herdr_source(&entry.address, where_lbl),
                program,
                detail: detail_text,
                pid,
            });
            continue;
        }

        // Fast-skip panes with an explicit idle/done agent status (no need to
        // spawn `hc get`). Note: `hc ls` keeps `"agent": "bash"` while a shell
        // pane runs a foreground command (like `rails db:migrate` or `cargo`),
        // so local shell panes with `status == None` must still inspect `hc get`.
        if entry.status.is_some() {
            continue;
        }

        let Some(detail) = fetch_detail(&entry.address) else {
            continue;
        };
        if let Some(kind) = detail
            .status
            .as_ref()
            .and_then(|s| herdr_busy_status(s.state.as_deref()))
        {
            let where_lbl = detail
                .labels
                .where_label
                .as_deref()
                .or(entry.where_label.as_deref());
            let title = detail
                .status
                .as_ref()
                .and_then(|s| s.title.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let pid = detail
                .foreground
                .as_ref()
                .map(|fg| fg.pid)
                .filter(|&p| p > 0);
            let program = detail
                .status
                .as_ref()
                .and_then(|s| s.app.as_deref())
                .filter(|s| !s.is_empty())
                .unwrap_or(&entry.agent)
                .to_string();
            let detail_text = match (kind, title) {
                (BusyKind::AgentWorking, Some(t)) => format!("working — {}", truncate_chars(t, 56)),
                (BusyKind::AgentWorking, None) => "working (mid-turn)".into(),
                (BusyKind::AgentBlocked, Some(t)) => {
                    format!("waiting for approval — {}", truncate_chars(t, 44))
                }
                (BusyKind::AgentBlocked, None) => "waiting for approval".into(),
                (BusyKind::RunningCommand, _) => unreachable!(),
            };
            out.push(BusyItem {
                kind,
                source: format_herdr_source(&entry.address, where_lbl),
                program,
                detail: detail_text,
                pid,
            });
            continue;
        }
        let Some(fg) = detail.foreground else {
            continue;
        };
        if fg.pid > 0 && self_ancestors.contains(&fg.pid) {
            continue;
        }
        // Prefer argv[0] over kernel `comm` (`fg.name`) when available, and check
        // both so wrapper binaries and `exec -a` aliases match reliably.
        let primary_name = fg
            .argv
            .first()
            .map(|a| terminal::unwrap_program_name(a))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| terminal::unwrap_program_name(&fg.name));
        let busy_match = is_busy_command(primary_name, &fg.argv, extra_patterns)
            || is_busy_command(&fg.name, &fg.argv, extra_patterns);
        if busy_match {
            let where_lbl = detail
                .labels
                .where_label
                .as_deref()
                .or(entry.where_label.as_deref());
            out.push(BusyItem {
                kind: BusyKind::RunningCommand,
                source: format_herdr_source(&entry.address, where_lbl),
                program: primary_name.to_string(),
                detail: format_command_preview(primary_name, &fg.argv),
                pid: (fg.pid > 0).then_some(fg.pid),
            });
        }
    }
    out
}

/// Pure core for classifying one standalone terminal window's foreground
/// process, given its optional live (non-zombie) child command (for standalone
/// coding agents executing a tool call).
pub fn classify_terminal_foreground(
    source: &str,
    fg_name: &str,
    fg_argv: &[String],
    fg_pid: i32,
    live_child: Option<(&str, &[String])>,
    extra_patterns: &[String],
    self_ancestors: &HashSet<i32>,
) -> Option<BusyItem> {
    if fg_name.is_empty() || herdr::is_shell_name(fg_name) {
        return None;
    }
    if is_coding_agent(fg_name) {
        let (child_name, child_argv) = live_child?;
        return Some(BusyItem {
            kind: BusyKind::AgentWorking,
            source: source.to_string(),
            program: terminal::unwrap_program_name(fg_name).to_string(),
            detail: format!(
                "running tool: {}",
                format_command_preview(child_name, child_argv)
            ),
            pid: (fg_pid > 0).then_some(fg_pid),
        });
    }
    if fg_pid > 0 && self_ancestors.contains(&fg_pid) {
        return None;
    }
    if is_busy_command(fg_name, fg_argv, extra_patterns) {
        return Some(BusyItem {
            kind: BusyKind::RunningCommand,
            source: source.to_string(),
            program: terminal::unwrap_program_name(fg_name).to_string(),
            detail: format_command_preview(fg_name, fg_argv),
            pid: (fg_pid > 0).then_some(fg_pid),
        });
    }
    None
}

/// One live pane parsed from `tmux list-panes -a`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxPane {
    pub target: String,
    pub pane_pid: i32,
    pub current_command: String,
}

/// Parse `tmux list-panes -a -F "#{session_name}:#{window_index}.#{pane_index}\t#{pane_pid}\t#{pane_current_command}"`.
pub fn parse_tmux_panes(stdout: &str) -> Vec<TmuxPane> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let target = parts.next()?.trim();
            let pane_pid: i32 = parts.next()?.trim().parse().ok()?;
            let current_command = parts.next()?.trim();
            if target.is_empty() || pane_pid <= 0 {
                return None;
            }
            Some(TmuxPane {
                target: target.to_string(),
                pane_pid,
                current_command: current_command.to_string(),
            })
        })
        .collect()
}

fn proc_display_name(p: &terminal::Proc) -> &str {
    p.argv
        .first()
        .map(|a| terminal::unwrap_program_name(a))
        .filter(|s| !s.is_empty())
        .unwrap_or(p.stat.comm.as_str())
}

/// Whether a live child process of a coding agent looks like an active tool
/// invocation rather than a persistent stdio MCP server / helper daemon.
///
/// Persistent MCP servers and helper runtimes (`UnrealInsightsMCP -mcp-proxy`,
/// `npm exec ...-mcp`, `node_repl`, etc.) inherit the parent agent's POSIX
/// session and controlling terminal (`child.session == parent.session &&
/// child.tty_nr == parent.tty_nr`), whereas active tool executions (`bash`,
/// `bwrap`, pty tool runners) start in a new session or on a different/detached
/// terminal.
pub fn is_active_agent_tool_child(parent: &terminal::ProcStat, child: &terminal::Proc) -> bool {
    if parent.session > 0
        && child.stat.session == parent.session
        && child.stat.tty_nr == parent.tty_nr
    {
        return false;
    }
    true
}

fn find_live_agent_child(
    fg_name: &str,
    fg_pid: i32,
    self_ancestors: &HashSet<i32>,
) -> Option<terminal::Proc> {
    if !is_coding_agent(fg_name) {
        return None;
    }
    let parent = capture::read_proc(fg_pid)?;
    capture::read_child_pids(fg_pid)
        .into_iter()
        .find_map(|cpid| {
            if self_ancestors.contains(&cpid) {
                return None;
            }
            let info = quit::read_proc(cpid)?;
            if info.exited() {
                return None;
            }
            let child = capture::read_proc(cpid)?;
            is_active_agent_tool_child(&parent.stat, &child).then_some(child)
        })
}

fn scan_herdr_busy(
    cfg: &Config,
    self_ancestors: &HashSet<i32>,
    seen_pids: &mut HashSet<i32>,
    items: &mut Vec<BusyItem>,
) {
    if let Some(ls_json) = herdr::hc_output(&["ls", "--json"]) {
        let entries = herdr::parse_hc_ls(&ls_json);
        let herdr_items =
            detect_herdr_busy(&entries, &cfg.busy_commands, self_ancestors, |addr| {
                herdr::hc_output(&["get", addr, "--json"]).and_then(|j| herdr::parse_hc_get(&j))
            });
        for item in herdr_items {
            if let Some(pid) = item.pid {
                seen_pids.insert(pid);
            }
            items.push(item);
        }
    }
}

fn scan_terminal_clients(
    cfg: &Config,
    clients: &[hypr::Client],
    self_ancestors: &HashSet<i32>,
    seen_pids: &mut HashSet<i32>,
    items: &mut Vec<BusyItem>,
) {
    let home = std::env::var("HOME").ok();
    let mut claimed: HashSet<i32> = HashSet::new();
    for c in clients {
        if c.pid <= 0 {
            continue;
        }
        if herdr::is_herdr_window(&c.class, &c.initial_class, &[]) {
            continue;
        }
        if !cfg.is_terminal(&c.class) && !cfg.is_terminal(&c.initial_class) {
            continue;
        }
        let children = capture::read_children(c.pid);
        let shells = terminal::shells(&children);
        if shells.is_empty() {
            continue;
        }
        let candidates: Vec<Vec<terminal::Proc>> = shells
            .iter()
            .map(|s| capture::read_foreground_candidates(&s.stat))
            .collect();
        let foregrounds: Vec<Option<&terminal::Proc>> = shells
            .iter()
            .zip(&candidates)
            .map(|(s, cand)| terminal::pick_foreground(&s.stat, cand))
            .collect();
        let shell = terminal::pick_shell_excluding(
            &shells,
            &c.title,
            &foregrounds,
            home.as_deref(),
            Some(&mut claimed),
        );
        if let Some(s) = shell {
            claimed.insert(s.stat.pid);
        }
        let fg = shell
            .and_then(|s| shells.iter().position(|x| x.stat.pid == s.stat.pid))
            .and_then(|i| foregrounds[i])
            .or(shell);
        let Some(fg) = fg else {
            continue;
        };
        if seen_pids.contains(&fg.stat.pid) {
            continue;
        }
        let fg_name = proc_display_name(fg);
        let live_child_proc = find_live_agent_child(fg_name, fg.stat.pid, self_ancestors);
        let live_child_ref = live_child_proc
            .as_ref()
            .map(|p| (proc_display_name(p), p.argv.as_slice()));

        let ws = if c.workspace.id > 0 {
            format!("WS {}", c.workspace.id)
        } else if !c.workspace.name.is_empty() {
            c.workspace.name.clone()
        } else {
            "terminal".into()
        };
        let term_label = if !c.class.is_empty() {
            c.class.as_str()
        } else {
            "terminal"
        };
        let source = format!("{ws} · {term_label}");

        if let Some(item) = classify_terminal_foreground(
            &source,
            fg_name,
            &fg.argv,
            fg.stat.pid,
            live_child_ref,
            &cfg.busy_commands,
            self_ancestors,
        ) {
            if let Some(pid) = item.pid {
                seen_pids.insert(pid);
            }
            items.push(item);
        }
    }
}

/// Inspect a specific subset of live Hyprland windows (for example, the windows
/// `encore switch` is about to close) for active agents or high-signal
/// foreground commands.
///
/// Only checks Herdr panes if one of `clients` is a Herdr window, and never
/// inspects unrelated windows that will be kept open.
pub fn detect_for_clients(cfg: &Config, clients: &[hypr::Client]) -> BusyReport {
    let self_pid = std::process::id() as i32;
    let self_ancestors: HashSet<i32> = quit::ancestors(self_pid, quit::read_proc)
        .into_iter()
        .collect();
    let mut items = Vec::new();
    let mut seen_pids: HashSet<i32> = HashSet::new();

    if clients
        .iter()
        .any(|c| herdr::is_herdr_window(&c.class, &c.initial_class, &[]))
    {
        scan_herdr_busy(cfg, &self_ancestors, &mut seen_pids, &mut items);
    }
    scan_terminal_clients(cfg, clients, &self_ancestors, &mut seen_pids, &mut items);

    BusyReport {
        enabled: cfg.warn_before_exit,
        items,
    }
}

/// Inspect the live desktop (local Herdr panes, standalone terminal windows,
/// and local `tmux` panes) for active agents and high-signal foreground
/// commands.
pub fn detect(cfg: &Config) -> BusyReport {
    let self_pid = std::process::id() as i32;
    let self_ancestors: HashSet<i32> = quit::ancestors(self_pid, quit::read_proc)
        .into_iter()
        .collect();

    let mut items = Vec::new();
    let mut seen_pids: HashSet<i32> = HashSet::new();

    // 1. Local Herdr panes (never remote machines).
    scan_herdr_busy(cfg, &self_ancestors, &mut seen_pids, &mut items);

    // 2. Standalone terminal windows via Hyprland + /proc.
    if let Ok(clients) = hypr::clients() {
        scan_terminal_clients(cfg, &clients, &self_ancestors, &mut seen_pids, &mut items);
    }

    // 3. Local `tmux` panes (processes live under `tmux: server`, not the
    //    terminal emulator). Silent no-op when tmux isn't installed/running.
    if let Ok(out) = std::process::Command::new("tmux")
        .args([
            "list-panes",
            "-a",
            "-F",
            "#{session_name}:#{window_index}.#{pane_index}\t#{pane_pid}\t#{pane_current_command}",
        ])
        .output()
    {
        if out.status.success() {
            let panes = parse_tmux_panes(&String::from_utf8_lossy(&out.stdout));
            for pane in panes {
                if herdr::is_shell_name(&pane.current_command) {
                    continue;
                }
                let Some(shell) = capture::read_proc(pane.pane_pid) else {
                    continue;
                };
                let candidates = capture::read_foreground_candidates(&shell.stat);
                let fg = terminal::pick_foreground(&shell.stat, &candidates).unwrap_or(&shell);
                if seen_pids.contains(&fg.stat.pid) {
                    continue;
                }
                let fg_name = proc_display_name(fg);
                let live_child_proc = find_live_agent_child(fg_name, fg.stat.pid, &self_ancestors);
                let live_child_ref = live_child_proc
                    .as_ref()
                    .map(|p| (proc_display_name(p), p.argv.as_slice()));
                let source = format!("tmux {}", pane.target);

                if let Some(item) = classify_terminal_foreground(
                    &source,
                    fg_name,
                    &fg.argv,
                    fg.stat.pid,
                    live_child_ref,
                    &cfg.busy_commands,
                    &self_ancestors,
                ) {
                    if let Some(pid) = item.pid {
                        seen_pids.insert(pid);
                    }
                    items.push(item);
                }
            }
        }
    }

    BusyReport {
        enabled: cfg.warn_before_exit,
        items,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::herdr::{HcForeground, HcLabels, HcStatus};

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn high_signal_commands_match_and_interactive_tools_do_not() {
        let extra = vec!["my-deploy*".to_string()];

        // High-signal commands
        assert!(is_busy_command("pacman", &args(&["pacman", "-Syu"]), &[]));
        assert!(is_busy_command("cargo", &args(&["cargo", "build", "--release"]), &[]));
        assert!(is_busy_command("alembic", &args(&["alembic", "upgrade", "head"]), &[]));
        assert!(is_busy_command("rsync", &args(&["rsync", "-av", "a/", "b/"]), &[]));
        assert!(is_busy_command("omarchy-update-perform", &args(&["omarchy-update-perform"]), &[]));
        assert!(is_busy_command("my-deploy-prod", &args(&["my-deploy-prod"]), &extra));

        // Subcommand-aware matches
        assert!(is_busy_command("rails", &args(&["rails", "db:migrate"]), &[]));
        assert!(is_busy_command("bundle", &args(&["bundle", "exec", "rails", "db:migrate"]), &[]));
        assert!(is_busy_command("npm", &args(&["npm", "run", "build"]), &[]));
        assert!(is_busy_command("git", &args(&["git", "push", "origin", "main"]), &[]));
        assert!(is_busy_command("docker", &args(&["docker", "compose", "up", "-d"]), &[]));
        assert!(is_busy_command("python3", &args(&["python3", "manage.py", "migrate"]), &[]));
        assert!(is_busy_command("sudo", &args(&["sudo", "pacman", "-Syu"]), &[]));

        // Benign interactive tools / read-only subcommands must NOT warn
        assert!(!is_busy_command("bash", &args(&["bash"]), &[]));
        assert!(!is_busy_command("nvim", &args(&["nvim", "src/main.rs"]), &[]));
        assert!(!is_busy_command("btop", &args(&["btop"]), &[]));
        assert!(!is_busy_command("lazygit", &args(&["lazygit"]), &[]));
        assert!(!is_busy_command("tmux", &args(&["tmux", "attach"]), &[]));
        assert!(!is_busy_command("ssh", &args(&["ssh", "dev"]), &[]));
        assert!(!is_busy_command("git", &args(&["git", "status"]), &[]));
        assert!(!is_busy_command("git", &args(&["git", "log"]), &[]));
        assert!(!is_busy_command("docker", &args(&["docker", "ps"]), &[]));
        assert!(!is_busy_command("python3", &args(&["python3"]), &[]));
        assert!(!is_busy_command("rails", &args(&["rails", "console"]), &[]));
    }

    #[test]
    fn detect_herdr_busy_flags_working_blocked_and_commands_but_skips_idle_and_remote() {
        let json = r#"{
            "terminals": [
                {"address": "t1", "agent": "antigravity", "state": "live", "status": "working", "where": "app / 1"},
                {"address": "t2", "agent": "claude-code", "state": "live", "status": "blocked", "where": "api / 2"},
                {"address": "t3", "agent": "claude-code", "state": "live", "status": "idle", "where": "web / 1"},
                {"address": "t4", "agent": "antigravity", "state": "live", "status": "done", "where": "docs / 1"},
                {"address": "t5", "agent": "bash", "state": "live", "where": "shell / 1"},
                {"address": "t6", "agent": "bash", "state": "live", "where": "api / 3"},
                {"address": "remote/t9", "agent": "claude-code", "state": "live", "status": "working", "where": "srv / 1"}
            ]
        }"#;
        let entries = herdr::parse_hc_ls(json);
        let items = detect_herdr_busy(&entries, &[], &HashSet::new(), |addr| match addr {
            "t1" => Some(HcTerminalDetail {
                address: "t1".into(),
                state: "live".into(),
                cwd: None,
                labels: HcLabels {
                    where_label: Some("app / 1".into()),
                },
                foreground: Some(HcForeground {
                    name: "agy".into(),
                    argv: args(&["agy"]),
                    cwd: None,
                    pid: 101,
                }),
                status: Some(HcStatus {
                    app: Some("antigravity".into()),
                    state: Some("working".into()),
                    title: Some("Running DB migration".into()),
                }),
            }),
            "t2" => Some(HcTerminalDetail {
                address: "t2".into(),
                state: "live".into(),
                cwd: None,
                labels: HcLabels {
                    where_label: Some("api / 2".into()),
                },
                foreground: Some(HcForeground {
                    name: "claude".into(),
                    argv: args(&["claude"]),
                    cwd: None,
                    pid: 102,
                }),
                status: Some(HcStatus {
                    app: Some("claude-code".into()),
                    state: Some("blocked".into()),
                    title: None,
                }),
            }),
            "t6" => Some(HcTerminalDetail {
                address: "t6".into(),
                state: "live".into(),
                cwd: None,
                labels: HcLabels {
                    where_label: Some("api / 3".into()),
                },
                foreground: Some(HcForeground {
                    name: "rails".into(),
                    argv: args(&["rails", "db:migrate"]),
                    cwd: None,
                    pid: 106,
                }),
                status: None,
            }),
            _ => None,
        });

        assert_eq!(items.len(), 3);
        assert_eq!(items[0].kind, BusyKind::AgentWorking);
        assert_eq!(items[0].source, "herdr t1 (app / 1)");
        assert!(items[0].detail.contains("Running DB migration"));
        assert_eq!(items[1].kind, BusyKind::AgentBlocked);
        assert_eq!(items[1].detail, "waiting for approval");
        assert_eq!(items[2].kind, BusyKind::RunningCommand);
        assert_eq!(items[2].detail, "rails db:migrate");
    }

    #[test]
    fn standalone_terminal_agent_and_self_exclusion() {
        let mut ancestors = HashSet::new();
        ancestors.insert(500);

        // Idle standalone agent (no live child) -> None
        assert!(classify_terminal_foreground(
            "WS 2 · foot",
            "claude",
            &args(&["claude"]),
            200,
            None,
            &[],
            &ancestors
        )
        .is_none());

        // Active standalone agent (running tool subprocess) -> AgentWorking
        let tool_argv = args(&["bash", "-c", "alembic upgrade head"]);
        let item = classify_terminal_foreground(
            "WS 2 · foot",
            "claude",
            &args(&["claude"]),
            200,
            Some(("bash", &tool_argv)),
            &[],
            &ancestors,
        )
        .unwrap();
        assert_eq!(item.kind, BusyKind::AgentWorking);
        assert!(item.detail.contains("alembic upgrade head"));

        // Self ancestor running `cargo` (e.g. `cargo run -- prepare-exit`) -> excluded
        assert!(classify_terminal_foreground(
            "WS 1 · foot",
            "cargo",
            &args(&["cargo", "run", "--", "prepare-exit"]),
            500,
            None,
            &[],
            &ancestors
        )
        .is_none());
    }

    #[test]
    fn parses_tmux_panes_output() {
        let out = "dev:1.0\t4201\tbash\ndev:1.1\t4202\trails\nops:2.0\t0\tinvalid\nbadline\n";
        let panes = parse_tmux_panes(out);
        assert_eq!(panes.len(), 2);
        assert_eq!(panes[0].target, "dev:1.0");
        assert_eq!(panes[0].pane_pid, 4201);
        assert_eq!(panes[0].current_command, "bash");
        assert_eq!(panes[1].target, "dev:1.1");
        assert_eq!(panes[1].pane_pid, 4202);
        assert_eq!(panes[1].current_command, "rails");
    }

    #[test]
    fn agent_tool_child_ignores_persistent_mcp_servers_and_catches_active_tools() {
        let mk = |pid: i32, pgrp: i32, session: i32, tty_nr: i32, argv: &[&str]| terminal::Proc {
            stat: terminal::ProcStat {
                pid,
                comm: argv[0].into(),
                ppid: 100,
                pgrp,
                session,
                tty_nr,
                tpgid: 100,
            },
            argv: args(argv),
            cwd: None,
        };
        let parent = mk(100, 100, 90, 34844, &["claude"]).stat;
        // Persistent MCP servers share the parent's session and controlling tty.
        let mcp_proxy = mk(101, 100, 90, 34844, &["UnrealInsightsMCP", "-mcp-proxy"]);
        let npm_mcp = mk(102, 102, 90, 34844, &["npm", "exec", "@shopify/dev-mcp@latest"]);
        assert!(!is_active_agent_tool_child(&parent, &mcp_proxy));
        assert!(!is_active_agent_tool_child(&parent, &npm_mcp));

        // Active tool calls spawn in a new session or on a new/detached tty.
        let tool_new_pty = mk(201, 201, 201, 34858, &["bash", "-c", "cargo test"]);
        let tool_detached = mk(202, 202, 202, 0, &["bwrap", "--", "bash", "-c", "ls"]);
        assert!(is_active_agent_tool_child(&parent, &tool_new_pty));
        assert!(is_active_agent_tool_child(&parent, &tool_detached));

        // When persistent MCP servers precede an active tool child, scanning all
        // children skips the MCP servers and returns the real tool child.
        let picked = [mcp_proxy, npm_mcp, tool_new_pty]
            .into_iter()
            .find(|c| is_active_agent_tool_child(&parent, c));
        assert_eq!(picked.map(|p| p.stat.pid), Some(201));
    }
}
