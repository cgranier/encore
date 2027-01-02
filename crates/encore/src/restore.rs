//! Relaunch the windows of a layout.
//!
//! Each window is launched through Hyprland's `exec` dispatcher with inline
//! window rules (`exec [workspace 3 silent; float; ...] cmd`), so Hyprland
//! itself places the window when it maps. That avoids racing on window events.
//! When `omarchy-launch-app` is on `PATH`, the command is wrapped with it
//! so the app runs in its own `app-graphical.slice` scope instead of inside
//! the compositor unit. If that helper is missing but `app-graphical.slice`
//! exists, restore falls back to `systemd-run --user --scope`.
//!
//! Exec rules only reach windows whose process carries the launch's
//! `HL_EXEC_RULE_TOKEN` (or, failing that, its pid). An app that hands the
//! launch to an instance that is already running (a browser, a web app while
//! the browser runs, a single-instance terminal) maps its window from that
//! other process, so the rules miss it. For a launch that restore knows is
//! handed off (see below), it installs a temporary named window rule
//! (`hl.window_rule`) matching that entry's initial class, carrying the same
//! placement as its exec rules (see [`handoff_rule_fields`] for what is
//! carried), just before launching, and turns it off once the launch's
//! window has been found or its waits have run out; Hyprland then places the
//! window itself when it maps, on its workspace and never on the one being
//! looked at. Hyprland also turns the rule off by itself after
//! [`HANDOFF_RULE_EXPIRY`] in case encore dies first. As a fallback, for a
//! rule that could not be installed and for hand-offs restore does not know
//! of, it watches for a while after launching for new windows that belong
//! to a launched entry but landed elsewhere, and moves them (see
//! [`correspond`]).
//!
//! The `workspace` rule only picks the workspace. Inside it, dwindle splits
//! whichever tile is under the pointer, so a workspace comes back with the
//! right windows in the wrong places. Once the windows have mapped, restore
//! rebuilds the tiling of each workspace it launched into (see
//! [`crate::tiling`] and [`arrange`]).
//!
//! Windows recorded in one process (a browser's normal and web app windows)
//! are relaunched as one command each, and every command after the first
//! hands its window to the process the first one started. Chromium cannot
//! take that hand-off until it has finished starting: a second command that
//! arrives earlier may conclude the profile is unlocked, lose the race for
//! the lock and quit without a window (see [`handoff_leader`]). So such a
//! launch first waits for a window of the process launched before it, and
//! is launched once more if its own window does not appear. Its temporary
//! rule covers only that launch and its relaunch, so that windows the
//! browser reopens by itself are not swept along for longer than needed,
//! and each rule is off before the next handed-off launch installs its own.

use crate::browser::BrowserWindow;
use crate::hypr::{self, Client};
use crate::model::{shell_quote, Layout, MonitorInfo, WindowEntry};
use crate::tiling::{self, Rect};
use anyhow::Result;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Options {
    /// Print what would run without running it.
    pub dry_run: bool,
    /// Pause between launches so apps don't all start at once.
    pub stagger: Duration,
    /// Optional initial wait before launching the first window (e.g. letting a
    /// local backend or gateway service start up after login).
    pub initial_delay: Duration,
    /// Launch only the windows that have no live counterpart. The default:
    /// restoring into a session that still has some of the windows must not
    /// open them twice. Off with `--all`.
    pub missing_only: bool,
    /// After launching, watch this long for windows that missed their exec
    /// rules and move them to their saved workspace. Zero disables it, and
    /// with it `arrange`, which needs to know which window is which.
    pub fixup: Duration,
    /// Afterwards, rebuild the tiling of the dwindle workspaces that got
    /// windows so that tiled windows get their saved position and size.
    pub arrange: bool,
    /// Also rebuild the workspace being looked at (the focused monitor's
    /// active one). Login restore needs it for the workspace it starts on.
    pub arrange_on_screen: bool,
    /// Execute optional `on_enter` / `on_leave` layout hook commands.
    pub run_hooks: bool,
    /// Proceed with `encore switch` even if a window being closed has an
    /// active coding agent or high-signal foreground command.
    pub force: bool,
    /// Suppress human-readable stdout lines during `dry_run` (used by `--json`
    /// so stdout contains only structured JSON).
    pub quiet_dry_run: bool,
    /// Focus the layout's target active workspace(s) after launching (used by
    /// `--ws empty` so the newly created workspace comes into view unless
    /// `--background` is set).
    pub focus_workspaces: bool,
    /// Reposition already-open live windows matching saved entries back to
    /// their saved workspace, floating geometry, pinned, and fullscreen state
    /// instead of skipping them untouched (enabled by default with `--class`
    /// unless `--no-reposition` is set, or explicitly via `--reposition`).
    pub reposition_open: bool,
    /// Update the active restored-layout marker (`encore restored`) and
    /// supersede any prior pending late-arrival transaction. Disabled for
    /// single-app `--class` restores so partial restores do not overwrite the
    /// session's active layout name.
    pub record_restored: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dry_run: false,
            stagger: Duration::from_millis(250),
            initial_delay: Duration::ZERO,
            missing_only: true,
            fixup: Duration::from_secs(20),
            arrange: true,
            arrange_on_screen: true,
            run_hooks: true,
            force: false,
            quiet_dry_run: false,
            focus_workspaces: false,
            reposition_open: false,
            record_restored: true,
        }
    }
}

/// Schema version for structured JSON restore/switch reports and transaction
/// status snapshots.
pub const OUTCOME_SCHEMA: u32 = 1;

/// Machine-readable lifecycle state of one layout entry during restore/switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowOutcomeState {
    Planned,
    Skipped,
    DispatchAccepted,
    ProcessFailed,
    PendingMapping,
    Mapped,
    Placed,
    PlacementFailed,
}

/// Machine-readable process launch observation for one entry.
///
/// A detached wrapper or singleton handoff exiting `0` does not prove a window
/// mapped; `Unknown` is reported whenever child exit status is not reliably
/// observed for that attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessOutcome {
    NotRun,
    Unknown,
    Failed,
}

/// Privacy-safe structured outcome for a single entry in a restored layout.
/// Never includes captured environment values, full argv, personal titles, or
/// personal document paths.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WindowOutcome {
    pub entry_index: usize,
    pub class: String,
    pub workspace: String,
    pub floating: bool,
    pub launch_strategy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_id: Option<String>,
    pub desktop_launcher_distinct: bool,
    pub state: WindowOutcomeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    pub process_outcome: ProcessOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_category: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_libraries: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Aggregate counters distinguishing requested process launches from expected,
/// mapped, placed, failed, and pending windows (one process can produce many
/// windows, e.g. same-process multi-window browsers).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RestoreSummary {
    pub total_entries: usize,
    pub enabled_entries: usize,
    pub expected_windows: usize,
    pub requested_launches: usize,
    pub mapped_windows: usize,
    pub placed_windows: usize,
    pub skipped: usize,
    pub failed: usize,
    pub pending: usize,
    pub closed: usize,
}

/// Final or active disposition of a late-arrival reconciliation transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionDisposition {
    Pending,
    Reconciled,
    PartiallyReconciled,
    ExpiredUnmapped,
    Cancelled,
}

/// Privacy-safe persisted transaction status exposed via `encore status --json`
/// and embedded in `encore restore --json` when pending windows remain.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RestoreTransactionStatus {
    pub schema: u32,
    pub transaction_id: String,
    pub instance: String,
    pub layout: String,
    pub status: TransactionDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub expires_at: u64,
    pub resolved_entries: Vec<usize>,
    pub unresolved_entries: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reconciled_workspaces: Vec<String>,
}

/// Privacy-safe summary of an active task inside a window that `encore switch`
/// would close. Omits free-form command arguments and personal window titles.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SwitchBusyPreviewItem {
    pub kind: String,
    pub program: String,
    pub source: String,
}

/// Additive, privacy-safe preview payload included in `encore switch --dry-run --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SwitchPreviewJson {
    pub keep_count: usize,
    pub launch_count: usize,
    pub close_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closing_apps: Vec<String>,
    #[serde(default)]
    pub busy_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub busy_items: Vec<SwitchBusyPreviewItem>,
}

/// Top-level versioned JSON output for `encore restore --json` and
/// `encore switch --json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RestoreJsonReport {
    pub schema: u32,
    pub layout: String,
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_workspace: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_id: Option<String>,
    pub summary: RestoreSummary,
    pub windows: Vec<WindowOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_transaction: Option<RestoreTransactionStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arranged_workspaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_preview: Option<SwitchPreviewJson>,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub launched: Vec<String>,
    /// Windows closed gracefully during a context switch (`encore switch`).
    pub closed: Vec<String>,
    pub skipped: Vec<(String, String)>,
    /// Entries that could not be launched, or were launched but could not be
    /// moved to their workspace afterwards, with the reason.
    pub failed: Vec<(String, String)>,
    /// Launched/expected entries that had not mapped before `--fixup` timed
    /// out. When `encore watch` is running, a bounded late-arrival transaction
    /// reconciles them if they map shortly afterwards.
    pub unmapped: Vec<(String, String)>,
    /// Windows that missed their exec rules (or were repositioned during a
    /// switch / monitor-profile reflow) and were moved afterwards, with the
    /// workspace they were moved to.
    pub moved: Vec<(String, String)>,
    /// Workspaces whose tiling or groups were rebuilt (or already matched),
    /// with what was done.
    pub arranged: Vec<(String, String)>,
    /// Workspaces, or windows in them, whose saved tiled geometry could not
    /// be restored, with the reason.
    pub not_arranged: Vec<(String, String)>,
    /// Things that did not go as planned but were worked around, such as a
    /// window launched a second time because the first launch showed none.
    pub notes: Vec<(String, String)>,
    /// Browser profiles marked as cleanly exited before their browser was
    /// relaunched (or that would be, in a dry run): the `Preferences` file
    /// and the `exit_type` it had.
    pub profiles_marked: Vec<(String, String)>,
    /// Structured, privacy-safe per-entry outcomes populated by restore/switch.
    pub outcomes: Vec<WindowOutcome>,
    /// Active late-arrival reconciliation transaction (if unresolved windows
    /// remain when restore returns).
    pub pending_transaction: Option<RestoreTransactionStatus>,
    /// Target workspace ID when stamping a layout via `--ws` (e.g. `--ws empty`).
    pub target_workspace: Option<i32>,
    /// Privacy-safe switch preview populated by `encore switch --dry-run`.
    pub switch_preview: Option<SwitchPreviewJson>,
}

impl Report {
    /// Build a versioned, privacy-safe JSON report suitable for `--json` output.
    pub fn to_json_report(&self, layout: &str, dry_run: bool) -> RestoreJsonReport {
        let mut summary = RestoreSummary {
            total_entries: self.outcomes.len(),
            closed: self.closed.len(),
            ..Default::default()
        };
        for o in &self.outcomes {
            let disabled = o.skip_reason.as_deref() == Some("disabled");
            if !disabled {
                summary.enabled_entries += 1;
            }
            if !disabled && o.skip_reason.as_deref() != Some("no_command") {
                summary.expected_windows += 1;
            }
            match o.state {
                WindowOutcomeState::Planned => {
                    summary.requested_launches += 1;
                }
                WindowOutcomeState::Skipped => {
                    summary.skipped += 1;
                    if o.skip_reason.as_deref() == Some("already_open") {
                        summary.mapped_windows += 1;
                        summary.placed_windows += 1;
                    }
                }
                WindowOutcomeState::DispatchAccepted => {
                    summary.requested_launches += 1;
                }
                WindowOutcomeState::ProcessFailed => {
                    summary.failed += 1;
                }
                WindowOutcomeState::PendingMapping => {
                    if o.launch_strategy != "browser_self_reopen"
                        && o.launch_strategy != "shared_process"
                    {
                        summary.requested_launches += 1;
                    }
                    summary.pending += 1;
                }
                WindowOutcomeState::Mapped => {
                    if o.launch_strategy != "browser_self_reopen"
                        && o.launch_strategy != "shared_process"
                    {
                        summary.requested_launches += 1;
                    }
                    summary.mapped_windows += 1;
                }
                WindowOutcomeState::Placed => {
                    if o.launch_strategy != "browser_self_reopen"
                        && o.launch_strategy != "shared_process"
                        && o.skip_reason.as_deref() != Some("already_open")
                    {
                        summary.requested_launches += 1;
                    }
                    summary.mapped_windows += 1;
                    summary.placed_windows += 1;
                }
                WindowOutcomeState::PlacementFailed => {
                    if o.launch_strategy != "browser_self_reopen"
                        && o.launch_strategy != "shared_process"
                    {
                        summary.requested_launches += 1;
                    }
                    summary.failed += 1;
                }
            }
        }
        let arranged_workspaces = self
            .arranged
            .iter()
            .map(|(ws, _)| ws.clone())
            .collect();
        RestoreJsonReport {
            schema: OUTCOME_SCHEMA,
            layout: layout.to_string(),
            dry_run,
            target_workspace: self.target_workspace,
            transaction_id: self
                .pending_transaction
                .as_ref()
                .map(|tx| tx.transaction_id.clone()),
            summary,
            windows: self.outcomes.clone(),
            pending_transaction: self.pending_transaction.clone(),
            arranged_workspaces,
            switch_preview: self.switch_preview.clone(),
        }
    }
}

/// Progress events emitted by [`restore_with_progress`] and
/// [`switch_with_progress`] so callers (like `encore-ui`) can show live
/// progress instead of blocking silently.
#[derive(Debug, Clone)]
pub enum RestoreEvent {
    Closing { count: usize },
    Launching { index: usize, total: usize, label: String },
    WaitingHandoff { label: String },
    Fixup { pending: usize },
    Arranging { workspaces: usize },
    Grouping { groups: usize },
}

/// How often the placement fallback polls the client list if the event socket
/// is unavailable.
const FIXUP_POLL: Duration = Duration::from_millis(300);
/// Pause before rebuilding the tiling, for windows that just mapped.
const ARRANGE_SETTLE: Duration = Duration::from_millis(500);
/// Bounded lifetime of a late-arrival reconciliation transaction persisted
/// when `encore restore` finishes with windows that have not mapped yet.
pub const PENDING_RESTORE_TTL: Duration = Duration::from_secs(90);
/// Tries per workspace when the pointer moves between planning and running.
const ARRANGE_ATTEMPTS: usize = 3;
/// Pixels a tiled window may be off its saved geometry and still count as
/// in place (rounding of fractional tiles).
const TILE_TOLERANCE: f64 = 3.0;
/// How long a launch that hands its window to a process started earlier in
/// the same restore waits for that process to show a window. A browser
/// restoring its session on a machine that just booted can take a while.
const HANDOFF_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a handed-off launch waits for its own window before it is
/// launched once more.
const HANDOFF_WINDOW_TIMEOUT: Duration = Duration::from_secs(10);
/// How often those waits poll the client list.
const HANDOFF_POLL: Duration = Duration::from_millis(200);
/// After the first window of an app shows, how long to give the app to
/// reopen its other windows by itself before asking it for them.
const SELF_REOPEN_SETTLE: Duration = Duration::from_secs(2);

/// Special workspaces get ids in -99..=-2 (`SPECIAL_WORKSPACE_START` is -99
/// in Hyprland 0.56); named workspaces are allocated downwards from -1337.
/// Hyprland 0.57 may omit the id; serde then supplies zero. In that case
/// the name distinguishes special workspaces from ordinary named ones.
fn special_id_or_name(id: i32, name: &str) -> bool {
    (-99..=-2).contains(&id) || (id == 0 && crate::capture::is_special_workspace(name))
}

fn is_special(w: &WindowEntry) -> bool {
    special_id_or_name(w.workspace_id, w.workspace_name.trim())
}

/// Workspace selector for a saved window: the id for normal workspaces,
/// `special:<name>` for special ones and `name:<name>` for named ones. The
/// same string works in the `workspace` exec rule and in `hl.dsp.window.move`.
pub fn workspace_selector(w: &WindowEntry) -> Result<String, String> {
    workspace_selector_for(w.workspace_id, w.workspace_name.trim())
}

fn workspace_selector_for(id: i32, name: &str) -> Result<String, String> {
    if id > 0 {
        return Ok(id.to_string());
    }
    let sel = if special_id_or_name(id, name) {
        if name.is_empty() || name == "special" {
            "special".to_string()
        } else if name.starts_with("special:") {
            name.to_string()
        } else {
            format!("special:{name}")
        }
    } else if name.is_empty() {
        return Err(format!("named workspace {id} has no name recorded"));
    } else {
        format!("name:{name}")
    };

    Ok(sel)
}

/// Inline rules are `;`-separated inside `[...]` and Hyprland cuts the list
/// at the first `]`, so values containing either cannot be expressed.
fn rule_value(what: &str, v: &str) -> Result<(), String> {
    if v.contains(';') || v.contains(']') {
        Err(format!(
            "{what} `{v}` contains `;` or `]`, which exec rules cannot carry"
        ))
    } else {
        Ok(())
    }
}

/// One placement rule for a relaunched window. Both the inline `exec` rules
/// and the temporary named rule of a handed-off launch are rendered from
/// these, so the two cannot drift apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Workspace selector (see [`workspace_selector`]); always silent.
    Workspace(String),
    /// Monitor name; always silent.
    Monitor(String),
    Float,
    Size(i32, i32),
    /// Monitor-local position.
    Move(i32, i32),
    Center,
    Pin,
    Maximize,
    Fullscreen,
}

impl Effect {
    /// The rule as written inside `exec [...]`.
    fn exec_rule(&self) -> String {
        match self {
            Effect::Workspace(ws) => format!("workspace {ws} silent"),
            // Without `silent` the rule focuses that monitor when it differs
            // from the current one.
            Effect::Monitor(m) => format!("monitor {m} silent"),
            Effect::Float => "float".into(),
            Effect::Size(w, h) => format!("size {w} {h}"),
            Effect::Move(x, y) => format!("move {x} {y}"),
            Effect::Center => "center".into(),
            Effect::Pin => "pin".into(),
            Effect::Maximize => "maximize".into(),
            Effect::Fullscreen => "fullscreen".into(),
        }
    }

    /// The field of an `hl.window_rule` spec that has the same effect, for
    /// those verified live on Hyprland 0.56.2 to place a window that maps
    /// without changing focus or the workspace on screen. `None` for the
    /// rest (see [`handoff_rule_fields`]).
    fn rule_field(&self) -> Option<(&'static str, hypr::RuleValue)> {
        use hypr::RuleValue::{On, Str};
        Some(match self {
            Effect::Workspace(ws) => ("workspace", Str(format!("{ws} silent"))),
            Effect::Float => ("float", On),
            Effect::Size(w, h) => ("size", Str(format!("{w} {h}"))),
            Effect::Move(x, y) => ("move", Str(format!("{x} {y}"))),
            Effect::Center => ("center", On),
            Effect::Maximize => ("maximize", On),
            Effect::Fullscreen => ("fullscreen", On),
            Effect::Monitor(_) | Effect::Pin => return None,
        })
    }
}

/// The placement rules of a saved window.
///
/// `saved` are the monitors recorded in the layout (to turn the global `at`
/// into monitor-local coordinates, which is what the `move` rule takes) and
/// `connected` the names of the monitors present now; `None` means unknown,
/// in which case the saved monitor is assumed present.
pub fn effects_for(
    w: &WindowEntry,
    saved: &[MonitorInfo],
    connected: Option<&[String]>,
) -> Result<Vec<Effect>, String> {
    let ws = workspace_selector(w)?;
    rule_value("workspace", &ws)?;
    let mut rules = vec![Effect::Workspace(ws)];

    let present = !w.monitor.is_empty() && connected.is_none_or(|c| c.contains(&w.monitor));
    if present {
        rule_value("monitor", &w.monitor)?;
        rules.push(Effect::Monitor(w.monitor.clone()));
    }
    if w.floating {
        rules.push(Effect::Float);
        rules.push(Effect::Size(w.size[0], w.size[1]));
        // The move rule is relative to the monitor of the target workspace.
        // If the saved monitor is gone, the saved offset means nothing on
        // whichever monitor the workspace lands on, so center instead.
        match saved.iter().find(|m| m.name == w.monitor) {
            Some(m) if present => rules.push(Effect::Move(w.at[0] - m.x, w.at[1] - m.y)),
            _ => rules.push(Effect::Center),
        }
    }
    if w.pinned {
        rules.push(Effect::Pin);
    }
    // `fullscreen` in `hyprctl -j clients` is the internal mode: 0 none,
    // 1 maximized, 2 fullscreen (Hyprland 0.56 `eFullscreenMode`). Older
    // releases used a bitmask where 3 meant both; treat it as fullscreen.
    match w.fullscreen {
        1 => rules.push(Effect::Maximize),
        2 | 3 => rules.push(Effect::Fullscreen),
        _ => {}
    }
    Ok(rules)
}

/// Extract `(size, global_pos, center)` for [`hypr::apply_window_state`] from
/// placement `effects`.
///
/// [`effects_for`] emits monitor-local coordinates in `Effect::Move` because
/// Hyprland's `exec` and `window_rule` `move` rules are monitor-relative.
/// `hl.dsp.window.move({ x, y, relative = false })` takes **global** compositor
/// coordinates, so add the target monitor's origin back here.
pub fn floating_apply_args(
    w: &WindowEntry,
    effects: &[Effect],
    saved_monitors: &[MonitorInfo],
    live_monitors: &[hypr::Monitor],
) -> (Option<(i32, i32)>, Option<(i32, i32)>, bool) {
    let size = effects.iter().find_map(|e| match e {
        Effect::Size(sw, sh) => Some((*sw, *sh)),
        _ => None,
    });
    let origin = live_monitors
        .iter()
        .find(|m| m.name == w.monitor)
        .map(|m| (m.x, m.y))
        .or_else(|| {
            saved_monitors
                .iter()
                .find(|m| m.name == w.monitor)
                .map(|m| (m.x, m.y))
        })
        .unwrap_or((0, 0));
    let pos = effects.iter().find_map(|e| match e {
        Effect::Move(lx, ly) => Some((origin.0 + *lx, origin.1 + *ly)),
        _ => None,
    });
    let center = effects.contains(&Effect::Center);
    (size, pos, center)
}

/// The inline rule list for `exec`, e.g. `workspace 3 silent; float`.
pub fn exec_rules(effects: &[Effect]) -> String {
    effects
        .iter()
        .map(Effect::exec_rule)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Build the inline rule list for `exec` (see [`effects_for`]).
pub fn rules_for(
    w: &WindowEntry,
    saved: &[MonitorInfo],
    connected: Option<&[String]>,
) -> Result<String, String> {
    effects_for(w, saved, connected).map(|e| exec_rules(&e))
}

// ---- temporary rule for a handed-off launch ---------------------------------

/// Window property the temporary rule matches on. Rules are applied when a
/// window maps, and `initial_class` is the class at that moment and never
/// changes afterwards (both keys were verified to match at map time).
const HANDOFF_RULE_MATCH: &str = "initial_class";
/// How many restores can hold a temporary rule at the same time. Each holds
/// at most one at a time, under a name that starts with its slot number.
const HANDOFF_RULE_SLOTS: usize = 8;
/// After this long Hyprland turns a temporary rule off by itself, for when
/// encore is killed before it does: longer than a launch and its relaunch
/// wait for their window.
const HANDOFF_RULE_EXPIRY: Duration =
    Duration::from_secs(2 * HANDOFF_WINDOW_TIMEOUT.as_secs() + 10);

/// The fields of the temporary rule for a window with `effects`, and the
/// effects left to the existing paths. `monitor` is left out: with one
/// monitor here it could not be checked that it neither moves focus nor
/// misplaces a workspace, and the after-the-fact move never set a monitor
/// either. `pin` is left out because a pinned window shows on every
/// workspace, so trying it would have put a window on the user's screen; a
/// handed-off window was never pinned before either.
pub fn handoff_rule_fields(
    effects: &[Effect],
) -> (Vec<(&'static str, hypr::RuleValue)>, Vec<&'static str>) {
    let mut fields = Vec::new();
    let mut left_out = Vec::new();
    for e in effects {
        match e.rule_field() {
            Some(f) => fields.push(f),
            None => left_out.push(match e {
                Effect::Monitor(_) => "monitor",
                _ => "pin",
            }),
        }
    }
    (fields, left_out)
}

/// The rule's name: `encore-handoff-<slot>-<fields>`, e.g.
/// `encore-handoff-0-workspace-float-size-move`. Redeclaring a rule merges
/// into its earlier declaration, so a name is only ever used with one set
/// of fields; that makes the names at most slots × field sets (9: tiled or
/// floating with `move` or `center`, each plain, maximized or fullscreen).
pub fn handoff_rule_name(slot: usize, fields: &[(&str, hypr::RuleValue)]) -> String {
    let keys: Vec<&str> = fields.iter().map(|(k, _)| *k).collect();
    format!("encore-handoff-{slot}-{}", keys.join("-"))
}

/// The pattern for the class a handed-off window will map with: its saved
/// initial class (or class, if none was recorded), matched exactly.
pub fn handoff_rule_pattern(w: &WindowEntry) -> Option<String> {
    let class = if w.initial_class.is_empty() {
        &w.class
    } else {
        &w.initial_class
    };
    (!class.is_empty()).then(|| format!("^{}$", hypr::regex_quote(class)))
}

/// A slot for a temporary rule: an exclusive `flock` on
/// `$XDG_RUNTIME_DIR/encore/handoff-rule-<n>.lock`. It is per user rather
/// than per state dir, so restores with different `XDG_STATE_HOME` still
/// get different names; the lock dies with the process.
fn take_rule_slot() -> anyhow::Result<(usize, fs::File)> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or_else(|| anyhow::anyhow!("XDG_RUNTIME_DIR is not set"))?;
    let dir = std::path::PathBuf::from(runtime).join("encore");
    for n in 0..HANDOFF_RULE_SLOTS {
        let file = crate::guard::open_lock(&dir, &format!("handoff-rule-{n}.lock"))?;
        match file.try_lock() {
            Ok(()) => return Ok((n, file)),
            Err(fs::TryLockError::WouldBlock) => continue,
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    anyhow::bail!("all {HANDOFF_RULE_SLOTS} rule slots are taken by other restores")
}

/// A temporary named window rule that places the window of a handed-off
/// launch. Turned off when dropped, so that it never outlives the launch's
/// wait whichever way the loop leaves it; Hyprland turns it off by itself
/// after [`HANDOFF_RULE_EXPIRY`] should encore die first.
struct HandoffRule {
    name: String,
    active: bool,
    /// Held for as long as the rule is on; released after it is turned off
    /// (fields drop after `Drop::drop`).
    _slot: fs::File,
}

impl HandoffRule {
    fn install(w: &WindowEntry, effects: &[Effect]) -> anyhow::Result<Self> {
        let pattern =
            handoff_rule_pattern(w).ok_or_else(|| anyhow::anyhow!("no class recorded"))?;
        let (fields, _) = handoff_rule_fields(effects);
        let (slot, lock) = take_rule_slot()?;
        let name = handoff_rule_name(slot, &fields);
        hypr::install_temp_rule(
            &name,
            HANDOFF_RULE_MATCH,
            &pattern,
            &fields,
            HANDOFF_RULE_EXPIRY,
        )?;
        Ok(HandoffRule {
            name,
            active: true,
            _slot: lock,
        })
    }

    fn disable(mut self) -> anyhow::Result<()> {
        self.active = false;
        hypr::disable_rule(&self.name)
    }
}

impl Drop for HandoffRule {
    fn drop(&mut self) {
        if self.active {
            let _ = hypr::disable_rule(&self.name);
        }
    }
}

/// What `--dry-run` shows for the temporary rule of a handed-off launch.
fn handoff_rule_preview(w: &WindowEntry, effects: &[Effect]) -> String {
    let Some(pattern) = handoff_rule_pattern(w) else {
        return "no temporary window rule (no class recorded)".into();
    };
    let (fields, left_out) = handoff_rule_fields(effects);
    let mut s = format!(
        "until its window appears (at most {} s): {}",
        HANDOFF_RULE_EXPIRY.as_secs(),
        hypr::window_rule_lua(
            &handoff_rule_name(0, &fields),
            HANDOFF_RULE_MATCH,
            &pattern,
            &fields
        )
    );
    if !left_out.is_empty() {
        s.push_str(&format!(" (not carried: {})", left_out.join(", ")));
    }
    s
}

fn label(w: &WindowEntry) -> String {
    if w.title.is_empty() {
        w.class.clone()
    } else {
        format!("{} ({})", w.class, w.title)
    }
}

fn same_class(class: &str, initial_class: &str, c: &Client) -> bool {
    (!class.is_empty() && c.class == class)
        || (!initial_class.is_empty() && c.initial_class == initial_class)
}

// Only positive IDs are stable. Zero means omitted, and named/special
// workspaces can receive new negative IDs. An empty name is not an identity.
fn workspace_matches(id: i32, name: &str, other_id: i32, other_name: &str) -> bool {
    if id > 0 && other_id > 0 {
        id == other_id
    } else {
        !name.is_empty() && name == other_name
    }
}

fn on_workspace(id: i32, name: &str, c: &Client) -> bool {
    workspace_matches(id, name, c.workspace.id, &c.workspace.name)
}

/// For `--missing`: decide which saved windows already have a live
/// counterpart. Returns, per entry, the index into `live` it was paired with.
///
/// Windows are compared by class as a multiset: with N saved and M live
/// windows of a class, min(N, M) saved entries count as present and the rest
/// are launched. Titles and workspaces only decide *which* saved entries get
/// paired, so that a title that changed (terminals, browsers) never causes a
/// duplicate. Pairing runs in passes from the strictest key to the loosest:
/// class+title+workspace, class+title, class+workspace, class.
pub fn match_present(entries: &[&WindowEntry], live: &[Client]) -> Vec<Option<usize>> {
    let live: Vec<(usize, &Client)> = live.iter().enumerate().filter(|(_, c)| c.mapped).collect();
    let mut taken = vec![false; live.len()];
    let mut out = vec![None; entries.len()];
    let passes: [(bool, bool); 4] = [(true, true), (true, false), (false, true), (false, false)];
    for (by_title, by_ws) in passes {
        for (i, w) in entries.iter().enumerate() {
            if out[i].is_some() {
                continue;
            }
            let found = live.iter().enumerate().find(|(j, (_, c))| {
                !taken[*j]
                    && same_class(&w.class, &w.initial_class, c)
                    && (!by_title || (!w.title.is_empty() && c.title == w.title))
                    && (!by_ws || on_workspace(w.workspace_id, &w.workspace_name, c))
            });
            if let Some((j, (idx, _))) = found {
                taken[j] = true;
                out[i] = Some(*idx);
            }
        }
    }
    out
}

/// A launched layout entry whose window has not been seen yet.
#[derive(Debug, Clone)]
pub struct Pending {
    /// Index of the entry in the layout.
    pub entry: usize,
    pub label: String,
    pub class: String,
    pub initial_class: String,
    pub title: String,
    pub workspace_id: i32,
    pub workspace_name: String,
    /// Where to move a stray window, as for [`workspace_selector`].
    pub selector: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    /// The window mapped where it belongs; nothing to do.
    InPlace { pending: usize, address: String },
    /// The window mapped elsewhere; move it to `workspace`.
    Move {
        pending: usize,
        address: String,
        workspace: String,
    },
}

/// Whether a browser window title looks like a transient loading placeholder
/// (before session-restored tabs finish loading their actual titles).
pub fn is_transient_title(title: &str) -> bool {
    let t = title.trim();
    t.is_empty()
        || t.eq_ignore_ascii_case("New Tab")
        || t.starts_with("New Tab -")
        || t.starts_with("New Tab —")
        || t.eq_ignore_ascii_case("Untitled")
        || t.starts_with("Untitled -")
        || t.starts_with("Untitled —")
        || matches!(
            t,
            "Google Chrome"
                | "Chromium"
                | "Brave"
                | "Vivaldi"
                | "Microsoft Edge"
                | "Opera"
                | "Helium"
                | "Mozilla Firefox"
                | "Firefox"
                | "Zen Browser"
                | "LibreWolf"
                | "Floorp"
                | "Waterfox"
                | "Loading..."
                | "Loading…"
        )
}

/// Pair windows that appeared since `before` with pending entries.
pub fn correspond(pending: &[Pending], before: &[Client], now: &[Client]) -> Vec<Placement> {
    correspond_with_options(pending, before, now, false)
}

/// Like [`correspond`], optionally deferring the class-only fallback pass for
/// ambiguous multi-window classes (such as 2+ reopened Chrome windows with
/// distinct saved titles) while a window still shows a transient/unmatched
/// title during startup.
fn is_same_seen_client(seen: &Client, live: &Client) -> bool {
    if seen.address != live.address {
        return false;
    }
    if seen.pid > 0 && live.pid > 0 && seen.pid != live.pid {
        return false;
    }
    if !seen.initial_class.is_empty()
        && !live.initial_class.is_empty()
        && !seen.initial_class.eq_ignore_ascii_case(&live.initial_class)
    {
        return false;
    }
    true
}

pub fn correspond_with_options(
    pending: &[Pending],
    before: &[Client],
    now: &[Client],
    defer_ambiguous_fallback: bool,
) -> Vec<Placement> {
    let fresh: Vec<&Client> = now
        .iter()
        .filter(|c| {
            c.mapped
                && !c.class.is_empty()
                && !before.iter().any(|old| is_same_seen_client(old, c))
        })
        .collect();
    let mut used = vec![false; pending.len()];
    let mut handled = vec![false; fresh.len()];
    let mut out = Vec::new();

    let pick_pass = |used: &[bool], c: &Client, in_place: bool, exact_title: bool| -> Option<usize> {
        (0..pending.len()).find(|&i| {
            !used[i]
                && same_class(&pending[i].class, &pending[i].initial_class, c)
                && (!in_place || on_workspace(pending[i].workspace_id, &pending[i].workspace_name, c))
                && (!exact_title || (!pending[i].title.is_empty() && pending[i].title == c.title))
        })
    };

    // Match exact class+title across all fresh windows (in-place first, then
    // stray) before falling back to class-only matching. Otherwise a window
    // that landed on another entry's workspace (e.g. a multi-window browser
    // whose first restored window consumed the leader's one-shot workspace
    // rule) would steal that workspace's entry instead of moving to its own.
    for (in_place, exact_title) in [(true, true), (false, true), (true, false), (false, false)] {
        for (k, c) in fresh.iter().enumerate() {
            if handled[k] {
                continue;
            }
            if !exact_title && defer_ambiguous_fallback && (!in_place || is_transient_title(&c.title))
            {
                // Count remaining unmatched pending entries for this class that
                // carry distinct non-empty saved titles. For stray windows,
                // wait for tabs to finish loading before falling back to
                // arbitrary order. For in-place windows, only defer while the
                // title is still transient so settled non-browser windows (such
                // as relaunched terminals) do not stall for the settle window.
                let matching_titles: HashSet<&str> = pending
                    .iter()
                    .enumerate()
                    .filter(|(i, p)| {
                        !used[*i]
                            && same_class(&p.class, &p.initial_class, c)
                            && !p.title.is_empty()
                    })
                    .map(|(_, p)| p.title.as_str())
                    .collect();
                if matching_titles.len() >= 2 {
                    continue;
                }
            }
            if let Some(i) = pick_pass(&used, c, in_place, exact_title) {
                used[i] = true;
                handled[k] = true;
                if in_place || on_workspace(pending[i].workspace_id, &pending[i].workspace_name, c) {
                    out.push(Placement::InPlace {
                        pending: i,
                        address: c.address.clone(),
                    });
                } else {
                    out.push(Placement::Move {
                        pending: i,
                        address: c.address.clone(),
                        workspace: pending[i].selector.clone(),
                    });
                }
            }
        }
    }
    out
}

/// For the `k`-th launch of `order`, the earlier entry (an index into
/// `order`) it hands its window to: the first one launched from the same
/// recorded process. `launched[j]` says whether entry `j` was launched.
///
/// The process launched for that entry has to be up before this launch can
/// hand off to it. Chromium in particular cannot take a hand-off while it is
/// still starting: the second process finds no socket to connect to, and
/// when its executable is not named `chrome` (Arch's is `chromium`) it takes
/// the first process's profile lock for a stale one, removes it, and then
/// either loses the race to create its own and quits ("Failed to create a
/// ProcessSingleton for your profile directory", no window) or runs as a
/// second browser on the same profile.
pub fn handoff_leader(order: &[&WindowEntry], launched: &[bool], k: usize) -> Option<usize> {
    let pid = order[k].pid;
    if pid <= 0 {
        return None;
    }
    (0..k).find(|&j| launched[j] && order[j].pid == pid)
}

/// Whether two saved layout entries share the same window class or initial
/// class (such as two distinct Zen/Firefox browser profiles or two separate
/// editor processes).
fn same_class_entries(a: &WindowEntry, b: &WindowEntry) -> bool {
    (!a.class.is_empty() && a.class == b.class)
        || (!a.initial_class.is_empty() && a.initial_class == b.initial_class)
}

/// Earliest earlier candidate `j < k` that shares `order[k]`'s window class
/// and was already launched during this restore, but whose window has not yet
/// been observed (`!up[j]`).
///
/// Waiting for `j`'s window to map into `known` before launching `k` (or
/// installing a class-matched temporary `HandoffRule` for `k`) prevents `k`
/// from stealing `j`'s window or hijacking `j` onto `k`'s workspace — e.g.
/// when restoring two Zen or Firefox profiles onto different workspaces.
fn prior_unmapped_same_class(
    order: &[&WindowEntry],
    started: &[bool],
    up: &[bool],
    k: usize,
) -> Option<usize> {
    (0..k).find(|&j| started[j] && !up[j] && same_class_entries(order[j], order[k]))
}

/// Whether a non-secondary leader entry shares its recorded process with at
/// least one active secondary window in `layout`.
///
/// For multi-window session-restoring processes (such as Chromium), the first
/// window to map after launch may belong to a different saved workspace and
/// consume the leader's one-shot `exec` / handoff rule, so the leader must
/// stay in `fix_placement` to be title-matched rather than prematurely bound.
fn leader_has_secondary(layout: &Layout, leader: &WindowEntry) -> bool {
    leader.pid > 0
        && !leader.secondary
        && layout.windows.iter().any(|other| {
            other.secondary
                && !other.disabled
                && other.pid == leader.pid
                && !std::ptr::eq(other, leader)
        })
}

/// Entries whose workspaces should be considered by `arrange`: all launched
/// entries plus any secondary entries resolved by `fix_placement` (so
/// workspaces containing only session-restored secondary windows are arranged
/// too, without touching unrelated already-running `--missing` workspaces).
fn arrange_entries<'a>(
    layout: &'a Layout,
    launched: &[&'a WindowEntry],
    resolved: &[(usize, String)],
) -> Vec<&'a WindowEntry> {
    if launched.is_empty() {
        return layout.windows.iter().filter(|w| !w.disabled).collect();
    }
    let mut entries = launched.to_vec();
    for (idx, _) in resolved {
        if let Some(w) = layout.windows.get(*idx) {
            if !w.disabled && !entries.iter().any(|e| std::ptr::eq(*e, w)) {
                entries.push(w);
            }
        }
    }
    entries
}

/// What the window of a launched entry looks like, to spot it among the
/// windows that appear.
#[derive(Debug, Clone, Copy)]
pub struct Expect<'a> {
    pub class: &'a str,
    pub initial_class: &'a str,
    /// Also accept any window whose process runs this executable (argv[0]
    /// as recorded), whatever its class.
    pub exe: Option<&'a str>,
}

impl<'a> Expect<'a> {
    fn of(w: &'a WindowEntry, any_window_of_exe: bool) -> Self {
        Expect {
            class: &w.class,
            initial_class: &w.initial_class,
            // Not with a command override or through a desktop entry: argv
            // is not what runs then.
            exe: (any_window_of_exe
                && w.launch.command.is_none()
                && !w.launch.desktop.as_ref().is_some_and(|d| d.relaunch))
            .then(|| w.launch.argv.first().map(String::as_str))
            .flatten(),
        }
    }
}

/// Whether the executable `actual` (from `/proc/<pid>/exe`) is `recorded`
/// (argv[0]: a path, or a bare name looked up in `PATH`).
fn same_exe(recorded: &str, actual: &str) -> bool {
    let actual = actual.trim_end_matches(" (deleted)");
    if recorded.contains('/') {
        actual == recorded
    } else {
        crate::terminal::basename(actual) == recorded
    }
}

/// The first mapped window in `now` that is not in `known` and looks like
/// `want`. A class match wins over an executable match. `exe_of` gives the
/// executable of a pid.
pub fn find_new_window(
    want: &Expect,
    known: &HashSet<String>,
    now: &[Client],
    exe_of: &dyn Fn(i32) -> Option<String>,
) -> Option<String> {
    let fresh = || {
        now.iter()
            .filter(|c| c.mapped && !c.class.is_empty() && !known.contains(&c.address))
    };
    fresh()
        .find(|c| same_class(want.class, want.initial_class, c))
        .or_else(|| {
            let exe = want.exe?;
            fresh().find(|c| exe_of(c.pid).is_some_and(|e| same_exe(exe, &e)))
        })
        .map(|c| c.address.clone())
}

/// Whether a process already runs the program this entry was recorded
/// from, given the executables of the live processes. Launching then most
/// likely hands the window to that process (a single-instance app that
/// outlived its windows, such as Nautilus for a few seconds after its last
/// window closes, or a browser with only web app windows open), where the
/// exec rules cannot reach it. Terminals start a process per window and are
/// never handed off; with a command override the recorded program is not
/// what runs.
pub fn program_running<'a>(w: &WindowEntry, exes: impl IntoIterator<Item = &'a str>) -> bool {
    if w.launch.terminal.is_some() || w.launch.command.is_some() {
        return false;
    }
    let Some(recorded) = w.launch.argv.first().filter(|a| !a.is_empty()) else {
        return false;
    };
    exes.into_iter().any(|e| same_exe(recorded, e))
}

/// The executables of the live processes, from `/proc`.
fn live_exes() -> Vec<String> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(read_exe)
        .collect()
}

fn read_exe(pid: i32) -> Option<String> {
    fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// Event-driven waiter on Hyprland's `.socket2.sock` that wakes immediately
/// when windows open, move, or retitle, falling back to `thread::sleep` when
/// the event socket is unavailable.
struct WindowWaiter {
    events: Option<hypr::Events>,
    poll: Duration,
}

impl WindowWaiter {
    fn new(poll: Duration) -> Self {
        Self {
            events: hypr::Events::connect(poll).ok(),
            poll,
        }
    }

    /// Block until a relevant window event arrives or `max_wait` elapses.
    fn wait_until(&mut self, deadline: Instant) {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let step = self.poll.min(deadline - now);
        if let Some(ev) = self.events.as_mut() {
            let _ = ev.set_timeout(step);
            while Instant::now() < deadline {
                match ev.next() {
                    Some(Ok(e)) => {
                        if matches!(
                            e.name.as_str(),
                            "openwindow" | "movewindow" | "movewindowv2" | "windowtitle" | "windowtitlev2" | hypr::TICK
                        ) {
                            return;
                        }
                    }
                    _ => {
                        self.events = None;
                        break;
                    }
                }
            }
        } else {
            thread::sleep(step);
        }
    }
}

/// Wait for up to `timeout` for a new window like `want` using Hyprland's
/// event socket. A window found is added to `known`, so that it is not taken
/// for another entry's.
fn wait_for_window(
    want: &Expect,
    known: &mut HashSet<String>,
    timeout: Duration,
    waiter: &mut WindowWaiter,
) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(now) = hypr::clients() {
            if let Some(a) = find_new_window(want, known, &now, &read_exe) {
                known.insert(a.clone());
                return Some(a);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        waiter.wait_until(deadline);
    }
}

/// Web app windows launch after everything else (the sort is stable, so the
/// layout order is otherwise kept). A browser started by a web app launch
/// does not restore its previous session, and the normal window launched
/// afterwards is handed to that process and opens empty; starting the normal
/// window first avoids that.
///
/// Secondary windows that are launched (a new-window command or a command
/// override; see [`crate::new_window::relaunched`]) launch late too: their
/// command asks the process started for the first window of the same
/// recorded process for another one, so that window has to be launched
/// first, and the layout is sorted by position, not by process.
pub fn launches_late(w: &WindowEntry) -> bool {
    w.secondary
        || matches!(
            w.launch.browser,
            Some(BrowserWindow::WebApp { .. } | BrowserWindow::InstalledApp { .. })
        )
}

/// Why an entry is not launched, or `None` if it is. A secondary window is
/// launched when it has a new-window command or a command override (see
/// [`crate::new_window::relaunched`]); `encore watch` expects back the same
/// windows (see [`crate::watch::launchable`]). The skip cases of
/// [`method`].
pub fn skip_reason(w: &WindowEntry) -> Option<&'static str> {
    method(w).skip_reason()
}

/// How restore brings a window back, from the layout alone (whether the
/// window is already open, which decides whether it is launched at all
/// without `--all`, is up to the live session).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Not launched: `disabled` is set.
    Disabled,
    /// Not launched: a later normal window of a browser, which the
    /// browser's own session restore brings back.
    BrowserSession,
    /// Not launched: a later window of another app's process, with no
    /// new-window command and no override.
    SharedProcess,
    /// Not launched: nothing recorded to run.
    NoCommand,
    /// Not launched: Omarchy's nested agent desktop compositor.
    AgentDesktop,
    /// The user's `launch.command`, as it is.
    Override,
    /// The app's desktop entry (`launch.desktop` marked `relaunch`).
    DesktopEntry,
    /// The app's new-window command, once its first window is up.
    NewWindow,
    /// The terminal, opened in its shell's directory; `foreground` when
    /// it also reruns the program that was in the foreground.
    Terminal { foreground: bool },
    /// The browser's first normal window; the browser's session restore
    /// reopens its tabs and its other normal windows.
    Browser,
    /// A browser web app window (`--app=` or `--app-id=`).
    WebApp,
    /// The recorded command line, replayed.
    Replay,
}

impl Method {
    /// Why a window with this method is not launched, or `None` if it is.
    pub fn skip_reason(self) -> Option<&'static str> {
        match self {
            Method::Disabled => Some("disabled"),
            Method::BrowserSession | Method::SharedProcess => {
                Some("shares a process with an earlier window")
            }
            Method::NoCommand => Some("no launch command recorded"),
            Method::AgentDesktop => Some("nested agent desktop"),
            _ => None,
        }
    }

    pub fn launched(self) -> bool {
        self.skip_reason().is_none()
    }

    /// A few plain words for the UI.
    pub fn describe(self) -> &'static str {
        match self {
            Method::Disabled => "not launched: disabled",
            Method::BrowserSession => "not launched: the browser's session restore reopens it",
            Method::SharedProcess => {
                "not launched: shares a process with an earlier window, and the app has no new-window command"
            }
            Method::NoCommand => "not launched: no launch command recorded",
            Method::AgentDesktop => "not launched: nested agent desktop",
            Method::Override => "runs your command override",
            Method::DesktopEntry => "relaunched through its desktop entry",
            Method::NewWindow => "asks the app for a new window once its first window is up",
            Method::Terminal { foreground: false } => {
                "terminal, reopened in its shell's directory"
            }
            Method::Terminal { foreground: true } => {
                "terminal, reopened in its shell's directory with its program rerun"
            }
            Method::Browser => "browser; its session restore reopens the tabs",
            Method::WebApp => "web app window",
            Method::Replay => "replays the recorded command line",
        }
    }
}

/// Look up `name` on `PATH`.
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(name);
        candidate.is_file().then_some(candidate)
    })
}

fn omarchy_launch_app_path() -> Option<PathBuf> {
    static CACHE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| find_in_path("omarchy-launch-app"))
        .clone()
}

fn systemd_run_path() -> Option<PathBuf> {
    static CACHE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| find_in_path("systemd-run")).clone()
}

fn current_uid() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix("Uid:")?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

fn app_graphical_slice_exists() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| {
        let Some(uid) = current_uid() else {
            return false;
        };
        Path::new(&format!(
            "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/app-graphical.slice"
        ))
        .is_dir()
    })
}

fn already_scoped(cmd: &str) -> bool {
    cmd.split_whitespace().any(|w| {
        let base = w.trim_matches('\'').rsplit('/').next().unwrap_or(w);
        base == "omarchy-launch-app" || base == "systemd-run"
    })
}

/// The command run inside the new scope: drop the compositor unit's notify
/// socket, then run the restore command. `HL_EXEC_RULE_TOKEN` stays set.
fn scoped_inner_command(cmd: &str) -> String {
    format!(
        "env -u NOTIFY_SOCKET -u INVOCATION_ID sh -c {}",
        shell_quote(cmd)
    )
}

/// How restore puts an app in `app-graphical.slice`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeLaunch<'a> {
    /// Omarchy's `omarchy-launch-app`, when that helper is on `PATH`.
    OmarchyApp(&'a str),
    /// Direct `systemd-run --user --scope` fallback (Omarchy 4.6 / uwsm).
    SystemdRun(&'a str),
}

/// Wrap a restore command so it starts in its own graphical app scope.
/// Terminals get `OOMPolicy=continue`, matching Omarchy's own terminal
/// launcher. Commands that already start a scope are left alone.
pub fn wrap_launch_command(cmd: &str, terminal: bool, launcher: Option<ScopeLaunch<'_>>) -> String {
    let Some(launcher) = launcher else {
        return cmd.to_string();
    };
    if already_scoped(cmd) {
        return cmd.to_string();
    }
    let inner = scoped_inner_command(cmd);
    match launcher {
        ScopeLaunch::OmarchyApp(path) if !path.is_empty() => {
            let mut out = shell_quote(path);
            if terminal {
                out.push_str(" -p OOMPolicy=continue");
            }
            out.push_str(" -- ");
            out.push_str(&inner);
            out
        }
        ScopeLaunch::SystemdRun(path) if !path.is_empty() => {
            let mut out = shell_quote(path);
            out.push_str(
                " --user --scope --slice=app-graphical.slice --quiet --collect --same-dir",
            );
            if terminal {
                out.push_str(" -p OOMPolicy=continue");
            }
            out.push_str(" -- ");
            out.push_str(&inner);
            out
        }
        _ => cmd.to_string(),
    }
}

/// [`wrap_launch_command`] preferring `omarchy-launch-app`, then
/// `systemd-run --scope` when `app-graphical.slice` exists.
pub fn scoped_launch_command(cmd: &str, terminal: bool) -> String {
    if let Some(path) = omarchy_launch_app_path() {
        return wrap_launch_command(cmd, terminal, path.to_str().map(ScopeLaunch::OmarchyApp));
    }
    if app_graphical_slice_exists() {
        if let Some(path) = systemd_run_path() {
            return wrap_launch_command(cmd, terminal, path.to_str().map(ScopeLaunch::SystemdRun));
        }
    }
    cmd.to_string()
}

/// How restore brings `w` back. Restore skips a window by
/// [`Method::skip_reason`]; for the others, the method follows the same
/// order as [`crate::model::Launch::shell_command_with_env`], which builds
/// the command that runs.
pub fn method(w: &WindowEntry) -> Method {
    if w.disabled {
        return Method::Disabled;
    }
    if crate::capture::is_agent_desktop_window(w) {
        return Method::AgentDesktop;
    }
    if !crate::new_window::relaunched(w) {
        return match w.launch.browser {
            Some(BrowserWindow::Normal) => Method::BrowserSession,
            _ => Method::SharedProcess,
        };
    }
    if w.shell_command().is_none() {
        return Method::NoCommand;
    }
    let l = &w.launch;
    if l.command.is_some() {
        Method::Override
    } else if l.new_window.is_some() {
        Method::NewWindow
    } else if l
        .desktop
        .as_ref()
        .is_some_and(|d| d.relaunch && d.shell_command().is_some())
    {
        Method::DesktopEntry
    } else if let Some(t) = &l.terminal {
        Method::Terminal {
            foreground: t.relaunch_foreground && t.foreground.is_some(),
        }
    } else {
        match l.browser {
            Some(BrowserWindow::Normal) => Method::Browser,
            Some(_) => Method::WebApp,
            None => Method::Replay,
        }
    }
}

pub fn restore(layout: &Layout, opts: &Options) -> Result<Report> {
    restore_with_progress(layout, opts, |_| {})
}

pub fn restore_with_progress(
    layout: &Layout,
    opts: &Options,
    mut on_progress: impl FnMut(RestoreEvent),
) -> Result<Report> {
    // Keep `encore watch` from autosaving while windows are still mapping.
    let _guard = if opts.dry_run {
        None
    } else {
        Some(crate::guard::RestoreGuard::acquire()?)
    };
    let mut report = Report::default();
    if !opts.initial_delay.is_zero() {
        let secs = opts.initial_delay.as_secs_f64();
        if opts.dry_run {
            if !opts.quiet_dry_run {
                println!("# waiting {secs:.0}s before first launch");
            }
        } else {
            thread::sleep(opts.initial_delay);
            report.notes.push((
                "initial delay".into(),
                format!("waited {secs:.0}s before launching"),
            ));
        }
    }
    restore_inner(
        layout,
        opts,
        opts.focus_workspaces,
        &mut on_progress,
        &mut report,
    )?;
    Ok(report)
}

/// Pure diff of a live session against a target layout for context switching:
/// returns `(close_indices, reposition_pairs)` where `close_indices` are indices
/// into `live` to close gracefully, and `reposition_pairs` are
/// `(entry_index, live_index)` pairs of kept windows that should be moved to
/// their saved workspace/state.
fn floating_geometry_differs(
    w: &WindowEntry,
    c: &Client,
    saved_monitors: &[MonitorInfo],
    live_monitors: &[hypr::Monitor],
) -> bool {
    if !w.floating || !c.floating {
        return false;
    }
    let connected: Option<Vec<String>> = (!live_monitors.is_empty())
        .then(|| live_monitors.iter().map(|m| m.name.clone()).collect());
    let mut effects = effects_for(w, saved_monitors, connected.as_deref()).unwrap_or_default();
    clamp_floating_effects(&mut effects, w, live_monitors);
    let (exp_size, exp_pos, center) =
        floating_apply_args(w, &effects, saved_monitors, live_monitors);
    let (ew, eh) = exp_size.unwrap_or((w.size[0], w.size[1]));
    if (c.size[0] - ew).abs() > 4 || (c.size[1] - eh).abs() > 4 {
        return true;
    }
    if center {
        return false;
    }
    let (ex, ey) = exp_pos.unwrap_or((w.at[0], w.at[1]));
    (c.at[0] - ex).abs() > 4 || (c.at[1] - ey).abs() > 4
}

/// Whether a window that already mapped onto its target workspace still needs
/// [`hypr::apply_window_state`] because its floating mode, pin, fullscreen
/// state, or floating position/size differs from the saved layout (e.g. a
/// same-process browser secondary window that reopened at the leader's
/// floating coordinates).
pub fn needs_in_place_state_apply(
    w: &WindowEntry,
    c: &Client,
    saved_monitors: &[MonitorInfo],
    live_monitors: &[hypr::Monitor],
) -> bool {
    c.floating != w.floating
        || c.pinned != w.pinned
        || c.fullscreen != w.fullscreen
        || floating_geometry_differs(w, c, saved_monitors, live_monitors)
}

pub fn plan_switch_actions(
    layout: &Layout,
    live: &[Client],
    cfg: &crate::config::Config,
) -> (Vec<usize>, Vec<(usize, usize)>) {
    plan_switch_actions_with_monitors(layout, live, &[], cfg)
}

pub fn plan_switch_actions_with_monitors(
    layout: &Layout,
    live: &[Client],
    live_monitors: &[hypr::Monitor],
    cfg: &crate::config::Config,
) -> (Vec<usize>, Vec<(usize, usize)>) {
    let entries: Vec<(usize, &WindowEntry)> = layout
        .windows
        .iter()
        .enumerate()
        .filter(|(_, w)| !w.disabled)
        .collect();
    let entry_refs: Vec<&WindowEntry> = entries.iter().map(|(_, w)| *w).collect();
    let matches = match_present(&entry_refs, live);
    let mut matched_live: HashSet<usize> = HashSet::new();
    let mut reposition: Vec<(usize, usize)> = Vec::new();
    for ((entry_idx, w), m) in entries.into_iter().zip(matches) {
        if let Some(live_idx) = m {
            matched_live.insert(live_idx);
            let c = &live[live_idx];
            let wrong_ws = !same_workspace(w, c.workspace.id, &c.workspace.name);
            let wrong_state =
                c.floating != w.floating || c.pinned != w.pinned || c.fullscreen != w.fullscreen;
            if wrong_ws
                || wrong_state
                || floating_geometry_differs(w, c, &layout.monitors, live_monitors)
            {
                reposition.push((entry_idx, live_idx));
            }
        }
    }
    let close: Vec<usize> = live
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            c.mapped
                && !c.hidden
                && !matched_live.contains(i)
                && !cfg.is_ignored(&c.class)
                && !cfg.is_title_ignored(&c.title)
        })
        .map(|(i, _)| i)
        .collect();
    (close, reposition)
}

/// Switch the live Hyprland session to `layout`: optionally snapshots the
/// current session to `previous`, gracefully closes live windows that do not
/// belong to `layout`, moves shared kept windows into place, and launches the
/// missing windows of `layout`.
pub fn switch(layout: &Layout, opts: &Options, save_previous: bool) -> Result<Report> {
    switch_with_progress(layout, opts, save_previous, |_| {})
}

/// Human-readable preview of what `encore switch` will close, keep, and launch.
#[derive(Debug, Clone, Default)]
pub struct SwitchPreview {
    pub close: Vec<String>,
    pub keep: Vec<String>,
    pub launch: Vec<String>,
}

/// Compute a non-destructive preview of switching the live session to `layout`.
pub fn preview_switch(
    layout: &Layout,
    live: &[Client],
    cfg: &crate::config::Config,
) -> SwitchPreview {
    let entries: Vec<_> = layout.windows.iter().filter(|w| !w.disabled).collect();
    let matches = match_present(&entries, live);
    let mut matched_live: HashSet<usize> = HashSet::new();
    let mut keep = Vec::new();
    for (w, m) in entries.iter().zip(matches) {
        if let Some(live_idx) = m {
            matched_live.insert(live_idx);
            keep.push(label(w));
        }
    }
    // As in restore_inner, match only launch candidates for --missing.
    // A session-restored browser window can be kept without consuming the
    // only live match for the browser's launch command.
    let candidates: Vec<_> = entries
        .into_iter()
        .filter(|w| skip_reason(w).is_none())
        .collect();
    let launch = match_present(&candidates, live)
        .into_iter()
        .zip(candidates)
        .filter(|(m, _)| m.is_none())
        .map(|(_, w)| label(w))
        .collect();
    let close = live
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            c.mapped
                && !c.hidden
                && !matched_live.contains(i)
                && !cfg.is_ignored(&c.class)
                && !cfg.is_title_ignored(&c.title)
        })
        .map(|(_, c)| {
            if c.title.is_empty() {
                c.class.clone()
            } else {
                format!("{} ({})", c.class, c.title)
            }
        })
        .collect();
    SwitchPreview {
        close,
        keep,
        launch,
    }
}

/// Filter `layout` to only enabled windows whose `class` or `initial_class`
/// matches at least one regex in `patterns`. Strips layout-level `on_enter`
/// and `on_leave` hooks while keeping `monitors` so floating coordinates and
/// monitor offsets stay accurate during partial restores (`--class`).
pub fn filter_layout_by_classes(layout: &Layout, patterns: &[regex::Regex]) -> Layout {
    let windows = layout
        .windows
        .iter()
        .filter(|w| {
            !w.disabled
                && patterns
                    .iter()
                    .any(|re| re.is_match(&w.class) || re.is_match(&w.initial_class))
        })
        .cloned()
        .collect();
    Layout {
        schema: layout.schema,
        name: layout.name.clone(),
        saved_at: layout.saved_at,
        monitors: layout.monitors.clone(),
        windows,
        on_enter: None,
        on_leave: None,
    }
}

/// Whether an already-open live client differs from its matched saved window's
/// workspace, floating/pinned/fullscreen state, or floating geometry.
pub fn window_needs_reposition(
    w: &WindowEntry,
    c: &Client,
    saved_monitors: &[MonitorInfo],
    live_monitors: &[hypr::Monitor],
) -> bool {
    let wrong_ws = !same_workspace(w, c.workspace.id, &c.workspace.name);
    let wrong_state =
        c.floating != w.floating || c.pinned != w.pinned || c.fullscreen != w.fullscreen;
    wrong_ws || wrong_state || floating_geometry_differs(w, c, saved_monitors, live_monitors)
}

/// Convert a Hyprland window class into a concise, privacy-safe application
/// label for UI previews. Never exposes personal window titles or internal PWA
/// hostnames.
pub fn closing_app_label(class: &str) -> String {
    let trimmed = class.trim();
    if trimmed.is_empty() {
        return "Window".into();
    }
    let low = trimmed.to_ascii_lowercase();
    if low.contains("x.com") || low.contains("twitter.com") {
        return "X".into();
    }
    if low.contains("github.com") {
        return "GitHub".into();
    }
    if low.contains("youtube.com") {
        return "YouTube".into();
    }
    if low.contains("discord") {
        return "Discord".into();
    }
    if low.contains("slack") {
        return "Slack".into();
    }
    if low.contains("spotify") {
        return "Spotify".into();
    }
    if low.starts_with("chrome-") || low.starts_with("brave-") || low.starts_with("crx_") {
        return "Web App".into();
    }
    if low == "google-chrome" || low.starts_with("google-chrome-") {
        return "Chrome".into();
    }
    if low == "chromium" || low.starts_with("chromium-") {
        return "Chromium".into();
    }
    if low == "brave-browser" {
        return "Brave".into();
    }
    if low == "vivaldi-stable" {
        return "Vivaldi".into();
    }
    if low == "firefox" || low.starts_with("firefox-") {
        return "Firefox".into();
    }
    if low == "librewolf" {
        return "LibreWolf".into();
    }
    if low == "zen" || low.starts_with("zen-") {
        return "Zen".into();
    }
    if low == "folio"
        || low.contains("nautilus")
        || low.contains("dolphin")
        || low.contains("thunar")
        || low.contains("nemo")
    {
        return "Files".into();
    }
    if low == "herdr-app" {
        return "Herdr".into();
    }
    if low == "localsend_app" || low.contains("localsend") {
        return "LocalSend".into();
    }
    if low.contains("ghostty") {
        return "Ghostty".into();
    }
    if low.contains("wezterm") {
        return "WezTerm".into();
    }
    if low == "alacritty" {
        return "Alacritty".into();
    }
    if low == "foot" {
        return "Foot".into();
    }
    if low == "kitty" {
        return "Kitty".into();
    }
    if low == "code" || low == "code-oss" || low == "codium" {
        return "VS Code".into();
    }
    if low.contains("zed") {
        return "Zed".into();
    }
    let tail = trimmed.rsplit('.').next().unwrap_or(trimmed);
    let clean = tail.trim_end_matches("_app").replace(['_', '-'], " ");
    let mut chars = clean.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => "Window".into(),
    }
}

/// Build a privacy-safe [`SwitchPreviewJson`] from the live session, planned
/// closures, and busy-work report.
pub fn build_switch_preview_json(
    layout: &Layout,
    live: &[Client],
    to_close: &[usize],
    cfg: &crate::config::Config,
    busy: &crate::busy::BusyReport,
) -> SwitchPreviewJson {
    let preview = preview_switch(layout, live, cfg);
    let mut counts: Vec<(String, usize)> = Vec::new();
    for &idx in to_close {
        let label = closing_app_label(&live[idx].class);
        if let Some((_, n)) = counts.iter_mut().find(|(k, _)| *k == label) {
            *n += 1;
        } else {
            counts.push((label, 1));
        }
    }
    let closing_apps = counts
        .into_iter()
        .map(|(name, n)| if n > 1 { format!("{name} ×{n}") } else { name })
        .collect();
    let busy_items: Vec<SwitchBusyPreviewItem> = busy
        .items
        .iter()
        .map(|item| SwitchBusyPreviewItem {
            kind: item.kind.short_label().to_string(),
            program: item.program.clone(),
            source: item.source.clone(),
        })
        .collect();
    SwitchPreviewJson {
        keep_count: preview.keep.len(),
        launch_count: preview.launch.len(),
        close_count: to_close.len(),
        closing_apps,
        busy_count: busy_items.len(),
        busy_items,
    }
}

/// Rewrite every window of `layout` onto `target_ws_id` / `target_mon` so a
/// saved single-workspace template can be stamped onto any workspace & display,
/// scaling window coordinates proportionally from the saved monitor's logical
/// bounds into the target monitor's logical bounds.
/// Find the lowest positive workspace ID (`>= 1`) that currently has zero
/// windows across both `workspaces` and live mapped `clients`.
pub fn first_empty_workspace_id(workspaces: &[hypr::Workspace], clients: &[Client]) -> i32 {
    let mut occupied: HashSet<i32> = HashSet::new();
    for ws in workspaces {
        if ws.id > 0 && ws.windows > 0 {
            occupied.insert(ws.id);
        }
    }
    for c in clients {
        if c.mapped && c.workspace.id > 0 {
            occupied.insert(c.workspace.id);
        }
    }
    (1..=999).find(|id| !occupied.contains(id)).unwrap_or(1)
}

/// Remap `layout` onto the lowest empty positive workspace on the currently
/// focused monitor, returning `(remapped_layout, empty_ws_id)`.
pub fn remap_to_empty_workspace(layout: &Layout) -> Result<(Layout, i32)> {
    let mons = hypr::monitors()?;
    let focused = mons
        .iter()
        .find(|m| m.focused)
        .or_else(|| mons.first())
        .ok_or_else(|| anyhow::anyhow!("no Hyprland monitors available"))?;
    let workspaces = hypr::workspaces().unwrap_or_default();
    let clients = hypr::clients().unwrap_or_default();
    let empty_id = first_empty_workspace_id(&workspaces, &clients);
    let mut remapped = remap_to_workspace(layout, empty_id, &empty_id.to_string(), focused);
    if let Some(m) = remapped.monitors.first_mut() {
        m.active_workspace_id = Some(empty_id);
        m.active_workspace_name = Some(empty_id.to_string());
    }
    Ok((remapped, empty_id))
}

pub fn remap_to_workspace(
    layout: &Layout,
    target_ws_id: i32,
    target_ws_name: &str,
    target_mon: &hypr::Monitor,
) -> Layout {
    let logical_size = |w: i32, h: i32, scale: f32, transform: i32| -> (f32, f32) {
        let s = if scale > 0.0 { scale } else { 1.0 };
        if transform % 2 == 1 {
            ((h as f32 / s).max(1.0), (w as f32 / s).max(1.0))
        } else {
            ((w as f32 / s).max(1.0), (h as f32 / s).max(1.0))
        }
    };
    let (tw, th) = logical_size(
        target_mon.width,
        target_mon.height,
        target_mon.scale,
        target_mon.transform,
    );
    let mut out = layout.clone();
    for w in &mut out.windows {
        if let Some(src) = layout.monitors.iter().find(|m| m.name == w.monitor) {
            let (sw, sh) = logical_size(src.width, src.height, src.scale, src.transform);
            let rx = (w.at[0] - src.x) as f32 / sw;
            let ry = (w.at[1] - src.y) as f32 / sh;
            let rw = w.size[0] as f32 / sw;
            let rh = w.size[1] as f32 / sh;
            w.at = [
                target_mon.x + (rx * tw).round() as i32,
                target_mon.y + (ry * th).round() as i32,
            ];
            w.size = [
                (rw * tw).round().max(1.0) as i32,
                (rh * th).round().max(1.0) as i32,
            ];
        }
        w.workspace_id = target_ws_id;
        w.workspace_name = target_ws_name.to_string();
        w.monitor = target_mon.name.clone();
    }
    out.monitors = vec![MonitorInfo {
        id: target_mon.id,
        name: target_mon.name.clone(),
        width: target_mon.width,
        height: target_mon.height,
        x: target_mon.x,
        y: target_mon.y,
        scale: target_mon.scale,
        transform: target_mon.transform,
        active_workspace_id: Some(target_ws_id),
        active_workspace_name: Some(target_ws_name.to_string()),
        focused: target_mon.focused,
    }];
    out
}

/// Run a per-layout hook (`on_enter` or `on_leave`) via `sh -c` with a 15s
/// bound so a misbehaving hook never blocks restore indefinitely.
pub fn run_layout_hook(
    phase: &str,
    layout_name: &str,
    cmd: &str,
    dry_run: bool,
    quiet_dry_run: bool,
    report: &mut Report,
) {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return;
    }
    let tag = format!("hook {phase} ({layout_name})");
    if dry_run {
        if !quiet_dry_run {
            println!("# {tag}: {trimmed}");
        }
        report.arranged.push((tag, format!("would run `{trimmed}`")));
        return;
    }
    let mut child = match std::process::Command::new("sh")
        .args(["-c", trimmed])
        .env("ENCORE_LAYOUT", layout_name)
        .env("ENCORE_HOOK", phase)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            report.notes.push((tag, format!("could not run hook: {e}")));
            return;
        }
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    report.arranged.push((tag, format!("ran `{trimmed}`")));
                } else {
                    let mut err = String::new();
                    if let Some(mut s) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut s, &mut err);
                    }
                    let msg = err.trim();
                    report.notes.push((
                        tag,
                        if msg.is_empty() {
                            format!("exited with {status}")
                        } else {
                            format!("exited with {status}: {msg}")
                        },
                    ));
                }
                return;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    report.notes.push((tag, "timed out after 15s".into()));
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                report.notes.push((tag, format!("wait failed: {e}")));
                return;
            }
        }
    }
}

/// [`switch`] with streaming progress events.
pub fn switch_with_progress(
    layout: &Layout,
    opts: &Options,
    save_previous: bool,
    mut on_progress: impl FnMut(RestoreEvent),
) -> Result<Report> {
    let _guard = if opts.dry_run {
        None
    } else {
        Some(crate::guard::RestoreGuard::acquire()?)
    };
    let mut report = Report::default();
    let cfg = crate::config::Config::load().unwrap_or_default();
    let live = hypr::clients()?;
    let live_monitors = hypr::monitors().unwrap_or_default();
    let connected: Option<Vec<String>> = (!live_monitors.is_empty())
        .then(|| live_monitors.iter().map(|m| m.name.clone()).collect());

    let (to_close, to_reposition) =
        plan_switch_actions_with_monitors(layout, &live, &live_monitors, &cfg);

    // Refuse to close windows running an active agent or high-signal command
    // unless `--force` was passed (checked before running `on_leave` or
    // overwriting `previous` so an aborted switch leaves the session untouched).
    let busy = if !to_close.is_empty() && !opts.force && cfg.warn_before_exit {
        let closing: Vec<Client> = to_close.iter().map(|&i| live[i].clone()).collect();
        crate::busy::detect_for_clients(&cfg, &closing)
    } else {
        crate::busy::BusyReport {
            enabled: cfg.warn_before_exit,
            items: Vec::new(),
        }
    };
    if busy.is_busy() {
        if opts.dry_run {
            if !opts.quiet_dry_run {
                println!(
                    "# warning: {} active task(s) in windows that would close (pass --force to proceed):",
                    busy.items.len()
                );
                for item in &busy.items {
                    println!(
                        "#   [{}] {} · {} — {}",
                        item.kind.short_label(),
                        item.program,
                        item.source,
                        item.detail
                    );
                }
            }
        } else {
            let mut msg = format!(
                "refusing to switch: {} active task(s) in windows that would close (finish them first or re-run with --force):",
                busy.items.len()
            );
            for item in &busy.items {
                msg.push_str(&format!(
                    "\n  [{}] {} · {} — {}",
                    item.kind.short_label(),
                    item.program,
                    item.source,
                    item.detail
                ));
            }
            anyhow::bail!("{msg}");
        }
    }

    if opts.dry_run {
        report.switch_preview = Some(build_switch_preview_json(
            layout, &live, &to_close, &cfg, &busy,
        ));
    }

    // Run `on_leave` of the outgoing active layout (if any and distinct).
    if opts.run_hooks {
        if let Some(prev_name) = crate::store::restored().filter(|n| n != &layout.name) {
            if let Ok(prev_layout) = crate::store::load(&prev_name) {
                if let Some(cmd) = prev_layout.on_leave.as_deref() {
                    run_layout_hook(
                        "on_leave",
                        &prev_layout.name,
                        cmd,
                        opts.dry_run,
                        opts.quiet_dry_run,
                        &mut report,
                    );
                }
            }
        }
    }

    // Snapshot the outgoing session to `previous` so 1-click switch-back works
    // (including toggling back and forth via `encore switch previous`).
    // Bail before closing any windows if saving the rollback snapshot fails.
    if save_previous {
        if opts.dry_run {
            if !opts.quiet_dry_run {
                println!("# save current live session to `{}`", crate::store::PREVIOUS);
            }
        } else {
            let prev = crate::capture::snapshot_with(crate::store::PREVIOUS, &cfg).map_err(|e| {
                anyhow::anyhow!(
                    "could not capture rollback snapshot `{}` before closing windows (re-run with --no-save-previous to proceed anyway): {e:#}",
                    crate::store::PREVIOUS
                )
            })?;
            if crate::watch::launchable_count(&prev) > 0 {
                crate::store::save(&prev).map_err(|e| {
                    anyhow::anyhow!(
                        "could not save rollback snapshot `{}` before closing windows (re-run with --no-save-previous to proceed anyway): {e:#}",
                        crate::store::PREVIOUS
                    )
                })?;
            }
        }
    }

    // 1. Gracefully close unrelated windows.
    if !to_close.is_empty() {
        on_progress(RestoreEvent::Closing {
            count: to_close.len(),
        });
        let mut closed_addrs: Vec<(String, String)> = Vec::new();
        for idx in to_close {
            let c = &live[idx];
            let lbl = if c.title.is_empty() {
                c.class.clone()
            } else {
                format!("{} ({})", c.class, c.title)
            };
            if opts.dry_run {
                if !opts.quiet_dry_run {
                    println!("# close {lbl} ({})", c.address);
                }
                report.closed.push(lbl);
            } else {
                match hypr::close_window(&c.address) {
                    Ok(()) => {
                        closed_addrs.push((c.address.clone(), lbl.clone()));
                        report.closed.push(lbl);
                    }
                    Err(e) => report
                        .notes
                        .push((lbl, format!("could not close window: {e:#}"))),
                }
            }
        }
        if !opts.dry_run && !closed_addrs.is_empty() {
            let mut waiter = WindowWaiter::new(Duration::from_millis(150));
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let Ok(now) = hypr::clients() else { break };
                let remaining = closed_addrs
                    .iter()
                    .filter(|(a, _)| now.iter().any(|c| &c.address == a))
                    .count();
                if remaining == 0 {
                    break;
                }
                waiter.wait_until(deadline);
            }
            if let Ok(now) = hypr::clients() {
                for (a, lbl) in &closed_addrs {
                    if now.iter().any(|c| &c.address == a) {
                        report.notes.push((
                            lbl.clone(),
                            "still open after close request (may have unsaved changes)".into(),
                        ));
                    }
                }
            }
        }
    }

    // 2. Move shared kept windows into their target workspace/state.
    for (entry_idx, live_idx) in to_reposition {
        let w = &layout.windows[entry_idx];
        let c = &live[live_idx];
        let Ok(ws) = workspace_selector(w) else {
            continue;
        };
        if opts.dry_run {
            if !opts.quiet_dry_run {
                println!("# move {} to workspace {ws}", label(w));
            }
            continue;
        }
        let mut effects =
            effects_for(w, &layout.monitors, connected.as_deref()).unwrap_or_default();
        clamp_floating_effects(&mut effects, w, &live_monitors);
        let (size, pos, center) =
            floating_apply_args(w, &effects, &layout.monitors, &live_monitors);
        match hypr::apply_window_state(
            &c.address,
            &ws,
            w.floating,
            size,
            pos,
            center,
            w.pinned,
            w.fullscreen,
        ) {
            Ok(()) => report.moved.push((label(w), ws)),
            Err(e) => report
                .notes
                .push((label(w), format!("could not reposition kept window: {e:#}"))),
        }
    }

    // 3. Launch missing windows of the target layout, arrange, group, and focus.
    let mut switch_opts = opts.clone();
    switch_opts.missing_only = true;
    restore_inner(layout, &switch_opts, true, &mut on_progress, &mut report)?;
    Ok(report)
}

/// Non-disruptive live reflow for monitor-topology changes: moves currently
/// open windows that match `layout` back to their saved workspaces, monitors,
/// floating coordinates, and tiling without launching or closing any apps.
pub fn reflow_to_layout(layout: &Layout) -> Result<Report> {
    if crate::guard::restore_status() == crate::guard::RestoreStatus::Active {
        return Ok(Report::default());
    }
    let _guard = crate::guard::RestoreGuard::acquire()?;
    let mut report = Report::default();
    let live = hypr::clients()?;
    let live_monitors = hypr::monitors().unwrap_or_default();
    let connected: Option<Vec<String>> = (!live_monitors.is_empty())
        .then(|| live_monitors.iter().map(|m| m.name.clone()).collect());

    // First move any saved workspaces that migrated onto another monitor (e.g.
    // after unplug or suspend/resume) back onto their saved connected monitor.
    let moved_ws = ensure_workspace_monitors(layout, &live_monitors);
    for (ws, mon) in moved_ws {
        report
            .arranged
            .push((format!("workspace {ws}"), format!("moved back to {mon}")));
    }

    let entries: Vec<(usize, &WindowEntry)> = layout
        .windows
        .iter()
        .enumerate()
        .filter(|(_, w)| !w.disabled)
        .collect();
    let entry_refs: Vec<&WindowEntry> = entries.iter().map(|(_, w)| *w).collect();
    let matches = match_present(&entry_refs, &live);
    let mut assigned: Vec<(usize, String)> = Vec::new();
    let mut touched: Vec<&WindowEntry> = Vec::new();

    for ((entry_idx, w), m) in entries.into_iter().zip(matches) {
        let Some(live_idx) = m else { continue };
        let c = &live[live_idx];
        assigned.push((entry_idx, c.address.clone()));
        let Ok(ws) = workspace_selector(w) else {
            continue;
        };
        let cur_mon = live_monitors
            .iter()
            .find(|mon| mon.id == c.monitor)
            .map(|mon| mon.name.as_str())
            .unwrap_or("");
        let wrong_ws = !same_workspace(w, c.workspace.id, &c.workspace.name);
        let wrong_mon = !w.monitor.is_empty() && cur_mon != w.monitor;
        let wrong_state =
            c.floating != w.floating || c.pinned != w.pinned || c.fullscreen != w.fullscreen;
        if wrong_ws
            || wrong_mon
            || wrong_state
            || floating_geometry_differs(w, c, &layout.monitors, &live_monitors)
        {
            let mut effects =
                effects_for(w, &layout.monitors, connected.as_deref()).unwrap_or_default();
            clamp_floating_effects(&mut effects, w, &live_monitors);
            let (size, pos, center) =
                floating_apply_args(w, &effects, &layout.monitors, &live_monitors);
            if hypr::apply_window_state(
                &c.address,
                &ws,
                w.floating,
                size,
                pos,
                center,
                w.pinned,
                w.fullscreen,
            )
            .is_ok()
            {
                report.moved.push((label(w), ws));
                touched.push(w);
            }
        }
    }
    if !touched.is_empty() || !report.arranged.is_empty() {
        let mut noop = |_| {};
        if !touched.is_empty() {
            // Re-check workspace monitors in case moving windows recreated an
            // empty workspace on the wrong output.
            for (ws, mon) in ensure_workspace_monitors(layout, &live_monitors) {
                report
                    .arranged
                    .push((format!("workspace {ws}"), format!("moved back to {mon}")));
            }
            arrange(layout, &touched, &assigned, true, &mut noop, &mut report);
            restore_groups(layout, &assigned, &mut noop, &mut report);
        }
        restore_active_workspaces(layout, &live_monitors);
    }
    Ok(report)
}

/// Ensure every non-special workspace referenced in `layout` sits on its saved
/// monitor whenever that monitor is currently connected. Returns `(ws, monitor)`
/// pairs that were moved.
fn ensure_workspace_monitors(
    layout: &Layout,
    live_monitors: &[hypr::Monitor],
) -> Vec<(String, String)> {
    if live_monitors.len() < 2 {
        return Vec::new();
    }
    let Ok(live_ws) = hypr::workspaces() else {
        return Vec::new();
    };
    let mut want = std::collections::BTreeMap::new();
    for w in &layout.windows {
        if w.disabled || w.monitor.is_empty() || is_special(w) {
            continue;
        }
        if !live_monitors.iter().any(|m| m.name == w.monitor) {
            continue;
        }
        if let Ok(sel) = workspace_selector(w) {
            want.entry(sel).or_insert(w);
        }
    }
    let mut moved = Vec::new();
    for (sel, w) in want {
        if let Some(cur) = live_ws.iter().find(|ws| same_workspace(w, ws.id, &ws.name)) {
            if !cur.monitor.is_empty() && cur.monitor != w.monitor {
                if hypr::move_workspace_to_monitor(&sel, &w.monitor).is_ok() {
                    moved.push((sel, w.monitor.clone()));
                }
            }
        }
    }
    moved
}

fn init_window_outcome(entry_index: usize, w: &WindowEntry) -> WindowOutcome {
    let class = if !w.initial_class.is_empty() {
        w.initial_class.clone()
    } else {
        w.class.clone()
    };
    let workspace = workspace_selector(w).unwrap_or_else(|_| {
        if w.workspace_id > 0 {
            w.workspace_id.to_string()
        } else {
            w.workspace_name.clone()
        }
    });
    let strategy = if w.secondary && w.launch.new_window.is_none() {
        if w.launch.browser.is_some() {
            "browser_self_reopen".to_string()
        } else {
            "shared_process".to_string()
        }
    } else {
        w.launch.strategy().as_str().to_string()
    };
    let desktop_id = w.launch.desktop.as_ref().and_then(|d| d.id.clone());
    let argv0 = w.launch.argv.first().map(String::as_str);
    let distinct = crate::preflight::desktop_launcher_distinct(
        argv0,
        w.launch.effective_cwd(),
        w.launch.desktop.as_ref(),
        Some(&w.launch.env),
    );
    WindowOutcome {
        entry_index,
        class,
        workspace,
        floating: w.floating,
        launch_strategy: strategy,
        desktop_id,
        desktop_launcher_distinct: distinct,
        state: WindowOutcomeState::Skipped,
        skip_reason: None,
        process_outcome: ProcessOutcome::NotRun,
        exit_code: None,
        error_category: None,
        missing_libraries: Vec::new(),
        detail: None,
    }
}

fn restore_inner(
    layout: &Layout,
    opts: &Options,
    force_focus_workspaces: bool,
    on_progress: &mut impl FnMut(RestoreEvent),
    report: &mut Report,
) -> Result<()> {
    let cfg = crate::config::Config::load().unwrap_or_default();
    let mut outcomes: Vec<WindowOutcome> = layout
        .windows
        .iter()
        .enumerate()
        .map(|(idx, w)| init_window_outcome(idx, w))
        .collect();

    // Live window of each layout entry that has one: (entry index, address).
    let mut assigned: Vec<(usize, String)> = Vec::new();

    // Live state, read once up front. `--missing` cannot work without the
    // client list; the placement fallback just turns itself off.
    let fixup_wanted = !opts.dry_run && !opts.fixup.is_zero();
    let baseline: Option<Vec<Client>> = if opts.missing_only {
        Some(hypr::clients()?)
    } else if fixup_wanted {
        hypr::clients().ok()
    } else {
        None
    };
    let live_monitors: Vec<hypr::Monitor> = hypr::monitors().unwrap_or_default();
    let connected: Option<Vec<String>> = (!live_monitors.is_empty())
        .then(|| live_monitors.iter().map(|m| m.name.clone()).collect());
    let fresh_session = baseline
        .as_ref()
        .is_some_and(|cs| cs.iter().all(|c| !c.mapped));

    // The session is now on its way to this layout: tell `encore restored`
    // (the bar widget) right away rather than after the fix-up wait. Best
    // effort; a failed note must not stop the restore.
    if !opts.dry_run && opts.record_restored {
        supersede_pending_restore_if_any();
        if let Err(e) = crate::store::record_restored(&layout.name) {
            eprintln!(
                "encore: recording `{}` as restored failed: {e:#}",
                layout.name
            );
        }
    }

    // Entries that would be launched, in layout order.
    let mut candidates: Vec<&WindowEntry> = Vec::new();
    for (idx, w) in layout.windows.iter().enumerate() {
        match skip_reason(w) {
            Some(why) => {
                report.skipped.push((label(w), why.into()));
                outcomes[idx].state = WindowOutcomeState::Skipped;
                outcomes[idx].skip_reason = Some(if w.disabled {
                    "disabled".into()
                } else if matches!(method(w), Method::AgentDesktop) {
                    "agent_desktop".into()
                } else if w.secondary && w.launch.new_window.is_none() {
                    "shared_process".into()
                } else {
                    "no_command".into()
                });
            }
            None => candidates.push(w),
        }
    }

    if opts.missing_only {
        let live = baseline.as_deref().unwrap_or(&[]);
        if opts.reposition_open {
            // Match across all enabled windows (including multi-window
            // `secondary` entries) so already-relaunched apps with multiple
            // windows get every open window moved back into place.
            let enabled: Vec<(usize, &WindowEntry)> = layout
                .windows
                .iter()
                .enumerate()
                .filter(|(_, w)| !w.disabled)
                .collect();
            let enabled_refs: Vec<&WindowEntry> = enabled.iter().map(|(_, w)| *w).collect();
            let present = match_present(&enabled_refs, live);
            let mut matched_entries: HashSet<usize> = HashSet::new();
            for ((entry_idx, w), m) in enabled.into_iter().zip(present) {
                let Some(j) = m else { continue };
                let c = &live[j];
                matched_entries.insert(entry_idx);
                assigned.push((entry_idx, c.address.clone()));
                if window_needs_reposition(w, c, &layout.monitors, &live_monitors) {
                    if let Ok(ws) = workspace_selector(w) {
                        if opts.dry_run {
                            if !opts.quiet_dry_run {
                                println!("# move {} to workspace {ws}", label(w));
                            }
                            report.moved.push((label(w), ws));
                            outcomes[entry_idx].state = WindowOutcomeState::Skipped;
                            outcomes[entry_idx].skip_reason = Some("already_open".into());
                            outcomes[entry_idx].detail = Some("would_reposition".into());
                        } else {
                            let mut effects =
                                effects_for(w, &layout.monitors, connected.as_deref())
                                    .unwrap_or_default();
                            clamp_floating_effects(&mut effects, w, &live_monitors);
                            let (size, pos, center) =
                                floating_apply_args(w, &effects, &layout.monitors, &live_monitors);
                            match hypr::apply_window_state(
                                &c.address,
                                &ws,
                                w.floating,
                                size,
                                pos,
                                center,
                                w.pinned,
                                w.fullscreen,
                            ) {
                                Ok(()) => {
                                    report.moved.push((label(w), ws));
                                    outcomes[entry_idx].state = WindowOutcomeState::Placed;
                                    outcomes[entry_idx].skip_reason = Some("already_open".into());
                                    outcomes[entry_idx].detail = Some("repositioned".into());
                                }
                                Err(e) => {
                                    let msg = format!("could not reposition open window: {e:#}");
                                    report.failed.push((label(w), msg.clone()));
                                    outcomes[entry_idx].state = WindowOutcomeState::PlacementFailed;
                                    outcomes[entry_idx].error_category =
                                        Some("placement_error".into());
                                    outcomes[entry_idx].detail = Some(msg);
                                }
                            }
                        }
                        continue;
                    }
                }
                outcomes[entry_idx].state = WindowOutcomeState::Skipped;
                outcomes[entry_idx].skip_reason = Some("already_open".into());
                report.skipped.push((
                    label(w),
                    format!(
                        "already running ({} on workspace {})",
                        c.class, c.workspace.name
                    ),
                ));
            }
            candidates.retain(|w| !matched_entries.contains(&index_of(layout, w)));
        } else {
            let present = match_present(&candidates, live);
            let mut keep = Vec::new();
            for (w, m) in candidates.into_iter().zip(present) {
                match m {
                    Some(j) => {
                        let c = &live[j];
                        let entry_idx = index_of(layout, w);
                        assigned.push((entry_idx, c.address.clone()));
                        outcomes[entry_idx].state = WindowOutcomeState::Skipped;
                        outcomes[entry_idx].skip_reason = Some("already_open".into());
                        report.skipped.push((
                            label(w),
                            format!(
                                "already running ({} on workspace {})",
                                c.class, c.workspace.name
                            ),
                        ));
                    }
                    None => keep.push(w),
                }
            }
            candidates = keep;
        }
    }

    // Snapshot live executables once when non-terminal candidates might hand
    // off to an already-running process (e.g. Omarchy's prewarmed Chrome).
    let initial_exes: Vec<String> = if !opts.dry_run
        && candidates
            .iter()
            .any(|w| !w.secondary && w.launch.terminal.is_none() && w.launch.command.is_none())
    {
        live_exes()
    } else {
        Vec::new()
    };
    // Launch independent non-running apps first, then already-running apps
    // (which wait on a hand-off), then late apps (web apps, secondary windows).
    // Within each tier, preserve workspace and left-to-right (`at[0]`, `at[1]`)
    // order so `scrolling` workspaces map columns in their saved order.
    candidates.sort_by_key(|w| {
        let late = launches_late(w);
        let running = !late
            && !opts.dry_run
            && program_running(w, initial_exes.iter().map(String::as_str));
        (late, running, w.workspace_id, w.at[0], w.at[1])
    });
    let mut clean_exit = CleanExit::new(&candidates, report);
    let mut waiter = if opts.dry_run {
        None
    } else {
        Some(WindowWaiter::new(HANDOFF_POLL))
    };

    // Windows that are not the window of a launch: those open before it,
    // and those already found for one. `None` (dry run, or the client list
    // could not be read) turns the hand-off waits off.
    let mut known: Option<HashSet<String>> = if opts.dry_run {
        None
    } else {
        baseline
            .as_ref()
            .map(|b| b.iter().map(|c| c.address.clone()).collect())
            .or_else(|| {
                hypr::clients()
                    .ok()
                    .map(|cs| cs.into_iter().map(|c| c.address).collect())
            })
    };
    let mut launched: Vec<&WindowEntry> = Vec::new();
    // Entries whose window was already discovered or already timed out during
    // a hand-off wait, so `fix_placement` does not wait for them a second time.
    let mut skip_fixup: HashSet<usize> = HashSet::new();
    // Per candidate: launched, and its process known to be up.
    let mut started = vec![false; candidates.len()];
    let mut up = vec![false; candidates.len()];
    let total = candidates.len();
    for k in 0..candidates.len() {
        let w = candidates[k];
        let entry_idx = index_of(layout, w);
        let Some(mut cmd) = (if opts.dry_run {
            w.shell_command()
        } else {
            w.restore_command()
        }) else {
            outcomes[entry_idx].state = WindowOutcomeState::Skipped;
            outcomes[entry_idx].skip_reason = Some("no_command".into());
            continue;
        };

        // Deterministic pre-dispatch check (missing binary, non-executable,
        // or ELF missing shared library under the launch environment).
        if let Err(err) = crate::preflight::check_launch(w) {
            let mut recovered_via_desktop = false;
            if matches!(err, crate::preflight::PreflightError::LibraryLoadError { .. })
                && cfg.desktop_fallback_on_loader_error
                && outcomes[entry_idx].desktop_launcher_distinct
            {
                if let Some(d) = w.launch.desktop.as_ref().filter(|d| !d.relaunch) {
                    let has_doc_args =
                        crate::preflight::has_unpreserved_positional_args(&w.launch.argv, d);
                    if !has_doc_args && crate::preflight::check_desktop_launch(d).is_ok() {
                        if let Some(dcmd) = d.shell_command() {
                            cmd = dcmd;
                            outcomes[entry_idx].launch_strategy = "desktop_fallback".into();
                            outcomes[entry_idx].detail = Some(format!(
                                "raw binary failed loader check ({}); fell back to distinct desktop entry",
                                err.sanitized_detail()
                            ));
                            report.notes.push((
                                label(w),
                                format!(
                                    "{}; fell back to distinct desktop entry `{}`",
                                    err.sanitized_detail(),
                                    d.id.as_deref().unwrap_or("desktop")
                                ),
                            ));
                            recovered_via_desktop = true;
                        }
                    }
                }
            }
            if !recovered_via_desktop {
                let mut detail = err.sanitized_detail();
                if matches!(err, crate::preflight::PreflightError::LibraryLoadError { .. })
                    && outcomes[entry_idx].desktop_launcher_distinct
                {
                    if let Some(did) = outcomes[entry_idx].desktop_id.as_deref() {
                        detail.push_str(&format!(
                            " (distinct desktop entry `{did}` is available; add it to desktop_relaunch or app_capture_env in config.toml)"
                        ));
                    }
                }
                outcomes[entry_idx].state = WindowOutcomeState::ProcessFailed;
                outcomes[entry_idx].process_outcome = ProcessOutcome::Failed;
                outcomes[entry_idx].error_category = Some(err.category().into());
                outcomes[entry_idx].missing_libraries = err.missing_libs().to_vec();
                outcomes[entry_idx].detail = Some(detail.clone());
                report.failed.push((label(w), detail));
                continue;
            }
        }

        let mut effects = match effects_for(w, &layout.monitors, connected.as_deref()) {
            Ok(e) => e,
            Err(why) => {
                outcomes[entry_idx].state = WindowOutcomeState::PlacementFailed;
                outcomes[entry_idx].error_category = Some("placement_error".into());
                outcomes[entry_idx].detail = Some("invalid workspace selector".into());
                report.failed.push((label(w), why));
                continue;
            }
        };
        clamp_floating_effects(&mut effects, w, &live_monitors);
        let rules = exec_rules(&effects);
        clean_exit.before_launch(w, opts.dry_run, opts.quiet_dry_run, report);
        let leader = handoff_leader(&candidates, &started, k);
        let mut leader_just_up = false;
        if let Some(j) = leader {
            if opts.dry_run {
                if !opts.quiet_dry_run {
                    println!("# after a window of {} has appeared", label(candidates[j]));
                }
            } else if let (false, Some(known), Some(waiter)) =
                (up[j], known.as_mut(), waiter.as_mut())
            {
                on_progress(RestoreEvent::WaitingHandoff {
                    label: label(candidates[j]),
                });
                leader_just_up = true;
                if let Some(addr) = wait_for_window(
                    &Expect::of(candidates[j], true),
                    known,
                    HANDOFF_READY_TIMEOUT,
                    waiter,
                ) {
                    if !leader_has_secondary(layout, candidates[j]) {
                        let entry_idx = index_of(layout, candidates[j]);
                        if !assigned.iter().any(|(e, _)| *e == entry_idx) {
                            assigned.push((entry_idx, addr));
                            skip_fixup.insert(entry_idx);
                            outcomes[entry_idx].state = WindowOutcomeState::Placed;
                        }
                    }
                } else {
                    report.notes.push((
                        label(w),
                        format!(
                            "{} showed no window within {} s; launched anyway",
                            label(candidates[j]),
                            HANDOFF_READY_TIMEOUT.as_secs()
                        ),
                    ));
                }
                up[j] = true;
            }
        }
        // A secondary window asks the app this restore just started for one
        // more window. Apps that reopen their windows by themselves (VS
        // Code, or Firefox set to restore its session) may already have
        // done so; then that window is this entry's, and asking for another
        // would make a duplicate. It is left to the placement fallback,
        // like a browser's other windows.
        if let (true, Some(_)) = (w.secondary, leader) {
            if opts.dry_run {
                if !opts.quiet_dry_run {
                    println!("# unless {} has reopened it by itself", w.class);
                }
            } else if let Some(known) = known.as_mut() {
                if leader_just_up {
                    thread::sleep(SELF_REOPEN_SETTLE);
                }
                let now = hypr::clients().unwrap_or_default();
                if let Some(a) = find_new_window(&Expect::of(w, false), known, &now, &read_exe) {
                    known.insert(a);
                    outcomes[entry_idx].state = WindowOutcomeState::Placed;
                    outcomes[entry_idx].launch_strategy = "shared_process".into();
                    outcomes[entry_idx].process_outcome = ProcessOutcome::NotRun;
                    report
                        .skipped
                        .push((label(w), "the app reopened it by itself".into()));
                    continue;
                }
            }
        }
        // Handed off: the window will be mapped by the leader's process, out
        // of reach of the exec rules. A temporary rule on its class places
        // it instead, from just before the launch until its window has been
        // found or the waits below have run out (dropping it turns it off on
        // every way out of this iteration). Without the waits (no client
        // list) there is nothing to bound it by, so there is no rule then.
        // If it cannot be installed, the placement fallback moves the window
        // after it maps, as before. A secondary window's command is always
        // handed off: to the process launched for the first window, or to
        // one already running (`--missing`).
        // So is a launch whose program is already running without a window
        // for this entry: placed by exec rules alone, its window would show
        // on the current workspace until the placement fallback moved it.
        let is_single_instance_terminal = w.launch.terminal.is_some()
            && (cmd.contains("footclient")
                || cmd.contains("--single-instance")
                || cmd.contains("--gtk-single-instance=true"));
        // If an earlier launched candidate in this same restore shares our
        // window class (e.g. a second Zen/Firefox profile on another workspace)
        // and hasn't mapped yet, wait for its window to enter `known` BEFORE
        // installing any class-matched `HandoffRule` or launching `w`.
        if leader.is_none()
            && !w.secondary
            && !opts.dry_run
            && (w.launch.terminal.is_none() || is_single_instance_terminal)
        {
            while let Some(j) = prior_unmapped_same_class(&candidates, &started, &up, k) {
                if let (Some(known), Some(waiter)) = (known.as_mut(), waiter.as_mut()) {
                    on_progress(RestoreEvent::WaitingHandoff {
                        label: label(candidates[j]),
                    });
                    if let Some(addr) = wait_for_window(
                        &Expect::of(candidates[j], false),
                        known,
                        HANDOFF_WINDOW_TIMEOUT,
                        waiter,
                    ) {
                        let landed_in_place = hypr::clients()
                            .ok()
                            .and_then(|cs| cs.into_iter().find(|c| c.address == addr))
                            .is_some_and(|c| {
                                on_workspace(
                                    candidates[j].workspace_id,
                                    &candidates[j].workspace_name,
                                    &c,
                                )
                            });
                        if landed_in_place && !leader_has_secondary(layout, candidates[j]) {
                            let j_idx = index_of(layout, candidates[j]);
                            if !assigned.iter().any(|(e, _)| *e == j_idx) {
                                assigned.push((j_idx, addr));
                                skip_fixup.insert(j_idx);
                                outcomes[j_idx].state = WindowOutcomeState::Placed;
                            }
                        }
                    }
                }
                up[j] = true;
            }
        }
        let needs_running_check = leader.is_none()
            && !w.secondary
            && !opts.dry_run
            && (w.launch.terminal.is_none() || is_single_instance_terminal)
            && w.launch.command.is_none()
            && w.launch.argv.first().is_some_and(|a| !a.is_empty());
        let already_running = needs_running_check
            && (program_running(w, initial_exes.iter().map(String::as_str))
                || program_running(w, live_exes().iter().map(String::as_str)));
        let handed_off = leader.is_some() || w.secondary || already_running;
        let mut handoff_rule = None;
        if handed_off {
            if opts.dry_run {
                if !opts.quiet_dry_run {
                    println!("# window rule {}", handoff_rule_preview(w, &effects));
                }
            } else if known.is_some() {
                match HandoffRule::install(w, &effects) {
                    Ok(r) => handoff_rule = Some(r),
                    Err(e) => report.notes.push((
                        label(w),
                        format!(
                            "no temporary window rule ({e:#}); it is moved to its workspace after it maps"
                        ),
                    )),
                }
            }
        }
        on_progress(RestoreEvent::Launching {
            index: k + 1,
            total,
            label: label(w),
        });
        cmd = scoped_launch_command(&cmd, w.launch.terminal.is_some());
        if opts.dry_run {
            if !opts.quiet_dry_run {
                println!("exec [{rules}] {cmd}");
            }
            outcomes[entry_idx].state = WindowOutcomeState::Planned;
        } else {
            if let Err(e) = hypr::exec_with_rules(&rules, &cmd) {
                outcomes[entry_idx].state = WindowOutcomeState::ProcessFailed;
                outcomes[entry_idx].process_outcome = ProcessOutcome::Failed;
                outcomes[entry_idx].error_category = Some("dispatch_error".into());
                outcomes[entry_idx].detail = Some("compositor exec dispatch failed".into());
                report.failed.push((label(w), format!("{e:#}")));
                continue;
            }
            outcomes[entry_idx].state = WindowOutcomeState::DispatchAccepted;
            outcomes[entry_idx].process_outcome = ProcessOutcome::Unknown;
            let mut waited_for_handoff = false;
            if let (true, Some(known), Some(waiter)) = (handed_off, known.as_mut(), waiter.as_mut())
            {
                waited_for_handoff = true;
                // Handed off: check that the window came, and try once more
                // if it did not. Not for a secondary window: it asked a
                // running app for a window, which only takes long when the
                // app is busy, and asking twice could open two. Nor for a
                // non-browser `already_running` app, which might just be a
                // slow new process. A running Chromium browser (e.g.
                // Omarchy's prewarm service at login) drops hand-offs while
                // it is still starting up, so retrying once recovers from
                // that race.
                let want = Expect::of(w, false);
                let secs = HANDOFF_WINDOW_TIMEOUT.as_secs();
                let mut found_addr =
                    wait_for_window(&want, known, HANDOFF_WINDOW_TIMEOUT, waiter);
                let no_retry = w.secondary || (already_running && w.launch.browser.is_none());
                if found_addr.is_none() && no_retry {
                    report.notes.push((
                        label(w),
                        format!("no window within {secs} s; not launched again, so that it cannot open twice"),
                    ));
                } else if found_addr.is_none() {
                    let again = hypr::exec_with_rules(&rules, &cmd).map(|()| {
                        wait_for_window(&want, known, HANDOFF_WINDOW_TIMEOUT, waiter)
                    });
                    report.notes.push((
                        label(w),
                        match again {
                            Ok(Some(addr)) => {
                                found_addr = Some(addr);
                                format!("no window within {secs} s; launched again, which worked")
                            }
                            Ok(None) => format!(
                                "no window within {secs} s; launched again, still no window after {secs} s"
                            ),
                            Err(e) => format!(
                                "no window within {secs} s; launching it again failed: {e:#}"
                            ),
                        },
                    ));
                }
                let entry_idx = index_of(layout, w);
                if let Some(addr) = found_addr {
                    // Only skip fixup when the temporary rule actually placed
                    // the window onto `w`'s target workspace and this isn't a
                    // multi-window leader whose first mapped window may belong
                    // to a sibling secondary entry.
                    let landed_in_place = hypr::clients()
                        .ok()
                        .and_then(|cs| cs.into_iter().find(|c| c.address == addr))
                        .is_some_and(|c| {
                            on_workspace(w.workspace_id, &w.workspace_name, &c)
                                && !needs_in_place_state_apply(
                                    w,
                                    &c,
                                    &layout.monitors,
                                    &live_monitors,
                                )
                        });
                    if handoff_rule.is_some()
                        && landed_in_place
                        && !leader_has_secondary(layout, w)
                    {
                        assigned.push((entry_idx, addr));
                        skip_fixup.insert(entry_idx);
                        outcomes[entry_idx].state = WindowOutcomeState::Placed;
                    }
                } else {
                    // Already waited 10-20s with no window; don't burn another
                    // 20s in fix_placement waiting for the same missing window.
                    skip_fixup.insert(entry_idx);
                }
                up[k] = true;
            }
            if let Some(r) = handoff_rule.take() {
                if let Err(e) = r.disable() {
                    report.notes.push((
                        label(w),
                        format!(
                            "turning its temporary window rule off failed ({e:#}); Hyprland turns it off within {} s",
                            HANDOFF_RULE_EXPIRY.as_secs()
                        ),
                    ));
                }
            }
            if !waited_for_handoff && k + 1 < candidates.len() && !opts.stagger.is_zero() {
                thread::sleep(opts.stagger);
            }
        }
        started[k] = true;
        report.launched.push(label(w));
        launched.push(w);
    }

    if let (true, Some(before)) = (fixup_wanted, baseline) {
        let outcome = fix_placement(
            layout,
            &launched,
            &skip_fixup,
            &assigned,
            before,
            &live_monitors,
            opts.fixup,
            waiter.as_mut(),
            on_progress,
            report,
        );
        let arrange_list = arrange_entries(layout, &launched, &outcome.resolved);
        for (idx, _) in &outcome.resolved {
            if let Some(o) = outcomes.get_mut(*idx) {
                o.state = WindowOutcomeState::Placed;
                o.skip_reason = None;
            }
        }
        for (idx, _) in &outcome.failed_entries {
            if let Some(o) = outcomes.get_mut(*idx) {
                o.state = WindowOutcomeState::PlacementFailed;
                o.error_category = Some("placement_error".into());
                o.detail = Some("failed to apply saved workspace/geometry".into());
            }
        }
        for &idx in &outcome.unresolved {
            if let Some(o) = outcomes.get_mut(idx) {
                o.state = WindowOutcomeState::PendingMapping;
                o.skip_reason = None;
            }
        }
        assigned.extend(outcome.resolved);
        for (ws, mon) in ensure_workspace_monitors(layout, &live_monitors) {
            report
                .arranged
                .push((format!("workspace {ws}"), format!("moved to {mon}")));
        }
        if opts.arrange && (!launched.is_empty() || force_focus_workspaces) {
            arrange(
                layout,
                &arrange_list,
                &assigned,
                opts.arrange_on_screen,
                on_progress,
                report,
            );
        }
        restore_groups(layout, &assigned, on_progress, report);
        if !outcome.unresolved.is_empty() {
            if let Some(instance) = crate::guard::hyprland_instance() {
                let now_secs = unix_now_secs();
                let expires_at = now_secs.saturating_add(PENDING_RESTORE_TTL.as_secs());
                let tx_id = generate_transaction_id();
                let live_snapshot = hypr::clients().unwrap_or_default();
                let assigned_identities: Vec<AssignedIdentity> = assigned
                    .iter()
                    .map(|(entry, addr)| {
                        let pid = live_snapshot
                            .iter()
                            .find(|c| &c.address == addr)
                            .map(|c| c.pid)
                            .unwrap_or(0);
                        AssignedIdentity {
                            entry: *entry,
                            address: addr.clone(),
                            pid,
                        }
                    })
                    .collect();
                let tx = PendingRestore {
                    transaction_id: tx_id.clone(),
                    created_at: now_secs,
                    instance: instance.clone(),
                    expires_at,
                    layout: layout.clone(),
                    unresolved: outcome.unresolved.clone(),
                    resolved_entries: Vec::new(),
                    reconciled_workspaces: Vec::new(),
                    assigned: assigned.clone(),
                    assigned_identities,
                    seen_addresses: outcome
                        .seen_clients
                        .iter()
                        .map(|s| s.address.clone())
                        .collect(),
                    seen_clients: outcome.seen_clients,
                    arrange: opts.arrange,
                    arrange_on_screen: opts.arrange_on_screen,
                };
                let _ = save_pending_restore(&tx);
                let tx_status = RestoreTransactionStatus {
                    schema: OUTCOME_SCHEMA,
                    transaction_id: tx_id,
                    instance,
                    layout: layout.name.clone(),
                    status: TransactionDisposition::Pending,
                    reason: None,
                    created_at: now_secs,
                    updated_at: now_secs,
                    expires_at,
                    resolved_entries: Vec::new(),
                    unresolved_entries: outcome.unresolved,
                    reconciled_workspaces: Vec::new(),
                };
                let _ = save_transaction_status(&tx_status);
                report.pending_transaction = Some(tx_status);
            }
        }
    }
    report.outcomes = outcomes;
    if crate::config::Config::load()
        .map(|c| c.restore_herdr_sessions)
        .unwrap_or(true)
    {
        for w in layout.windows.iter().filter(|w| !w.disabled) {
            if let Some(hint) = &w.launch.herdr {
                crate::herdr::restore_panes(hint, opts.dry_run, opts.quiet_dry_run, report);
            }
        }
    }
    if (fresh_session || force_focus_workspaces) && !opts.dry_run {
        restore_active_workspaces(layout, &live_monitors);
    }
    if opts.run_hooks {
        if let Some(cmd) = layout.on_enter.as_deref() {
            run_layout_hook(
                "on_enter",
                &layout.name,
                cmd,
                opts.dry_run,
                opts.quiet_dry_run,
                report,
            );
        }
    }
    Ok(())
}

/// Restore Hyprland tab groups recorded in `layout` (`WindowEntry.group` +
/// `group_index`) once windows are placed on their workspaces.
fn restore_groups(
    layout: &Layout,
    assigned: &[(usize, String)],
    on_progress: &mut impl FnMut(RestoreEvent),
    report: &mut Report,
) {
    let mut groups: std::collections::BTreeMap<(i32, u32), Vec<(usize, usize)>> =
        std::collections::BTreeMap::new();
    for (idx, w) in layout.windows.iter().enumerate() {
        if w.disabled {
            continue;
        }
        if let Some(gid) = w.group {
            groups
                .entry((w.workspace_id, gid))
                .or_default()
                .push((w.group_index.unwrap_or(0), idx));
        }
    }
    if groups.is_empty() {
        return;
    }
    let Ok(live) = hypr::clients() else { return };
    let mut todo: Vec<(i32, Vec<String>)> = Vec::new();
    for ((ws_id, _gid), mut members) in groups {
        members.sort_by_key(|(tab_idx, entry_idx)| (*tab_idx, *entry_idx));
        let mut addrs: Vec<String> = Vec::new();
        for (_, entry_idx) in members {
            if let Some((_, addr)) = assigned.iter().find(|(e, _)| *e == entry_idx) {
                if live.iter().any(|c| &c.address == addr && c.mapped) && !addrs.contains(addr) {
                    addrs.push(addr.clone());
                }
            }
        }
        if addrs.len() < 2 {
            continue;
        }
        // Skip if all members already belong to the same live Hyprland group.
        let already_grouped = live
            .iter()
            .find(|c| c.address == addrs[0])
            .is_some_and(|c| addrs.iter().all(|a| c.grouped.contains(a)));
        if !already_grouped {
            todo.push((ws_id, addrs));
        }
    }
    if todo.is_empty() {
        return;
    }
    on_progress(RestoreEvent::Grouping { groups: todo.len() });
    for (ws_id, addrs) in todo {
        let ws = format!("workspace {ws_id}");
        match hypr::group_windows(&addrs) {
            Ok(()) => report
                .arranged
                .push((ws, format!("grouped {} windows into tabs", addrs.len()))),
            Err(e) => report
                .notes
                .push((ws, format!("grouping {} windows failed: {e:#}", addrs.len()))),
        }
    }
}

/// Clamp floating window `Move` coordinates so a window saved on a larger or
/// differently scaled monitor is not placed off-screen on the live monitor.
fn clamp_floating_effects(
    effects: &mut [Effect],
    w: &WindowEntry,
    live_monitors: &[hypr::Monitor],
) {
    if !w.floating {
        return;
    }
    let (m, unplugged_fallback) = match live_monitors.iter().find(|m| m.name == w.monitor) {
        Some(m) => (m, false),
        None => match live_monitors
            .iter()
            .find(|m| m.focused)
            .or_else(|| live_monitors.first())
        {
            Some(m) => (m, true),
            None => return,
        },
    };
    let box_m = monitor_box(m);
    let mut max_w = (box_m.w.round() as i32).max(1);
    let mut max_h = (box_m.h.round() as i32).max(1);
    if unplugged_fallback {
        // Leave comfortable breathing room on a smaller fallback display
        // (e.g. shutting down docked on a 2560×1440 monitor and booting on a
        // 1500×1000 laptop panel).
        max_w = (max_w - 32).max(320).min(max_w);
        max_h = (max_h - 64).max(240).min(max_h);
    }
    let win_w = w.size[0].clamp(1, max_w);
    let win_h = w.size[1].clamp(1, max_h);
    for e in effects.iter_mut() {
        match e {
            Effect::Size(sw, sh) => {
                *sw = (*sw).clamp(1, max_w);
                *sh = (*sh).clamp(1, max_h);
            }
            Effect::Move(x, y) => {
                *x = (*x).clamp(0, (max_w - win_w).max(0));
                *y = (*y).clamp(0, (max_h - win_h).max(0));
            }
            _ => {}
        }
    }
}

fn active_workspace_selector(id: Option<i32>, name: Option<&str>) -> Option<String> {
    let id = id?;
    if id <= 0 && name.is_none() {
        return None;
    }
    workspace_selector_for(id, name.unwrap_or_default()).ok()
}

/// Restore the active workspace per connected monitor (and focus the saved
/// focused monitor) after a fresh-session restore.
fn restore_active_workspaces(layout: &Layout, live_monitors: &[hypr::Monitor]) {
    let mut focused_mon: Option<&str> = None;
    for saved in &layout.monitors {
        if !live_monitors.iter().any(|m| m.name == saved.name) {
            continue;
        }
        let sel = active_workspace_selector(
            saved.active_workspace_id,
            saved.active_workspace_name.as_deref(),
        );

        if let Some(ws) = sel {
            if live_monitors.len() > 1 {
                let _ = hypr::focus_monitor(&saved.name);
            }
            let _ = hypr::focus_workspace(&ws);
            if saved.focused {
                focused_mon = Some(&saved.name);
            }
        }
    }
    if live_monitors.len() > 1 {
        if let Some(m) = focused_mon {
            let _ = hypr::focus_monitor(m);
        }
    }
}

/// Marks the profiles of each browser user-data directory as cleanly exited
/// before that browser's first launch, so its own session restore reopens
/// the tabs without asking (see [`crate::profile`]). Once per directory;
/// never fails the restore, problems end up in the report's notes.
struct CleanExit {
    /// `None` when turned off in the config, or nothing to do.
    config_home: Option<PathBuf>,
    done: HashSet<PathBuf>,
    /// Cached snapshot of running Chromium-family browser processes so we
    /// scan `/proc` once instead of twice per user-data directory.
    procs: Option<Vec<(i32, Vec<String>, Option<String>)>>,
}

impl CleanExit {
    fn new(candidates: &[&WindowEntry], report: &mut Report) -> Self {
        let mut config_home = None;
        if candidates.iter().any(|w| w.launch.browser.is_some()) {
            match crate::config::Config::load() {
                Ok(c) if c.mark_browser_clean_exit => {
                    config_home = crate::profile::chromium_config_home()
                }
                Ok(_) => {}
                Err(e) => report.notes.push((
                    "browser profiles".into(),
                    format!("not marked as cleanly exited: {e:#}"),
                )),
            }
        }
        Self {
            config_home,
            done: HashSet::new(),
            procs: None,
        }
    }

    fn before_launch(
        &mut self,
        w: &WindowEntry,
        dry_run: bool,
        quiet_dry_run: bool,
        report: &mut Report,
    ) {
        let Some(home) = &self.config_home else {
            return;
        };
        if w.launch.browser.is_none() {
            return;
        }
        let argv = &w.launch.argv;
        let Some(dir) = crate::profile::user_data_dir(argv, w.launch.cwd.as_deref(), home) else {
            return;
        };
        if !self.done.insert(dir.clone()) {
            return;
        }
        let procs = self
            .procs
            .get_or_insert_with(crate::profile::live_browser_processes);
        // The browser is already up (`--missing`, or a web app of a running
        // browser): nothing to do, and nothing to report.
        if crate::profile::process_using(&dir, procs, home).is_some() {
            return;
        }
        let program = argv.first().map(String::as_str).unwrap_or("");
        match crate::profile::mark_clean_exit_with_procs(&dir, program, home, procs, dry_run) {
            Err(why) => report.notes.push((label(w), why)),
            Ok(outcomes) => {
                for o in outcomes {
                    match o {
                        crate::profile::Outcome::Marked { prefs, was } => {
                            let prefs = prefs.display().to_string();
                            if dry_run && !quiet_dry_run {
                                println!("# mark {prefs} as cleanly exited (exit_type {was})");
                            }
                            report.profiles_marked.push((prefs, was));
                        }
                        crate::profile::Outcome::Clean { .. } => {}
                        crate::profile::Outcome::NotMarked { prefs, why } => report.notes.push((
                            label(w),
                            format!("{} not marked as cleanly exited: {why}", prefs.display()),
                        )),
                    }
                }
            }
        }
    }
}

/// Position of an entry (a reference into `layout.windows`) in the layout.
fn index_of(layout: &Layout, w: &WindowEntry) -> usize {
    layout
        .windows
        .iter()
        .position(|x| std::ptr::eq(x, w))
        .expect("entry belongs to the layout")
}

/// Placement fallback: for up to `timeout`, move windows of launched entries
/// that mapped outside their workspace. Also covers the `secondary` entries
/// of a launched process that were not launched themselves (a browser's
/// other windows that its own session restore reopens, or an app's that it
/// reopened by itself). Returns the window found for each entry, as (entry
/// index, address).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SeenClient {
    pub address: String,
    #[serde(default)]
    pub pid: i32,
    #[serde(default)]
    pub initial_class: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AssignedIdentity {
    pub entry: usize,
    pub address: String,
    #[serde(default)]
    pub pid: i32,
}

struct FixupOutcome {
    resolved: Vec<(usize, String)>,
    unresolved: Vec<usize>,
    failed_entries: Vec<(usize, String)>,
    seen_clients: Vec<SeenClient>,
}

/// Bounded, instance-scoped transaction persisted when `encore restore`
/// finishes before every launched window has mapped. `encore watch` reads it on
/// `openwindow` events to place and re-arrange affected workspaces once late
/// arrivals map, without relaunching duplicates or overwriting manual user
/// changes.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PendingRestore {
    #[serde(default)]
    pub transaction_id: String,
    #[serde(default)]
    pub created_at: u64,
    pub instance: String,
    pub expires_at: u64,
    pub layout: Layout,
    pub unresolved: Vec<usize>,
    #[serde(default)]
    pub resolved_entries: Vec<usize>,
    #[serde(default)]
    pub reconciled_workspaces: Vec<String>,
    pub assigned: Vec<(usize, String)>,
    #[serde(default)]
    pub assigned_identities: Vec<AssignedIdentity>,
    pub seen_addresses: Vec<String>,
    #[serde(default)]
    pub seen_clients: Vec<SeenClient>,
    pub arrange: bool,
    pub arrange_on_screen: bool,
}

const PENDING_RESTORE_FILE: &str = "pending-restore.json";
const LAST_TRANSACTION_FILE: &str = "last-restore-transaction.json";

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn generate_transaction_id() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("tx-{ms}-{}", std::process::id())
}

fn pending_restore_path_in(dir: &std::path::Path) -> PathBuf {
    dir.join(PENDING_RESTORE_FILE)
}

fn last_transaction_path_in(dir: &std::path::Path) -> PathBuf {
    dir.join(LAST_TRANSACTION_FILE)
}

fn write_json_atomic_0600<T: serde::Serialize>(path: &std::path::Path, val: &T) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    let tmp = path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(format!("{name}.tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec(val)?;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn has_pending_restore() -> bool {
    pending_restore_path_in(&crate::store::state_dir()).exists()
}

pub fn clear_pending_restore() {
    let _ = fs::remove_file(pending_restore_path_in(&crate::store::state_dir()));
}

fn save_transaction_status(st: &RestoreTransactionStatus) -> Result<()> {
    write_json_atomic_0600(&last_transaction_path_in(&crate::store::state_dir()), st)
}

fn save_transaction_status_in(dir: &std::path::Path, st: &RestoreTransactionStatus) -> Result<()> {
    write_json_atomic_0600(&last_transaction_path_in(dir), st)
}

fn load_transaction_status_in(dir: &std::path::Path) -> Option<RestoreTransactionStatus> {
    let text = fs::read_to_string(last_transaction_path_in(dir)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Read the most recent late-arrival transaction status for `instance` (or any
/// instance when `instance` is `None`). If an active pending transaction has
/// already expired past its TTL, reflects `ExpiredUnmapped` (or
/// `PartiallyReconciled`) without mutating state.
pub fn last_transaction_status(instance: Option<&str>) -> Option<RestoreTransactionStatus> {
    last_transaction_status_in(&crate::store::state_dir(), instance, unix_now_secs())
}

pub fn last_transaction_status_in(
    dir: &std::path::Path,
    instance: Option<&str>,
    now_secs: u64,
) -> Option<RestoreTransactionStatus> {
    let mut st = load_transaction_status_in(dir)?;
    if let Some(inst) = instance.filter(|i| !i.is_empty()) {
        if st.instance != inst {
            return None;
        }
    }
    if st.status == TransactionDisposition::Pending && now_secs >= st.expires_at {
        st.status = if st.resolved_entries.is_empty() {
            TransactionDisposition::ExpiredUnmapped
        } else {
            TransactionDisposition::PartiallyReconciled
        };
        st.reason = Some("ttl_expired".into());
    }
    Some(st)
}

fn tx_status_from_pending(
    tx: &PendingRestore,
    status: TransactionDisposition,
    reason: Option<String>,
    now_secs: u64,
) -> RestoreTransactionStatus {
    RestoreTransactionStatus {
        schema: OUTCOME_SCHEMA,
        transaction_id: if tx.transaction_id.is_empty() {
            format!("tx-{}", tx.expires_at)
        } else {
            tx.transaction_id.clone()
        },
        instance: tx.instance.clone(),
        layout: tx.layout.name.clone(),
        status,
        reason,
        created_at: if tx.created_at > 0 {
            tx.created_at
        } else {
            now_secs
        },
        updated_at: now_secs,
        expires_at: tx.expires_at,
        resolved_entries: tx.resolved_entries.clone(),
        unresolved_entries: tx.unresolved.clone(),
        reconciled_workspaces: tx.reconciled_workspaces.clone(),
    }
}

/// Mark any active pending-restore transaction as superseded before starting a
/// new restore, then remove `pending-restore.json`.
fn supersede_pending_restore_if_any() {
    let dir = crate::store::state_dir();
    if let Some(tx) = load_pending_restore_in(&dir) {
        let now = unix_now_secs();
        let st = tx_status_from_pending(
            &tx,
            TransactionDisposition::Cancelled,
            Some("superseded_by_new_restore".into()),
            now,
        );
        let _ = save_transaction_status_in(&dir, &st);
    }
    clear_pending_restore();
}

fn save_pending_restore(tx: &PendingRestore) -> Result<()> {
    save_pending_restore_in(&crate::store::state_dir(), tx)
}

fn save_pending_restore_in(dir: &std::path::Path, tx: &PendingRestore) -> Result<()> {
    write_json_atomic_0600(&pending_restore_path_in(dir), tx)
}

fn load_pending_restore_in(dir: &std::path::Path) -> Option<PendingRestore> {
    let text = fs::read_to_string(pending_restore_path_in(dir)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Whether `tx` is still active for `instance` at `now_secs`.
pub fn pending_restore_active(
    tx: &PendingRestore,
    now_secs: u64,
    instance: Option<&str>,
) -> bool {
    !tx.unresolved.is_empty()
        && now_secs < tx.expires_at
        && instance.is_some_and(|i| !i.is_empty() && i == tx.instance)
}

/// Whether a workspace affected by a late-arriving window is still safe and
/// ready to re-arrange:
/// 1. No remaining unresolved entries belong to this workspace.
/// 2. Every previously assigned non-floating sibling on this workspace is still
///    mapped on this workspace (so we do not override manual user closures or
///    moves made after restore returned).
fn workspace_ready_for_reconcile(
    tx: &PendingRestore,
    ws_id: i32,
    ws_name: &str,
    prev_assigned: &[(usize, String)],
    live: &[Client],
) -> bool {
    let still_waiting = tx.unresolved.iter().any(|&idx| {
        tx.layout
            .windows
            .get(idx)
            .is_some_and(|w| !w.floating && !w.disabled && same_workspace(w, ws_id, ws_name))
    });
    if still_waiting {
        return false;
    }
    for (idx, addr) in prev_assigned {
        let Some(w) = tx.layout.windows.get(*idx) else {
            continue;
        };
        if w.floating || w.disabled || !same_workspace(w, ws_id, ws_name) {
            continue;
        }
        let expected_pid = tx
            .assigned_identities
            .iter()
            .find(|a| a.entry == *idx && a.address == *addr)
            .map(|a| a.pid)
            .unwrap_or(0);
        let still_there = live.iter().any(|c| {
            c.address == *addr
                && c.mapped
                && !c.floating
                && on_workspace(ws_id, ws_name, c)
                && (expected_pid <= 0 || c.pid <= 0 || c.pid == expected_pid)
        });
        if !still_there {
            return false;
        }
    }
    true
}

/// Inspect the persisted late-arrival transaction (if any) against live
/// Hyprland windows. Moves any newly mapped pending windows to their saved
/// workspace/state and re-arranges only the affected workspace(s) once their
/// expected tiled set has arrived.
///
/// Clears the transaction file once all entries resolve, or once it expires or
/// belongs to another Hyprland session.
pub fn reconcile_pending_restore() -> Option<(String, Report)> {
    if !has_pending_restore() {
        return None;
    }
    let dir = crate::store::state_dir();
    let mut tx = match load_pending_restore_in(&dir) {
        Some(tx) => tx,
        None => {
            clear_pending_restore();
            return None;
        }
    };
    let instance = crate::guard::hyprland_instance();
    let now_secs = unix_now_secs();
    if !pending_restore_active(&tx, now_secs, instance.as_deref()) {
        let (status, reason) = if instance
            .as_deref()
            .is_none_or(|i| i.is_empty() || i != tx.instance)
        {
            (TransactionDisposition::Cancelled, "instance_changed")
        } else if now_secs >= tx.expires_at {
            if tx.resolved_entries.is_empty() {
                (TransactionDisposition::ExpiredUnmapped, "ttl_expired")
            } else {
                (TransactionDisposition::PartiallyReconciled, "ttl_expired")
            }
        } else {
            (TransactionDisposition::Reconciled, "completed")
        };
        let st = tx_status_from_pending(&tx, status, Some(reason.into()), now_secs);
        let _ = save_transaction_status_in(&dir, &st);
        clear_pending_restore();
        return None;
    }
    let Ok(live) = hypr::clients() else {
        return None;
    };
    let live_monitors = hypr::monitors().unwrap_or_default();
    let connected: Option<Vec<String>> = (!live_monitors.is_empty())
        .then(|| live_monitors.iter().map(|m| m.name.clone()).collect());

    let mut seen: Vec<Client> = if !tx.seen_clients.is_empty() {
        tx.seen_clients
            .iter()
            .map(|s| Client {
                address: s.address.clone(),
                pid: s.pid,
                initial_class: s.initial_class.clone(),
                ..Default::default()
            })
            .collect()
    } else {
        tx.seen_addresses
            .iter()
            .map(|addr| Client {
                address: addr.clone(),
                ..Default::default()
            })
            .collect()
    };
    for (entry, addr) in &tx.assigned {
        if !seen.iter().any(|c| &c.address == addr) {
            let pid = tx
                .assigned_identities
                .iter()
                .find(|a| a.entry == *entry && &a.address == addr)
                .map(|a| a.pid)
                .unwrap_or(0);
            let initial_class = tx
                .layout
                .windows
                .get(*entry)
                .map(|w| w.initial_class.clone())
                .unwrap_or_default();
            seen.push(Client {
                address: addr.clone(),
                pid,
                initial_class,
                ..Default::default()
            });
        }
    }

    let mut pending: Vec<Pending> = Vec::new();
    for &entry in &tx.unresolved {
        let Some(w) = tx.layout.windows.get(entry) else {
            continue;
        };
        if let Ok(selector) = workspace_selector(w) {
            pending.push(Pending {
                entry,
                label: label(w),
                class: w.class.clone(),
                initial_class: w.initial_class.clone(),
                title: w.title.clone(),
                workspace_id: w.workspace_id,
                workspace_name: w.workspace_name.clone(),
                selector,
            });
        }
    }
    if pending.is_empty() {
        clear_pending_restore();
        return None;
    }

    let placements = correspond_with_options(&pending, &seen, &live, false);
    if placements.is_empty() {
        return None;
    }

    let prev_assigned = tx.assigned.clone();
    let mut report = Report::default();
    let mut newly_resolved: Vec<usize> = Vec::new();
    for p in placements {
        match p {
            Placement::InPlace {
                pending: i,
                address,
            } => {
                let entry = pending[i].entry;
                let w = &tx.layout.windows[entry];
                let live_client = live.iter().find(|c| c.address == address);
                let mut ok = true;
                if live_client.is_some_and(|c| {
                    needs_in_place_state_apply(w, c, &tx.layout.monitors, &live_monitors)
                }) {
                    let mut effects = effects_for(w, &tx.layout.monitors, connected.as_deref())
                        .unwrap_or_default();
                    clamp_floating_effects(&mut effects, w, &live_monitors);
                    let (size, pos, center) =
                        floating_apply_args(w, &effects, &tx.layout.monitors, &live_monitors);
                    if hypr::apply_window_state(
                        &address,
                        &pending[i].selector,
                        w.floating,
                        size,
                        pos,
                        center,
                        w.pinned,
                        w.fullscreen,
                    )
                    .is_ok()
                    {
                        report
                            .moved
                            .push((pending[i].label.clone(), pending[i].selector.clone()));
                    } else {
                        ok = false;
                    }
                }
                if ok {
                    let pid = live_client.map(|c| c.pid).unwrap_or(0);
                    let initial_class = live_client
                        .map(|c| c.initial_class.clone())
                        .unwrap_or_else(|| w.initial_class.clone());
                    tx.assigned.push((entry, address.clone()));
                    tx.assigned_identities.push(AssignedIdentity {
                        entry,
                        address: address.clone(),
                        pid,
                    });
                    tx.seen_addresses.push(address.clone());
                    tx.seen_clients.push(SeenClient {
                        address,
                        pid,
                        initial_class,
                    });
                    newly_resolved.push(entry);
                }
            }
            Placement::Move {
                pending: i,
                address,
                workspace,
            } => {
                let entry = pending[i].entry;
                let w = &tx.layout.windows[entry];
                let live_client = live.iter().find(|c| c.address == address);
                let mut effects =
                    effects_for(w, &tx.layout.monitors, connected.as_deref()).unwrap_or_default();
                clamp_floating_effects(&mut effects, w, &live_monitors);
                let (size, pos, center) =
                    floating_apply_args(w, &effects, &tx.layout.monitors, &live_monitors);
                if hypr::apply_window_state(
                    &address,
                    &workspace,
                    w.floating,
                    size,
                    pos,
                    center,
                    w.pinned,
                    w.fullscreen,
                )
                .is_ok()
                {
                    let pid = live_client.map(|c| c.pid).unwrap_or(0);
                    let initial_class = live_client
                        .map(|c| c.initial_class.clone())
                        .unwrap_or_else(|| w.initial_class.clone());
                    tx.assigned.push((entry, address.clone()));
                    tx.assigned_identities.push(AssignedIdentity {
                        entry,
                        address: address.clone(),
                        pid,
                    });
                    tx.seen_addresses.push(address.clone());
                    tx.seen_clients.push(SeenClient {
                        address,
                        pid,
                        initial_class,
                    });
                    report.moved.push((pending[i].label.clone(), workspace));
                    newly_resolved.push(entry);
                }
            }
        }
    }
    if newly_resolved.is_empty() {
        return None;
    }

    tx.unresolved.retain(|idx| !newly_resolved.contains(idx));
    for &idx in &newly_resolved {
        if !tx.resolved_entries.contains(&idx) {
            tx.resolved_entries.push(idx);
        }
    }

    let mut skipped_by_closed_peer_guard = false;
    if tx.arrange {
        let fresh_live = hypr::clients().unwrap_or(live);
        let mut affected_entries: Vec<&WindowEntry> = Vec::new();
        for &idx in &newly_resolved {
            let Some(w) = tx.layout.windows.get(idx) else {
                continue;
            };
            if w.floating || w.disabled {
                continue;
            }
            if workspace_ready_for_reconcile(
                &tx,
                w.workspace_id,
                &w.workspace_name,
                &prev_assigned,
                &fresh_live,
            ) {
                affected_entries.push(w);
            } else {
                // Only flag closed-peer guard when no more unresolved entries
                // remain on this workspace (i.e., a previously assigned sibling
                // was closed or moved by the user).
                let still_waiting = tx.unresolved.iter().any(|&u| {
                    tx.layout.windows.get(u).is_some_and(|uw| {
                        !uw.floating && !uw.disabled && same_workspace(uw, w.workspace_id, &w.workspace_name)
                    })
                });
                if !still_waiting {
                    skipped_by_closed_peer_guard = true;
                }
            }
        }
        if !affected_entries.is_empty() {
            let mut noop = |_| {};
            arrange(
                &tx.layout,
                &affected_entries,
                &tx.assigned,
                tx.arrange_on_screen,
                &mut noop,
                &mut report,
            );
            restore_groups(&tx.layout, &tx.assigned, &mut noop, &mut report);
            for (ws, _) in &report.arranged {
                if !tx.reconciled_workspaces.contains(ws) {
                    tx.reconciled_workspaces.push(ws.clone());
                }
            }
        }
    }

    let layout_name = tx.layout.name.clone();
    let now_done = unix_now_secs();
    if tx.unresolved.is_empty() {
        let (status, reason) = if skipped_by_closed_peer_guard {
            (
                TransactionDisposition::Cancelled,
                Some("closed_peer_guard".into()),
            )
        } else {
            (TransactionDisposition::Reconciled, None)
        };
        let st = tx_status_from_pending(&tx, status, reason, now_done);
        let _ = save_transaction_status_in(&dir, &st);
        clear_pending_restore();
    } else {
        let st = tx_status_from_pending(&tx, TransactionDisposition::Pending, None, now_done);
        let _ = save_transaction_status_in(&dir, &st);
        let _ = save_pending_restore_in(&dir, &tx);
    }
    Some((layout_name, report))
}

#[allow(clippy::too_many_arguments)]
fn fix_placement(
    layout: &Layout,
    launched: &[&WindowEntry],
    skip_fixup: &HashSet<usize>,
    already_assigned: &[(usize, String)],
    before: Vec<Client>,
    live_monitors: &[hypr::Monitor],
    timeout: Duration,
    waiter: Option<&mut WindowWaiter>,
    on_progress: &mut impl FnMut(RestoreEvent),
    report: &mut Report,
) -> FixupOutcome {
    let launched_pids: HashSet<i32> = launched.iter().map(|w| w.pid).filter(|p| *p > 0).collect();
    let mut pending: Vec<Pending> = Vec::new();
    let expected = launched
        .iter()
        .copied()
        .chain(layout.windows.iter().filter(|w| {
            w.secondary
                && !w.disabled
                && launched_pids.contains(&w.pid)
                && !launched.iter().any(|l| std::ptr::eq(*l, *w))
        }));
    for w in expected {
        let entry = index_of(layout, w);
        if skip_fixup.contains(&entry) {
            continue;
        }
        // Entries whose selector fails were reported when launching.
        if let Ok(selector) = workspace_selector(w) {
            pending.push(Pending {
                entry,
                label: label(w),
                class: w.class.clone(),
                initial_class: w.initial_class.clone(),
                title: w.title.clone(),
                workspace_id: w.workspace_id,
                workspace_name: w.workspace_name.clone(),
                selector,
            });
        }
    }
    if pending.is_empty() {
        return FixupOutcome {
            resolved: Vec::new(),
            unresolved: Vec::new(),
            failed_entries: Vec::new(),
            seen_clients: before
                .into_iter()
                .map(|c| SeenClient {
                    address: c.address,
                    pid: c.pid,
                    initial_class: c.initial_class,
                })
                .collect(),
        };
    }
    on_progress(RestoreEvent::Fixup {
        pending: pending.len(),
    });
    let connected: Option<Vec<String>> = (!live_monitors.is_empty())
        .then(|| live_monitors.iter().map(|m| m.name.clone()).collect());

    // Last move error per pending entry. A failed move leaves the entry
    // pending: the window may have been a splash screen that closed before
    // the move, and the real one is still to come.
    let mut errors: Vec<Option<String>> = vec![None; pending.len()];
    let mut resolved = Vec::new();
    let mut seen = before;
    for (_, addr) in already_assigned {
        if !seen.iter().any(|c| c.address == *addr) {
            seen.push(Client {
                address: addr.clone(),
                ..Default::default()
            });
        }
    }
    let mut fallback_waiter = if waiter.is_none() {
        Some(WindowWaiter::new(FIXUP_POLL))
    } else {
        None
    };
    let mut waiter = waiter.or(fallback_waiter.as_mut());
    let start = Instant::now();
    let title_settle_until = start + Duration::from_secs(6).min(timeout / 2);
    let deadline = start + timeout;
    let mut first_pass = true;
    while !pending.is_empty() && Instant::now() < deadline {
        if !first_pass {
            let wake_limit = if Instant::now() < title_settle_until {
                deadline.min(title_settle_until)
            } else {
                deadline
            };
            if let Some(w) = waiter.as_deref_mut() {
                w.wait_until(wake_limit);
            } else {
                thread::sleep(FIXUP_POLL);
            }
        }
        first_pass = false;
        let Ok(now) = hypr::clients() else { continue };
        let defer = Instant::now() < title_settle_until;
        let placements = correspond_with_options(&pending, &seen, &now, defer);
        let mut done = vec![false; pending.len()];
        for p in placements {
            match p {
                Placement::InPlace {
                    pending: i,
                    address,
                } => {
                    let w = &layout.windows[pending[i].entry];
                    let live_client = now.iter().find(|c| c.address == address);
                    if live_client.is_some_and(|c| {
                        needs_in_place_state_apply(w, c, &layout.monitors, live_monitors)
                    }) {
                        let mut effects = effects_for(w, &layout.monitors, connected.as_deref())
                            .unwrap_or_default();
                        clamp_floating_effects(&mut effects, w, live_monitors);
                        let (size, pos, center) =
                            floating_apply_args(w, &effects, &layout.monitors, live_monitors);
                        match hypr::apply_window_state(
                            &address,
                            &pending[i].selector,
                            w.floating,
                            size,
                            pos,
                            center,
                            w.pinned,
                            w.fullscreen,
                        ) {
                            Ok(()) => {
                                done[i] = true;
                                resolved.push((pending[i].entry, address.clone()));
                                report
                                    .moved
                                    .push((pending[i].label.clone(), pending[i].selector.clone()));
                            }
                            Err(e) => {
                                errors[i] = Some(format!(
                                    "launched, but applying saved window geometry/state failed: {e:#}"
                                ));
                            }
                        }
                    } else {
                        done[i] = true;
                        resolved.push((pending[i].entry, address.clone()));
                    }
                    seen.push(live_client.cloned().unwrap_or_else(|| Client {
                        address,
                        initial_class: w.initial_class.clone(),
                        ..Default::default()
                    }));
                }
                Placement::Move {
                    pending: i,
                    address,
                    workspace,
                } => {
                    let w = &layout.windows[pending[i].entry];
                    let live_client = now.iter().find(|c| c.address == address);
                    let mut effects =
                        effects_for(w, &layout.monitors, connected.as_deref()).unwrap_or_default();
                    clamp_floating_effects(&mut effects, w, live_monitors);
                    let (size, pos, center) =
                        floating_apply_args(w, &effects, &layout.monitors, live_monitors);
                    match hypr::apply_window_state(
                        &address,
                        &workspace,
                        w.floating,
                        size,
                        pos,
                        center,
                        w.pinned,
                        w.fullscreen,
                    ) {
                        Ok(()) => {
                            done[i] = true;
                            resolved.push((pending[i].entry, address.clone()));
                            report.moved.push((pending[i].label.clone(), workspace));
                        }
                        Err(e) => {
                            errors[i] = Some(format!(
                                "launched, but moving it to workspace {workspace} failed: {e:#}"
                            ))
                        }
                    }
                    seen.push(live_client.cloned().unwrap_or_else(|| Client {
                        address,
                        initial_class: w.initial_class.clone(),
                        ..Default::default()
                    }));
                }
            }
        }
        let keep: Vec<bool> = done.iter().map(|d| !d).collect();
        let mut k = keep.iter();
        pending.retain(|_| *k.next().unwrap());
        let mut k = keep.iter();
        errors.retain(|_| *k.next().unwrap());
    }
    let mut unresolved = Vec::new();
    let mut failed_entries = Vec::new();
    for (p, e) in pending.iter().zip(errors) {
        if let Some(e) = e {
            failed_entries.push((p.entry, e.clone()));
            report.failed.push((p.label.clone(), e));
        } else {
            unresolved.push(p.entry);
            report.unmapped.push((
                p.label.clone(),
                format!(
                    "did not map within {}s (will reconcile if it maps within {}s)",
                    timeout.as_secs(),
                    PENDING_RESTORE_TTL.as_secs()
                ),
            ));
        }
    }
    let seen_clients = seen
        .into_iter()
        .map(|c| SeenClient {
            address: c.address,
            pid: c.pid,
            initial_class: c.initial_class,
        })
        .collect();
    FixupOutcome {
        resolved,
        unresolved,
        failed_entries,
        seen_clients,
    }
}

fn same_workspace(w: &WindowEntry, id: i32, name: &str) -> bool {
    workspace_matches(w.workspace_id, &w.workspace_name, id, name)
}

/// Rebuild the tiling of every workspace that got a tiled window, so that
/// the tiled windows match their saved geometry. Only acts on dwindle
/// workspaces that are not on screen; see [`crate::tiling`] for how.
fn arrange(
    layout: &Layout,
    launched: &[&WindowEntry],
    assigned: &[(usize, String)],
    on_screen: bool,
    on_progress: &mut impl FnMut(RestoreEvent),
    report: &mut Report,
) {
    let mut targets: Vec<(i32, String)> = Vec::new();
    for w in launched.iter().filter(|w| !w.floating) {
        let key = (w.workspace_id, w.workspace_name.clone());
        if !targets.contains(&key) {
            targets.push(key);
        }
    }
    if targets.is_empty() {
        return;
    }
    on_progress(RestoreEvent::Arranging {
        workspaces: targets.len(),
    });
    // Only settle before reading geometry if at least one target workspace has
    // 2+ saved tiled windows to rebuild.
    let needs_settle = targets.iter().any(|(id, name)| {
        layout
            .windows
            .iter()
            .filter(|w| same_workspace(w, *id, name) && !w.floating && !w.disabled)
            .count()
            >= 2
    });
    if needs_settle {
        thread::sleep(ARRANGE_SETTLE);
    }
    let cfg = match hypr::dwindle_config() {
        Ok(c) => c,
        Err(e) => {
            report.not_arranged.push((
                "tiling".into(),
                format!("reading the dwindle settings failed: {e:#}"),
            ));
            return;
        }
    };
    for (id, name) in targets {
        let ws = format!(
            "workspace {}",
            if id > 0 {
                id.to_string()
            } else {
                name.clone()
            }
        );
        match arrange_workspace(layout, id, &name, assigned, &cfg, on_screen) {
            Ok((done, off)) => {
                report.arranged.push((ws.clone(), done));
                for (label, why) in off {
                    report.not_arranged.push((format!("{ws}: {label}"), why));
                }
            }
            Err(why) => report.not_arranged.push((ws, why)),
        }
    }
}

/// Rebuild one workspace. Returns what was done and the windows that still
/// differ from their saved geometry, or why nothing was done.
fn arrange_workspace(
    layout: &Layout,
    id: i32,
    name: &str,
    assigned: &[(usize, String)],
    cfg: &tiling::DwindleConfig,
    on_screen: bool,
) -> Result<(String, Vec<(String, String)>), String> {
    let saved: Vec<usize> = (0..layout.windows.len())
        .filter(|&i| {
            let w = &layout.windows[i];
            same_workspace(w, id, name) && !w.floating && !w.disabled
        })
        .collect();
    let saved_layout = saved
        .iter()
        .find_map(|&i| layout.windows[i].tiled_layout.as_deref());
    let err = |e: anyhow::Error| format!("{e:#}");
    for attempt in 1..=ARRANGE_ATTEMPTS {
        let clients = hypr::clients().map_err(err)?;
        let workspaces = hypr::workspaces().map_err(err)?;
        let monitors = hypr::monitors().map_err(err)?;
        let Some(ws) = workspaces
            .iter()
            .find(|ws| workspace_matches(id, name, ws.id, &ws.name))
        else {
            return Err("the workspace is gone".into());
        };
        // Restore the workspace's saved layout mode (e.g. `scrolling`,
        // `master`, `dwindle`) when the live workspace uses a different one.
        let mut active_layout = ws.tiled_layout.as_str();
        if let Some(want_layout) = saved_layout {
            if !want_layout.is_empty() && !active_layout.is_empty() && active_layout != want_layout {
                let ws_sel = if id > 0 {
                    id.to_string()
                } else {
                    name.to_string()
                };
                if hypr::set_workspace_layout(&ws_sel, want_layout).is_ok() {
                    active_layout = want_layout;
                }
            }
        }
        // Handle `scrolling` and `master` layouts cleanly instead of failing.
        if active_layout == "scrolling" {
            let live: Vec<&Client> = clients
                .iter()
                .filter(|c| c.mapped && !c.floating && on_workspace(ws.id, &ws.name, c))
                .collect();
            let mon_max_w = monitors
                .iter()
                .find(|m| m.name == ws.monitor)
                .map(|m| monitor_box(m).w as i32)
                .unwrap_or(i32::MAX);
            let mut resized = 0usize;
            for &i in &saved {
                let Some((_, addr)) = assigned.iter().find(|(e, _)| *e == i) else {
                    continue;
                };
                let Some(c) = live.iter().find(|c| &c.address == addr) else {
                    continue;
                };
                let want_w = layout.windows[i].size[0].min(mon_max_w);
                if want_w > 0 && c.size[1] > 0 && (c.size[0] - want_w).abs() > 8 {
                    if hypr::resize_window(&c.address, want_w, c.size[1]).is_ok() {
                        resized += 1;
                    }
                }
            }
            let summary = if resized > 0 {
                format!(
                    "scrolling layout ({} window(s), {resized} column width(s) restored)",
                    live.len()
                )
            } else {
                format!("scrolling layout ({} window(s))", live.len())
            };
            return Ok((summary, Vec::new()));
        }
        if active_layout == "master" {
            let live: Vec<&Client> = clients
                .iter()
                .filter(|c| c.mapped && !c.floating && on_workspace(ws.id, &ws.name, c))
                .collect();
            let pairs: Vec<(usize, &Client)> = saved
                .iter()
                .filter_map(|&i| {
                    let (_, addr) = assigned.iter().find(|(e, _)| *e == i)?;
                    live.iter().find(|c| &c.address == addr).map(|c| (i, *c))
                })
                .collect();
            if pairs.len() >= 2 {
                // Saved master is the leftmost (largest area on ties) window.
                let saved_master = pairs
                    .iter()
                    .min_by_key(|(i, _)| {
                        let w = &layout.windows[*i];
                        (w.at[0], -(w.size[0] as i64 * w.size[1] as i64))
                    })
                    .map(|(_, c)| c.address.as_str());
                let live_master = live
                    .iter()
                    .min_by_key(|c| (c.at[0], -(c.size[0] as i64 * c.size[1] as i64)))
                    .map(|c| c.address.as_str());
                if let (Some(want_m), Some(cur_m)) = (saved_master, live_master) {
                    if want_m != cur_m {
                        let _ = hypr::swap_with_master(want_m);
                        return Ok((
                            format!("master layout ({} windows, master restored)", pairs.len()),
                            Vec::new(),
                        ));
                    }
                }
            }
            return Ok((
                format!("master layout ({} window(s) in place)", pairs.len()),
                Vec::new(),
            ));
        }
        if !active_layout.is_empty() && active_layout != "dwindle" {
            return Err(format!(
                "it uses the {active_layout} layout; only dwindle, master, and scrolling are handled"
            ));
        }
        if ws.hasfullscreen {
            return Err("it has a fullscreen window".into());
        }
        if monitors.iter().any(|m| {
            let special = &m.special_workspace;
            workspace_matches(ws.id, &ws.name, special.id, &special.name)
        }) {
            return Err(
                "it is a special workspace on screen; only regular workspaces are rebuilt there"
                    .into(),
            );
        }
        // On the focused monitor's active workspace an un-floated window
        // goes next to the window under the pointer; anywhere else next to
        // the oldest node of the tree.
        let shown = monitors.iter().find(|m| {
            let active = &m.active_workspace;
            m.focused && workspace_matches(ws.id, &ws.name, active.id, &active.name)
        });
        if shown.is_some() && !on_screen {
            return Err(
                "it is the workspace on screen and --no-arrange-on-screen was given".into(),
            );
        }
        let live: Vec<&Client> = clients
            .iter()
            .filter(|c| c.mapped && !c.floating && on_workspace(ws.id, &ws.name, c))
            .collect();
        if live.iter().any(|c| !c.grouped.is_empty()) {
            return Err("it has grouped windows".into());
        }
        // Saved entries with a live tiled window here, as (entry, client).
        let pairs: Vec<(usize, &Client)> = saved
            .iter()
            .filter_map(|&i| {
                let (_, addr) = assigned.iter().find(|(e, _)| *e == i)?;
                live.iter().find(|c| &c.address == addr).map(|c| (i, *c))
            })
            .collect();
        if live.len() > pairs.len() {
            return Err(format!(
                "it has {} tiled window(s) that are not in the layout",
                live.len() - pairs.len()
            ));
        }
        if pairs.len() < 2 {
            if saved.len() > pairs.len() {
                return Err(format!(
                    "only {} of {} tiled window(s) mapped so far; waiting for late arrival",
                    pairs.len(),
                    saved.len()
                ));
            }
            return Ok((
                format!("{} tiled window(s), nothing to arrange", pairs.len()),
                Vec::new(),
            ));
        }

        let saved_rects: Vec<Rect> = saved
            .iter()
            .map(|&i| Rect::from_hypr(layout.windows[i].at, layout.windows[i].size))
            .collect();
        let tree = tiling::infer_tree(&saved_rects, cfg)
            .ok_or("the saved windows do not tile the workspace")?;
        let pos = |k: usize| pairs.iter().position(|(e, _)| *e == saved[k]);
        let tree = tree
            .prune(&|k| pos(k).is_some())
            .ok_or("no saved window is here")?;
        let tree = tree.map_leaves(&|k| pos(k).unwrap());
        let live_rects: Vec<(usize, Rect)> = pairs
            .iter()
            .enumerate()
            .map(|(i, (_, c))| (i, Rect::from_hypr(c.at, c.size)))
            .collect();
        let rects: Vec<Rect> = live_rects.iter().map(|(_, r)| *r).collect();
        let work = tiling::work_area(&rects, cfg).ok_or("no windows")?;
        let want = tiling::layout_rects(&tree, work, cfg);
        let off_target = |now: &[(usize, Rect)]| -> Vec<(String, String)> {
            tiling::matches(now, &want, TILE_TOLERANCE)
                .into_iter()
                .filter(|(_, ok)| !ok)
                .map(|(i, _)| {
                    let got = now.iter().find(|(w, _)| *w == i).map(|(_, r)| *r);
                    let goal = want.iter().find(|(w, _)| *w == i).map(|(_, r)| *r).unwrap();
                    (
                        label(&layout.windows[pairs[i].0]),
                        format!("at {} instead of {}", fmt_rect(got), fmt_rect(Some(goal))),
                    )
                })
                .collect()
        };
        if off_target(&live_rects).is_empty() {
            return Ok((
                format!("{} tiled windows already in place", pairs.len()),
                Vec::new(),
            ));
        }

        let cursor = hypr::cursor_pos().ok();
        let pointer = cursor.map(|c| (c.0 as f64 + 0.5, c.1 as f64 + 0.5));
        let (place, monitor) = match (shown, pointer) {
            (Some(m), Some(pointer)) => {
                let monitor = monitor_box(m);
                (
                    tiling::Placement::Visible { pointer, monitor },
                    Some(monitor),
                )
            }
            (Some(_), None) => {
                return Err("it is on screen and the pointer position is unknown".into())
            }
            (None, _) => (tiling::Placement::FirstNode, None),
        };
        let plan = match tiling::plan_rebuild(&tree, work, cfg, place, pointer) {
            Ok(p) => p,
            Err(_) if attempt < ARRANGE_ATTEMPTS => {
                // Only a plan that needs the pointer can fail; it may move
                // somewhere that works.
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            Err(why) => return Err(format!("not rebuilt: {why}")),
        };
        let uses_pointer = shown.is_some()
            || plan.ops.iter().any(|o| {
                matches!(
                    o,
                    tiling::Op::Insert {
                        near_pointer: true,
                        ..
                    }
                )
            });
        let addrs: Vec<String> = pairs.iter().map(|(_, c)| c.address.clone()).collect();
        match hypr::run_tiling(
            &addrs,
            &plan.ops,
            if uses_pointer { cursor } else { None },
            monitor,
        ) {
            Ok(()) => {}
            Err(e) if format!("{e:#}").contains("pointer moved") && attempt < ARRANGE_ATTEMPTS => {
                continue
            }
            Err(e) => return Err(format!("rebuilding failed: {e:#}")),
        }
        let after = hypr::clients().map_err(err)?;
        let now: Vec<(usize, Rect)> = addrs
            .iter()
            .enumerate()
            .filter_map(|(i, a)| {
                after
                    .iter()
                    .find(|c| &c.address == a)
                    .map(|c| (i, Rect::from_hypr(c.at, c.size)))
            })
            .collect();
        let off = off_target(&now);
        let done = format!(
            "{} tiled windows rebuilt with {} operations{}, {} of them in place",
            pairs.len(),
            plan.ops.len(),
            if shown.is_some() {
                " on screen"
            } else if uses_pointer {
                " (using the pointer)"
            } else {
                ""
            },
            pairs.len() - off.len()
        );
        return Ok((done, off));
    }
    Err("the pointer kept moving".into())
}

/// Rebuild a single workspace's `dwindle` split tree and ratios from a
/// previously captured set of `(window_address, Rect)` pairs (used by
/// `encore watch` when a workspace returns to `dwindle` after visiting
/// `scrolling`, `master`, `monocle`, or floating workspace mode).
///
/// Windows opened while the workspace was in another layout are temporarily
/// floated while the saved tree is reconstructed, then unfloated so they append
/// cleanly onto the restored tree.
///
/// Returns `Ok(Some(summary))` when the tree was rebuilt, or `Ok(None)` when
/// already in place or nothing needed rebuilding.
pub fn restore_dwindle_tree(
    ws_id: i32,
    ws_name: &str,
    saved_entries: &[(String, Rect)],
) -> Result<Option<String>> {
    if saved_entries.len() < 2 {
        return Ok(None);
    }
    let cfg = hypr::dwindle_config()?;
    let workspaces = hypr::workspaces()?;
    let Some(ws) = workspaces
        .iter()
        .find(|ws| workspace_matches(ws_id, ws_name, ws.id, &ws.name))
    else {
        return Ok(None);
    };
    let active_layout = ws.tiled_layout.trim();
    if !active_layout.is_empty() && !active_layout.eq_ignore_ascii_case("dwindle") {
        return Ok(None);
    }
    if ws.hasfullscreen {
        return Ok(None);
    }
    let monitors = hypr::monitors()?;
    if monitors.iter().any(|m| {
        let special = &m.special_workspace;
        workspace_matches(ws.id, &ws.name, special.id, &special.name)
    }) {
        return Ok(None);
    }

    let clients = hypr::clients()?;
    let live_tiled: Vec<&Client> = clients
        .iter()
        .filter(|c| c.mapped && !c.hidden && !c.floating && on_workspace(ws.id, &ws.name, c))
        .collect();
    if live_tiled.len() < 2 || live_tiled.iter().any(|c| !c.grouped.is_empty()) {
        return Ok(None);
    }

    // Partition live tiled windows into those present in the saved dwindle tree
    // and any new windows opened while away in another layout mode.
    let mut known: Vec<(usize, &Client)> = Vec::new();
    let mut extras: Vec<String> = Vec::new();
    for c in &live_tiled {
        if let Some(idx) = saved_entries.iter().position(|(a, _)| a == &c.address) {
            known.push((idx, *c));
        } else {
            extras.push(c.address.clone());
        }
    }
    if known.len() < 2 {
        return Ok(None);
    }

    let saved_rects: Vec<Rect> = saved_entries.iter().map(|(_, r)| *r).collect();
    let Some(tree) = tiling::infer_tree(&saved_rects, &cfg) else {
        return Ok(None);
    };
    let pos = |k: usize| known.iter().position(|(idx, _)| *idx == k);
    let Some(tree) = tree.prune(&|k| pos(k).is_some()) else {
        return Ok(None);
    };
    let tree = tree.map_leaves(&|k| pos(k).unwrap());

    // If no extras exist and live rectangles already match the saved tree,
    // skip without touching any windows.
    if extras.is_empty() {
        let live_rects: Vec<(usize, Rect)> = known
            .iter()
            .enumerate()
            .map(|(i, (_, c))| (i, Rect::from_hypr(c.at, c.size)))
            .collect();
        let rects: Vec<Rect> = live_rects.iter().map(|(_, r)| *r).collect();
        if let Some(work) = tiling::work_area(&rects, &cfg) {
            let want = tiling::layout_rects(&tree, work, &cfg);
            if tiling::matches(&live_rects, &want, TILE_TOLERANCE)
                .iter()
                .all(|(_, ok)| *ok)
            {
                return Ok(None);
            }
        }
    }

    // Temporarily park newly opened windows so the saved tree rebuilds into
    // exact proportions, then unfloat them so they append cleanly.
    let mut parked_extras: Vec<String> = Vec::new();
    for addr in &extras {
        if hypr::set_window_floating(addr, true).is_ok() {
            parked_extras.push(addr.clone());
        }
    }

    let rebuild_res = (|| -> Result<String> {
        let clients_now = hypr::clients()?;
        let live_known: Vec<(usize, Rect)> = known
            .iter()
            .enumerate()
            .filter_map(|(i, (_, orig))| {
                clients_now
                    .iter()
                    .find(|c| c.address == orig.address)
                    .map(|c| (i, Rect::from_hypr(c.at, c.size)))
            })
            .collect();
        if live_known.len() != known.len() {
            anyhow::bail!("window closed during dwindle rebuild");
        }
        let rects: Vec<Rect> = live_known.iter().map(|(_, r)| *r).collect();
        let work = tiling::work_area(&rects, &cfg)
            .ok_or_else(|| anyhow::anyhow!("could not compute workspace work area"))?;

        let shown = monitors.iter().find(|m| {
            let active = &m.active_workspace;
            m.focused && workspace_matches(ws.id, &ws.name, active.id, &active.name)
        });
        let cursor = hypr::cursor_pos().ok();
        let pointer = cursor.map(|c| (c.0 as f64 + 0.5, c.1 as f64 + 0.5));
        let (place, monitor) = match (shown, pointer) {
            (Some(m), Some(pointer)) => {
                let monitor = monitor_box(m);
                (
                    tiling::Placement::Visible { pointer, monitor },
                    Some(monitor),
                )
            }
            (Some(_), None) => anyhow::bail!("pointer position unknown on visible workspace"),
            (None, _) => (tiling::Placement::FirstNode, None),
        };
        let plan = tiling::plan_rebuild(&tree, work, &cfg, place, pointer)
            .map_err(|why| anyhow::anyhow!("dwindle plan failed: {why}"))?;
        let uses_pointer = shown.is_some()
            || plan.ops.iter().any(|o| {
                matches!(
                    o,
                    tiling::Op::Insert {
                        near_pointer: true,
                        ..
                    }
                )
            });
        let addrs: Vec<String> = known.iter().map(|(_, c)| c.address.clone()).collect();
        hypr::run_tiling(
            &addrs,
            &plan.ops,
            if uses_pointer { cursor } else { None },
            monitor,
        )?;
        Ok(if parked_extras.is_empty() {
            format!("{} tiled windows rebuilt", known.len())
        } else {
            format!(
                "{} tiled windows rebuilt (+ {} new appended)",
                known.len(),
                parked_extras.len()
            )
        })
    })();

    for addr in &parked_extras {
        let _ = hypr::set_window_floating(addr, false);
    }

    match rebuild_res {
        Ok(summary) => Ok(Some(summary)),
        Err(e) => Err(e),
    }
}

/// A monitor's area in layout coordinates.
fn monitor_box(m: &hypr::Monitor) -> Rect {
    let scale = if m.scale > 0.0 { m.scale as f64 } else { 1.0 };
    let (w, h) = (m.width as f64 / scale, m.height as f64 / scale);
    let (w, h) = if m.transform % 2 == 1 { (h, w) } else { (w, h) };
    Rect::new(m.x as f64, m.y as f64, w, h)
}

fn fmt_rect(r: Option<Rect>) -> String {
    match r {
        Some(r) => format!("{:.0},{:.0} {:.0}x{:.0}", r.x, r.y, r.w, r.h),
        None => "nowhere".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hypr::WorkspaceRef;
    use crate::model::Launch;

    #[test]
    fn workspace_matching_handles_mixed_ids_symmetrically() {
        for (left, right, name, expected) in [
            (3, 0, "3", true),
            (-98, 0, "special:chat", true),
            (-98, -97, "special:chat", true),
            (-1337, -1338, "chat", true),
            (3, 4, "chat", false),
            (0, 0, "", false),
            (0, 3, "", false),
        ] {
            for (a, b) in [(left, right), (right, left)] {
                let w = entry("foot", "", a, name);
                let c = client("0x1", "foot", "", b, name);
                assert_eq!(on_workspace(a, name, &c), expected, "{a}, {b}, {name}");
                assert_eq!(same_workspace(&w, b, name), expected, "{a}, {b}, {name}");
            }
        }
    }

    #[test]
    fn active_workspace_selector_preserves_special_names() {
        for (id, name, expected) in [
            (Some(0), Some("special"), Some("special")),
            (Some(0), Some("special:special"), Some("special:special")),
            (Some(-98), Some("scratch"), Some("special:scratch")),
            (Some(-1337), Some("special"), Some("name:special")),
            (Some(5), None, Some("5")),
            (Some(-98), None, None),
            (Some(0), Some(""), None),
            (None, Some("special"), None),
        ] {
            assert_eq!(active_workspace_selector(id, name).as_deref(), expected);
        }
    }

    #[test]
    fn idless_special_workspaces_restore_and_match_by_name() {
        let w = entry("foot", "", 0, "special:scratchpad");
        let other = client("0x1", "foot", "", 0, "special:minimized");
        assert_eq!(workspace_selector(&w).unwrap(), "special:scratchpad");
        assert!(is_special(&w));
        assert!(!on_workspace(0, &w.workspace_name, &other));
        assert!(!same_workspace(&w, 0, &other.workspace.name));
        assert!(same_workspace(&w, -98, "special:scratchpad"));
        assert_eq!(workspace_selector(&entry("foot", "", 0, "chat")).unwrap(), "name:chat");
    }

    fn entry(class: &str, title: &str, ws: i32, ws_name: &str) -> WindowEntry {
        WindowEntry {
            class: class.into(),
            initial_class: class.into(),
            title: title.into(),
            workspace_id: ws,
            workspace_name: ws_name.into(),
            monitor: "DP-1".into(),
            floating: false,
            pinned: false,
            fullscreen: 0,
            at: [0, 0],
            size: [100, 100],
            pid: 1,
            launch: Launch {
                argv: vec![class.to_lowercase()],
                ..Default::default()
            },
            secondary: false,
            disabled: false,
            tiled_layout: None,
            group: None,
            group_index: None,
        }
    }

    fn client(addr: &str, class: &str, title: &str, ws: i32, ws_name: &str) -> Client {
        Client {
            address: addr.into(),
            mapped: true,
            class: class.into(),
            initial_class: class.into(),
            title: title.into(),
            workspace: WorkspaceRef {
                id: ws,
                name: ws_name.into(),
            },
            ..Default::default()
        }
    }

    fn mon(name: &str, x: i32, y: i32) -> MonitorInfo {
        MonitorInfo {
            id: 0,
            name: name.into(),
            width: 1920,
            height: 1080,
            x,
            y,
            scale: 1.0,
            transform: 0,
            active_workspace_id: None,
            active_workspace_name: None,
            focused: false,
        }
    }

    #[test]
    fn correspond_does_not_steal_exact_title() {
        let pending = vec![
            Pending {
                entry: 0,
                label: "Docs".into(),
                class: "firefox".into(),
                initial_class: "firefox".into(),
                title: "Docs".into(),
                workspace_id: 2,
                workspace_name: "2".into(),
                selector: "2".into(),
            },
            Pending {
                entry: 1,
                label: "Mail".into(),
                class: "firefox".into(),
                initial_class: "firefox".into(),
                title: "Mail".into(),
                workspace_id: 3,
                workspace_name: "3".into(),
                selector: "3".into(),
            },
        ];
        // Fresh window 0 has a changed title ("NewTab"); fresh window 1 matches
        // "Docs" exactly. "NewTab" must not steal pending[0] ("Docs").
        let now = vec![
            client("0x1", "firefox", "NewTab", 1, "1"),
            client("0x2", "firefox", "Docs", 1, "1"),
        ];
        let got = correspond(&pending, &[], &now);
        assert!(got.contains(&Placement::Move {
            pending: 0,
            address: "0x2".into(),
            workspace: "2".into(),
        }));
        assert!(got.contains(&Placement::Move {
            pending: 1,
            address: "0x1".into(),
            workspace: "3".into(),
        }));
    }

    fn rules(w: &WindowEntry) -> String {
        rules_for(w, &[mon("DP-1", 0, 0)], None).unwrap()
    }

    #[test]
    fn web_apps_launch_after_everything_else() {
        let mut app = entry("chrome-x.com__-Default", "X", 2, "2");
        app.launch.browser = Some(BrowserWindow::WebApp {
            url: "https://x.com/".into(),
            url_source: crate::browser::UrlSource::Process,
            profile: None,
        });
        let mut normal = entry("chromium", "tab", 3, "3");
        normal.launch.browser = Some(BrowserWindow::Normal);
        let term = entry("kitty", "t", 4, "4");
        let mut order = [&app, &normal, &term];
        order.sort_by_key(|w| launches_late(w));
        let classes: Vec<&str> = order.iter().map(|w| w.class.as_str()).collect();
        assert_eq!(classes, ["chromium", "kitty", "chrome-x.com__-Default"]);
    }

    // ---- hand-off ----------------------------------------------------------

    fn browser_entry(class: &str, pid: i32, app: Option<&str>) -> WindowEntry {
        let mut w = entry(class, "", 2, "2");
        w.pid = pid;
        w.launch.argv = vec!["/usr/lib/chromium/chromium".into()];
        w.launch.browser = Some(match app {
            Some(url) => BrowserWindow::WebApp {
                url: url.into(),
                url_source: crate::browser::UrlSource::Process,
                profile: None,
            },
            None => BrowserWindow::Normal,
        });
        w
    }

    #[test]
    fn handoff_follows_the_first_launched_window_of_the_process() {
        let normal = browser_entry("chromium", 7, None);
        let x = browser_entry("chrome-x.com__-Default", 7, Some("https://x.com/"));
        let maps = browser_entry(
            "chrome-maps.google.com__-Default",
            7,
            Some("https://maps.google.com/"),
        );
        let other = browser_entry("chromium", 8, None);
        let term = entry("kitty", "", 1, "1");
        let mut unknown = entry("foo", "", 1, "1");
        unknown.pid = 0;
        let mut unknown2 = unknown.clone();
        unknown2.class = "bar".into();
        let order = [&normal, &term, &other, &unknown, &x, &unknown2, &maps];
        let all = [true; 7];
        let leaders: Vec<Option<usize>> = (0..order.len())
            .map(|k| handoff_leader(&order, &all, k))
            .collect();
        assert_eq!(
            leaders,
            vec![None, None, None, None, Some(0), None, Some(0)]
        );
        // The normal window failed to launch: the first web app starts the
        // browser and the second one waits for it.
        let mut launched = all;
        launched[0] = false;
        assert_eq!(handoff_leader(&order, &launched, 4), None);
        assert_eq!(handoff_leader(&order, &launched, 6), Some(4));
    }

    fn nautilus(pid: i32, ws: i32, secondary: bool, cmd: bool) -> WindowEntry {
        let mut w = entry("org.gnome.Nautilus", "", ws, &ws.to_string());
        w.pid = pid;
        w.launch.argv = vec!["nautilus".into(), "--new-window".into()];
        w.secondary = secondary;
        if cmd {
            w.launch.new_window = Some(crate::model::NewWindow {
                argv: vec!["nautilus".into(), "--new-window".into()],
            });
        }
        w
    }

    #[test]
    fn secondary_windows_launch_with_a_new_window_command_or_an_override() {
        let first = nautilus(5, 1, false, false);
        let known = nautilus(5, 2, true, true);
        let unknown = nautilus(5, 3, true, false);
        assert_eq!(skip_reason(&first), None);
        assert_eq!(skip_reason(&known), None);
        assert_eq!(
            skip_reason(&unknown),
            Some("shares a process with an earlier window")
        );
        let mut custom = unknown.clone();
        custom.launch.command = Some("nautilus -w /tmp".into());
        assert_eq!(skip_reason(&custom), None);
        let mut off = known.clone();
        off.disabled = true;
        assert_eq!(skip_reason(&off), Some("disabled"));
        // Restore and the watcher agree on what comes back.
        for w in [&first, &known, &unknown, &custom, &off] {
            assert_eq!(skip_reason(w).is_none(), crate::watch::launchable(w));
        }
    }

    /// One window of every kind, with the method it should get.
    fn method_cases() -> Vec<(&'static str, WindowEntry, Method)> {
        use crate::desktop::{DesktopKind, DesktopLaunch};
        use crate::model::{ForegroundProcess, TerminalHint};
        use crate::terminal::TerminalKind;
        let steam = DesktopLaunch {
            kind: DesktopKind::SteamGame,
            id: None,
            file: None,
            argv: vec!["steam".into(), "steam://rungameid/570".into()],
            cwd: None,
            terminal: false,
            relaunch: true,
        };
        let term = |relaunch_foreground: bool, foreground: bool| {
            let mut w = entry("Alacritty", "", 1, "1");
            w.launch.argv = vec!["alacritty".into()];
            w.launch.terminal = Some(TerminalHint {
                kind: TerminalKind::Alacritty,
                shell_cwd: Some("/home/u".into()),
                shell: Some("bash".into()),
                foreground: foreground.then(|| ForegroundProcess {
                    name: "nvim".into(),
                    argv: vec!["nvim".into()],
                    cwd: None,
                }),
                relaunch_foreground,
                multiplexer: None,
            });
            w
        };
        let with = |mut w: WindowEntry, f: &dyn Fn(&mut WindowEntry)| {
            f(&mut w);
            w
        };
        let normal = browser_entry("chromium", 7, None);
        let unknown = nautilus(5, 3, true, false);
        vec![
            ("plain", entry("kitty", "", 1, "1"), Method::Replay),
            (
                "nested agent desktop",
                with(entry("aquamarine", "", 0, "special:agent"), &|w| {
                    w.launch.argv = vec![
                        "Hyprland".into(),
                        "-c".into(),
                        "/usr/share/omarchy/default/computer/omarchy_computer/desktop.lua"
                            .into(),
                    ];
                }),
                Method::AgentDesktop,
            ),
            (
                "no argv",
                with(entry("foo", "", 1, "1"), &|w| w.launch.argv.clear()),
                Method::NoCommand,
            ),
            (
                "disabled wins over everything",
                with(normal.clone(), &|w| {
                    w.disabled = true;
                    w.launch.command = Some("x".into());
                }),
                Method::Disabled,
            ),
            (
                "override",
                with(entry("kitty", "", 1, "1"), &|w| {
                    w.launch.command = Some("foot".into())
                }),
                Method::Override,
            ),
            (
                "override on a window with no argv",
                with(entry("foo", "", 1, "1"), &|w| {
                    w.launch.argv.clear();
                    w.launch.command = Some("foo".into());
                }),
                Method::Override,
            ),
            (
                "override wins over the desktop entry",
                with(entry("steam_app_570", "", 1, "1"), &|w| {
                    w.launch.desktop = Some(steam.clone());
                    w.launch.command = Some("gamescope -- steam".into());
                }),
                Method::Override,
            ),
            (
                "desktop entry",
                with(entry("steam_app_570", "", 1, "1"), &|w| {
                    w.launch.desktop = Some(steam.clone())
                }),
                Method::DesktopEntry,
            ),
            (
                "desktop entry recorded for the UI only",
                with(entry("steam_app_570", "", 1, "1"), &|w| {
                    let mut d = steam.clone();
                    d.relaunch = false;
                    w.launch.desktop = Some(d);
                }),
                Method::Replay,
            ),
            (
                "desktop entry with no command",
                with(entry("steam_app_570", "", 1, "1"), &|w| {
                    let mut d = steam.clone();
                    d.argv.clear();
                    w.launch.desktop = Some(d);
                }),
                Method::Replay,
            ),
            (
                "first window of an app",
                nautilus(5, 1, false, false),
                Method::Replay,
            ),
            (
                "new-window command",
                nautilus(5, 2, true, true),
                Method::NewWindow,
            ),
            (
                "later window, no command",
                unknown.clone(),
                Method::SharedProcess,
            ),
            (
                "later window with an override",
                with(unknown, &|w| {
                    w.launch.command = Some("nautilus -w /tmp".into())
                }),
                Method::Override,
            ),
            ("browser", normal.clone(), Method::Browser),
            (
                "second browser window",
                with(normal, &|w| w.secondary = true),
                Method::BrowserSession,
            ),
            (
                "web app",
                browser_entry("chrome-x.com__-Default", 7, Some("https://x.com/")),
                Method::WebApp,
            ),
            (
                "terminal",
                term(false, true),
                Method::Terminal { foreground: false },
            ),
            (
                "terminal rerunning its program",
                term(true, true),
                Method::Terminal { foreground: true },
            ),
            (
                "terminal allowed to rerun, nothing was running",
                term(true, false),
                Method::Terminal { foreground: false },
            ),
        ]
    }

    #[test]
    fn wrap_launch_command_scopes_omarchy_apps() {
        assert_eq!(
            wrap_launch_command("exec Telegram", false, None),
            "exec Telegram"
        );
        assert_eq!(
            wrap_launch_command(
                "cd /home/u && exec foot",
                true,
                Some(ScopeLaunch::OmarchyApp("omarchy-launch-app"))
            ),
            "omarchy-launch-app -p OOMPolicy=continue -- env -u NOTIFY_SOCKET -u INVOCATION_ID sh -c 'cd /home/u && exec foot'"
        );
        assert_eq!(
            wrap_launch_command(
                "exec Telegram",
                false,
                Some(ScopeLaunch::OmarchyApp("omarchy-launch-app"))
            ),
            "omarchy-launch-app -- env -u NOTIFY_SOCKET -u INVOCATION_ID sh -c 'exec Telegram'"
        );
        assert_eq!(
            wrap_launch_command(
                "systemd-run --user --scope --slice=app-graphical.slice --quiet -- foot",
                true,
                Some(ScopeLaunch::SystemdRun("systemd-run"))
            ),
            "systemd-run --user --scope --slice=app-graphical.slice --quiet -- foot"
        );
        assert_eq!(
            wrap_launch_command(
                "cd /home/u && exec foot",
                true,
                Some(ScopeLaunch::SystemdRun("systemd-run"))
            ),
            "systemd-run --user --scope --slice=app-graphical.slice --quiet --collect --same-dir -p OOMPolicy=continue -- env -u NOTIFY_SOCKET -u INVOCATION_ID sh -c 'cd /home/u && exec foot'"
        );
        assert_eq!(
            wrap_launch_command(
                "omarchy-launch-app -- foot",
                true,
                Some(ScopeLaunch::OmarchyApp("omarchy-launch-app"))
            ),
            "omarchy-launch-app -- foot"
        );
    }

    #[test]
    fn method_names_how_each_window_comes_back() {
        for (what, w, want) in method_cases() {
            assert_eq!(method(&w), want, "{what}");
        }
    }

    #[test]
    fn method_agrees_with_what_restore_and_the_watcher_do() {
        for (what, w, m) in method_cases() {
            // The rule restore skipped by before `method` existed.
            let skip = if w.disabled {
                Some("disabled")
            } else if crate::capture::is_agent_desktop_window(&w) {
                Some("nested agent desktop")
            } else if !crate::new_window::relaunched(&w) {
                Some("shares a process with an earlier window")
            } else if w.shell_command().is_none() {
                Some("no launch command recorded")
            } else {
                None
            };
            assert_eq!(skip_reason(&w), skip, "{what}");
            assert_eq!(m.launched(), skip.is_none(), "{what}");
            assert_eq!(m.launched(), crate::watch::launchable(&w), "{what}");
            if m.launched() {
                assert!(w.shell_command().is_some(), "{what}");
            }
            assert!(!m.describe().is_empty());
        }
    }

    #[test]
    fn method_matches_the_command_that_runs() {
        for (what, w, m) in method_cases() {
            let cmd = w.shell_command().unwrap_or_default();
            match m {
                Method::Override => assert_eq!(Some(&cmd), w.launch.command.as_ref(), "{what}"),
                Method::DesktopEntry => assert_eq!(cmd, "steam steam://rungameid/570", "{what}"),
                Method::NewWindow => assert!(cmd.ends_with("nautilus --new-window"), "{what}"),
                Method::Terminal { foreground } => {
                    assert_eq!(cmd.contains("nvim"), foreground, "{what}")
                }
                Method::WebApp => assert!(cmd.contains("--app="), "{what}"),
                Method::Browser => assert!(!cmd.contains("--app"), "{what}"),
                _ => {}
            }
        }
    }

    #[test]
    fn secondary_windows_follow_the_first_window_of_their_process() {
        // Sorted by position, a second window may come before the first.
        let second = nautilus(5, 1, true, true);
        let first = nautilus(5, 2, false, false);
        let third = nautilus(5, 3, true, true);
        let other = entry("kitty", "", 4, "4");
        let mut order = vec![&second, &first, &other, &third];
        order.sort_by_key(|w| launches_late(w));
        assert!(std::ptr::eq(order[0], &first) && std::ptr::eq(order[1], &other));
        assert!(std::ptr::eq(order[2], &second) && std::ptr::eq(order[3], &third));
        let all = [true; 4];
        let leaders: Vec<Option<usize>> = (0..order.len())
            .map(|k| handoff_leader(&order, &all, k))
            .collect();
        assert_eq!(leaders, vec![None, None, Some(0), Some(0)]);
        // The first window was not launched (disabled, `--missing` found it
        // running, or it failed): the second goes to whatever runs.
        let mut launched = all;
        launched[0] = false;
        assert_eq!(handoff_leader(&order, &launched, 2), None);
    }

    #[test]
    fn a_running_program_means_a_handed_off_launch() {
        let mut w = entry("org.gnome.Nautilus", "", 4, "4");
        w.launch.argv = vec!["/usr/bin/nautilus".into(), "--gapplication-service".into()];
        let live = ["/usr/lib/chromium/chromium", "/usr/bin/nautilus"];
        assert!(program_running(&w, live));
        assert!(!program_running(&w, ["/usr/bin/bash"]));
        assert!(program_running(&w, ["/usr/bin/nautilus (deleted)"]));
        // A bare recorded name is compared by file name.
        w.launch.argv = vec!["nautilus".into()];
        assert!(program_running(&w, live));
        // Not with an override, for a terminal, or with nothing recorded.
        w.launch.command = Some("nautilus -w".into());
        assert!(!program_running(&w, live));
        w.launch.command = None;
        w.launch.argv.clear();
        assert!(!program_running(&w, live));
        let mut t = entry("Alacritty", "", 1, "1");
        t.launch.argv = vec!["alacritty".into()];
        t.launch.terminal = Some(crate::model::TerminalHint {
            kind: crate::terminal::TerminalKind::Alacritty,
            shell_cwd: None,
            shell: None,
            foreground: None,
            relaunch_foreground: false,
            multiplexer: None,
        });
        assert!(!program_running(&t, ["/usr/bin/alacritty"]));
    }

    #[test]
    fn new_window_by_class_then_executable() {
        let mut known: HashSet<String> = ["0x1".to_string()].into();
        let mut a = client("0x1", "chromium", "", 3, "3");
        a.pid = 10;
        let mut b = client("0x2", "chromium-browser", "", 3, "3");
        b.pid = 11;
        let mut c = client("0x3", "kitty", "", 3, "3");
        c.pid = 12;
        let now = [a, b, c];
        let exe_of = |pid: i32| match pid {
            10 | 11 => Some("/usr/lib/chromium/chromium".to_string()),
            12 => Some("/usr/bin/kitty (deleted)".to_string()),
            _ => None,
        };
        let by_class = Expect {
            class: "chromium",
            initial_class: "chromium",
            exe: None,
        };
        // 0x1 is not new; nothing else has the class.
        assert_eq!(find_new_window(&by_class, &known, &now, &exe_of), None);
        let by_exe = Expect {
            exe: Some("/usr/lib/chromium/chromium"),
            ..by_class
        };
        assert_eq!(
            find_new_window(&by_exe, &known, &now, &exe_of).as_deref(),
            Some("0x2")
        );
        // A bare argv[0] matches the file name of the executable.
        let kitty = Expect {
            class: "other",
            initial_class: "",
            exe: Some("kitty"),
        };
        assert_eq!(
            find_new_window(&kitty, &known, &now, &exe_of).as_deref(),
            Some("0x3")
        );
        known.insert("0x2".into());
        assert_eq!(find_new_window(&by_exe, &known, &now, &exe_of), None);
        // Unmapped windows and windows without a class yet do not count.
        let mut d = client("0x4", "chromium", "", 3, "3");
        d.mapped = false;
        let e = client("0x5", "", "", 3, "3");
        assert_eq!(find_new_window(&by_class, &known, &[d, e], &exe_of), None);
    }

    #[test]
    fn expect_uses_executable_only_for_the_process_leader() {
        let w = browser_entry("chromium", 7, None);
        assert_eq!(Expect::of(&w, true).exe, Some("/usr/lib/chromium/chromium"));
        assert_eq!(Expect::of(&w, false).exe, None);
        let mut custom = w.clone();
        custom.launch.command = Some("my-browser".into());
        assert_eq!(Expect::of(&custom, true).exe, None);
    }

    // ---- rules_for -------------------------------------------------------

    #[test]
    fn rules_tiled() {
        let w = entry("kitty", "t", 3, "3");
        assert_eq!(rules(&w), "workspace 3 silent; monitor DP-1 silent");
    }

    #[test]
    fn rules_no_monitor_recorded() {
        let mut w = entry("kitty", "t", 3, "3");
        w.monitor.clear();
        assert_eq!(rules(&w), "workspace 3 silent");
    }

    #[test]
    fn rules_floating_monitor_at_origin() {
        let mut w = entry("pavucontrol", "", 2, "2");
        w.floating = true;
        w.at = [100, 200];
        w.size = [640, 480];
        assert_eq!(
            rules(&w),
            "workspace 2 silent; monitor DP-1 silent; float; size 640 480; move 100 200"
        );
    }

    #[test]
    fn rules_floating_is_monitor_local() {
        let mut w = entry("pavucontrol", "", 2, "2");
        w.monitor = "HDMI-A-1".into();
        w.floating = true;
        w.at = [2660, 250];
        w.size = [640, 480];
        let saved = [mon("DP-1", 0, 0), mon("HDMI-A-1", 2560, 200)];
        let connected = vec!["DP-1".to_string(), "HDMI-A-1".to_string()];
        assert_eq!(
            rules_for(&w, &saved, Some(&connected)).unwrap(),
            "workspace 2 silent; monitor HDMI-A-1 silent; float; size 640 480; move 100 50"
        );
    }

    #[test]
    fn rules_negative_monitor_offset() {
        let mut w = entry("x", "", 1, "1");
        w.monitor = "DP-2".into();
        w.floating = true;
        w.at = [-1900, 10];
        let saved = [mon("DP-2", -1920, 0)];
        assert_eq!(
            rules_for(&w, &saved, None).unwrap(),
            "workspace 1 silent; monitor DP-2 silent; float; size 100 100; move 20 10"
        );
    }

    #[test]
    fn rules_monitor_disconnected() {
        let mut w = entry("pavucontrol", "", 2, "2");
        w.monitor = "HDMI-A-1".into();
        w.floating = true;
        w.at = [2660, 250];
        let saved = [mon("DP-1", 0, 0), mon("HDMI-A-1", 2560, 200)];
        let connected = vec!["DP-1".to_string()];
        assert_eq!(
            rules_for(&w, &saved, Some(&connected)).unwrap(),
            "workspace 2 silent; float; size 100 100; center"
        );
        // Tiled windows just lose the monitor rule.
        w.floating = false;
        assert_eq!(
            rules_for(&w, &saved, Some(&connected)).unwrap(),
            "workspace 2 silent"
        );
    }

    #[test]
    fn rules_floating_monitor_not_in_layout() {
        let mut w = entry("x", "", 2, "2");
        w.monitor = "DP-9".into();
        w.floating = true;
        assert_eq!(
            rules_for(&w, &[mon("DP-1", 0, 0)], None).unwrap(),
            "workspace 2 silent; monitor DP-9 silent; float; size 100 100; center"
        );
    }

    #[test]
    fn rules_pinned() {
        let mut w = entry("mpv", "", 1, "1");
        w.floating = true;
        w.pinned = true;
        assert_eq!(
            rules(&w),
            "workspace 1 silent; monitor DP-1 silent; float; size 100 100; move 0 0; pin"
        );
    }

    #[test]
    fn rules_fullscreen_states() {
        let mut w = entry("mpv", "", 1, "1");
        let base = "workspace 1 silent; monitor DP-1 silent";
        w.fullscreen = 0;
        assert_eq!(rules(&w), base);
        w.fullscreen = 1;
        assert_eq!(rules(&w), format!("{base}; maximize"));
        w.fullscreen = 2;
        assert_eq!(rules(&w), format!("{base}; fullscreen"));
        w.fullscreen = 3;
        assert_eq!(rules(&w), format!("{base}; fullscreen"));
        w.fullscreen = -1;
        assert_eq!(rules(&w), base);
    }

    #[test]
    fn rules_special_workspace() {
        let w = entry("kitty", "", -98, "special:magic");
        assert_eq!(
            rules(&w),
            "workspace special:magic silent; monitor DP-1 silent"
        );
        let w = entry("kitty", "", -99, "special:special");
        assert_eq!(
            rules(&w),
            "workspace special:special silent; monitor DP-1 silent"
        );
        let w = entry("kitty", "", -99, "");
        assert_eq!(rules(&w), "workspace special silent; monitor DP-1 silent");
    }

    #[test]
    fn rules_named_workspace() {
        let w = entry("kitty", "", -1337, "chat");
        assert_eq!(rules(&w), "workspace name:chat silent; monitor DP-1 silent");
        let w = entry("kitty", "", -1338, "my notes");
        assert_eq!(
            rules(&w),
            "workspace name:my notes silent; monitor DP-1 silent"
        );
        // A name that merely starts with "special" is still a named workspace;
        // without the `name:` prefix Hyprland would read it as special.
        let w = entry("kitty", "", -1339, "specialist");
        assert_eq!(
            rules(&w),
            "workspace name:specialist silent; monitor DP-1 silent"
        );
    }

    #[test]
    fn rules_unrepresentable() {
        assert!(rules_for(&entry("k", "", -1337, "a;b"), &[], None).is_err());
        assert!(rules_for(&entry("k", "", -1337, "a]b"), &[], None).is_err());
        assert!(rules_for(&entry("k", "", -1337, ""), &[], None).is_err());
    }

    // ---- temporary hand-off rule -----------------------------------------

    fn handoff(w: &WindowEntry) -> (String, Vec<&'static str>) {
        let effects = effects_for(w, &[mon("DP-1", 0, 0)], None).unwrap();
        let (fields, left_out) = handoff_rule_fields(&effects);
        let pattern = handoff_rule_pattern(w).unwrap();
        (
            hypr::window_rule_lua(
                &handoff_rule_name(3, &fields),
                "initial_class",
                &pattern,
                &fields,
            ),
            left_out,
        )
    }

    #[test]
    fn handoff_rule_tiled() {
        let w = entry("chrome-x.com__-Default", "X", 2, "2");
        let (lua, left_out) = handoff(&w);
        assert_eq!(
            lua,
            r#"hl.window_rule({ name = "encore-handoff-3-workspace", enabled = true, match = { initial_class = "^chrome\\-x\\.com__\\-Default$" }, workspace = "2 silent" })"#
        );
        assert_eq!(left_out, ["monitor"]);
    }

    #[test]
    fn handoff_rule_floating_carries_the_exec_rules() {
        let mut w = entry("pavucontrol", "", 2, "2");
        w.floating = true;
        w.at = [100, 200];
        w.size = [640, 480];
        w.fullscreen = 1;
        let (lua, left_out) = handoff(&w);
        assert_eq!(
            rules(&w),
            "workspace 2 silent; monitor DP-1 silent; float; size 640 480; move 100 200; maximize"
        );
        assert_eq!(
            lua,
            r#"hl.window_rule({ name = "encore-handoff-3-workspace-float-size-move-maximize", enabled = true, match = { initial_class = "^pavucontrol$" }, workspace = "2 silent", float = true, size = "640 480", move = "100 200", maximize = true })"#
        );
        assert_eq!(left_out, ["monitor"]);

        w.monitor = "gone".into();
        w.pinned = true;
        w.fullscreen = 2;
        let (lua, left_out) = handoff(&w);
        assert!(lua.starts_with(
            r#"hl.window_rule({ name = "encore-handoff-3-workspace-float-size-center-fullscreen","#
        ));
        assert!(
            lua.ends_with(r#"float = true, size = "640 480", center = true, fullscreen = true })"#)
        );
        assert_eq!(left_out, ["monitor", "pin"]);
    }

    #[test]
    fn handoff_rule_special_and_named_workspaces() {
        let (lua, _) = handoff(&entry("kitty", "", -98, "special:magic"));
        assert!(lua.contains(r#"workspace = "special:magic silent""#));
        let (lua, _) = handoff(&entry("kitty", "", -1338, "my notes"));
        assert!(lua.contains(r#"workspace = "name:my notes silent""#));
    }

    #[test]
    fn handoff_rule_matches_the_initial_class() {
        let mut w = entry("renamed", "", 1, "1");
        w.initial_class = "app.one".into();
        assert_eq!(handoff_rule_pattern(&w).as_deref(), Some(r"^app\.one$"));
        w.initial_class.clear();
        assert_eq!(handoff_rule_pattern(&w).as_deref(), Some("^renamed$"));
        w.class.clear();
        assert_eq!(handoff_rule_pattern(&w), None);
    }

    #[test]
    fn handoff_rule_names_are_bounded() {
        // Every combination of the saved state that changes the rule's
        // fields gives one of nine names per slot.
        let mut names = HashSet::new();
        for floating in [false, true] {
            for monitor in ["DP-1", "gone", ""] {
                for pinned in [false, true] {
                    for fullscreen in [0, 1, 2, 3] {
                        for ws in [(2, "2"), (-98, "special:magic"), (-1337, "chat")] {
                            let mut w = entry("x", "", ws.0, ws.1);
                            w.floating = floating;
                            w.monitor = monitor.into();
                            w.pinned = pinned;
                            w.fullscreen = fullscreen;
                            let effects = effects_for(&w, &[mon("DP-1", 0, 0)], None).unwrap();
                            let (fields, _) = handoff_rule_fields(&effects);
                            names.insert(handoff_rule_name(0, &fields));
                        }
                    }
                }
            }
        }
        assert_eq!(names.len(), 9, "{names:?}");
    }

    #[test]
    fn handoff_rule_preview_names_what_is_left_out() {
        let mut w = entry("mpv", "", 1, "1");
        w.floating = true;
        w.pinned = true;
        let effects = effects_for(&w, &[mon("DP-1", 0, 0)], None).unwrap();
        let p = handoff_rule_preview(&w, &effects);
        assert!(p.starts_with("until its window appears (at most 30 s): hl.window_rule({ name = \"encore-handoff-0-workspace-float-size-move\""));
        assert!(p.ends_with(" (not carried: monitor, pin)"));
        let mut nameless = w.clone();
        nameless.class.clear();
        nameless.initial_class.clear();
        assert!(handoff_rule_preview(&nameless, &effects).contains("no class recorded"));
    }

    // ---- match_present ---------------------------------------------------

    fn present(entries: &[WindowEntry], live: &[Client]) -> Vec<Option<usize>> {
        let refs: Vec<&WindowEntry> = entries.iter().collect();
        match_present(&refs, live)
    }

    #[test]
    fn missing_nothing_running() {
        let e = [entry("kitty", "a", 1, "1")];
        assert_eq!(present(&e, &[]), vec![None]);
    }

    #[test]
    fn missing_counts_as_multiset() {
        let e = [
            entry("kitty", "a", 1, "1"),
            entry("kitty", "b", 2, "2"),
            entry("kitty", "c", 3, "3"),
        ];
        let live = [
            client("0x1", "kitty", "zzz", 7, "7"),
            client("0x2", "kitty", "yyy", 8, "8"),
        ];
        let r = present(&e, &live);
        assert_eq!(r.iter().filter(|m| m.is_some()).count(), 2);
        assert_eq!(r, vec![Some(0), Some(1), None]);
    }

    #[test]
    fn missing_more_live_than_saved() {
        let e = [entry("kitty", "a", 1, "1")];
        let live = [
            client("0x1", "kitty", "x", 1, "1"),
            client("0x2", "kitty", "y", 1, "1"),
        ];
        assert_eq!(present(&e, &live), vec![Some(0)]);
    }

    #[test]
    fn missing_prefers_title_then_workspace() {
        let e = [
            entry("Alacritty", "htop", 1, "1"),
            entry("Alacritty", "carlos@host:~", 1, "1"),
            entry("Alacritty", "vim", 3, "3"),
        ];
        // One live terminal with the second entry's title, one on ws 3.
        let live = [
            client("0x1", "Alacritty", "something", 3, "3"),
            client("0x2", "Alacritty", "carlos@host:~", 4, "4"),
        ];
        // Title match pairs entry 1 with 0x2; workspace match pairs entry 2
        // with 0x1; entry 0 is the one launched.
        assert_eq!(present(&e, &live), vec![None, Some(1), Some(0)]);
    }

    #[test]
    fn missing_title_does_not_block_class_match() {
        let e = [entry("Alacritty", "old title", 1, "1")];
        let live = [client("0x1", "Alacritty", "new title", 5, "5")];
        assert_eq!(present(&e, &live), vec![Some(0)]);
    }

    #[test]
    fn missing_classes_are_separate() {
        let e = [entry("kitty", "", 1, "1"), entry("firefox", "", 1, "1")];
        let live = [client("0x1", "firefox", "", 1, "1")];
        assert_eq!(present(&e, &live), vec![None, Some(0)]);
    }

    #[test]
    fn missing_matches_initial_class() {
        let mut e = entry("renamed", "", 1, "1");
        e.initial_class = "app".into();
        let mut c = client("0x1", "other", "", 1, "1");
        c.initial_class = "app".into();
        assert_eq!(present(&[e], &[c]), vec![Some(0)]);
    }

    #[test]
    fn missing_ignores_unmapped() {
        let e = [entry("kitty", "", 1, "1")];
        let mut c = client("0x1", "kitty", "", 1, "1");
        c.mapped = false;
        assert_eq!(present(&e, &[c]), vec![None]);
    }

    #[test]
    fn missing_special_workspace_by_name() {
        let e = [
            entry("kitty", "", -97, "special:term"),
            entry("kitty", "", -98, "special:magic"),
        ];
        let live = [client("0x1", "kitty", "", -98, "special:magic")];
        assert_eq!(present(&e, &live), vec![None, Some(0)]);
    }

    // ---- correspond ------------------------------------------------------

    fn pend(class: &str, title: &str, ws: i32, ws_name: &str) -> Pending {
        let e = entry(class, title, ws, ws_name);
        Pending {
            entry: 0,
            label: label(&e),
            class: e.class.clone(),
            initial_class: e.initial_class.clone(),
            title: e.title.clone(),
            workspace_id: ws,
            workspace_name: ws_name.into(),
            selector: workspace_selector(&e).unwrap(),
        }
    }

    #[test]
    fn fixup_rules_applied() {
        let p = [pend("kitty", "", 3, "3")];
        let now = [client("0xa", "kitty", "", 3, "3")];
        assert_eq!(
            correspond(&p, &[], &now),
            vec![Placement::InPlace {
                pending: 0,
                address: "0xa".into()
            }]
        );
    }

    #[test]
    fn fixup_stray_is_moved() {
        let p = [pend("chrome-x.com__-Default", "", 2, "2")];
        let before = [client("0x1", "chromium", "", 3, "3")];
        let now = [
            client("0x1", "chromium", "", 3, "3"),
            client("0xb", "chrome-x.com__-Default", "", 1, "1"),
        ];
        assert_eq!(
            correspond(&p, &before, &now),
            vec![Placement::Move {
                pending: 0,
                address: "0xb".into(),
                workspace: "2".into()
            }]
        );
    }

    #[test]
    fn fixup_ignores_old_and_unrelated_windows() {
        let p = [pend("kitty", "", 3, "3")];
        let before = [client("0x1", "kitty", "", 1, "1")];
        let now = [
            client("0x1", "kitty", "", 1, "1"),
            client("0x2", "firefox", "", 1, "1"),
        ];
        assert!(correspond(&p, &before, &now).is_empty());
    }

    #[test]
    fn fixup_waits_for_class() {
        let p = [pend("kitty", "", 3, "3")];
        let now = [client("0x2", "", "", 1, "1")];
        assert!(correspond(&p, &[], &now).is_empty());
    }

    #[test]
    fn fixup_placed_window_claims_its_entry_first() {
        // Two terminals; one landed right on ws 4, the other on ws 1.
        // Even though the stray comes first in the list, it must take the ws 2
        // entry and leave the ws 4 entry to the placed window.
        let p = [pend("foot", "", 4, "4"), pend("foot", "", 2, "2")];
        let now = [
            client("0xs", "foot", "", 1, "1"),
            client("0xp", "foot", "", 4, "4"),
        ];
        let r = correspond(&p, &[], &now);
        assert_eq!(
            r,
            vec![
                Placement::InPlace {
                    pending: 0,
                    address: "0xp".into()
                },
                Placement::Move {
                    pending: 1,
                    address: "0xs".into(),
                    workspace: "2".into()
                },
            ]
        );
    }

    #[test]
    fn fixup_prefers_title() {
        let p = [
            pend("chromium", "Mail", 2, "2"),
            pend("chromium", "Docs", 5, "5"),
        ];
        let now = [client("0xd", "chromium", "Docs", 1, "1")];
        assert_eq!(
            correspond(&p, &[], &now),
            vec![Placement::Move {
                pending: 1,
                address: "0xd".into(),
                workspace: "5".into()
            }]
        );
    }

    #[test]
    fn fixup_more_windows_than_pending() {
        let p = [pend("kitty", "", 3, "3")];
        let now = [
            client("0x1", "kitty", "", 1, "1"),
            client("0x2", "kitty", "", 1, "1"),
        ];
        let r = correspond(&p, &[], &now);
        assert_eq!(r.len(), 1);
        assert_eq!(
            r[0],
            Placement::Move {
                pending: 0,
                address: "0x1".into(),
                workspace: "3".into()
            }
        );
    }

    #[test]
    fn fixup_special_and_named_targets() {
        let p = [
            pend("kitty", "", -98, "special:magic"),
            pend("slack", "", -1337, "chat"),
        ];
        let now = [
            client("0x1", "slack", "", 1, "1"),
            client("0x2", "kitty", "", -98, "special:magic"),
        ];
        assert_eq!(
            correspond(&p, &[], &now),
            vec![
                Placement::InPlace {
                    pending: 0,
                    address: "0x2".into()
                },
                Placement::Move {
                    pending: 1,
                    address: "0x1".into(),
                    workspace: "name:chat".into()
                },
            ]
        );
    }

    #[test]
    fn fixup_unmapped_ignored() {
        let p = [pend("kitty", "", 3, "3")];
        let mut c = client("0x1", "kitty", "", 1, "1");
        c.mapped = false;
        assert!(correspond(&p, &[], &[c]).is_empty());
    }

    #[test]
    fn switch_preview_only_lists_windows_restore_will_launch() {
        let mut target = crate::store::testutil::layout(
            "work",
            &["code", "code", "editor", "empty", "shared", "disabled"],
        );
        target.windows[1].secondary = true;
        target.windows[1].title = "project".into();
        target.windows[2].secondary = true;
        target.windows[2].launch.command = Some("editor --new".into());
        target.windows[3].launch.argv.clear();
        target.windows[4].secondary = true;
        target.windows[5].disabled = true;
        let cfg = crate::config::Config::default();
        crate::new_window::assign(&mut target.windows, &cfg);
        let live = [client("0x1", "code", "code window", 1, "1")];
        let preview = preview_switch(&target, &live, &cfg);
        assert_eq!(preview.keep, ["code (code window)"]);
        assert_eq!(preview.launch, ["code (project)", "editor (editor window)"]);
    }

    #[test]
    fn switch_preview_does_not_double_count_a_running_browser() {
        let mut target = crate::store::testutil::layout("work", &["chromium", "chromium"]);
        for w in &mut target.windows {
            w.pid = 7;
            w.launch.browser = Some(BrowserWindow::Normal);
        }
        target.windows[1].secondary = true;
        target.windows[1].title = "Mail".into();
        let live = [client("0x1", "chromium", "Mail", 1, "1")];
        let preview = preview_switch(&target, &live, &crate::config::Config::default());
        assert_eq!(preview.keep, ["chromium (Mail)"]);
        assert!(preview.launch.is_empty(), "{:?}", preview.launch);
    }

    #[test]
    fn switch_plan_keeps_shared_closes_unrelated_and_spares_ignored() {
        let target = Layout {
            schema: crate::model::SCHEMA,
            name: "work".into(),
            saved_at: chrono::Utc::now(),
            monitors: Vec::new(),
            windows: vec![
                WindowEntry {
                    class: "foot".into(),
                    initial_class: "foot".into(),
                    workspace_id: 2,
                    workspace_name: "2".into(),
                    ..Default::default()
                },
                WindowEntry {
                    class: "firefox".into(),
                    initial_class: "firefox".into(),
                    workspace_id: 3,
                    workspace_name: "3".into(),
                    ..Default::default()
                },
            ],
            on_enter: None,
            on_leave: None,
        };
        let live = vec![
            client("0x1", "foot", "", 1, "1"),       // shared, wrong ws -> reposition
            client("0x2", "spotify", "", 4, "4"),    // unrelated -> close
            client("0x3", "encore-ui", "", 1, "1"),  // ignored -> spare!
            client("0x4", "firefox", "", 3, "3"),    // shared, right ws -> keep as-is
        ];
        let cfg = crate::config::Config::default();
        let (close, reposition) = plan_switch_actions(&target, &live, &cfg);
        assert_eq!(close, vec![1], "only spotify should be closed");
        assert_eq!(
            reposition,
            vec![(0, 0)],
            "foot on ws 1 should be moved to ws 2; firefox already in place"
        );
    }

    #[test]
    fn correspond_defers_ambiguous_transient_chrome_titles() {
        let p = [
            pend("google-chrome", "Docs - Google Chrome", 3, "3"),
            pend("google-chrome", "Mail - Google Chrome", 11, "11"),
        ];
        // While tabs are still loading ("New Tab - Google Chrome"), defer
        // falling back to arbitrary order so we don't swap WS 3 and WS 11.
        let loading = [client("0xa", "google-chrome", "New Tab - Google Chrome", 1, "1")];
        assert!(correspond_with_options(&p, &[], &loading, true).is_empty());

        // Once the real title loads, exact title match places it on WS 11.
        let loaded = [client("0xa", "google-chrome", "Mail - Google Chrome", 1, "1")];
        assert_eq!(
            correspond_with_options(&p, &[], &loaded, true),
            vec![Placement::Move {
                pending: 1,
                address: "0xa".into(),
                workspace: "11".into(),
            }]
        );

        // After the settle window expires (defer=false), unmatched titles still place.
        assert_eq!(
            correspond_with_options(&p, &[], &loading, false),
            vec![Placement::Move {
                pending: 0,
                address: "0xa".into(),
                workspace: "3".into(),
            }]
        );
    }

    #[test]
    fn correspond_exact_title_beats_wrong_window_on_target_workspace() {
        // Primary Chrome window (Docs) belonged on WS 4, secondary (Mail)
        // belonged on WS 5. Mail mapped first and consumed `exec [workspace 4 silent]`,
        // while Docs mapped onto active WS 1.
        let p = [
            pend("google-chrome", "Docs - Google Chrome", 4, "4"),
            pend("google-chrome", "Mail - Google Chrome", 5, "5"),
        ];
        // While Mail on WS 4 still has a transient title, don't let it steal WS 4.
        let loading = [client("0x1", "google-chrome", "Google Chrome", 4, "4")];
        assert!(correspond_with_options(&p, &[], &loading, true).is_empty());

        // Once the settle window expires (`defer = false`), fallback still resolves it.
        assert_eq!(
            correspond_with_options(&p, &[], &loading, false),
            vec![Placement::InPlace {
                pending: 0,
                address: "0x1".into(),
            }]
        );

        // Once both titles load, Mail moves 4->5 and Docs moves 1->4.
        let loaded = [
            client("0x1", "google-chrome", "Mail - Google Chrome", 4, "4"),
            client("0x2", "google-chrome", "Docs - Google Chrome", 1, "1"),
        ];
        assert_eq!(
            correspond_with_options(&p, &[], &loaded, true),
            vec![
                Placement::Move {
                    pending: 1,
                    address: "0x1".into(),
                    workspace: "5".into(),
                },
                Placement::Move {
                    pending: 0,
                    address: "0x2".into(),
                    workspace: "4".into(),
                },
            ]
        );

        // If one in-place window was transiently deferred while a sibling resolved
        // in the same pass, the subsequent fallback pass still records it InPlace
        // rather than issuing a redundant Move to its current workspace.
        let mixed = [
            client("0x1", "google-chrome", "Google Chrome", 4, "4"),
            client("0x2", "google-chrome", "Custom Title - Google Chrome", 5, "5"),
        ];
        assert_eq!(
            correspond_with_options(&p, &[], &mixed, true),
            vec![
                Placement::InPlace {
                    pending: 1,
                    address: "0x2".into(),
                },
                Placement::InPlace {
                    pending: 0,
                    address: "0x1".into(),
                },
            ]
        );
    }

    #[test]
    fn correspond_does_not_defer_settled_in_place_terminals() {
        let p = [
            pend("foot", "nvim a.rs", 1, "1"),
            pend("foot", "cargo test", 2, "2"),
        ];
        let fresh = [
            client("0x1", "foot", "~", 1, "1"),
            client("0x2", "foot", "~", 2, "2"),
        ];
        assert_eq!(
            correspond_with_options(&p, &[], &fresh, true),
            vec![
                Placement::InPlace {
                    pending: 0,
                    address: "0x1".into(),
                },
                Placement::InPlace {
                    pending: 1,
                    address: "0x2".into(),
                },
            ]
        );
    }

    #[test]
    fn leader_has_secondary_checks_active_sibling_same_pid() {
        let mut leader = entry("google-chrome", "Docs", 1, "1");
        leader.pid = 42;
        let mut sibling = entry("google-chrome", "Mail", 2, "2");
        sibling.pid = 42;
        sibling.secondary = true;
        let mut disabled_sibling = entry("google-chrome", "Notes", 3, "3");
        disabled_sibling.pid = 42;
        disabled_sibling.secondary = true;
        disabled_sibling.disabled = true;
        let mut other_pid_leader = entry("firefox", "Web", 4, "4");
        other_pid_leader.pid = 99;
        let mut zero_pid = entry("foot", "~", 5, "5");
        zero_pid.pid = 0;

        let layout = Layout {
            schema: crate::model::SCHEMA,
            name: "test".into(),
            saved_at: chrono::Utc::now(),
            monitors: vec![],
            windows: vec![
                leader,
                sibling,
                disabled_sibling,
                other_pid_leader,
                zero_pid,
            ],
            on_enter: None,
            on_leave: None,
        };

        assert!(leader_has_secondary(&layout, &layout.windows[0]));
        assert!(!leader_has_secondary(&layout, &layout.windows[1]));
        assert!(!leader_has_secondary(&layout, &layout.windows[3]));
        assert!(!leader_has_secondary(&layout, &layout.windows[4]));

        // Only a disabled secondary does not count.
        let mut only_disabled = layout.clone();
        only_disabled.windows[1].disabled = true;
        assert!(!leader_has_secondary(
            &only_disabled,
            &only_disabled.windows[0]
        ));
    }

    #[test]
    fn arrange_entries_includes_resolved_secondary_and_excludes_unlaunched_skipped() {
        let w_launched = entry("google-chrome", "Docs", 5, "5");
        let mut w_resolved_sec = entry("google-chrome", "Mail", 2, "2");
        w_resolved_sec.secondary = true;
        let w_already_running = entry("foot", "~", 1, "1");
        let mut w_disabled = entry("google-chrome", "Notes", 3, "3");
        w_disabled.secondary = true;
        w_disabled.disabled = true;

        let layout = Layout {
            schema: crate::model::SCHEMA,
            name: "test".into(),
            saved_at: chrono::Utc::now(),
            monitors: vec![],
            windows: vec![w_launched, w_resolved_sec, w_already_running, w_disabled],
            on_enter: None,
            on_leave: None,
        };

        // `launched` has idx 0; `resolved` has idx 0 (dup), idx 1 (secondary), idx 3 (disabled).
        // idx 2 was already running (`--missing`) and is NOT in `resolved`.
        let launched = vec![&layout.windows[0]];
        let resolved = vec![(0, "0x1".into()), (1, "0x2".into()), (3, "0x4".into())];
        let got = arrange_entries(&layout, &launched, &resolved);
        let ws: Vec<i32> = got.iter().map(|w| w.workspace_id).collect();
        assert_eq!(ws, vec![5, 2]);

        // Empty `launched` (e.g. `encore switch` keeping all windows) returns
        // all non-disabled layout entries.
        let all_got = arrange_entries(&layout, &[], &[]);
        let all_ws: Vec<i32> = all_got.iter().map(|w| w.workspace_id).collect();
        assert_eq!(all_ws, vec![5, 2, 1]);
    }

    #[test]
    fn remap_to_workspace_scales_geometry_and_updates_target() {
        let src_mon = MonitorInfo {
            id: 0,
            name: "eDP-1".into(),
            width: 2400,
            height: 1600,
            x: 0,
            y: 0,
            scale: 2.0, // logical 1200x800
            transform: 0,
            active_workspace_id: Some(5),
            active_workspace_name: Some("5".into()),
            focused: true,
        };
        let tpl = Layout {
            schema: crate::model::SCHEMA,
            name: "dev-ws".into(),
            saved_at: chrono::Utc::now(),
            monitors: vec![src_mon],
            windows: vec![WindowEntry {
                class: "foot".into(),
                initial_class: "foot".into(),
                workspace_id: 5,
                workspace_name: "5".into(),
                monitor: "eDP-1".into(),
                at: [0, 0],
                size: [600, 800], // left half of 1200x800
                ..Default::default()
            }],
            on_enter: None,
            on_leave: None,
        };
        let dst_mon = hypr::Monitor {
            id: 1,
            name: "DP-2".into(),
            width: 3840,
            height: 2160,
            x: 1500,
            y: 0,
            scale: 1.5, // logical 2560x1440
            transform: 0,
            active_workspace: hypr::WorkspaceRef {
                id: 12,
                name: "12".into(),
            },
            special_workspace: hypr::WorkspaceRef {
                id: 0,
                name: String::new(),
            },
            focused: true,
        };
        let stamped = remap_to_workspace(&tpl, 12, "12", &dst_mon);
        assert_eq!(stamped.windows[0].workspace_id, 12);
        assert_eq!(stamped.windows[0].monitor, "DP-2");
        assert_eq!(stamped.windows[0].at, [1500, 0]);
        assert_eq!(stamped.windows[0].size, [1280, 1440]); // exact left half of 2560x1440!
    }

    #[test]
    fn clamp_floating_effects_falls_back_to_laptop_when_saved_monitor_unplugged() {
        let w = WindowEntry {
            class: "encore-ui".into(),
            workspace_id: 2,
            workspace_name: "2".into(),
            monitor: "DP-2".into(), // unplugged!
            floating: true,
            at: [100, 100],
            size: [2000, 1300], // huge on 2560x1440 external monitor
            ..Default::default()
        };
        let laptop = hypr::Monitor {
            id: 0,
            name: "eDP-1".into(),
            width: 2400,
            height: 1600,
            x: 0,
            y: 0,
            scale: 1.6, // logical 1500x1000
            transform: 0,
            active_workspace: hypr::WorkspaceRef { id: 1, name: "1".into() },
            special_workspace: hypr::WorkspaceRef { id: 0, name: String::new() },
            focused: true,
        };
        let mut effects = vec![
            Effect::Workspace("2".into()),
            Effect::Float,
            Effect::Size(2000, 1300),
            Effect::Center,
        ];
        clamp_floating_effects(&mut effects, &w, &[laptop]);
        assert!(effects.contains(&Effect::Size(1468, 936)));
        assert!(effects.contains(&Effect::Center));
    }

    #[test]
    fn prior_unmapped_same_class_serializes_multi_profile_browsers() {
        let mut zen_a = entry("zen", "Profile A - Zen Browser", 1, "1");
        zen_a.pid = 1001;
        let mut foot = entry("foot", "~", 2, "2");
        foot.pid = 1002;
        let mut zen_b = entry("zen", "Profile B - Zen Browser", 3, "3");
        zen_b.pid = 1003;

        let order = [&zen_a, &foot, &zen_b];
        // Zen A launched, not yet mapped; Foot launched, not yet mapped -> Zen B waits on Zen A (idx 0).
        assert_eq!(
            prior_unmapped_same_class(&order, &[true, true, false], &[false, false, false], 2),
            Some(0)
        );
        // Foot does not wait on Zen A (different class).
        assert_eq!(
            prior_unmapped_same_class(&order, &[true, false, false], &[false, false, false], 1),
            None
        );
        // Once Zen A has mapped (`up[0] = true`), Zen B proceeds without waiting.
        assert_eq!(
            prior_unmapped_same_class(&order, &[true, true, false], &[true, false, false], 2),
            None
        );
    }

    #[test]
    fn floating_apply_args_converts_local_move_to_global_on_offset_monitor() {
        let saved_mon = MonitorInfo {
            id: 0,
            name: "eDP-1".into(),
            width: 2400,
            height: 1600,
            x: 0,
            y: 440,
            scale: 1.6,
            transform: 0,
            active_workspace_id: Some(1),
            active_workspace_name: Some("1".into()),
            focused: true,
        };
        let live_mon = hypr::Monitor {
            id: 0,
            name: "eDP-1".into(),
            width: 2400,
            height: 1600,
            x: 0,
            y: 440,
            scale: 1.6,
            transform: 0,
            active_workspace: hypr::WorkspaceRef {
                id: 1,
                name: "1".into(),
            },
            special_workspace: hypr::WorkspaceRef {
                id: 0,
                name: String::new(),
            },
            focused: true,
        };
        let w = WindowEntry {
            class: "encore-ui".into(),
            workspace_id: 2,
            workspace_name: "2".into(),
            monitor: "eDP-1".into(),
            floating: true,
            at: [210, 560],
            size: [1080, 720],
            ..Default::default()
        };
        let connected = vec!["eDP-1".to_string()];
        let effects = effects_for(&w, &[saved_mon.clone()], Some(&connected)).unwrap();
        // Exec rule receives monitor-local coordinates (560 - 440 = 120).
        assert!(effects.contains(&Effect::Move(210, 120)));
        // apply_window_state receives global coordinates (210, 560).
        let (size, pos, center) =
            floating_apply_args(&w, &effects, &[saved_mon], &[live_mon]);
        assert_eq!(size, Some((1080, 720)));
        assert_eq!(pos, Some((210, 560)));
        assert!(!center);
    }

    #[test]
    fn floating_geometry_differs_accounts_for_shifted_monitor_origin() {
        let saved_mon = MonitorInfo {
            id: 0,
            name: "eDP-1".into(),
            width: 2400,
            height: 1600,
            x: 0,
            y: 0,
            scale: 1.6,
            transform: 0,
            active_workspace_id: Some(1),
            active_workspace_name: Some("1".into()),
            focused: true,
        };
        // Live monitor shifted down to y=440 after docking.
        let live_mon = hypr::Monitor {
            id: 0,
            name: "eDP-1".into(),
            width: 2400,
            height: 1600,
            x: 0,
            y: 440,
            scale: 1.6,
            transform: 0,
            active_workspace: hypr::WorkspaceRef {
                id: 1,
                name: "1".into(),
            },
            special_workspace: hypr::WorkspaceRef {
                id: 0,
                name: String::new(),
            },
            focused: true,
        };
        let w = WindowEntry {
            class: "encore-ui".into(),
            workspace_id: 2,
            workspace_name: "2".into(),
            monitor: "eDP-1".into(),
            floating: true,
            at: [210, 120],
            size: [1080, 720],
            ..Default::default()
        };
        // Live window sits at the matching local offset on the shifted monitor (y = 440 + 120 = 560).
        let mut c = client("0x1", "encore-ui", "Encore", 2, "2");
        c.floating = true;
        c.at = [210, 560];
        c.size = [1080, 720];
        assert!(!floating_geometry_differs(&w, &c, &[saved_mon.clone()], &[live_mon.clone()]));
        // Live window still at the old global y=120 DOES differ from the shifted monitor target.
        c.at = [210, 120];
        assert!(floating_geometry_differs(&w, &c, &[saved_mon], &[live_mon]));
    }

    #[test]
    fn pending_restore_transaction_round_trips_validates_ttl_and_checks_user_edits() {
        let dir = std::env::temp_dir().join(format!(
            "encore-pending-tx-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let mut calc = entry("org.gnome.Calculator", "Calculator", 91, "91");
        calc.at = [14, 48];
        calc.size = [1259, 1018];
        let mut editor = entry("org.gnome.TextEditor", "Text Editor", 91, "91");
        editor.at = [1287, 48];
        editor.size = [1259, 1018];
        let layout = Layout {
            schema: crate::model::SCHEMA,
            name: "tiled-pair".into(),
            saved_at: chrono::Utc::now(),
            monitors: Vec::new(),
            windows: vec![calc, editor],
            on_enter: None,
            on_leave: None,
        };
        let tx = PendingRestore {
            transaction_id: "tx-test-1".into(),
            created_at: 1000,
            instance: "sig-a".into(),
            expires_at: 1090,
            layout,
            unresolved: vec![0],
            resolved_entries: Vec::new(),
            reconciled_workspaces: Vec::new(),
            assigned: vec![(1, "0xeditor".into())],
            assigned_identities: vec![AssignedIdentity {
                entry: 1,
                address: "0xeditor".into(),
                pid: 1001,
            }],
            seen_addresses: vec!["0xeditor".into()],
            seen_clients: vec![SeenClient {
                address: "0xeditor".into(),
                pid: 1001,
                initial_class: "org.gnome.TextEditor".into(),
            }],
            arrange: true,
            arrange_on_screen: true,
        };
        save_pending_restore_in(&dir, &tx).unwrap();
        let loaded = load_pending_restore_in(&dir).unwrap();
        assert!(pending_restore_active(&loaded, 1050, Some("sig-a")));
        assert!(!pending_restore_active(&loaded, 1090, Some("sig-a")));
        assert!(!pending_restore_active(&loaded, 1050, Some("sig-other")));
        assert!(!pending_restore_active(&loaded, 1050, None));

        let prev_assigned = loaded.assigned.clone();
        let mut editor_live = client("0xeditor", "org.gnome.TextEditor", "Text Editor", 91, "91");
        editor_live.pid = 1001;
        let mut calc_live = client("0xcalc", "org.gnome.Calculator", "Calculator", 91, "91");
        calc_live.pid = 2002;
        // Still waiting on unresolved entry 0 -> not ready yet.
        assert!(!workspace_ready_for_reconcile(
            &loaded,
            91,
            "91",
            &prev_assigned,
            &[editor_live.clone()]
        ));

        // Once entry 0 maps and is removed from `unresolved`, workspace 91 is ready.
        let mut resolved_tx = loaded.clone();
        resolved_tx.unresolved.clear();
        resolved_tx.assigned.push((0, "0xcalc".into()));
        assert!(workspace_ready_for_reconcile(
            &resolved_tx,
            91,
            "91",
            &prev_assigned,
            &[editor_live, calc_live.clone()]
        ));

        // If the user already closed/moved the earlier window off WS 91, do NOT overwrite their workspace.
        assert!(!workspace_ready_for_reconcile(
            &resolved_tx,
            91,
            "91",
            &prev_assigned,
            &[calc_live]
        ));

        // Recycled address edge case (#14): TextEditor (0xeditor, pid 1001) closed,
        // and Calculator (pid 2002) mapped reusing the exact address `0xeditor`.
        let mut recycled_calc =
            client("0xeditor", "org.gnome.Calculator", "Calculator", 91, "91");
        recycled_calc.pid = 2002;
        let seen_before = vec![Client {
            address: "0xeditor".into(),
            pid: 1001,
            initial_class: "org.gnome.TextEditor".into(),
            ..Default::default()
        }];
        let pending = vec![Pending {
            entry: 0,
            label: "Calculator".into(),
            class: "org.gnome.Calculator".into(),
            initial_class: "org.gnome.Calculator".into(),
            title: "Calculator".into(),
            workspace_id: 91,
            workspace_name: "91".into(),
            selector: "91".into(),
        }];
        // correspond_with_options must NOT filter out the recycled-address Calculator.
        let placements = correspond_with_options(&pending, &seen_before, &[recycled_calc.clone()], false);
        assert_eq!(placements.len(), 1);
        // Meanwhile, workspace_ready_for_reconcile sees pid 1001 is gone and refuses to rearrange WS 91.
        assert!(!workspace_ready_for_reconcile(
            &resolved_tx,
            91,
            "91",
            &prev_assigned,
            &[recycled_calc]
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_place_floating_window_with_wrong_geometry_triggers_state_apply() {
        let saved_mon = MonitorInfo {
            id: 0,
            name: "DP-1".into(),
            width: 2560,
            height: 1080,
            x: 0,
            y: 0,
            scale: 1.0,
            transform: 0,
            active_workspace_id: Some(2),
            active_workspace_name: Some("2".into()),
            focused: true,
        };
        let live_mon = hypr::Monitor {
            id: 0,
            name: "DP-1".into(),
            width: 2560,
            height: 1080,
            x: 0,
            y: 0,
            scale: 1.0,
            transform: 0,
            active_workspace: hypr::WorkspaceRef {
                id: 2,
                name: "2".into(),
            },
            special_workspace: hypr::WorkspaceRef {
                id: 0,
                name: String::new(),
            },
            focused: true,
        };
        let mut win_b = entry("google-chrome", "Page B - Google Chrome", 2, "2");
        win_b.monitor = "DP-1".into();
        win_b.floating = true;
        win_b.at = [1305, 65];
        win_b.size = [850, 640];

        // Chrome self-reopened secondary Window B on WS 2, but at Window A's coordinates [25, 65].
        let mut live_b = client("0xb", "google-chrome", "Page B - Google Chrome", 2, "2");
        live_b.floating = true;
        live_b.at = [25, 65];
        live_b.size = [850, 640];
        assert!(needs_in_place_state_apply(
            &win_b,
            &live_b,
            &[saved_mon.clone()],
            &[live_mon.clone()]
        ));

        // Once moved to [1305, 65, 850, 640], it is genuinely in place.
        live_b.at = [1305, 65];
        assert!(!needs_in_place_state_apply(
            &win_b,
            &live_b,
            &[saved_mon],
            &[live_mon]
        ));
    }

    #[test]
    fn restore_json_report_counts_and_privacy() {
        let rep = Report {
            outcomes: vec![
            // Same-process browser Window A (leader): 1 requested launch, 1 mapped/placed
            WindowOutcome {
                entry_index: 0,
                class: "google-chrome".into(),
                workspace: "2".into(),
                floating: true,
                launch_strategy: "browser".into(),
                desktop_id: None,
                desktop_launcher_distinct: false,
                state: WindowOutcomeState::Placed,
                skip_reason: None,
                process_outcome: ProcessOutcome::Unknown,
                exit_code: None,
                error_category: None,
                missing_libraries: Vec::new(),
                detail: None,
            },
            // Same-process browser Window B (self-reopened): 0 extra launches, 1 mapped/placed
            WindowOutcome {
                entry_index: 1,
                class: "google-chrome".into(),
                workspace: "2".into(),
                floating: true,
                launch_strategy: "browser_self_reopen".into(),
                desktop_id: None,
                desktop_launcher_distinct: false,
                state: WindowOutcomeState::Placed,
                skip_reason: None,
                process_outcome: ProcessOutcome::NotRun,
                exit_code: None,
                error_category: None,
                missing_libraries: Vec::new(),
                detail: None,
            },
            // Missing binary: 0 launched, 1 failed
            WindowOutcome {
                entry_index: 2,
                class: "missing-app".into(),
                workspace: "1".into(),
                floating: false,
                launch_strategy: "argv".into(),
                desktop_id: None,
                desktop_launcher_distinct: false,
                state: WindowOutcomeState::ProcessFailed,
                skip_reason: None,
                process_outcome: ProcessOutcome::Failed,
                exit_code: None,
                error_category: Some("executable_not_found".into()),
                missing_libraries: Vec::new(),
                detail: Some("executable not found: missing-app".into()),
            },
            // Slow app: dispatched, pending mapping
            WindowOutcome {
                entry_index: 3,
                class: "slow-app".into(),
                workspace: "1".into(),
                floating: false,
                launch_strategy: "argv".into(),
                desktop_id: Some("slow-app".into()),
                desktop_launcher_distinct: false,
                state: WindowOutcomeState::PendingMapping,
                skip_reason: None,
                process_outcome: ProcessOutcome::Unknown,
                exit_code: None,
                error_category: None,
                missing_libraries: Vec::new(),
                detail: None,
            },
            ],
            pending_transaction: Some(RestoreTransactionStatus {
                schema: OUTCOME_SCHEMA,
                transaction_id: "tx-123".into(),
                instance: "inst-a".into(),
                layout: "last".into(),
                status: TransactionDisposition::Pending,
                reason: None,
                created_at: 100,
                updated_at: 100,
                expires_at: 190,
                resolved_entries: Vec::new(),
                unresolved_entries: vec![3],
                reconciled_workspaces: Vec::new(),
            }),
            arranged: vec![("workspace 2".into(), "in place".into())],
            // Raw not_arranged might have a personal title in human text; JSON report omits it.
            not_arranged: vec![("workspace 1: Secret Private Title".into(), "partial".into())],
            ..Default::default()
        };

        let json_rep = rep.to_json_report("last", false);
        assert_eq!(json_rep.schema, OUTCOME_SCHEMA);
        assert_eq!(json_rep.transaction_id.as_deref(), Some("tx-123"));
        assert_eq!(json_rep.summary.total_entries, 4);
        assert_eq!(json_rep.summary.enabled_entries, 4);
        assert_eq!(json_rep.summary.expected_windows, 4);
        // Leader browser + slow-app = 2 launches (not 3: self-reopened Window B didn't spawn a second process; missing-app failed preflight)
        assert_eq!(json_rep.summary.requested_launches, 2);
        assert_eq!(json_rep.summary.mapped_windows, 2);
        assert_eq!(json_rep.summary.placed_windows, 2);
        assert_eq!(json_rep.summary.failed, 1);
        assert_eq!(json_rep.summary.pending, 1);

        let serialized = serde_json::to_string(&json_rep).unwrap();
        assert!(!serialized.contains("Secret Private Title"));
    }

    #[test]
    fn transaction_status_tracks_expiry_and_instance_scoping() {
        let dir = std::env::temp_dir().join(format!(
            "encore-tx-status-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let pending = RestoreTransactionStatus {
            schema: OUTCOME_SCHEMA,
            transaction_id: "tx-exp-1".into(),
            instance: "inst-a".into(),
            layout: "last".into(),
            status: TransactionDisposition::Pending,
            reason: None,
            created_at: 1000,
            updated_at: 1000,
            expires_at: 1090,
            resolved_entries: Vec::new(),
            unresolved_entries: vec![0],
            reconciled_workspaces: Vec::new(),
        };
        save_transaction_status_in(&dir, &pending).unwrap();

        // Active before deadline on matching instance
        let live = last_transaction_status_in(&dir, Some("inst-a"), 1050).unwrap();
        assert_eq!(live.status, TransactionDisposition::Pending);
        // Hidden on a different Hyprland instance
        assert!(last_transaction_status_in(&dir, Some("inst-b"), 1050).is_none());
        // Transitions cleanly to ExpiredUnmapped past TTL
        let expired = last_transaction_status_in(&dir, Some("inst-a"), 1090).unwrap();
        assert_eq!(expired.status, TransactionDisposition::ExpiredUnmapped);
        assert_eq!(expired.reason.as_deref(), Some("ttl_expired"));

        // Partial resolution before expiry reports PartiallyReconciled past TTL
        let mut partial = pending.clone();
        partial.resolved_entries = vec![1];
        save_transaction_status_in(&dir, &partial).unwrap();
        let part_exp = last_transaction_status_in(&dir, Some("inst-a"), 1090).unwrap();
        assert_eq!(part_exp.status, TransactionDisposition::PartiallyReconciled);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_empty_workspace_finds_lowest_gap_and_ignores_empty_shells() {
        let ws = vec![
            hypr::Workspace {
                id: 1,
                name: "1".into(),
                windows: 2,
                ..Default::default()
            },
            hypr::Workspace {
                id: 2,
                name: "2".into(),
                windows: 0, // empty workspace shell -> reusable!
                ..Default::default()
            },
            hypr::Workspace {
                id: 3,
                name: "3".into(),
                windows: 1,
                ..Default::default()
            },
        ];
        assert_eq!(first_empty_workspace_id(&ws, &[]), 2);

        // If a mapped client sits on WS 2 even though `workspaces` said 0, skip WS 2 -> pick 4.
        let c2 = client("0x2", "foot", "foot", 2, "2");
        assert_eq!(first_empty_workspace_id(&ws, &[c2]), 4);
    }

    #[test]
    fn switch_preview_json_summarizes_counts_sanitizes_closing_apps_and_includes_busy() {
        let layout = Layout {
            schema: crate::model::SCHEMA,
            name: "work".into(),
            saved_at: chrono::Utc::now(),
            monitors: vec![],
            windows: vec![
                entry("foot", "foot", 1, "1"),
                entry("zed", "zed", 2, "2"),
            ],
            on_enter: None,
            on_leave: None,
        };
        let mut c_chrome1 = client("0x2", "google-chrome", "google-chrome", 1, "1");
        c_chrome1.title = "Secret Banking Portal".into();
        let mut c_chrome2 = client("0x3", "google-chrome", "google-chrome", 2, "2");
        c_chrome2.title = "Private Doc".into();
        let mut c_pwa = client("0x4", "chrome-internal.example.internal__app_-Default", "chrome-internal.example.internal__app_-Default", 3, "3");
        c_pwa.title = "Internal Secret Dashboard".into();
        let live = vec![
            client("0x1", "foot", "foot", 1, "1"),
            c_chrome1,
            c_chrome2,
            c_pwa,
            client("0x5", "folio", "folio", 4, "4"),
        ];
        let cfg = crate::config::Config::default();
        let (to_close, _) = plan_switch_actions(&layout, &live, &cfg);
        let busy = crate::busy::BusyReport {
            enabled: true,
            items: vec![crate::busy::BusyItem {
                kind: crate::busy::BusyKind::RunningCommand,
                source: "WS 3 · Foot".into(),
                program: "cargo".into(),
                detail: "cargo test --secret-token=xyz".into(),
                pid: Some(42),
            }],
        };

        let preview = build_switch_preview_json(&layout, &live, &to_close, &cfg, &busy);
        assert_eq!(preview.keep_count, 1);
        assert_eq!(preview.launch_count, 1);
        assert_eq!(preview.close_count, 4);
        assert_eq!(
            preview.closing_apps,
            vec!["Chrome ×2", "Web App", "Files"]
        );
        assert_eq!(preview.busy_count, 1);
        assert_eq!(preview.busy_items[0].program, "cargo");

        // Ensure JSON output leaks zero personal window titles, internal hostnames, or command args.
        let report = Report {
            switch_preview: Some(preview),
            ..Default::default()
        };
        let json = serde_json::to_string(&report.to_json_report("work", true)).unwrap();
        assert!(!json.contains("Secret Banking Portal"));
        assert!(!json.contains("internal.example.internal"));
        assert!(!json.contains("--secret-token=xyz"));
        assert!(json.contains("\"switch_preview\""));
    }

    #[test]
    fn filter_layout_by_classes_matches_class_or_initial_class_and_strips_hooks() {
        let mut w_match_class = entry("com.example.App", "Main", 2, "2");
        w_match_class.initial_class = "other".into();
        let mut w_match_initial = entry("renamed-class", "Sub", 3, "3");
        w_match_initial.initial_class = "com.example.App".into();
        let mut w_disabled = entry("com.example.App", "Disabled", 4, "4");
        w_disabled.disabled = true;
        let w_other = entry("foot", "Terminal", 1, "1");

        let layout = Layout {
            schema: crate::model::SCHEMA,
            name: "last".into(),
            saved_at: chrono::Utc::now(),
            monitors: vec![mon("DP-1", 0, 0)],
            windows: vec![w_match_class, w_match_initial, w_disabled, w_other],
            on_enter: Some("echo enter".into()),
            on_leave: Some("echo leave".into()),
        };

        let re = regex::Regex::new(r"^com\.example\.App$").unwrap();
        let filtered = filter_layout_by_classes(&layout, &[re]);
        assert_eq!(filtered.windows.len(), 2);
        assert_eq!(filtered.windows[0].workspace_id, 2);
        assert_eq!(filtered.windows[1].workspace_id, 3);
        assert_eq!(filtered.monitors.len(), 1);
        assert!(filtered.on_enter.is_none());
        assert!(filtered.on_leave.is_none());

        // Non-matching regex yields empty window list
        let none_re = regex::Regex::new(r"^org\.nonexistent\.App$").unwrap();
        assert!(filter_layout_by_classes(&layout, &[none_re]).windows.is_empty());
    }

    #[test]
    fn window_needs_reposition_detects_wrong_workspace_and_floating_drift() {
        let mut saved = entry("com.example.App", "App", 3, "3");
        saved.floating = true;
        saved.at = [200, 120];
        saved.size = [800, 600];
        saved.monitor = "DP-1".into();
        let saved_mons = vec![mon("DP-1", 0, 0)];
        let live_mons = vec![hypr::Monitor {
            id: 0,
            name: "DP-1".into(),
            width: 1920,
            height: 1080,
            x: 0,
            y: 0,
            scale: 1.0,
            transform: 0,
            active_workspace: hypr::WorkspaceRef {
                id: 1,
                name: "1".into(),
            },
            special_workspace: hypr::WorkspaceRef {
                id: 0,
                name: String::new(),
            },
            focused: true,
        }];

        // Exact match -> no reposition needed
        let mut live_ok = client("0x1", "com.example.App", "App", 3, "3");
        live_ok.floating = true;
        live_ok.at = [200, 120];
        live_ok.size = [800, 600];
        assert!(!window_needs_reposition(
            &saved,
            &live_ok,
            &saved_mons,
            &live_mons
        ));

        // Wrong workspace -> reposition needed
        let mut live_ws = live_ok.clone();
        live_ws.workspace.id = 1;
        live_ws.workspace.name = "1".into();
        assert!(window_needs_reposition(
            &saved,
            &live_ws,
            &saved_mons,
            &live_mons
        ));

        // Drifted floating position -> reposition needed
        let mut live_pos = live_ok.clone();
        live_pos.at = [500, 400];
        assert!(window_needs_reposition(
            &saved,
            &live_pos,
            &saved_mons,
            &live_mons
        ));
    }
}
