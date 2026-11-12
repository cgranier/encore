//! The on-disk shape of a saved layout.

use crate::browser::{self, BrowserWindow};
use crate::terminal::{self, TerminalKind};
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    /// Windows another entry already relaunches (e.g. a second normal window
    /// of a browser, which the browser's session restore brings back). They
    /// are not launched again; recorded for the UI only.
    #[serde(default)]
    pub secondary: bool,
    /// Set from the UI to skip this window on restore without deleting it.
    #[serde(default)]
    pub disabled: bool,
    /// Tiled layout of the window's workspace at capture (`dwindle`,
    /// `master`, ...). Restore only rebuilds the tiling of dwindle
    /// workspaces. Absent in layouts saved before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiled_layout: Option<String>,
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
    /// Set for terminal emulators: what ran inside the terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<TerminalHint>,
    /// Set for windows of Chromium-family browsers, whose process is shared by
    /// all windows: what this particular window is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserWindow>,
}

/// What ran inside a terminal window at capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalHint {
    pub kind: TerminalKind,
    /// Working directory of the shell in the terminal's pty. The relaunch
    /// opens the terminal here instead of where the terminal itself started.
    /// `None` when the shell could not be told apart from those of other
    /// windows of the same terminal process.
    #[serde(default)]
    pub shell_cwd: Option<String>,
    /// Name of the shell (the pty's session leader), e.g. `bash`.
    #[serde(default)]
    pub shell: Option<String>,
    /// The program in the pty's foreground, when it is not the shell.
    /// Always recorded; relaunched only with `relaunch_foreground`.
    #[serde(default)]
    pub foreground: Option<ForegroundProcess>,
    /// Relaunch `foreground` inside the terminal. Set at capture from the
    /// config's `relaunch_foreground` allowlist.
    #[serde(default)]
    pub relaunch_foreground: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundProcess {
    /// File name of argv[0] (or the kernel's `comm`), e.g. `nvim`.
    pub name: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

impl Launch {
    /// The argv a relaunch runs: `argv`, adjusted per window for terminals
    /// (shell directory, optional foreground program) and browsers (this
    /// window's `--app=`, or none for a normal window).
    pub fn effective_argv(&self) -> Vec<String> {
        if let Some(t) = &self.terminal {
            let run = t
                .foreground
                .as_ref()
                .filter(|_| t.relaunch_foreground)
                .map(|f| f.argv.as_slice());
            return terminal::relaunch_argv(t.kind, &self.argv, t.shell_cwd.as_deref(), run);
        }
        if let Some(b) = &self.browser {
            return browser::relaunch_argv(&self.argv, b);
        }
        self.argv.clone()
    }

    /// Directory the relaunch starts in.
    pub fn effective_cwd(&self) -> Option<&str> {
        self.terminal
            .as_ref()
            .and_then(|t| t.shell_cwd.as_deref())
            .or(self.cwd.as_deref())
    }

    /// Shell command that recreates the process, or `None` if we know nothing.
    /// This is the one place a captured window becomes a command; restore and
    /// the UI both call it.
    pub fn shell_command(&self) -> Option<String> {
        if let Some(cmd) = &self.command {
            return Some(cmd.clone());
        }
        let argv = self.effective_argv();
        if argv.is_empty() {
            return None;
        }
        let exec = argv
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        Some(match self.effective_cwd() {
            Some(cwd) => format!("cd {} && exec {exec}", shell_quote(cwd)),
            None => exec,
        })
    }
}

/// Quote a string for POSIX sh.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::UrlSource;

    /// A window as written by the first released capture (schema 1, before
    /// `terminal`/`browser` existed and with `secondary`/`disabled` absent).
    const OLD_LAYOUT: &str = r#"{
      "schema": 1,
      "name": "last",
      "saved_at": "2026-11-01T10:00:00Z",
      "monitors": [{"id": 0, "name": "DP-1", "width": 2560, "height": 1440, "x": 0, "y": 0, "scale": 1.0, "transform": 0}],
      "windows": [{
        "class": "Alacritty", "initial_class": "Alacritty", "title": "~",
        "workspace_id": 1, "workspace_name": "1", "monitor": "DP-1",
        "floating": false, "pinned": false, "fullscreen": 0,
        "at": [0, 0], "size": [100, 100], "pid": 5102,
        "launch": {"argv": ["alacritty", "--working-directory=/home/u"], "cwd": "/home/u"}
      }]
    }"#;

    #[test]
    fn old_layout_deserializes_unchanged() {
        let layout: Layout = serde_json::from_str(OLD_LAYOUT).unwrap();
        let w = &layout.windows[0];
        assert!(!w.secondary && !w.disabled && w.tiled_layout.is_none());
        assert!(
            w.launch.terminal.is_none() && w.launch.browser.is_none() && w.launch.command.is_none()
        );
        assert_eq!(
            w.launch.shell_command().as_deref(),
            Some("cd /home/u && exec alacritty --working-directory=/home/u")
        );
    }

    #[test]
    fn new_fields_round_trip_and_stay_out_when_unset() {
        let mut layout: Layout = serde_json::from_str(OLD_LAYOUT).unwrap();
        let plain = serde_json::to_string(&layout).unwrap();
        assert!(
            !plain.contains("\"terminal\"")
                && !plain.contains("\"browser\"")
                && !plain.contains("tiled_layout")
        );
        layout.windows[0].tiled_layout = Some("dwindle".into());
        let back: Layout = serde_json::from_str(&serde_json::to_string(&layout).unwrap()).unwrap();
        assert_eq!(back.windows[0].tiled_layout.as_deref(), Some("dwindle"));
        layout.windows[0].tiled_layout = None;

        layout.windows[0].launch.terminal = Some(TerminalHint {
            kind: TerminalKind::Alacritty,
            shell_cwd: Some("/home/u/p".into()),
            shell: Some("bash".into()),
            foreground: Some(ForegroundProcess {
                name: "nvim".into(),
                argv: vec!["nvim".into()],
                cwd: None,
            }),
            relaunch_foreground: false,
        });
        let mut second = layout.windows[0].clone();
        second.launch.terminal = None;
        second.launch.browser = Some(BrowserWindow::WebApp {
            url: "https://x.com/".into(),
            url_source: UrlSource::Desktop,
            profile: None,
        });
        layout.windows.push(second);
        let json = serde_json::to_string_pretty(&layout).unwrap();
        assert!(json.contains("\"kind\": \"alacritty\"") && json.contains("\"kind\": \"web_app\""));
        let back: Layout = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.windows[0].launch.terminal,
            layout.windows[0].launch.terminal
        );
        assert_eq!(
            back.windows[1].launch.browser,
            layout.windows[1].launch.browser
        );
    }

    #[test]
    fn command_override_wins() {
        let launch = Launch {
            argv: vec!["alacritty".into()],
            command: Some("foot".into()),
            browser: Some(BrowserWindow::Normal),
            ..Default::default()
        };
        assert_eq!(launch.shell_command().as_deref(), Some("foot"));
        assert_eq!(Launch::default().shell_command(), None);
    }

    #[test]
    fn quoting() {
        let launch = Launch {
            argv: vec!["/opt/Grok Bot/grok-bot".into(), "--title=it's".into()],
            cwd: Some("/home/u".into()),
            ..Default::default()
        };
        assert_eq!(
            launch.shell_command().as_deref(),
            Some("cd /home/u && exec '/opt/Grok Bot/grok-bot' '--title=it'\\''s'")
        );
    }
}
