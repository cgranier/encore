//! Herdr (`herdr-app` / `herdr-core` `hc`) session capture, clean shutdown
//! parking, and post-reboot pane resume.
//!
//! `herdr-core` keeps local panes (`keep: true`) across restarts, restoring
//! their tabs, splits, and working directories — but interactive programs
//! started inside a pane's shell (such as `agy`, `claude`, `codex`, `tmux`,
//! `zellij`, or allowlisted foreground apps) come back as an idle shell after
//! a reboot or power loss.
//!
//! Encore bridges that gap:
//! - On **capture**, queries `hc ls --json` / `hc get <addr> --json` for local
//!   live panes (never touching remote machines) and records an idempotent
//!   resume command for each active session.
//! - On **`encore prepare-exit`**, runs `hc server stop` so clean logouts and
//!   reboots park kept terminals instead of killing the holder unexpectedly.
//! - On **restore**, once `herdr-core` is up and a saved pane is sitting at an
//!   idle shell, sends the resume command via `hc send <addr> <cmd>`.

use crate::config::Config;
use crate::model::{shell_quote, HerdrHint, HerdrPane};
use crate::terminal;
use serde::Deserialize;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

/// Whether a Hyprland window belongs to `herdr-app`.
pub fn is_herdr_window(class: &str, initial_class: &str, programs: &[&str]) -> bool {
    let matches_name = |s: &str| {
        let low = s.to_ascii_lowercase();
        low == "herdr-app" || low == "herdr"
    };
    matches_name(class)
        || matches_name(initial_class)
        || programs
            .iter()
            .any(|p| matches_name(terminal::unwrap_program_name(p)))
}

/// Interactive shell program names that indicate an idle shell inside a Herdr
/// pane (safe to send a resume command to, and skipped during capture).
pub fn is_shell_name(name: &str) -> bool {
    let base = terminal::unwrap_program_name(name)
        .trim_start_matches('-')
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "bash" | "zsh" | "fish" | "sh" | "dash" | "nu" | "nushell" | "elvish" | "pwsh" | "ksh" | "tcsh" | "csh"
    )
}

#[derive(Debug, Clone, Deserialize)]
pub struct HcListEntry {
    pub address: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(rename = "where", default)]
    pub where_label: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HcListResponse {
    #[serde(default)]
    terminals: Vec<HcListEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HcForeground {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub pid: i32,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HcLabels {
    #[serde(rename = "where", default)]
    pub where_label: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HcStatus {
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HcTerminalDetail {
    pub address: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub labels: HcLabels,
    #[serde(default)]
    pub foreground: Option<HcForeground>,
    #[serde(default)]
    pub status: Option<HcStatus>,
}

/// Parse `hc ls --json`, keeping only local (`!address.contains('/')`) live
/// terminals.
pub fn parse_hc_ls(json: &str) -> Vec<HcListEntry> {
    let Ok(resp) = serde_json::from_str::<HcListResponse>(json) else {
        return Vec::new();
    };
    resp.terminals
        .into_iter()
        .filter(|t| !t.address.is_empty() && !t.address.contains('/') && t.state == "live")
        .collect()
}

/// Parse `hc get <addr> --json`.
pub fn parse_hc_get(json: &str) -> Option<HcTerminalDetail> {
    serde_json::from_str(json).ok()
}

/// Extract a flag's value from `argv` (supports `--flag val`, `--flag=val`, `-f val`).
fn flag_value(argv: &[String], flags: &[&str]) -> Option<String> {
    let mut i = 1;
    while i < argv.len() {
        let a = argv[i].as_str();
        for &f in flags {
            if a == f {
                return argv
                    .get(i + 1)
                    .filter(|v| !v.is_empty() && !v.starts_with('-'))
                    .cloned();
            }
            if f.starts_with("--") {
                if let Some(rest) = a.strip_prefix(f).and_then(|s| s.strip_prefix('=')) {
                    if !rest.is_empty() {
                        return Some(rest.to_string());
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Validate an agent conversation/session ID extracted from a file path or JSON
/// so we never inject weird path characters into a resume command.
fn valid_session_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Extract the active Antigravity CLI (`agy`) conversation ID from the symlink
/// targets of `/proc/<pid>/fd/*`.
///
/// Every live `agy` process (embedded or attached to the shared server) holds
/// an open file descriptor to `.../antigravity-cli/presence/<uuid>.lock` for
/// its current conversation, and embedded processes also hold
/// `.../antigravity-cli/conversations/<uuid>.db`. Prefer the presence lock
/// because it always reflects the active conversation for that process.
pub fn agy_session_id_from_fd_targets<'a>(
    targets: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let mut from_db: Option<String> = None;
    for target in targets {
        if let Some(rest) = target.rsplit_once("/antigravity-cli/presence/").map(|(_, r)| r) {
            if let Some(id) = rest.strip_suffix(".lock") {
                if valid_session_id(id) {
                    return Some(id.to_string());
                }
            }
        }
        if from_db.is_none() {
            if let Some(rest) = target
                .rsplit_once("/antigravity-cli/conversations/")
                .map(|(_, r)| r)
            {
                if let Some(id) = rest.strip_suffix(".db") {
                    if valid_session_id(id) {
                        from_db = Some(id.to_string());
                    }
                }
            }
        }
    }
    from_db
}

/// Read symlink targets of `/proc/<pid>/fd/*`.
fn read_fd_targets(pid: i32) -> Option<Vec<String>> {
    if pid <= 0 {
        return None;
    }
    let dir = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    Some(
        dir.flatten()
            .filter_map(|e| std::fs::read_link(e.path()).ok())
            .filter_map(|p| p.into_os_string().into_string().ok())
            .collect(),
    )
}

/// Read a single environment variable from `/proc/<pid>/environ`.
fn read_proc_env_var(pid: i32, key: &str) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let raw = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let prefix = format!("{key}=");
    raw.split(|&b| b == 0).find_map(|entry| {
        let s = std::str::from_utf8(entry).ok()?;
        let val = s.strip_prefix(&prefix)?;
        (!val.is_empty()).then(|| val.to_string())
    })
}

/// Inspect `/proc/<pid>/fd` of a running `agy` process to find its exact
/// active conversation ID.
pub fn detect_agy_session_id(pid: i32) -> Option<String> {
    let targets = read_fd_targets(pid)?;
    agy_session_id_from_fd_targets(targets.iter().map(String::as_str))
}

/// Parse a Claude Code `~/.claude/sessions/<pid>.json` file for its session ID.
pub fn parse_claude_session_file(json: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct ClaudeSession {
        #[serde(rename = "sessionId", alias = "session_id", default)]
        session_id: String,
    }
    let parsed: ClaudeSession = serde_json::from_str(json).ok()?;
    valid_session_id(&parsed.session_id).then_some(parsed.session_id)
}

/// Inspect `$CLAUDE_CONFIG_DIR/sessions/<pid>.json` (or `~/.claude/sessions/<pid>.json`)
/// for a running `claude` process.
pub fn detect_claude_session_id(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let base = read_proc_env_var(pid, "CLAUDE_CONFIG_DIR").or_else(|| {
        std::env::var("HOME")
            .ok()
            .map(|h| Path::new(&h).join(".claude").to_string_lossy().into_owned())
    })?;
    let path = Path::new(&base)
        .join("sessions")
        .join(format!("{pid}.json"));
    let text = std::fs::read_to_string(path).ok()?;
    parse_claude_session_file(&text)
}

fn looks_like_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let lens = [8, 4, 4, 4, 12];
    parts
        .iter()
        .zip(lens)
        .all(|(p, n)| p.len() == n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Extract the active OpenAI Codex thread ID from `/proc/<pid>/fd/*` targets.
///
/// Active Codex threads hold an open lock in `.../thread-writer-locks/<uuid>.lock`
/// (ignoring hidden dotfiles like `.coordination.lock`) and/or a rollout log in
/// `.../sessions/.../rollout-...-<uuid>.jsonl`.
pub fn codex_session_id_from_fd_targets<'a>(
    targets: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let mut from_rollout: Option<String> = None;
    for target in targets {
        if let Some(rest) = target.rsplit_once("/thread-writer-locks/").map(|(_, r)| r) {
            if !rest.starts_with('.') {
                if let Some(id) = rest.strip_suffix(".lock") {
                    if valid_session_id(id) {
                        return Some(id.to_string());
                    }
                }
            }
        }
        if from_rollout.is_none() && target.contains("/sessions/") {
            if let Some(fname) = target.rsplit('/').next() {
                if let Some(stem) = fname
                    .strip_prefix("rollout-")
                    .and_then(|s| s.strip_suffix(".jsonl"))
                {
                    // Rollout filenames end with `-<36-char-uuid>`.
                    if stem.len() >= 36 {
                        let tail = &stem[stem.len() - 36..];
                        if looks_like_uuid(tail) {
                            from_rollout = Some(tail.to_string());
                        }
                    }
                }
            }
        }
    }
    from_rollout
}

/// Inspect `/proc/<pid>/fd` of a running `codex` process for its active thread ID.
pub fn detect_codex_session_id(pid: i32) -> Option<String> {
    let targets = read_fd_targets(pid)?;
    codex_session_id_from_fd_targets(targets.iter().map(String::as_str))
}

/// Extract the active Grok CLI session ID from `/proc/<pid>/fd/*` targets.
///
/// Live `grok` processes keep `.../sessions/<encoded-cwd>/<uuid>/events.jsonl` open.
pub fn grok_session_id_from_fd_targets<'a>(
    targets: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    for target in targets {
        if let Some(rest) = target.rsplit_once("/sessions/").map(|(_, r)| r) {
            if let Some(before_events) = rest.strip_suffix("/events.jsonl") {
                if let Some((_, id)) = before_events.rsplit_once('/') {
                    if valid_session_id(id) {
                        return Some(id.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Parse `~/.grok/active_sessions.json` and find the session ID owned by `pid`.
pub fn parse_grok_active_sessions(json: &str, pid: i32) -> Option<String> {
    #[derive(Deserialize)]
    struct GrokActive {
        #[serde(default)]
        session_id: String,
        #[serde(default)]
        pid: i32,
    }
    let list: Vec<GrokActive> = serde_json::from_str(json).ok()?;
    list.into_iter()
        .find(|e| e.pid == pid && valid_session_id(&e.session_id))
        .map(|e| e.session_id)
}

/// Inspect `/proc/<pid>/fd` (falling back to `$GROK_HOME/active_sessions.json`
/// or `~/.grok/active_sessions.json`) for a running `grok` process.
pub fn detect_grok_session_id(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    if let Some(targets) = read_fd_targets(pid) {
        if let Some(id) = grok_session_id_from_fd_targets(targets.iter().map(String::as_str)) {
            return Some(id);
        }
    }
    let base = read_proc_env_var(pid, "GROK_HOME").or_else(|| {
        std::env::var("HOME")
            .ok()
            .map(|h| Path::new(&h).join(".grok").to_string_lossy().into_owned())
    })?;
    let text = std::fs::read_to_string(Path::new(&base).join("active_sessions.json")).ok()?;
    parse_grok_active_sessions(&text, pid)
}

/// Inode numbers of the files `pids` hold locks on, from `/proc/locks`:
/// `66: POSIX  ADVISORY  READ 3974 00:1e:19962867 1073741826 1073742335`.
/// Lines marked `->` are waiters and hold nothing.
pub fn locked_inodes(locks: &str, pids: &[i32]) -> Vec<u64> {
    let mut inodes = Vec::new();
    for line in locks.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.get(1) == Some(&"->") {
            continue;
        }
        let Some(at) = fields.iter().position(|f| f.matches(':').count() == 2) else {
            continue;
        };
        let pid = at.checked_sub(1).and_then(|i| fields[i].parse::<i32>().ok());
        let inode = fields[at].rsplit(':').next().and_then(|n| n.parse().ok());
        if let (Some(pid), Some(inode)) = (pid, inode) {
            if pids.contains(&pid) && !inodes.contains(&inode) {
                inodes.push(inode);
            }
        }
    }
    inodes
}

/// A Cursor CLI chat that a running process has open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorChat {
    pub id: String,
    /// Directory the chat belongs to. Cursor files chats by directory, and
    /// resuming an id from anywhere else opens an empty chat.
    pub cwd: Option<String>,
}

/// Find the chat under `chats` (`<config>/chats/<md5 of cwd>/<id>/store.db`)
/// whose database is one of `inodes`. Subagent chats and chats without a
/// conversation are skipped; of several, the most recently updated wins.
pub fn cursor_chat_from_inodes(chats: &Path, inodes: &[u64]) -> Option<CursorChat> {
    use std::os::unix::fs::MetadataExt;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Meta {
        has_conversation: Option<bool>,
        #[serde(default)]
        is_subagent: bool,
        #[serde(default)]
        updated_at_ms: u64,
        cwd: Option<String>,
    }

    let subdirs = |dir: &Path| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
    };
    let mut best: Option<(u64, CursorChat)> = None;
    for dir in subdirs(chats).flat_map(|project| subdirs(&project)) {
        // Only the inode is compared: on btrfs the device in `/proc/locks`
        // differs from the one `stat` reports.
        let Some(db) = ["store.db", "store.db-shm"]
            .iter()
            .filter_map(|f| std::fs::metadata(dir.join(f)).ok())
            .find(|m| inodes.contains(&m.ino()))
        else {
            continue;
        };
        let Some(id) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !looks_like_uuid(id) {
            continue;
        }
        // Older releases write no `meta.json`.
        let meta: Option<Meta> = std::fs::read_to_string(dir.join("meta.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        let (updated, cwd) = match meta {
            Some(m) if m.is_subagent || m.has_conversation == Some(false) => continue,
            Some(m) => (m.updated_at_ms, m.cwd.filter(|c| Path::new(c).is_absolute())),
            None => (db.mtime().max(0) as u64 * 1000, None),
        };
        if best.as_ref().is_none_or(|(t, _)| updated > *t) {
            best = Some((
                updated,
                CursorChat {
                    id: id.to_string(),
                    cwd,
                },
            ));
        }
    }
    best.map(|(_, chat)| chat)
}

/// Directories the Cursor CLI may keep its chats in, in the order it picks
/// them: `$CURSOR_CONFIG_DIR`, `$XDG_CONFIG_HOME/cursor`, `~/.cursor`.
fn cursor_config_dirs(pid: i32) -> Vec<std::path::PathBuf> {
    let var = |key: &str| {
        read_proc_env_var(pid, key)
            .or_else(|| std::env::var(key).ok())
            .filter(|v| !v.trim().is_empty())
            .map(std::path::PathBuf::from)
    };
    let mut dirs = Vec::new();
    dirs.extend(var("CURSOR_CONFIG_DIR"));
    dirs.extend(var("XDG_CONFIG_HOME").map(|d| d.join("cursor")));
    dirs.extend(var("HOME").map(|h| h.join(".cursor")));
    dirs
}

/// Find the chat a running `cursor-agent` has open. The CLI hides its
/// `/proc/<pid>/fd`, environment and working directory, but SQLite keeps a
/// lock on the open chat's database and `/proc/locks` still shows it.
pub fn detect_cursor_chat(pid: i32) -> Option<CursorChat> {
    if pid <= 0 {
        return None;
    }
    let mut pids = vec![pid];
    // After switching teams the CLI relaunches itself as a child process on
    // the same terminal. Agents started by a tool call get their own.
    let parent = crate::capture::read_proc(pid)?;
    for child in crate::capture::read_children(pid) {
        if child.stat.pgrp == parent.stat.pgrp
            && child
                .argv
                .iter()
                .take(5)
                .any(|a| a.ends_with("/index.js") && a.contains("cursor"))
        {
            pids.push(child.stat.pid);
        }
    }
    let inodes = locked_inodes(&std::fs::read_to_string("/proc/locks").ok()?, &pids);
    if inodes.is_empty() {
        return None;
    }
    cursor_config_dirs(pid)
        .iter()
        .find_map(|d| cursor_chat_from_inodes(&d.join("chats"), &inodes))
}

/// Best-effort live session ID lookup for supported CLI coding agents (`agy`,
/// `claude`, `codex`, `grok`, `cursor-agent`) by inspecting the running
/// process's open state.
pub fn detect_agent_session_id(
    program: &str,
    status_app: Option<&str>,
    pid: i32,
) -> Option<String> {
    let norm = terminal::unwrap_program_name(program).to_ascii_lowercase();
    let app = status_app.unwrap_or("").to_ascii_lowercase();
    if norm == "agy" || app == "antigravity" {
        detect_agy_session_id(pid)
    } else if norm == "claude" || app == "claude" || app == "claude-code" {
        detect_claude_session_id(pid)
    } else if norm == "codex" || app == "codex" || app == "openai-codex" {
        detect_codex_session_id(pid)
    } else if norm == "grok" || norm == "grok-cli" || app == "grok" {
        detect_grok_session_id(pid)
    } else if norm == "cursor-agent" || app == "cursor" || app == "cursor-agent" {
        detect_cursor_chat(pid).map(|c| c.id)
    } else {
        None
    }
}

/// Compute an idempotent shell command to resume `program` inside a Herdr pane,
/// or `None` if this program should not be automatically resumed.
pub fn build_resume_command(
    program: &str,
    status_app: Option<&str>,
    argv: &[String],
    pid: i32,
    cfg: &Config,
    tmux_clients: &[(i32, String)],
    zellij_env: Option<&str>,
) -> Option<String> {
    build_resume_command_with_session(
        program,
        status_app,
        argv,
        pid,
        cfg,
        tmux_clients,
        zellij_env,
        None,
    )
}

/// Like [`build_resume_command`], accepting a live session/conversation ID
/// detected from the running agent process (taking precedence over `argv` so
/// sessions started with `-c` or switched via `/resume` resume the exact
/// conversation from that pane).
#[allow(clippy::too_many_arguments)]
pub fn build_resume_command_with_session(
    program: &str,
    status_app: Option<&str>,
    argv: &[String],
    pid: i32,
    cfg: &Config,
    tmux_clients: &[(i32, String)],
    zellij_env: Option<&str>,
    detected_session: Option<&str>,
) -> Option<String> {
    let norm = terminal::unwrap_program_name(program).to_ascii_lowercase();
    let app = status_app.unwrap_or("").to_ascii_lowercase();

    if norm.is_empty() || is_shell_name(&norm) {
        return None;
    }

    let live_id = detected_session.filter(|s| valid_session_id(s));

    // Antigravity CLI (`agy`)
    if norm == "agy" || app == "antigravity" {
        if let Some(conv) = live_id
            .map(str::to_string)
            .or_else(|| flag_value(argv, &["--conversation", "--resume", "-r"]))
        {
            return Some(format!("agy --resume {}", shell_quote(&conv)));
        }
        return Some("agy --continue".into());
    }

    // Claude Code (`claude`)
    if norm == "claude" || app == "claude" || app == "claude-code" {
        if let Some(sid) = live_id
            .map(str::to_string)
            .or_else(|| flag_value(argv, &["--resume", "-r"]))
        {
            return Some(format!("claude --resume {}", shell_quote(&sid)));
        }
        return Some("claude --continue".into());
    }

    // OpenAI Codex CLI (`codex`)
    if norm == "codex" || app == "codex" || app == "openai-codex" {
        if let Some(sid) = live_id.map(str::to_string).or_else(|| {
            argv.iter().position(|a| a == "resume").and_then(|pos| {
                argv.get(pos + 1)
                    .filter(|v| !v.is_empty() && !v.starts_with('-'))
                    .cloned()
            })
        }) {
            return Some(format!("codex resume {}", shell_quote(&sid)));
        }
        return Some("codex resume --last".into());
    }

    // Grok CLI (`grok`)
    if norm == "grok" || norm == "grok-cli" || app == "grok" {
        if let Some(sid) = live_id
            .map(str::to_string)
            .or_else(|| flag_value(argv, &["--resume", "-r", "--session-id", "-s"]))
        {
            return Some(format!("grok --resume {}", shell_quote(&sid)));
        }
        return Some("grok --continue".into());
    }

    // Cursor CLI (`cursor-agent`). Without a known chat it opens a new one:
    // `--continue` exits when the directory has no earlier chat.
    if norm == "cursor-agent" || app == "cursor" || app == "cursor-agent" {
        if let Some(sid) = live_id
            .map(str::to_string)
            .or_else(|| flag_value(argv, &["--resume"]).filter(|id| looks_like_uuid(id)))
        {
            return Some(format!("cursor-agent --resume {}", shell_quote(&sid)));
        }
        return Some("cursor-agent".into());
    }

    // Pi coding agent (`pi`)
    if norm == "pi" || app == "pi" {
        if let Some(sid) = live_id
            .map(str::to_string)
            .or_else(|| flag_value(argv, &["--session-id", "--session"]))
        {
            return Some(format!("pi --session {}", shell_quote(&sid)));
        }
        return Some("pi --continue".into());
    }

    // OpenCode (`opencode`)
    if norm == "opencode" || app == "opencode" {
        if let Some(sid) = flag_value(argv, &["--session", "-s"]) {
            return Some(format!("opencode --session {}", shell_quote(&sid)));
        }
        return Some("opencode --continue".into());
    }

    // Terminal multiplexers (`tmux` / `zellij`)
    if cfg.reattach_multiplexers {
        let names = [program, norm.as_str()];
        if let Some((_, mux_argv)) =
            terminal::multiplexer_reattach(&names, argv, pid, tmux_clients, zellij_env)
        {
            return Some(
                mux_argv
                    .iter()
                    .map(|a| shell_quote(a))
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
    }

    // Any other program explicitly allowlisted in `relaunch_foreground`.
    if !argv.is_empty() && cfg.may_relaunch(&[program, norm.as_str()]) {
        return Some(
            argv.iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" "),
        );
    }

    None
}

/// Build the final line to send into a Herdr pane, prepending `cd <cwd> &&`
/// only when the pane's current working directory differs from the saved one.
pub fn command_for_pane(pane: &HerdrPane, current_cwd: Option<&str>) -> String {
    if let Some(want) = pane.cwd.as_deref().filter(|s| !s.is_empty()) {
        let same = current_cwd
            .map(|c| c.trim_end_matches('/') == want.trim_end_matches('/'))
            .unwrap_or(false);
        if !same && Path::new(want).is_dir() {
            return format!("cd {} && {}", shell_quote(want), pane.resume_command);
        }
    }
    pane.resume_command.clone()
}

/// Path to the local `herdr-core` Unix control socket, when discoverable from
/// `$HC_SOCKET` or `$XDG_RUNTIME_DIR/herdr-core/<session>.sock`.
pub fn socket_path() -> Option<std::path::PathBuf> {
    if let Ok(sock) = std::env::var("HC_SOCKET") {
        let trimmed = sock.trim();
        if !trimmed.is_empty() {
            return Some(std::path::PathBuf::from(trimmed));
        }
    }
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty())?;
    let session = std::env::var("HC_SESSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string());
    Some(
        std::path::PathBuf::from(runtime_dir)
            .join("herdr-core")
            .join(format!("{session}.sock")),
    )
}

/// Probe whether `herdr-core` is currently listening without invoking `hc`
/// (on Linux, `hc server status` and `hc ls` auto-start a stopped core).
///
/// Returns `Some(true)` if the socket accepts a connection, `Some(false)` if
/// the socket path is known and not listening, or `None` if neither
/// `$HC_SOCKET` nor `$XDG_RUNTIME_DIR` is set.
pub fn socket_listening() -> Option<bool> {
    let sock = socket_path()?;
    Some(std::os::unix::net::UnixStream::connect(&sock).is_ok())
}

/// Whether a local `herdr-core` server is currently running, without
/// auto-starting a stopped daemon.
pub fn server_running() -> bool {
    if let Some(listening) = socket_listening() {
        if !listening {
            return false;
        }
    }
    let Ok(status) = Command::new("hc").args(["server", "status"]).output() else {
        return false;
    };
    if !status.status.success() {
        return false;
    }
    parse_server_running(&String::from_utf8_lossy(&status.stdout))
}

pub(crate) fn hc_output(args: &[&str]) -> Option<String> {
    // Avoid auto-starting a stopped `herdr-core` daemon when probing live
    // panes for capture or busy detection.
    if socket_listening() == Some(false) {
        return None;
    }
    let out = Command::new("hc").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Capture active local Herdr sessions via `hc`. Returns `None` if `hc` is not
/// installed, the core is not running, or no local pane has a resumable session.
pub fn capture_panes(
    cfg: &Config,
    tmux_cache: &mut Option<Vec<(i32, String)>>,
    read_tmux: impl Fn() -> Vec<(i32, String)>,
    read_zellij_env: impl Fn(i32) -> Option<String>,
) -> Option<HerdrHint> {
    if !cfg.restore_herdr_sessions {
        return None;
    }
    let ls_json = hc_output(&["ls", "--json"])?;
    let locals = parse_hc_ls(&ls_json);
    let mut panes = Vec::new();
    for entry in locals {
        // Always query `hc get` for local live panes: `hc ls` keeps `"agent": "bash"`
        // for programs that don't emit a Herdr status report (e.g. `codex`, `tmux`,
        // `zellij`, `pi`, or allowlisted foreground CLIs). Plain idle shells are
        // filtered out once `detail.foreground` is read.
        let Some(detail_json) = hc_output(&["get", &entry.address, "--json"]) else {
            continue;
        };
        let Some(detail) = parse_hc_get(&detail_json) else {
            continue;
        };
        let Some(fg) = detail.foreground else {
            continue;
        };
        let prog_name = fg
            .argv
            .first()
            .map(|a| terminal::unwrap_program_name(a))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| terminal::unwrap_program_name(&fg.name));
        if is_shell_name(prog_name) && is_shell_name(&fg.name) {
            continue;
        }
        let norm = terminal::unwrap_program_name(prog_name);
        let tmux_slice: &[(i32, String)] = if norm == "tmux" || fg.name.starts_with("tmux:") {
            tmux_cache.get_or_insert_with(&read_tmux).as_slice()
        } else {
            &[]
        };
        let zellij_env = if norm == "zellij" {
            read_zellij_env(fg.pid)
        } else {
            None
        };
        let prog_name = if crate::agent::is_cursor_process(&fg.argv) {
            "cursor-agent"
        } else {
            prog_name
        };
        let status_app = detail.status.as_ref().and_then(|s| s.app.as_deref());
        let is_cursor =
            prog_name == "cursor-agent" || matches!(status_app, Some("cursor" | "cursor-agent"));
        let cursor_chat = if is_cursor {
            detect_cursor_chat(fg.pid)
        } else {
            None
        };
        let detected_session = if is_cursor {
            cursor_chat.as_ref().map(|c| c.id.clone())
        } else {
            detect_agent_session_id(prog_name, status_app, fg.pid)
        };
        let Some(resume_command) = build_resume_command_with_session(
            prog_name,
            status_app,
            &fg.argv,
            fg.pid,
            cfg,
            tmux_slice,
            zellij_env.as_deref(),
            detected_session.as_deref(),
        ) else {
            continue;
        };
        panes.push(HerdrPane {
            address: detail.address,
            where_label: detail.labels.where_label.or(entry.where_label),
            cwd: cursor_chat
                .and_then(|c| c.cwd)
                .or(fg.cwd)
                .or(detail.cwd)
                .or(entry.cwd),
            program: prog_name.to_string(),
            resume_command,
            disabled: false,
        });
    }
    (!panes.is_empty()).then_some(HerdrHint { panes })
}

/// Wait up to `timeout` for `herdr-core` to report at least one of the saved
/// local panes as live.
fn wait_for_herdr_ready(addresses: &[&str], timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(ls_json) = hc_output(&["ls", "--json"]) {
            let locals = parse_hc_ls(&ls_json);
            if addresses
                .iter()
                .any(|a| locals.iter().any(|l| l.address == *a))
            {
                return true;
            }
        }
        thread::sleep(Duration::from_millis(300));
    }
    false
}

/// Resume saved local Herdr panes once `herdr-app` / `herdr-core` is up.
/// Only sends a command into a pane that is currently sitting at an idle shell.
pub fn restore_panes(
    hint: &HerdrHint,
    dry_run: bool,
    quiet_dry_run: bool,
    report: &mut crate::restore::Report,
) {
    let active: Vec<&HerdrPane> = hint.panes.iter().filter(|p| !p.disabled).collect();
    if active.is_empty() {
        return;
    }
    if dry_run {
        if !quiet_dry_run {
            for p in active {
                let cmd = command_for_pane(p, None);
                println!("# hc send {} {}", p.address, shell_quote(&cmd));
            }
        }
        return;
    }
    let addrs: Vec<&str> = active.iter().map(|p| p.address.as_str()).collect();
    if !wait_for_herdr_ready(&addrs, Duration::from_secs(8)) {
        report.notes.push((
            "Herdr sessions".into(),
            "herdr-core did not report saved panes within 8 s; skipped session resume".into(),
        ));
        return;
    }
    // Brief settle so newly recovered bash prompts finish sourcing rc files.
    thread::sleep(Duration::from_millis(400));

    for pane in active {
        let pane_label = match &pane.where_label {
            Some(w) if !w.is_empty() => format!("herdr {} ({w})", pane.address),
            _ => format!("herdr {}", pane.address),
        };
        let Some(detail_json) = hc_output(&["get", &pane.address, "--json"]) else {
            report.notes.push((
                pane_label,
                "pane not found in herdr-core; skipped resume".into(),
            ));
            continue;
        };
        let Some(detail) = parse_hc_get(&detail_json) else {
            continue;
        };
        if detail.state != "live" {
            report.notes.push((
                pane_label,
                format!("pane is {}, not live; skipped resume", detail.state),
            ));
            continue;
        }
        if let Some(fg) = &detail.foreground {
            if !fg.name.is_empty() && !is_shell_name(&fg.name) {
                report.skipped.push((
                    pane_label,
                    format!("already running {}", fg.name),
                ));
                continue;
            }
        }
        let cur_cwd = detail
            .foreground
            .as_ref()
            .and_then(|f| f.cwd.as_deref())
            .or(detail.cwd.as_deref());
        let cmd = command_for_pane(pane, cur_cwd);
        match Command::new("hc")
            .args(["send", &pane.address, &cmd])
            .output()
        {
            Ok(out) if out.status.success() => {
                report
                    .arranged
                    .push((pane_label, format!("resumed `{}`", pane.resume_command)));
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                report.notes.push((
                    pane_label,
                    format!("hc send failed: {}", if err.is_empty() { "non-zero exit" } else { &err }),
                ));
            }
            Err(e) => {
                report
                    .notes
                    .push((pane_label, format!("could not run hc: {e}")));
            }
        }
    }
}

/// Parse the output of `hc server status` (JSON when piped, plain text on a
/// TTY) to determine whether `herdr-core` is actually running.
///
/// Never matches `"running"` as a blind substring (piped JSON contains the key
/// `"keeps_running_after_logout"`, which would otherwise false-positive).
pub fn parse_server_running(output: &str) -> bool {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if val.get("error").is_some() {
                return false;
            }
            if val.get("pid").and_then(|v| v.as_i64()).is_some_and(|p| p > 0) {
                return true;
            }
            return val
                .pointer("/core/id")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty());
        }
        return false;
    }
    // Plain-text fallback (TTY output: `core <name> (<id>) running, pid <N>, ...`).
    let lower = trimmed.to_ascii_lowercase();
    lower.contains(" running") && !lower.contains("not running")
}

/// Cleanly park a running `herdr-core` server before logout/reboot/shutdown
/// (`hc server stop`). Returns `None` if `hc` is not installed or no core is
/// running (without auto-starting a stopped core).
pub fn park_server(dry_run: bool) -> Option<Result<String, String>> {
    if !server_running() {
        return None;
    }
    if dry_run {
        return Some(Ok("would park herdr-core (hc server stop)".into()));
    }
    match Command::new("hc").args(["server", "stop"]).output() {
        Ok(out) if out.status.success() => {
            Some(Ok("parked herdr-core kept terminals (hc server stop)".into()))
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Some(Err(format!("hc server stop failed: {err}")))
        }
        Err(e) => Some(Err(format!("could not run hc server stop: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_local_live_terminals_only() {
        let json = r#"{
            "hidden_finished": 1,
            "machines": [],
            "terminals": [
                {"address": "t12", "agent": "antigravity", "cwd": "/home/u/encore", "state": "live", "where": "encore / 1"},
                {"address": "t2", "agent": "bash", "cwd": "/home/u", "state": "live", "where": "arcade / 1"},
                {"address": "remote/t4", "agent": "claude", "cwd": "/srv", "state": "live", "where": "remote / 1"},
                {"address": "t99", "agent": "claude", "cwd": "/tmp", "state": "finished", "where": "old"}
            ]
        }"#;
        let locals = parse_hc_ls(json);
        let addrs: Vec<&str> = locals.iter().map(|t| t.address.as_str()).collect();
        assert_eq!(addrs, vec!["t12", "t2"]);
    }

    #[test]
    fn builds_idempotent_resume_commands_for_agents_and_mux() {
        let cfg = Config::default();
        assert_eq!(
            build_resume_command("bash", None, &v(&["/usr/bin/bash"]), 1, &cfg, &[], None),
            None
        );
        assert_eq!(
            build_resume_command("agy", Some("antigravity"), &v(&["agy", "-c"]), 1, &cfg, &[], None)
                .as_deref(),
            Some("agy --continue")
        );
        assert_eq!(
            build_resume_command(
                "agy",
                Some("antigravity"),
                &v(&["agy", "--conversation", "abc-123"]),
                1,
                &cfg,
                &[],
                None
            )
            .as_deref(),
            Some("agy --resume abc-123")
        );
        assert_eq!(
            build_resume_command("claude", None, &v(&["claude"]), 1, &cfg, &[], None).as_deref(),
            Some("claude --continue")
        );
        assert_eq!(
            build_resume_command(
                "claude",
                None,
                &v(&["claude", "--resume", "sess_9"]),
                1,
                &cfg,
                &[],
                None
            )
            .as_deref(),
            Some("claude --resume sess_9")
        );
        assert_eq!(
            build_resume_command("codex", None, &v(&["codex"]), 1, &cfg, &[], None).as_deref(),
            Some("codex resume --last")
        );
        assert_eq!(
            build_resume_command(
                "tmux: client",
                None,
                &v(&["tmux"]),
                42,
                &cfg,
                &[(42, "ops".into())],
                None
            )
            .as_deref(),
            Some("tmux new-session -A -s ops")
        );
        // Non-allowlisted arbitrary program is skipped unless in relaunch_foreground.
        assert_eq!(
            build_resume_command("nvim", None, &v(&["nvim", "main.rs"]), 1, &cfg, &[], None),
            None
        );
        let cfg_allow = Config {
            relaunch_foreground: v(&["nvim"]),
            ..Config::default()
        };
        assert_eq!(
            build_resume_command("nvim", None, &v(&["nvim", "main.rs"]), 1, &cfg_allow, &[], None)
                .as_deref(),
            Some("nvim main.rs")
        );
    }

    #[test]
    fn command_for_pane_cds_only_when_cwd_differs() {
        let p = HerdrPane {
            address: "t12".into(),
            where_label: Some("encore / 1".into()),
            cwd: Some("/tmp".into()),
            program: "agy".into(),
            resume_command: "agy --continue".into(),
            disabled: false,
        };
        assert_eq!(command_for_pane(&p, Some("/tmp")), "agy --continue");
        assert_eq!(command_for_pane(&p, Some("/tmp/")), "agy --continue");
        assert_eq!(
            command_for_pane(&p, Some("/")),
            "cd /tmp && agy --continue"
        );
    }

    #[test]
    fn extracts_agy_and_claude_session_ids_and_prefers_live_id() {
        let fds = [
            "/home/u/.gemini/antigravity-cli/conversations/old-db-id.db",
            "/home/u/.gemini/antigravity-cli/presence/bf8c8514-586f-458f-a09c-675f25ac920b.lock",
        ];
        assert_eq!(
            agy_session_id_from_fd_targets(fds).as_deref(),
            Some("bf8c8514-586f-458f-a09c-675f25ac920b")
        );
        // Falls back to conversations/<id>.db if no presence lock is open.
        assert_eq!(
            agy_session_id_from_fd_targets([
                "/home/u/.gemini/antigravity-cli/conversations/conv-42.db",
            ])
            .as_deref(),
            Some("conv-42")
        );
        assert_eq!(
            parse_claude_session_file(r#"{"pid":123,"sessionId":"sess-abc-99","cwd":"/tmp"}"#)
                .as_deref(),
            Some("sess-abc-99")
        );

        let cfg = Config::default();
        // Live session ID overrides `agy -c` AND stale `--resume` flags in argv.
        assert_eq!(
            build_resume_command_with_session(
                "agy",
                Some("antigravity"),
                &v(&["agy", "-c"]),
                1,
                &cfg,
                &[],
                None,
                Some("bf8c8514-586f-458f-a09c-675f25ac920b"),
            )
            .as_deref(),
            Some("agy --resume bf8c8514-586f-458f-a09c-675f25ac920b")
        );
        assert_eq!(
            build_resume_command_with_session(
                "claude",
                None,
                &v(&["claude", "--continue"]),
                1,
                &cfg,
                &[],
                None,
                Some("sess-abc-99"),
            )
            .as_deref(),
            Some("claude --resume sess-abc-99")
        );
        assert_eq!(
            build_resume_command(
                "opencode",
                None,
                &v(&["opencode", "-s", "oc-7"]),
                1,
                &cfg,
                &[],
                None,
            )
            .as_deref(),
            Some("opencode --session oc-7")
        );
    }

    #[test]
    fn extracts_codex_grok_and_pi_session_ids_and_resume_commands() {
        // Codex thread-writer-locks takes precedence and ignores dotfiles.
        let codex_fds = [
            "/home/u/.codex/thread-writer-locks/.coordination.lock",
            "/home/u/.codex/sessions/2026/12/24/rollout-2026-12-24T12-46-13-01a2a929-1b57-7791-8bbe-89d7fc120dd6.jsonl",
            "/home/u/.codex/thread-writer-locks/01a2a929-1b57-7791-8bbe-89d7fc120dd6.lock",
        ];
        assert_eq!(
            codex_session_id_from_fd_targets(codex_fds).as_deref(),
            Some("01a2a929-1b57-7791-8bbe-89d7fc120dd6")
        );
        // Falls back to rollout filename UUID when no lock FD is open.
        assert_eq!(
            codex_session_id_from_fd_targets([
                "/home/u/.codex/sessions/2026/12/24/rollout-2026-12-24T12-46-13-01a2a929-1b57-7791-8bbe-89d7fc120dd6.jsonl",
            ])
            .as_deref(),
            Some("01a2a929-1b57-7791-8bbe-89d7fc120dd6")
        );

        // Grok events.jsonl FD & active_sessions.json PID lookup.
        assert_eq!(
            grok_session_id_from_fd_targets([
                "/home/u/.grok/sessions/%2Fhome%2Fu%2Fproj/01a2aeea-1c0d-7e82-8d69-0fa57ebb029d/events.jsonl",
            ])
            .as_deref(),
            Some("01a2aeea-1c0d-7e82-8d69-0fa57ebb029d")
        );
        let active_json = r#"[
            {"session_id": "01a2a91d-e318-71f2-a472-47169ef20736", "pid": 1234},
            {"session_id": "01a2aeea-1c0d-7e82-8d69-0fa57ebb029d", "pid": 5678}
        ]"#;
        assert_eq!(
            parse_grok_active_sessions(active_json, 5678).as_deref(),
            Some("01a2aeea-1c0d-7e82-8d69-0fa57ebb029d")
        );
        assert_eq!(parse_grok_active_sessions(active_json, 9999), None);

        let cfg = Config::default();
        assert_eq!(
            build_resume_command_with_session(
                "codex",
                None,
                &v(&["/usr/lib/openai-codex/bin/codex"]),
                1,
                &cfg,
                &[],
                None,
                Some("01a2a929-1b57-7791-8bbe-89d7fc120dd6"),
            )
            .as_deref(),
            Some("codex resume 01a2a929-1b57-7791-8bbe-89d7fc120dd6")
        );
        assert_eq!(
            build_resume_command_with_session(
                "grok",
                Some("grok"),
                &v(&["/usr/lib/grok-cli/grok"]),
                1,
                &cfg,
                &[],
                None,
                Some("01a2aeea-1c0d-7e82-8d69-0fa57ebb029d"),
            )
            .as_deref(),
            Some("grok --resume 01a2aeea-1c0d-7e82-8d69-0fa57ebb029d")
        );
        assert_eq!(
            build_resume_command(
                "grok",
                Some("grok"),
                &v(&["grok"]),
                1,
                &cfg,
                &[],
                None,
            )
            .as_deref(),
            Some("grok --continue")
        );
        assert_eq!(
            build_resume_command(
                "pi",
                None,
                &v(&["pi"]),
                1,
                &cfg,
                &[],
                None,
            )
            .as_deref(),
            Some("pi --continue")
        );
    }

    #[test]
    fn finds_cursor_chat_from_database_locks() {
        use std::os::unix::fs::MetadataExt;

        let locks = "1: POSIX  ADVISORY  READ 3974 00:1e:19962867 1073741826 1073742335\n\
                     1: -> POSIX  ADVISORY  WRITE 3974 00:1e:555 0 EOF\n\
                     2: FLOCK  ADVISORY  WRITE 77 00:1e:42 0 EOF\n\
                     3: POSIX  ADVISORY  READ 3974 00:1e:19962867 128 128\n";
        assert_eq!(locked_inodes(locks, &[3974]), vec![19962867]);
        assert!(locked_inodes(locks, &[5]).is_empty());

        let root = std::env::temp_dir().join(format!("encore-cursor-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat = |id: &str, meta: Option<&str>| {
            let dir = root.join("bec8cdb56624ece851c1e0b5a9281647").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("store.db"), "").unwrap();
            if let Some(meta) = meta {
                std::fs::write(dir.join("meta.json"), meta).unwrap();
            }
            std::fs::metadata(dir.join("store.db")).unwrap().ino()
        };
        let main = "07fed231-11f9-45f1-b969-dc07f7a06871";
        let old = "fa4c1293-3f6b-42fb-9ba7-59693d33bc91";
        let main_ino = chat(
            main,
            Some(r#"{"hasConversation":true,"updatedAtMs":200,"cwd":"/home/u/Work"}"#),
        );
        let sub_ino = chat(
            "11111111-2222-4333-8444-555555555555",
            Some(r#"{"hasConversation":true,"isSubagent":true,"updatedAtMs":300}"#),
        );
        let empty_ino = chat(
            "22222222-2222-4333-8444-555555555555",
            Some(r#"{"hasConversation":false,"updatedAtMs":300}"#),
        );
        let old_ino = chat(old, None);

        assert_eq!(
            cursor_chat_from_inodes(&root, &[sub_ino, main_ino, empty_ino]),
            Some(CursorChat {
                id: main.into(),
                cwd: Some("/home/u/Work".into()),
            })
        );
        assert_eq!(cursor_chat_from_inodes(&root, &[sub_ino, empty_ino]), None);
        assert_eq!(
            cursor_chat_from_inodes(&root, &[old_ino]).map(|c| c.id),
            Some(old.to_string())
        );
        let _ = std::fs::remove_dir_all(&root);

        let cfg = Config::default();
        let argv = v(&["cursor-agent", "--yolo", "fix the build"]);
        assert_eq!(
            build_resume_command_with_session(
                "cursor-agent",
                None,
                &argv,
                1,
                &cfg,
                &[],
                None,
                Some(main),
            ),
            Some(format!("cursor-agent --resume {main}"))
        );
        assert_eq!(
            build_resume_command("cursor-agent", None, &argv, 1, &cfg, &[], None).as_deref(),
            Some("cursor-agent")
        );
    }

    #[test]
    fn parses_hc_server_status_json_without_substring_false_positives() {
        let running_json = r#"{"core":{"id":"1a9e7bfa","name":"host"},"keeps_running_after_logout":true,"live":5,"pid":1914}"#;
        assert!(parse_server_running(running_json));

        let stopped_error_json = r#"{"error":{"kind":"unavailable","message":"not running"},"keeps_running_after_logout":false}"#;
        assert!(!parse_server_running(stopped_error_json));

        let stopped_zero_pid = r#"{"keeps_running_after_logout":true,"pid":0}"#;
        assert!(!parse_server_running(stopped_zero_pid));

        assert!(parse_server_running("core host (1a9e7bfa) running, pid 1914, up 42s"));
        assert!(!parse_server_running("herdr-core is not running"));
        assert!(!parse_server_running(""));
    }
}
