//! In-memory preservation of Hyprland `dwindle` split trees across workspace
//! layout mode switches (`dwindle -> scrolling / master / monocle / floating ->
//! dwindle`).
//!
//! Hyprland creates a fresh empty `CDwindleAlgorithm` whenever a workspace
//! switches away from `dwindle` (and Omarchy's floating workspace mode floats
//! all windows on the workspace), wiping out split directions, ratios, and
//! window ordering. `ModeMemory` is a pure state machine fed by `encore watch`:
//! it tracks each regular workspace's effective mode, freezes the last known
//! `dwindle` window rectangles when a workspace leaves `dwindle`, prunes
//! windows that close while away, and schedules an exact rebuild when the
//! workspace returns to `dwindle`.

use crate::capture::is_special_workspace;
use crate::hypr::{Client, Workspace};
use crate::tiling::Rect;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Tag applied by Omarchy's `workspace-modes.lua` to every window on a
/// floating-mode workspace.
pub const OMARCHY_FLOATING_WS_TAG: &str = "omarchy-floating-workspace";

/// Default settle window after a workspace returns to `dwindle` before
/// rebuilding its tree, allowing bursts of `changefloatingmode` events (from
/// floating-workspace exit) to finish first.
pub const DEFAULT_SETTLE: Duration = Duration::from_millis(180);

/// Stable identity for a regular (non-special) Hyprland workspace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WorkspaceKey {
    Id(i32),
    Name(String),
}

impl WorkspaceKey {
    pub fn from_workspace(ws: &Workspace) -> Option<Self> {
        if (-99..=-2).contains(&ws.id) || is_special_workspace(&ws.name) {
            return None;
        }
        if ws.id > 0 {
            Some(Self::Id(ws.id))
        } else {
            let name = ws.name.trim();
            (!name.is_empty()).then(|| Self::Name(name.to_string()))
        }
    }

    fn matches_client(&self, c: &Client) -> bool {
        match self {
            Self::Id(id) => c.workspace.id == *id,
            Self::Name(name) => c.workspace.id <= 0 && c.workspace.name.trim() == name,
        }
    }
}

/// Effective layout mode observed on a regular workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceMode {
    Dwindle,
    Floating,
    Other(String),
}

/// Snapshot of tiled window geometries captured while a workspace was in
/// `dwindle` mode.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedDwindle {
    /// `(window_address, Rect)` pairs for the tiled windows on this workspace.
    pub entries: Vec<(String, Rect)>,
}

/// A scheduled dwindle rebuild triggered when a workspace returns to `dwindle`
/// after spending time in another layout mode.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingRestore {
    pub key: WorkspaceKey,
    pub ws_id: i32,
    pub ws_name: String,
    pub saved: SavedDwindle,
    pub ready_at: Instant,
}

#[derive(Debug, Clone)]
struct WorkspaceState {
    mode: WorkspaceMode,
    /// Number of mapped, tiled, non-fullscreen windows on the previous poll.
    last_tiled_count: usize,
    /// Latest valid `dwindle` geometry (>= 2 tiled ungrouped windows).
    live_dwindle: Option<SavedDwindle>,
    /// Frozen `dwindle` geometry captured when the workspace left `dwindle`.
    suspended: Option<SavedDwindle>,
}

/// Classify a regular workspace's effective layout mode.
///
/// Single-window `Super+T` floats leave other windows tiled (`floating == false`),
/// so the workspace stays `WorkspaceMode::Dwindle` and is never disrupted.
pub fn classify_mode(
    ws: &Workspace,
    ws_clients: &[&Client],
    prev_mode: Option<&WorkspaceMode>,
    prev_tiled_count: usize,
) -> WorkspaceMode {
    // 1. Explicit Omarchy floating-workspace tag takes precedence.
    if ws_clients
        .iter()
        .any(|c| c.tags.iter().any(|t| t == OMARCHY_FLOATING_WS_TAG))
    {
        return WorkspaceMode::Floating;
    }

    // 2. Explicit non-dwindle Hyprland tiledLayout (scrolling, master, monocle, ...).
    let layout = ws.tiled_layout.trim();
    if !layout.is_empty() && !layout.eq_ignore_ascii_case("dwindle") {
        return WorkspaceMode::Other(layout.to_string());
    }

    // 3. Non-Omarchy floating-workspace mode (`workspaceopt allfloat`): when a
    //    workspace with >= 2 windows has *every* mapped non-fullscreen window
    //    floating, treat it as floating mode if it previously had >= 2 tiled
    //    windows (or was already in floating mode).
    let active_non_fs: Vec<&Client> = ws_clients
        .iter()
        .copied()
        .filter(|c| c.mapped && !c.hidden && c.fullscreen == 0)
        .collect();
    if active_non_fs.len() >= 2 && active_non_fs.iter().all(|c| c.floating) {
        let was_dwindle_tiled =
            prev_mode == Some(&WorkspaceMode::Dwindle) && prev_tiled_count >= 2;
        let was_floating = prev_mode == Some(&WorkspaceMode::Floating);
        if was_dwindle_tiled || was_floating {
            return WorkspaceMode::Floating;
        }
    }

    WorkspaceMode::Dwindle
}

/// Pure in-memory tracker for preserving `dwindle` split trees across workspace
/// layout mode switches.
#[derive(Debug)]
pub struct ModeMemory {
    settle: Duration,
    workspaces: HashMap<WorkspaceKey, WorkspaceState>,
    pending: HashMap<WorkspaceKey, PendingRestore>,
}

impl Default for ModeMemory {
    fn default() -> Self {
        Self::new(DEFAULT_SETTLE)
    }
}

impl ModeMemory {
    pub fn new(settle: Duration) -> Self {
        Self {
            settle,
            workspaces: HashMap::new(),
            pending: HashMap::new(),
        }
    }

    /// Observe the current live Hyprland workspaces and clients.
    pub fn observe(&mut self, now: Instant, workspaces: &[Workspace], clients: &[Client]) {
        let live_addrs: HashSet<&str> = clients.iter().map(|c| c.address.as_str()).collect();

        // Prune closed windows from every suspended snapshot (matching PR #16405).
        for st in self.workspaces.values_mut() {
            if let Some(susp) = &mut st.suspended {
                susp.entries
                    .retain(|(addr, _)| live_addrs.contains(addr.as_str()));
                if susp.entries.len() < 2 {
                    st.suspended = None;
                }
            }
        }
        self.pending.retain(|_, p| {
            p.saved
                .entries
                .retain(|(addr, _)| live_addrs.contains(addr.as_str()));
            p.saved.entries.len() >= 2
        });

        let mut seen_keys = HashSet::new();
        for ws in workspaces {
            let Some(key) = WorkspaceKey::from_workspace(ws) else {
                continue;
            };
            seen_keys.insert(key.clone());

            let ws_clients: Vec<&Client> = clients
                .iter()
                .filter(|c| c.mapped && !c.hidden && key.matches_client(c))
                .collect();

            let tiled: Vec<&Client> = ws_clients
                .iter()
                .copied()
                .filter(|c| !c.floating && c.fullscreen == 0)
                .collect();

            let prev_mode = self.workspaces.get(&key).map(|s| s.mode.clone());
            let prev_tiled_count = self
                .workspaces
                .get(&key)
                .map(|s| s.last_tiled_count)
                .unwrap_or(0);

            let new_mode = classify_mode(ws, &ws_clients, prev_mode.as_ref(), prev_tiled_count);

            let st = self
                .workspaces
                .entry(key.clone())
                .or_insert_with(|| WorkspaceState {
                    mode: new_mode.clone(),
                    last_tiled_count: tiled.len(),
                    live_dwindle: None,
                    suspended: None,
                });

            match (&st.mode, &new_mode) {
                // Leaving dwindle -> freeze the last known dwindle split tree.
                (WorkspaceMode::Dwindle, WorkspaceMode::Other(_))
                | (WorkspaceMode::Dwindle, WorkspaceMode::Floating) => {
                    if st.suspended.is_none() {
                        if let Some(live) = st.live_dwindle.clone() {
                            if live.entries.len() >= 2 {
                                st.suspended = Some(live);
                            }
                        }
                    }
                    self.pending.remove(&key);
                }
                // Returning to dwindle from another mode -> schedule rebuild!
                (WorkspaceMode::Other(_), WorkspaceMode::Dwindle)
                | (WorkspaceMode::Floating, WorkspaceMode::Dwindle) => {
                    if let Some(mut saved) = st.suspended.take() {
                        saved
                            .entries
                            .retain(|(addr, _)| live_addrs.contains(addr.as_str()));
                        if saved.entries.len() >= 2 {
                            self.pending.insert(
                                key.clone(),
                                PendingRestore {
                                    key: key.clone(),
                                    ws_id: ws.id,
                                    ws_name: ws.name.clone(),
                                    saved,
                                    ready_at: now + self.settle,
                                },
                            );
                        }
                    }
                }
                _ => {}
            }

            st.mode = new_mode;
            st.last_tiled_count = tiled.len();

            // While stably in `dwindle` (and not waiting for a pending rebuild to
            // finish), refresh `live_dwindle` from current tiled geometries.
            if st.mode == WorkspaceMode::Dwindle && !self.pending.contains_key(&key) {
                if !ws.hasfullscreen
                    && tiled.len() >= 2
                    && tiled.iter().all(|c| c.grouped.is_empty())
                {
                    let mut entries: Vec<(String, Rect)> = tiled
                        .iter()
                        .map(|c| (c.address.clone(), Rect::from_hypr(c.at, c.size)))
                        .collect();
                    entries.sort_by(|a, b| a.0.cmp(&b.0));
                    st.live_dwindle = Some(SavedDwindle { entries });
                } else if !ws.hasfullscreen && tiled.len() < 2 {
                    st.live_dwindle = None;
                }
            }
        }

        // Drop state for workspaces that no longer exist.
        self.workspaces.retain(|k, _| seen_keys.contains(k));
        self.pending.retain(|k, _| seen_keys.contains(k));
    }

    /// Take all pending restores whose settle timer has elapsed.
    pub fn take_due(&mut self, now: Instant) -> Vec<PendingRestore> {
        let due_keys: Vec<WorkspaceKey> = self
            .pending
            .iter()
            .filter(|(_, p)| now >= p.ready_at)
            .map(|(k, _)| k.clone())
            .collect();
        due_keys
            .into_iter()
            .filter_map(|k| self.pending.remove(&k))
            .collect()
    }

    /// Time until the next pending restore becomes due, if any.
    pub fn next_deadline(&self, now: Instant) -> Option<Duration> {
        self.pending
            .values()
            .map(|p| p.ready_at.saturating_duration_since(now))
            .min()
    }

    /// Whether any workspace currently has a suspended dwindle snapshot or
    /// pending rebuild.
    pub fn has_suspended(&self) -> bool {
        self.workspaces.values().any(|s| s.suspended.is_some()) || !self.pending.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hypr::WorkspaceRef;

    fn ws(id: i32, layout: &str) -> Workspace {
        Workspace {
            id,
            name: id.to_string(),
            monitor: "DP-2".into(),
            windows: 3,
            hasfullscreen: false,
            tiled_layout: layout.into(),
        }
    }

    fn client(addr: &str, ws_id: i32, at: [i32; 2], size: [i32; 2], floating: bool) -> Client {
        Client {
            address: addr.into(),
            mapped: true,
            hidden: false,
            at,
            size,
            workspace: WorkspaceRef {
                id: ws_id,
                name: ws_id.to_string(),
            },
            floating,
            monitor: 1,
            class: "foot".into(),
            title: "foot".into(),
            ..Default::default()
        }
    }

    #[test]
    fn preserves_dwindle_across_scrolling_and_multi_hop_modes() {
        let mut mem = ModeMemory::new(Duration::from_millis(150));
        let t0 = Instant::now();

        let c1 = client("0x1", 11, [0, 0], [1500, 1440], false);
        let c2 = client("0x2", 11, [1500, 0], [1060, 720], false);
        let c3 = client("0x3", 11, [1500, 720], [1060, 720], false);

        // 1. Observed in dwindle.
        mem.observe(t0, &[ws(11, "dwindle")], &[c1.clone(), c2.clone(), c3.clone()]);
        assert!(!mem.has_suspended());

        // 2. Switch to scrolling (geometries change).
        let s1 = client("0x1", 11, [0, 0], [1280, 1440], false);
        let s2 = client("0x2", 11, [1280, 0], [1280, 1440], false);
        let s3 = client("0x3", 11, [2560, 0], [1280, 1440], false);
        mem.observe(
            t0 + Duration::from_secs(1),
            &[ws(11, "scrolling")],
            &[s1.clone(), s2.clone(), s3.clone()],
        );
        assert!(mem.has_suspended());

        // 3. Hop to master before coming back to dwindle: suspended tree stays intact.
        mem.observe(
            t0 + Duration::from_secs(2),
            &[ws(11, "master")],
            &[s1.clone(), s2.clone(), s3.clone()],
        );
        assert!(mem.has_suspended());

        // 4. Return to dwindle (Hyprland produces scrambled 50/50 split).
        let t_back = t0 + Duration::from_secs(3);
        mem.observe(t_back, &[ws(11, "dwindle")], &[s1, s2, s3]);
        assert!(mem.take_due(t_back + Duration::from_millis(50)).is_empty());

        let due = mem.take_due(t_back + Duration::from_millis(200));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].ws_id, 11);
        assert_eq!(due[0].saved.entries.len(), 3);
        assert_eq!(due[0].saved.entries[0], ("0x1".into(), Rect::from_hypr([0, 0], [1500, 1440])));
    }

    #[test]
    fn preserves_dwindle_across_omarchy_floating_workspace_mode() {
        let mut mem = ModeMemory::new(Duration::from_millis(100));
        let t0 = Instant::now();

        let c1 = client("0x1", 11, [0, 0], [1600, 1440], false);
        let c2 = client("0x2", 11, [1600, 0], [960, 1440], false);
        mem.observe(t0, &[ws(11, "dwindle")], &[c1.clone(), c2.clone()]);

        // Omarchy floating workspace mode keeps tiledLayout="dwindle" but tags windows.
        let mut f1 = client("0x1", 11, [100, 100], [1000, 700], true);
        f1.tags.push(OMARCHY_FLOATING_WS_TAG.into());
        let mut f2 = client("0x2", 11, [200, 200], [1000, 700], true);
        f2.tags.push(OMARCHY_FLOATING_WS_TAG.into());

        mem.observe(t0 + Duration::from_secs(1), &[ws(11, "dwindle")], &[f1, f2]);
        assert!(mem.has_suspended());

        // Exit floating mode -> tag removed, windows tiled back.
        let r1 = client("0x1", 11, [0, 0], [1280, 1440], false);
        let r2 = client("0x2", 11, [1280, 0], [1280, 1440], false);
        let t_back = t0 + Duration::from_secs(2);
        mem.observe(t_back, &[ws(11, "dwindle")], &[r1, r2]);

        let due = mem.take_due(t_back + Duration::from_millis(150));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].saved.entries[0].1, Rect::from_hypr([0, 0], [1600, 1440]));
    }

    #[test]
    fn single_window_super_t_float_does_not_trigger_mode_switch() {
        let mut mem = ModeMemory::new(Duration::from_millis(100));
        let t0 = Instant::now();

        let c1 = client("0x1", 11, [0, 0], [1280, 1440], false);
        let c2 = client("0x2", 11, [1280, 0], [1280, 720], false);
        let c3 = client("0x3", 11, [1280, 720], [1280, 720], false);
        mem.observe(t0, &[ws(11, "dwindle")], &[c1.clone(), c2.clone(), c3.clone()]);

        // User floats just one window (c3) with Super+T: c1 & c2 remain tiled!
        let f3 = client("0x3", 11, [300, 300], [800, 600], true);
        mem.observe(t0 + Duration::from_secs(1), &[ws(11, "dwindle")], &[c1.clone(), c2.clone(), f3]);
        assert!(!mem.has_suspended());

        // User unfloats c3: Encore must NOT interfere.
        mem.observe(t0 + Duration::from_secs(2), &[ws(11, "dwindle")], &[c1, c2, c3]);
        assert!(mem.take_due(t0 + Duration::from_secs(3)).is_empty());
    }

    #[test]
    fn prunes_closed_windows_while_suspended_and_drops_when_below_two() {
        let mut mem = ModeMemory::new(Duration::from_millis(100));
        let t0 = Instant::now();

        let c1 = client("0x1", 11, [0, 0], [1500, 1440], false);
        let c2 = client("0x2", 11, [1500, 0], [1060, 720], false);
        let c3 = client("0x3", 11, [1500, 720], [1060, 720], false);
        mem.observe(t0, &[ws(11, "dwindle")], &[c1.clone(), c2.clone(), c3.clone()]);

        // Enter scrolling, then close c3 while in scrolling.
        mem.observe(t0 + Duration::from_secs(1), &[ws(11, "scrolling")], &[c1.clone(), c2.clone(), c3]);
        mem.observe(t0 + Duration::from_secs(2), &[ws(11, "scrolling")], &[c1.clone(), c2.clone()]);
        assert!(mem.has_suspended());

        // Return to dwindle with c1 + c2 (and a newly opened c4).
        let c4 = client("0x4", 11, [0, 0], [800, 1440], false);
        let t_back = t0 + Duration::from_secs(3);
        mem.observe(t_back, &[ws(11, "dwindle")], &[c1.clone(), c2, c4]);
        let due = mem.take_due(t_back + Duration::from_millis(150));
        assert_eq!(due.len(), 1);
        // Saved tree pruned c3, retaining c1 and c2.
        let addrs: Vec<&str> = due[0].saved.entries.iter().map(|(a, _)| a.as_str()).collect();
        assert_eq!(addrs, vec!["0x1", "0x2"]);

        // Now test closing down to 1 window while suspended: drops suspended completely.
        let c5 = client("0x5", 11, [0, 0], [1280, 1440], false);
        mem.observe(t0 + Duration::from_secs(4), &[ws(11, "dwindle")], &[c1.clone(), c5.clone()]);
        mem.observe(t0 + Duration::from_secs(5), &[ws(11, "scrolling")], &[c1.clone(), c5]);
        mem.observe(t0 + Duration::from_secs(6), &[ws(11, "scrolling")], &[c1]);
        assert!(!mem.has_suspended());
    }
}
