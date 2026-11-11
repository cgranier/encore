//! The on-disk shape of a saved layout.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Current schema version. Bump when the shape changes incompatibly.
pub const SCHEMA: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Layout {
    pub schema: u32,
    pub name: String,
    pub saved_at: DateTime<Utc>,
    pub monitors: Vec<MonitorInfo>,
    pub windows: Vec<WindowEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: i32,
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
    pub scale: f32,
    pub transform: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowEntry {
    pub class: String,
    pub initial_class: String,
    pub title: String,
    pub workspace_id: i32,
    pub workspace_name: String,
    /// Monitor name (e.g. `DP-1`), resolved from the numeric id at capture.
    pub monitor: String,
    pub floating: bool,
    pub pinned: bool,
    pub fullscreen: i32,
    pub at: [i32; 2],
    pub size: [i32; 2],
    pub pid: i32,
    /// How to relaunch this window. Derived from `/proc/<pid>` at capture;
    /// editable afterwards from the UI.
    pub launch: Launch,
    /// Windows sharing a process with an earlier entry (e.g. a second browser
    /// window). They are not launched again; recorded for the UI only.
    #[serde(default)]
    pub secondary: bool,
    /// Set from the UI to skip this window on restore without deleting it.
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Launch {
    /// argv as read from `/proc/<pid>/cmdline`. Empty when the process was gone.
    pub argv: Vec<String>,
    /// Working directory from `/proc/<pid>/cwd`, if readable.
    pub cwd: Option<String>,
    /// Optional override. When set, this exact shell command is used instead
    /// of `argv`/`cwd`.
    #[serde(default)]
    pub command: Option<String>,
}

impl Launch {
    /// Shell command that recreates the process, or `None` if we know nothing.
    pub fn shell_command(&self) -> Option<String> {
        if let Some(cmd) = &self.command {
            return Some(cmd.clone());
        }
        if self.argv.is_empty() {
            return None;
        }
        let exec = self.argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
        Some(match &self.cwd {
            Some(cwd) => format!("cd {} && exec {exec}", shell_quote(cwd)),
            None => exec,
        })
    }
}

/// Quote a string for POSIX sh.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}
