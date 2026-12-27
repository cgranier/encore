//! Unsaved edits to a layout, and how they are written back.
//!
//! Edits are not written as they are made. A layout being edited is held as
//! a [`Draft`]: the layout as it was read from disk and the edited copy.
//! The window marks a layout with unsaved edits and writes it only on an
//! explicit Save, and only if the file on disk is still what was read
//! (see [`save_draft`]); otherwise the save is refused and nothing is
//! overwritten. A half-typed command never reaches the file, and a layout
//! saved from the CLI in the meantime is never silently replaced.
//!
//! The auto-saved layouts (`last` and its backups `last-1` ..) cannot be
//! edited (see [`auto_layout`]): the watcher rewrites `last` from the live
//! session, without what was edited, within about a minute.

use anyhow::{bail, Context, Result};
use encore::model::{Layout, WindowEntry};
use encore::store;
use std::path::{Path, PathBuf};

/// Why a layout cannot be edited in place, or `None` if it can.
pub fn auto_layout(name: &str) -> Option<&'static str> {
    if name == store::AUTO {
        Some("`encore watch` rewrites this layout from the live session about once a minute, so edits here would be lost. Keep a copy to edit it.")
    } else if name == store::PREVIOUS {
        Some("Updated automatically right before each `encore switch` so you can switch back. Keep a copy to edit it.")
    } else if store::is_profile_layout(name) {
        Some("Maintained automatically by `encore watch` for this monitor topology. Keep a copy to edit it.")
    } else if name == "last-skipped"
        || (1..=store::BACKUPS).any(|n| name == store::backup_name(n))
    {
        Some("This is a backup of `last`; it is replaced by an older copy of `last` from time to time, so edits here would be lost. Keep a copy to edit it.")
    } else {
        None
    }
}

/// The override for a command field: trimmed, and `None` (no override)
/// when empty.
pub fn normalize_command(text: &str) -> Option<String> {
    let t = text.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// The command restore runs for `w` when it has no override.
pub fn recorded_command(w: &WindowEntry) -> Option<String> {
    let mut plain = w.clone();
    plain.launch.command = None;
    plain.shell_command()
}

/// Two layouts with the same content, `saved_at` and name included.
pub fn same_layout(a: &Layout, b: &Layout) -> bool {
    serde_json::to_value(a).ok() == serde_json::to_value(b).ok()
}

#[derive(Debug, Clone)]
pub struct Draft {
    /// The layout as it was read from disk.
    pub original: Layout,
    /// The layout with the edits.
    pub edited: Layout,
}

impl Draft {
    pub fn new(layout: Layout) -> Self {
        Self {
            original: layout.clone(),
            edited: layout,
        }
    }

    pub fn is_dirty(&self) -> bool {
        !same_layout(&self.original, &self.edited)
    }

    /// Set (or, with an empty text, clear) window `i`'s launch command
    /// override. A text that is the command restore would run without an
    /// override clears it too: the field starts out holding that command,
    /// and confirming it unchanged must not freeze it into an override
    /// that later changes to how windows are relaunched would not reach.
    /// Returns whether anything changed.
    pub fn set_command(&mut self, i: usize, text: &str) -> bool {
        let Some(w) = self.edited.windows.get_mut(i) else {
            return false;
        };
        let new = normalize_command(text).filter(|t| Some(t) != recorded_command(w).as_ref());
        let changed = w.launch.command != new;
        w.launch.command = new;
        changed
    }

    pub fn set_disabled(&mut self, i: usize, disabled: bool) -> bool {
        let Some(w) = self.edited.windows.get_mut(i) else {
            return false;
        };
        let changed = w.disabled != disabled;
        w.disabled = disabled;
        changed
    }

    pub fn shift_workspace(&mut self, i: usize, delta: i32) -> bool {
        let Some(w) = self.edited.windows.get_mut(i) else {
            return false;
        };
        if w.workspace_id <= 0 {
            return false;
        }
        let next = (w.workspace_id + delta).max(1);
        if next == w.workspace_id {
            return false;
        }
        w.workspace_id = next;
        w.workspace_name = next.to_string();
        true
    }

    /// Move window `i` directly onto `ws_id` / `ws_name` (and optionally
    /// update its target monitor when dragged onto a workspace on another
    /// display), retiling the target workspace's non-floating windows cleanly
    /// within the target monitor's logical bounds so cross-monitor drags never
    /// clip to an edge sliver.
    pub fn move_to_workspace(
        &mut self,
        i: usize,
        ws_id: i32,
        ws_name: &str,
        monitor: Option<&str>,
    ) -> bool {
        let Some(w) = self.edited.windows.get_mut(i) else {
            return false;
        };
        let prev_ws = w.workspace_id;
        let prev_mon = w.monitor.clone();
        let mon_changed = monitor.is_some_and(|m| !m.is_empty() && w.monitor != m);
        if w.workspace_id == ws_id && w.workspace_name == ws_name && !mon_changed {
            return false;
        }
        // Inherit the target workspace's tiled layout (e.g. `scrolling` vs
        // `dwindle`) when moving into an existing workspace.
        let target_layout = self
            .edited
            .windows
            .iter()
            .enumerate()
            .filter(|(idx, other)| *idx != i && other.workspace_id == ws_id)
            .find_map(|(_, other)| other.tiled_layout.clone());
        if let Some(w) = self.edited.windows.get_mut(i) {
            w.workspace_id = ws_id;
            w.workspace_name = ws_name.to_string();
            if let Some(m) = monitor.filter(|m| !m.is_empty()) {
                w.monitor = m.to_string();
            }
            if let Some(tl) = target_layout {
                w.tiled_layout = Some(tl);
            }
        }
        let target_mon = self.edited.windows[i].monitor.clone();
        let is_floating = self.edited.windows[i].floating;

        let bounds_for =
            |monitors: &[encore::model::MonitorInfo], name: &str| -> (i32, i32, i32, i32) {
                if let Some(m) = monitors
                    .iter()
                    .find(|m| m.name == name && m.width > 0 && m.height > 0)
                {
                    let s = if m.scale > 0.0 { m.scale } else { 1.0 };
                    let (lw, lh) = if m.transform % 2 == 1 {
                        (
                            (m.height as f32 / s).round() as i32,
                            (m.width as f32 / s).round() as i32,
                        )
                    } else {
                        (
                            (m.width as f32 / s).round() as i32,
                            (m.height as f32 / s).round() as i32,
                        )
                    };
                    (m.x, m.y, lw.max(320), lh.max(240))
                } else {
                    (0, 0, 1920, 1080)
                }
            };

        if is_floating {
            let (mx, my, mw, mh) = bounds_for(&self.edited.monitors, &target_mon);
            if let Some(w) = self.edited.windows.get_mut(i) {
                let sw = w.size[0].clamp(120, (mw - 24).max(120));
                let sh = w.size[1].clamp(100, (mh - 48).max(100));
                w.size = [sw, sh];
                w.at = [mx + (mw - sw) / 2, my + (mh - sh) / 2];
            }
        } else {
            self.retile_workspace(ws_id, &target_mon, Some(i), &bounds_for);
            if prev_ws != ws_id {
                self.retile_workspace(prev_ws, &prev_mon, None, &bounds_for);
            }
        }
        true
    }

    /// Recompute clean preview rectangles for tiled windows on `ws_id` inside
    /// `mon_name`'s logical bounds after drag-and-drop moves.
    ///
    /// For `scrolling` workspaces, preserve existing columns' widths (and give
    /// a newly dropped window the workspace's column width or half the monitor)
    /// so `restore_scrolling_widths` never squishes 3+ columns into 1/N width.
    fn retile_workspace(
        &mut self,
        ws_id: i32,
        mon_name: &str,
        moved_idx: Option<usize>,
        bounds_for: &impl Fn(&[encore::model::MonitorInfo], &str) -> (i32, i32, i32, i32),
    ) {
        let idxs: Vec<usize> = self
            .edited
            .windows
            .iter()
            .enumerate()
            .filter(|(_, w)| w.workspace_id == ws_id && !w.floating && !w.disabled)
            .map(|(idx, _)| idx)
            .collect();
        if idxs.is_empty() {
            return;
        }
        let (mx, my, mw, mh) = bounds_for(&self.edited.monitors, mon_name);
        let pad = 8;
        let gap = 8;
        let rx0 = mx + pad;
        let ry0 = my + 32;
        let rw0 = (mw - 2 * pad).max(100);
        let rh0 = (mh - 32 - pad).max(100);

        let is_scrolling = idxs.iter().any(|&idx| {
            self.edited
                .windows
                .get(idx)
                .and_then(|w| w.tiled_layout.as_deref())
                == Some("scrolling")
        });

        let n = idxs.len();
        if is_scrolling {
            let default_col_w = ((rw0 - gap) / 2).max(200);
            let peer_col_w = idxs
                .iter()
                .copied()
                .filter(|&idx| Some(idx) != moved_idx)
                .find_map(|idx| {
                    let w = self.edited.windows.get(idx)?.size[0];
                    (w >= 160 && w <= rw0).then_some(w)
                })
                .unwrap_or(default_col_w);
            let mut cur_x = rx0;
            for &win_idx in &idxs {
                if let Some(w) = self.edited.windows.get_mut(win_idx) {
                    let cw = if Some(win_idx) == moved_idx || w.size[0] < 160 || w.size[0] > rw0 {
                        peer_col_w
                    } else {
                        w.size[0]
                    };
                    w.at = [cur_x, ry0];
                    w.size = [cw, rh0];
                    cur_x += cw + gap;
                }
            }
            return;
        }

        let mut rx = rx0;
        let mut ry = ry0;
        let mut rw = rw0;
        let mut rh = rh0;
        for (pos, &win_idx) in idxs.iter().enumerate() {
            let last = pos + 1 == n;
            let (wx, wy, ww, wh) = if last {
                (rx, ry, rw, rh)
            } else if rw >= rh {
                let half = (rw - gap) / 2;
                let rect = (rx, ry, half.max(40), rh);
                rx += half + gap;
                rw = (rw - half - gap).max(40);
                rect
            } else {
                let half = (rh - gap) / 2;
                let rect = (rx, ry, rw, half.max(40));
                ry += half + gap;
                rh = (rh - half - gap).max(40);
                rect
            };
            if let Some(w) = self.edited.windows.get_mut(win_idx) {
                w.at = [wx, wy];
                w.size = [ww, wh];
            }
        }
    }

    pub fn set_on_enter(&mut self, text: &str) -> bool {
        let next = normalize_command(text);
        let changed = self.edited.on_enter != next;
        self.edited.on_enter = next;
        changed
    }

    pub fn set_on_leave(&mut self, text: &str) -> bool {
        let next = normalize_command(text);
        let changed = self.edited.on_leave != next;
        self.edited.on_leave = next;
        changed
    }

    pub fn toggle_floating(&mut self, i: usize) -> bool {
        let Some(w) = self.edited.windows.get_mut(i) else {
            return false;
        };
        w.floating = !w.floating;
        true
    }

    pub fn toggle_pinned(&mut self, i: usize) -> bool {
        let Some(w) = self.edited.windows.get_mut(i) else {
            return false;
        };
        w.pinned = !w.pinned;
        true
    }

    pub fn cycle_fullscreen(&mut self, i: usize) -> bool {
        let Some(w) = self.edited.windows.get_mut(i) else {
            return false;
        };
        w.fullscreen = match w.fullscreen {
            0 => 1,
            1 => 2,
            _ => 0,
        };
        true
    }

    pub fn toggle_relaunch_foreground(&mut self, i: usize) -> bool {
        let Some(t) = self
            .edited
            .windows
            .get_mut(i)
            .and_then(|w| w.launch.terminal.as_mut())
        else {
            return false;
        };
        if t.foreground.is_none() {
            return false;
        }
        t.relaunch_foreground = !t.relaunch_foreground;
        true
    }

    pub fn toggle_desktop_relaunch(&mut self, i: usize) -> bool {
        let Some(d) = self
            .edited
            .windows
            .get_mut(i)
            .and_then(|w| w.launch.desktop.as_mut())
        else {
            return false;
        };
        d.relaunch = !d.relaunch;
        true
    }

    pub fn toggle_herdr_pane(&mut self, window_idx: usize, pane_idx: usize) -> bool {
        let Some(pane) = self
            .edited
            .windows
            .get_mut(window_idx)
            .and_then(|w| w.launch.herdr.as_mut())
            .and_then(|h| h.panes.get_mut(pane_idx))
        else {
            return false;
        };
        pane.disabled = !pane.disabled;
        true
    }

    pub fn remove_window(&mut self, i: usize) -> bool {
        if i >= self.edited.windows.len() {
            return false;
        }
        self.edited.windows.remove(i);
        true
    }

    pub fn add_window(&mut self, w: WindowEntry) {
        self.edited.windows.push(w);
        self.edited
            .windows
            .sort_by_key(|w| (w.workspace_id, w.at));
    }

    /// Whether window `i` differs from what is on disk.
    pub fn window_changed(&self, i: usize) -> bool {
        match (self.original.windows.get(i), self.edited.windows.get(i)) {
            (Some(a), Some(b)) => serde_json::to_value(a).ok() != serde_json::to_value(b).ok(),
            (None, Some(_)) => true,
            _ => false,
        }
    }

    /// How many windows differ from what is on disk (including removed ones).
    pub fn changed_windows(&self) -> usize {
        let modified = (0..self.edited.windows.len())
            .filter(|&i| self.window_changed(i))
            .count();
        let removed = self
            .original
            .windows
            .len()
            .saturating_sub(self.edited.windows.len());
        modified + removed
    }
}

/// Write a draft's edits to `dir`, if the file there still holds what the
/// draft was made from. The file keeps its `saved_at` (when the session was
/// captured). Returns the path written.
pub fn save_draft(dir: &Path, draft: &Draft) -> Result<PathBuf> {
    let name = &draft.edited.name;
    if let Some(why) = auto_layout(name) {
        bail!("`{name}` is not saved from the editor: {why}");
    }
    let on_disk = store::load_in(dir, name)
        .with_context(|| format!("`{name}` can no longer be read; edits not saved"))?;
    if !same_layout(&on_disk, &draft.original) {
        bail!("`{name}` was changed on disk since it was loaded; edits not saved (Discard, then edit again)");
    }
    store::save_in(dir, &draft.edited)
}

/// The new name typed for layout `from`, checked: a valid name, a
/// different one, and not one the watcher writes (a layout renamed to
/// `last` would be replaced within a minute).
pub fn rename_target(from: &str, text: &str) -> Result<String> {
    let to = text.trim();
    store::validate(to)?;
    if to == from {
        bail!("`{from}` already has that name");
    }
    if auto_layout(to).is_some() {
        bail!("`{to}` is written by `encore watch`; pick another name");
    }
    Ok(to.to_string())
}

/// Name for a copy of `name` made at `stamp` (e.g. `20261113-101500`).
pub fn copy_name(name: &str, stamp: &str) -> String {
    let suffix = format!("-copy-{stamp}");
    let keep = 64usize.saturating_sub(suffix.len());
    let base: String = name.chars().take(keep).collect();
    format!("{base}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore::model::{Launch, SCHEMA};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "encore-ui-test-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn layout(name: &str) -> Layout {
        let w = |class: &str| WindowEntry {
            class: class.into(),
            initial_class: class.into(),
            workspace_id: 1,
            workspace_name: "1".into(),
            launch: Launch {
                argv: vec![class.into()],
                ..Default::default()
            },
            ..Default::default()
        };
        Layout {
            schema: SCHEMA,
            name: name.into(),
            saved_at: chrono::Utc::now(),
            monitors: Vec::new(),
            windows: vec![w("kitty"), w("firefox")],
            on_enter: None,
            on_leave: None,
        }
    }

    #[test]
    fn commands_are_trimmed_and_empty_clears() {
        assert_eq!(
            normalize_command("  foot -e nvim \n"),
            Some("foot -e nvim".into())
        );
        assert_eq!(normalize_command("   "), None);
        assert_eq!(normalize_command(""), None);
    }

    #[test]
    fn dirty_follows_the_edits_and_undoing_them_cleans() {
        let mut d = Draft::new(layout("work"));
        assert!(!d.is_dirty());
        assert!(d.set_command(0, " foot "));
        assert_eq!(d.edited.windows[0].launch.command.as_deref(), Some("foot"));
        assert!(!d.set_command(0, "foot"), "same text is no change");
        assert!(d.set_disabled(1, true));
        assert!(d.is_dirty());
        assert_eq!(d.changed_windows(), 2);
        assert!(d.window_changed(0) && d.window_changed(1));
        // Back to what is on disk: clean again.
        d.set_command(0, "");
        d.set_disabled(1, false);
        assert!(!d.is_dirty());
        assert_eq!(d.changed_windows(), 0);
        // Out of range is ignored.
        assert!(!d.set_command(9, "x") && !d.set_disabled(9, true));
    }

    #[test]
    fn confirming_the_recorded_command_sets_no_override() {
        let mut d = Draft::new(layout("work"));
        let recorded = recorded_command(&d.edited.windows[0]).unwrap();
        assert_eq!(recorded, "kitty");
        assert!(!d.set_command(0, &format!(" {recorded} ")));
        assert!(d.edited.windows[0].launch.command.is_none());
        // With an override set, putting the recorded command back clears it.
        d.set_command(0, "foot");
        assert_eq!(recorded_command(&d.edited.windows[0]).unwrap(), "kitty");
        assert!(d.set_command(0, "kitty"));
        assert!(d.edited.windows[0].launch.command.is_none());
    }

    #[test]
    fn save_writes_the_edits_and_keeps_saved_at() {
        let tmp = TempDir::new();
        let l = layout("work");
        store::save_in(&tmp.0, &l).unwrap();
        let mut d = Draft::new(store::load_in(&tmp.0, "work").unwrap());
        d.set_command(0, "foot");
        d.set_disabled(1, true);
        save_draft(&tmp.0, &d).unwrap();
        let back = store::load_in(&tmp.0, "work").unwrap();
        assert_eq!(back.windows[0].launch.command.as_deref(), Some("foot"));
        assert!(back.windows[1].disabled);
        assert_eq!(back.saved_at, l.saved_at);
        // Clearing the override writes it back as absent.
        let mut d = Draft::new(back);
        d.set_command(0, " ");
        save_draft(&tmp.0, &d).unwrap();
        assert!(store::load_in(&tmp.0, "work").unwrap().windows[0]
            .launch
            .command
            .is_none());
    }

    #[test]
    fn save_refuses_a_file_changed_or_removed_since_it_was_read() {
        let tmp = TempDir::new();
        store::save_in(&tmp.0, &layout("work")).unwrap();
        let mut d = Draft::new(store::load_in(&tmp.0, "work").unwrap());
        d.set_disabled(0, true);
        // `encore save work` from a terminal in the meantime.
        let newer = layout("work");
        store::save_in(&tmp.0, &newer).unwrap();
        let err = format!("{:#}", save_draft(&tmp.0, &d).unwrap_err());
        assert!(err.contains("changed on disk"), "{err}");
        assert!(!store::load_in(&tmp.0, "work").unwrap().windows[0].disabled);
        // Deleted in the meantime: not recreated.
        store::delete_in(&tmp.0, "work").unwrap();
        assert!(save_draft(&tmp.0, &d).is_err());
        assert!(store::load_in(&tmp.0, "work").is_err());
    }

    #[test]
    fn auto_layouts_are_not_edited() {
        assert!(auto_layout("last").is_some());
        assert!(auto_layout("last-1").is_some() && auto_layout("last-3").is_some());
        assert!(auto_layout("last-4").is_none() && auto_layout("work").is_none());
        let tmp = TempDir::new();
        store::save_in(&tmp.0, &layout("last")).unwrap();
        let mut d = Draft::new(store::load_in(&tmp.0, "last").unwrap());
        d.set_disabled(0, true);
        assert!(save_draft(&tmp.0, &d).is_err());
    }

    #[test]
    fn rename_targets_are_checked() {
        assert_eq!(rename_target("work", "  desk ").unwrap(), "desk");
        assert!(rename_target("work", "work").is_err());
        assert!(rename_target("work", "").is_err());
        assert!(rename_target("work", "a/b").is_err());
        assert!(rename_target("work", "last").is_err());
        assert!(rename_target("work", "last-2").is_err());
        // Renaming the auto layout away is fine.
        assert_eq!(rename_target("last", "kept").unwrap(), "kept");
    }

    #[test]
    fn copy_names_are_valid() {
        assert_eq!(
            copy_name("last", "20261113-101500"),
            "last-copy-20261113-101500"
        );
        let long = copy_name(&"x".repeat(64), "20261113-101500");
        assert_eq!(long.len(), 64);
        assert!(store::validate(&long).is_ok());
    }

    #[test]
    fn move_to_workspace_retiles_cross_monitor_drag_without_sliver() {
        let mut l = layout("work");
        l.monitors = vec![
            encore::model::MonitorInfo {
                id: 0,
                name: "eDP-1".into(),
                width: 2400,
                height: 1600,
                x: 0,
                y: 0,
                scale: 1.6,
                transform: 0,
                active_workspace_id: Some(6),
                active_workspace_name: Some("6".into()),
                focused: true,
            },
            encore::model::MonitorInfo {
                id: 1,
                name: "DP-2".into(),
                width: 3840,
                height: 2160,
                x: 1500,
                y: 0,
                scale: 1.5,
                transform: 0,
                active_workspace_id: Some(11),
                active_workspace_name: Some("11".into()),
                focused: false,
            },
        ];
        l.windows[0].workspace_id = 6;
        l.windows[0].workspace_name = "6".into();
        l.windows[0].monitor = "eDP-1".into();
        l.windows[0].at = [8, 32];
        l.windows[0].size = [1484, 960];

        l.windows[1].workspace_id = 11;
        l.windows[1].workspace_name = "11".into();
        l.windows[1].monitor = "DP-2".into();
        l.windows[1].at = [2784, 33];
        l.windows[1].size = [1269, 1400];

        let mut d = Draft::new(l);
        assert!(d.move_to_workspace(1, 6, "6", Some("eDP-1")));
        let left = &d.edited.windows[0];
        let right = &d.edited.windows[1];
        assert_eq!(right.workspace_id, 6);
        assert_eq!(right.monitor, "eDP-1");
        assert!(left.size[0] >= 700 && right.size[0] >= 700);
        assert!(right.at[0] > left.at[0] && right.at[0] + right.size[0] <= 1500);

        // Moving into a scrolling workspace inherits `scrolling` and lays out
        // full-height horizontal columns instead of a 2D dwindle split.
        let mut sl = layout("scroll");
        sl.windows[0].workspace_id = 12;
        sl.windows[0].workspace_name = "12".into();
        sl.windows[0].tiled_layout = Some("scrolling".into());
        sl.windows[1].workspace_id = 1;
        sl.windows[1].workspace_name = "1".into();
        sl.windows[1].tiled_layout = Some("dwindle".into());
        let mut third = sl.windows[0].clone();
        third.class = "ghostty".into();
        sl.windows.push(third);
        let mut sd = Draft::new(sl);
        assert!(sd.move_to_workspace(1, 12, "12", None));
        assert_eq!(sd.edited.windows[1].tiled_layout.as_deref(), Some("scrolling"));
        // All 3 windows share the same y & full height, laid out left-to-right,
        // preserving scrolling column width (~50% of monitor) rather than squishing to 1/3.
        assert_eq!(sd.edited.windows[0].at[1], sd.edited.windows[1].at[1]);
        assert_eq!(sd.edited.windows[1].at[1], sd.edited.windows[2].at[1]);
        assert_eq!(sd.edited.windows[0].size[1], sd.edited.windows[2].size[1]);
        assert!(sd.edited.windows[0].at[0] < sd.edited.windows[1].at[0]);
        assert!(sd.edited.windows[1].at[0] < sd.edited.windows[2].at[0]);
        assert!(
            sd.edited.windows[0].size[0] >= 900 && sd.edited.windows[1].size[0] >= 900,
            "scrolling columns should keep ~half-screen width, got {:?}",
            sd.edited.windows.iter().map(|w| w.size[0]).collect::<Vec<_>>()
        );
    }

    #[test]
    fn shift_workspace_ignores_special_workspace_with_zero_id() {
        let mut l = layout("spec");
        l.windows[0].workspace_id = 0;
        l.windows[0].workspace_name = "special:minimized".into();
        let mut d = Draft::new(l);
        assert!(!d.shift_workspace(0, 1));
        assert!(!d.shift_workspace(0, -1));
        assert_eq!(d.edited.windows[0].workspace_id, 0);
        assert_eq!(d.edited.windows[0].workspace_name, "special:minimized");
    }
}
