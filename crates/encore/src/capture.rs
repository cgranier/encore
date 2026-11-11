//! Build a `Layout` from the live Hyprland state.

use crate::hypr;
use crate::model::{Launch, Layout, MonitorInfo, WindowEntry, SCHEMA};
use anyhow::Result;
use std::collections::HashSet;
use std::fs;

/// Window classes never captured. The UI skips itself; add more via config later.
const IGNORED_CLASSES: &[&str] = &["encore-ui"];

fn read_launch(pid: i32) -> Launch {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let mut argv: Vec<String> = raw
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    // Chromium and Electron rewrite their cmdline with spaces instead of NUL
    // separators, so the whole command arrives as one argument. Split it,
    // using /proc/<pid>/exe to keep an executable path that itself has spaces.
    if let [single] = argv.as_slice() {
        if single.contains(' ') {
            // A binary replaced while running reads as "<path> (deleted)".
            let exe = fs::read_link(format!("/proc/{pid}/exe"))
                .ok()
                .map(|p| p.to_string_lossy().trim_end_matches(" (deleted)").to_string());
            argv = match exe {
                Some(exe) if single.starts_with(&exe) => {
                    let rest = single[exe.len()..].split_whitespace().map(str::to_string);
                    std::iter::once(exe).chain(rest).collect()
                }
                _ => single.split_whitespace().map(str::to_string).collect(),
            };
        }
    }
    let cwd = fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    Launch { argv, cwd, command: None }
}

pub fn snapshot(name: &str) -> Result<Layout> {
    let monitors = hypr::monitors()?;
    let clients = hypr::clients()?;

    let monitor_name = |id: i32| {
        monitors
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.name.clone())
            .unwrap_or_default()
    };

    let mut seen_pids = HashSet::new();
    let mut windows = Vec::new();
    for c in clients {
        if !c.mapped || c.hidden {
            continue;
        }
        // Special (scratchpad) workspaces have negative ids. Skip them for now.
        if c.workspace.id < 0 {
            continue;
        }
        if IGNORED_CLASSES.contains(&c.class.as_str()) {
            continue;
        }
        let secondary = !seen_pids.insert(c.pid);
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
            launch: read_launch(c.pid),
            secondary,
            disabled: false,
        });
    }
    windows.sort_by_key(|w| (w.workspace_id, w.at));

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
            })
            .collect(),
        windows,
    })
}
