//! Relaunch the windows of a layout.
//!
//! Each window is launched through Hyprland's `exec` dispatcher with inline
//! window rules (`exec [workspace 3 silent; float; ...] cmd`), so Hyprland
//! itself places the window when it maps. That avoids racing on window events.

use crate::hypr;
use crate::model::{Layout, WindowEntry};
use anyhow::Result;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Options {
    /// Print what would run without running it.
    pub dry_run: bool,
    /// Pause between launches so apps don't all start at once.
    pub stagger: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self { dry_run: false, stagger: Duration::from_millis(250) }
    }
}

#[derive(Debug, Clone)]
pub struct Report {
    pub launched: Vec<String>,
    pub skipped: Vec<(String, String)>,
}

/// Build the inline rule list for `exec`.
pub fn rules_for(w: &WindowEntry) -> String {
    let mut rules = vec![format!("workspace {} silent", w.workspace_id)];
    if !w.monitor.is_empty() {
        rules.push(format!("monitor {}", w.monitor));
    }
    if w.floating {
        rules.push("float".into());
        rules.push(format!("size {} {}", w.size[0], w.size[1]));
        rules.push(format!("move {} {}", w.at[0], w.at[1]));
    }
    if w.pinned {
        rules.push("pin".into());
    }
    if w.fullscreen == 2 {
        rules.push("fullscreen".into());
    } else if w.fullscreen == 1 {
        rules.push("maximize".into());
    }
    rules.join("; ")
}

pub fn restore(layout: &Layout, opts: &Options) -> Result<Report> {
    // Keep `encore watch` from autosaving while windows are still mapping.
    let _guard = if opts.dry_run { None } else { Some(crate::guard::RestoreGuard::acquire()?) };
    let mut report = Report { launched: Vec::new(), skipped: Vec::new() };
    for w in &layout.windows {
        let label = if w.title.is_empty() { w.class.clone() } else { format!("{} ({})", w.class, w.title) };
        if w.disabled {
            report.skipped.push((label, "disabled".into()));
            continue;
        }
        if w.secondary {
            report.skipped.push((label, "shares a process with an earlier window".into()));
            continue;
        }
        let Some(cmd) = w.launch.shell_command() else {
            report.skipped.push((label, "no launch command recorded".into()));
            continue;
        };
        let rules = rules_for(w);
        if opts.dry_run {
            println!("exec [{rules}] {cmd}");
        } else {
            hypr::exec_with_rules(&rules, &cmd)?;
            thread::sleep(opts.stagger);
        }
        report.launched.push(label);
    }
    Ok(report)
}
