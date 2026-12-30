//! User configuration from `$XDG_CONFIG_HOME/encore/config.toml`
//! (default `~/.config/encore/config.toml`).
//!
//! Every key is optional; a missing file means all defaults. A list given in
//! the file replaces the default list rather than extending it, so copy the
//! defaults you want to keep. Class patterns match the whole window class,
//! case-sensitively; a trailing `*` makes a pattern match any class starting
//! with what comes before it.
//!
//! ```toml
//! # Windows never captured.
//! ignore_classes = ["encore-ui", "org.omarchy.screensaver"]
//! # Capture windows on special (scratchpad) workspaces.
//! capture_special_workspaces = true
//! # Windows treated as terminal emulators.
//! terminal_classes = ["Alacritty", "kitty", "com.mitchellh.ghostty", "foot"]
//! # Programs that are relaunched inside their terminal on restore when they
//! # were in the foreground at capture (matched on the program's file name).
//! relaunch_foreground = ["nvim", "btop"]
//! # Before relaunching a Chromium-family browser, mark its profiles as
//! # cleanly exited so it restores its tabs without the "Restore pages?"
//! # prompt. Only done while that browser is not running.
//! mark_browser_clean_exit = true
//!
//! # Commands that open one more window of an app whose windows share one
//! # process, run on restore for its second and later windows once the
//! # first is up. Keyed by class pattern; added to the built-in entries
//! # (`org.gnome.Nautilus`, `firefox`), replacing one with the same
//! # pattern. An empty command turns a built-in off. `hyprctl clients`
//! # shows an app's class.
//! [new_window_commands]
//! "code" = ["code", "--new-window"]
//! "firefox" = []
//! ```
//!
//! `encore prepare-exit` never sends SIGTERM to apps on its do-not-signal
//! list (see [`DEFAULT_NEVER_SIGNAL`]). The two keys below edit that list
//! instead of replacing it, so built-in entries added later still apply:
//!
//! ```toml
//! # Added to the built-in list. Matched against the window class and the
//! # program's file name (argv[0], executable, kernel name).
//! never_signal = ["blender", "krita"]
//! # Built-in entries to drop, by their exact text.
//! signal_anyway = ["gimp*"]
//! ```

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Transient windows Omarchy opens for itself, plus Encore's own window.
/// Only windows that are never worth reopening belong here.
pub const DEFAULT_IGNORE_CLASSES: &[&str] = &[
    "encore-ui",
    // Fullscreen screensaver (omarchy-launch-screensaver / omarchy-arcade-screensavers).
    "org.omarchy.screensaver",
    "omarchy-screensaver",
    // Quickshell / Omarchy shell overlays and plugin preview windows.
    "org.quickshell",
    // The fastfetch "About" popup (omarchy-launch-about).
    "org.omarchy.about",
    // Floating terminal for package install/remove and other one-off menu actions.
    "org.omarchy.terminal",
    // Webcam overlay (omarchy-webcam-overlay), one class per size preset.
    "WebcamOverlay-*",
    // Captive portal sign-in; closes itself once the network is up.
    "chrome-ping.omacom.io__*",
    // File pickers, screen-share and permission dialogs.
    "xdg-desktop-portal-gtk",
    "xdg-desktop-portal-hyprland",
    "xdg-desktop-portal-kde",
    "xdg-desktop-portal-gnome",
    "hyprland-share-picker",
    "hyprpolkitagent",
    "polkit-gnome-authentication-agent-1",
    "org.kde.polkit-kde-authentication-agent-1",
    // One-off Omarchy update popups (note: `org.omarchy.agent` sessions launched
    // from the Omarchy Agents widget are long-lived coding sessions and ARE captured).
    "org.omarchy.update*",
    // File-manager quick-look previews and choosers.
    "org.gnome.NautilusPreviewer",
    "folio-chooser",
    "folio-preview",
    // Nested Hyprland that draws Omarchy's agent desktop. Restoring it
    // without Omarchy's private bus and without unsetting NOTIFY_SOCKET
    // can stop the person's session (see capture::is_agent_desktop_window).
    "aquamarine",
];

/// Transient popup window titles never worth reopening after reboot.
pub const DEFAULT_IGNORE_TITLES: &[&str] = &[
    "Picture-in-Picture",
    "Picture in picture",
    "Open File*",
    "Open Folder*",
    "Save File*",
    "Save As*",
    "Choose Files*",
    "Select Folder*",
];

/// Apps `encore prepare-exit` never sends SIGTERM to: on SIGTERM they quit
/// without the save prompt a window close shows, so unsaved work is lost
/// (or, for LibreOffice, left to its crash recovery). Their windows are left
/// to the normal logout/shutdown, which closes them one by one. Matched like
/// class patterns, against the window class and the program's file names:
/// LibreOffice runs as `soffice.bin` with classes `libreoffice-writer`,
/// `soffice`, ...; GIMP as `gimp`, `gimp-2.10` or `gimp-3.0` with class
/// `gimp` or `Gimp-2.10`.
pub const DEFAULT_NEVER_SIGNAL: &[&str] = &[
    "soffice*",
    "libreoffice*",
    "gimp*",
    "Gimp*",
    "inkscape*",
    "krita*",
    "blender*",
    "kdenlive*",
    "audacity*",
    "obs",
    "com.obsproject.Studio",
];

/// Terminal emulators. Mirrors the `terminal` tag of Omarchy's window rules
/// (default/hypr/apps/terminals.lua), which also covers the TUIs Omarchy
/// launches under their own app ids (`org.omarchy.btop`, `TUI.float`, ...).
pub const DEFAULT_TERMINAL_CLASSES: &[&str] = &[
    "Alacritty",
    "kitty",
    "com.mitchellh.ghostty",
    "foot",
    "footclient",
    "org.codeberg.dnkl.foot",
    "wezterm",
    "org.wezfurlong.wezterm",
    "Rio",
    "com.raphamorim.rio",
    "contour",
    "org.contourterminal.Contour",
    "org.gnome.Ptyxis",
    "org.gnome.Console",
    "org.kde.konsole",
    "dev.warp.Warp",
    "org.omarchy.*",
    "TUI.*",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Window classes (or `prefix*` patterns) that are never captured.
    pub ignore_classes: Vec<String>,
    /// Window titles (or `prefix*` patterns) that are never captured (e.g.
    /// `"Picture-in-Picture"`, `"Open Files"`). Empty by default.
    pub ignore_titles: Vec<String>,
    /// Capture windows on special (scratchpad) workspaces such as `special:magic`.
    pub capture_special_workspaces: bool,
    /// Window classes (or `prefix*` patterns) treated as terminal emulators.
    pub terminal_classes: Vec<String>,
    /// Foreground programs relaunched inside their terminal on restore.
    /// Empty by default: only the shell's directory is restored.
    pub relaunch_foreground: Vec<String>,
    /// Extra environment variable names preserved from `/proc/<pid>/environ`
    /// on capture and set again on restore (in addition to `CAPTURED_ENV`).
    pub capture_env: Vec<String>,
    /// Per-app extra environment variable names preserved from
    /// `/proc/<pid>/environ` on capture, keyed by window class or desktop
    /// entry ID pattern (`prefix*` globs supported). Prefer this over global
    /// `capture_env` for runtime library vars like `LD_LIBRARY_PATH`.
    pub app_capture_env: BTreeMap<String, Vec<String>>,
    /// Window classes or desktop entry IDs (`prefix*` globs supported) whose
    /// matched `.desktop` entry should be used for relaunch instead of
    /// replaying `/proc/<pid>/cmdline` (useful for wrapper-launched apps).
    pub desktop_relaunch: Vec<String>,
    /// When `true`, if raw `argv` fails the ELF dynamic-loader preflight
    /// (`library_load_error`) and the entry has an unambiguous, distinct,
    /// verified `.desktop` entry without unpreserved document arguments,
    /// fall back to that desktop entry once instead of failing.
    pub desktop_fallback_on_loader_error: bool,
    /// Set `profile.exit_type` to `Normal` in each profile of a
    /// Chromium-family browser before restore relaunches it (see
    /// [`crate::profile`]).
    pub mark_browser_clean_exit: bool,
    /// Per class pattern, the argv that opens another window of an app
    /// whose windows share one process. Merged over
    /// [`crate::new_window::BUILTIN`]; empty by default.
    pub new_window_commands: BTreeMap<String, Vec<String>>,
    /// Patterns added to [`DEFAULT_NEVER_SIGNAL`].
    pub never_signal: Vec<String>,
    /// Entries of [`DEFAULT_NEVER_SIGNAL`] to drop (exact text).
    pub signal_anyway: Vec<String>,
    /// Automatically maintain per-monitor-topology layouts (`profile-<monitors>`)
    /// and reflow open windows when monitors are connected or disconnected.
    pub auto_monitor_profiles: bool,
    /// Automatically reattach `tmux` and `zellij` sessions running inside
    /// terminals on restore (`tmux new-session -A -s ...` / `zellij attach -c ...`).
    pub reattach_multiplexers: bool,
    /// Capture and resume interactive sessions inside local Herdr panes via
    /// `hc` (and cleanly park `herdr-core` on `encore prepare-exit`).
    pub restore_herdr_sessions: bool,
    /// Preserve each workspace's `dwindle` split tree and ratios across
    /// workspace layout mode switches (`dwindle` <-> `scrolling`/`master`/`floating`).
    pub preserve_dwindle_across_modes: bool,
    /// Warn (and pause `encore prepare-exit` / power menu exit) when a local
    /// coding agent is actively working or a high-signal foreground command
    /// (migration, build, package update, transfer) is running.
    pub warn_before_exit: bool,
    /// Extra foreground command names (or `prefix*` patterns) treated as busy
    /// by `encore check-busy` / `encore prepare-exit` in addition to the
    /// built-in migration/build/package/transfer commands.
    pub busy_commands: Vec<String>,
    /// Default milliseconds to wait between window launches during restore or
    /// switch when `--stagger` is not passed on the CLI (default: 250).
    pub restore_stagger_ms: u64,
    /// Optional delay in seconds before the post-boot hook launches the first
    /// window (useful for apps that depend on a local backend/gateway service
    /// finishing startup after login; default: 0).
    pub post_boot_delay_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ignore_classes: DEFAULT_IGNORE_CLASSES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            ignore_titles: DEFAULT_IGNORE_TITLES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            capture_special_workspaces: true,
            terminal_classes: DEFAULT_TERMINAL_CLASSES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            relaunch_foreground: Vec::new(),
            capture_env: Vec::new(),
            app_capture_env: BTreeMap::new(),
            desktop_relaunch: Vec::new(),
            desktop_fallback_on_loader_error: false,
            mark_browser_clean_exit: true,
            new_window_commands: BTreeMap::new(),
            never_signal: Vec::new(),
            signal_anyway: Vec::new(),
            auto_monitor_profiles: true,
            reattach_multiplexers: true,
            restore_herdr_sessions: true,
            preserve_dwindle_across_modes: true,
            warn_before_exit: true,
            busy_commands: Vec::new(),
            restore_stagger_ms: 250,
            post_boot_delay_secs: 0,
        }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// Load from `path`; a missing file yields the defaults.
    pub fn load_from(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Load from the standard location.
    pub fn load() -> Result<Self> {
        Self::load_from(&config_path())
    }

    /// Save atomically to `path` (mode 0600, creating parent dirs if needed).
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)
                .with_context(|| format!("creating {}", dir.display()))?;
        }
        let text = toml::to_string_pretty(self).context("serializing config")?;
        let dir = path.parent().unwrap_or(Path::new("."));
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
        let res = (|| -> std::io::Result<()> {
            let _ = fs::remove_file(&tmp);
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, path)
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("writing {}", path.display()));
        }
        Ok(())
    }

    /// Save to the standard location (`~/.config/encore/config.toml`).
    pub fn save(&self) -> Result<()> {
        self.save_to(&config_path())
    }

    pub fn is_ignored(&self, class: &str) -> bool {
        self.ignore_classes.iter().any(|p| class_matches(p, class))
    }

    pub fn is_title_ignored(&self, title: &str) -> bool {
        !title.is_empty() && self.ignore_titles.iter().any(|p| class_matches(p, title))
    }

    pub fn is_terminal(&self, class: &str) -> bool {
        self.terminal_classes
            .iter()
            .any(|p| class_matches(p, class))
    }

    /// The effective do-not-signal list: the built-in entries not named in
    /// `signal_anyway`, then `never_signal`.
    pub fn never_signal_patterns(&self) -> Vec<String> {
        DEFAULT_NEVER_SIGNAL
            .iter()
            .map(|s| s.to_string())
            .filter(|p| !self.signal_anyway.contains(p))
            .chain(self.never_signal.iter().cloned())
            .collect()
    }

    /// Whether a foreground program may be relaunched. Matches the file name
    /// of its argv[0] or its kernel `comm` name (supporting trailing `*` globs).
    pub fn may_relaunch(&self, names: &[&str]) -> bool {
        self.relaunch_foreground
            .iter()
            .any(|p| names.iter().any(|n| !n.is_empty() && class_matches(p, n)))
    }

    /// Whether a window matching `class`, `initial_class`, or `desktop_id` is
    /// opted into launching through its matched `.desktop` entry.
    pub fn prefers_desktop_relaunch(
        &self,
        class: &str,
        initial_class: &str,
        desktop_id: Option<&str>,
    ) -> bool {
        self.desktop_relaunch.iter().any(|pat| {
            (!class.is_empty() && class_matches(pat, class))
                || (!initial_class.is_empty() && class_matches(pat, initial_class))
                || desktop_id.is_some_and(|id| !id.is_empty() && class_matches(pat, id))
        })
    }

    /// Merged extra environment variable names to capture for a window
    /// (global `capture_env` plus any matching `app_capture_env` entries).
    pub fn extra_capture_env_for(
        &self,
        class: &str,
        initial_class: &str,
        desktop_id: Option<&str>,
    ) -> Vec<String> {
        let mut out = self.capture_env.clone();
        for (pat, vars) in &self.app_capture_env {
            let matched = (!class.is_empty() && class_matches(pat, class))
                || (!initial_class.is_empty() && class_matches(pat, initial_class))
                || desktop_id.is_some_and(|id| !id.is_empty() && class_matches(pat, id));
            if matched {
                for v in vars {
                    if !out.contains(v) {
                        out.push(v.clone());
                    }
                }
            }
        }
        out
    }
}

/// Whole-string match, with a trailing `*` matching any suffix.
pub fn class_matches(pattern: &str, class: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => class.starts_with(prefix),
        None => pattern == class,
    }
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("encore")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_file_is_absent() {
        let dir = std::env::temp_dir().join(format!("encore-config-test-{}", std::process::id()));
        let cfg = Config::load_from(&dir.join("missing.toml")).unwrap();
        assert_eq!(cfg, Config::default());
        assert!(cfg.capture_special_workspaces);
        assert!(cfg.relaunch_foreground.is_empty());
        assert!(cfg.mark_browser_clean_exit);
        assert!(cfg.is_ignored("encore-ui"));
        assert!(cfg.is_ignored("WebcamOverlay-small"));
        assert!(cfg.is_ignored("chrome-ping.omacom.io__-Default"));
        assert!(cfg.is_ignored("hyprland-share-picker"));
        assert!(cfg.is_ignored("aquamarine"));
        assert!(cfg.is_ignored("org.omarchy.update"));
        assert!(!cfg.is_ignored("org.omarchy.agent"));
        assert!(cfg.is_terminal("org.omarchy.agent"));
        assert!(cfg.is_title_ignored("Picture-in-Picture"));
        assert!(cfg.is_title_ignored("Save File - Chromium"));
        assert!(!cfg.is_title_ignored("encore - Visual Studio Code"));
        assert!(!cfg.is_ignored("chromium"));
        assert!(!cfg.is_ignored("org.omarchy.btop"));
        assert!(cfg.is_terminal("Alacritty"));
        assert!(cfg.is_terminal("org.omarchy.btop"));
        assert!(cfg.is_terminal("TUI.float"));
        assert!(!cfg.is_terminal("alacritty"));
        assert!(!cfg.is_terminal("chromium"));
    }

    #[test]
    fn empty_file_is_all_defaults() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let cfg = Config::parse(
            "relaunch_foreground = [\"nvim\", \"btop\"]\ncapture_special_workspaces = false\n",
        )
        .unwrap();
        assert_eq!(cfg.relaunch_foreground, vec!["nvim", "btop"]);
        assert!(!cfg.capture_special_workspaces);
        assert_eq!(cfg.ignore_classes, Config::default().ignore_classes);
        assert_eq!(cfg.terminal_classes, Config::default().terminal_classes);
        assert!(cfg.may_relaunch(&["nvim", "nvim"]));
        assert!(cfg.may_relaunch(&["", "btop"]));
        assert!(!cfg.may_relaunch(&["bash", "bash"]));
    }

    #[test]
    fn clean_exit_marking_can_be_turned_off() {
        let cfg = Config::parse("mark_browser_clean_exit = false").unwrap();
        assert!(!cfg.mark_browser_clean_exit);
        assert_eq!(cfg.ignore_classes, Config::default().ignore_classes);
        assert!(Config::parse("mark_browser_clean_exit = \"no\"").is_err());
    }

    #[test]
    fn lists_replace_defaults() {
        let cfg = Config::parse("ignore_classes = [\"steam*\"]\nterminal_classes = [\"wezterm\"]")
            .unwrap();
        assert!(cfg.is_ignored("steam_app_123"));
        assert!(!cfg.is_ignored("encore-ui"));
        assert!(cfg.is_terminal("wezterm"));
        assert!(!cfg.is_terminal("Alacritty"));
    }

    #[test]
    fn new_window_commands_table() {
        assert!(Config::default().new_window_commands.is_empty());
        let cfg = Config::parse(
            "[new_window_commands]\n\"code\" = [\"code\", \"--new-window\"]\n\"firefox\" = []\n",
        )
        .unwrap();
        assert_eq!(
            cfg.new_window_commands["code"],
            vec!["code", "--new-window"]
        );
        assert!(cfg.new_window_commands["firefox"].is_empty());
        assert_eq!(cfg.ignore_classes, Config::default().ignore_classes);
        assert!(Config::parse("[new_window_commands]\ncode = \"code -n\"").is_err());
    }

    #[test]
    fn never_signal_list_is_edited_not_replaced() {
        let d = Config::default().never_signal_patterns();
        assert_eq!(d, DEFAULT_NEVER_SIGNAL);
        let cfg = Config::parse(
            "never_signal = [\"blender\"]\nsignal_anyway = [\"gimp*\", \"not-there\"]",
        )
        .unwrap();
        let p = cfg.never_signal_patterns();
        assert!(p.contains(&"blender".to_string()));
        assert!(p.contains(&"soffice*".to_string()));
        assert!(!p.contains(&"gimp*".to_string()));
        assert!(p.contains(&"Gimp*".to_string()));
        assert!(Config::parse("never_signal = \"blender\"").is_err());
    }

    #[test]
    fn rejects_unknown_keys_and_bad_types() {
        assert!(Config::parse("ignore_class = [\"x\"]").is_err());
        assert!(Config::parse("capture_special_workspaces = \"yes\"").is_err());
    }

    #[test]
    fn load_reports_parse_errors_with_path() {
        let dir = std::env::temp_dir().join(format!("encore-config-bad-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, "ignore_classes = 3").unwrap();
        let err = Config::load_from(&path).unwrap_err();
        assert!(format!("{err:#}").contains("config.toml"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pattern_matching() {
        assert!(class_matches("foo", "foo"));
        assert!(!class_matches("foo", "foobar"));
        assert!(class_matches("foo*", "foobar"));
        assert!(class_matches("*", "anything"));
    }

    #[test]
    fn warn_before_exit_and_busy_commands() {
        let def = Config::default();
        assert!(def.warn_before_exit);
        assert!(def.busy_commands.is_empty());

        let cfg = Config::parse(
            "warn_before_exit = false\nbusy_commands = [\"my-deploy*\", \"db-sync\"]\n",
        )
        .unwrap();
        assert!(!cfg.warn_before_exit);
        assert_eq!(cfg.busy_commands, vec!["my-deploy*", "db-sync"]);
        assert!(Config::parse("warn_before_exit = \"no\"").is_err());
    }

    #[test]
    fn restore_timing_defaults_and_overrides() {
        let def = Config::default();
        assert_eq!(def.restore_stagger_ms, 250);
        assert_eq!(def.post_boot_delay_secs, 0);

        let cfg = Config::parse("restore_stagger_ms = 1500\npost_boot_delay_secs = 25\n").unwrap();
        assert_eq!(cfg.restore_stagger_ms, 1500);
        assert_eq!(cfg.post_boot_delay_secs, 25);
        assert!(Config::parse("restore_stagger_ms = -1").is_err());
    }

    #[test]
    fn per_app_desktop_relaunch_and_capture_env() {
        let def = Config::default();
        assert!(def.desktop_relaunch.is_empty());
        assert!(def.app_capture_env.is_empty());
        assert!(!def.desktop_fallback_on_loader_error);

        let cfg = Config::parse(
            r#"
capture_env = ["GLOBAL_VAR"]
desktop_relaunch = ["calibre-*", "org.example.App"]
desktop_fallback_on_loader_error = true

[app_capture_env]
"calibre-ebook-viewer" = ["CALIBRE_QT_PREFIX", "LD_LIBRARY_PATH", "GLOBAL_VAR"]
"org.example.*" = ["EXAMPLE_HOME"]
"#,
        )
        .unwrap();

        assert!(cfg.desktop_fallback_on_loader_error);
        assert!(cfg.prefers_desktop_relaunch("calibre-ebook-viewer", "", None));
        assert!(cfg.prefers_desktop_relaunch("foo", "", Some("org.example.App")));
        assert!(!cfg.prefers_desktop_relaunch("firefox", "firefox", Some("firefox")));

        let env_calibre = cfg.extra_capture_env_for("calibre-ebook-viewer", "", None);
        assert_eq!(
            env_calibre,
            vec!["GLOBAL_VAR", "CALIBRE_QT_PREFIX", "LD_LIBRARY_PATH"]
        );
        let env_other = cfg.extra_capture_env_for("firefox", "firefox", None);
        assert_eq!(env_other, vec!["GLOBAL_VAR"]);
        let env_by_desktop = cfg.extra_capture_env_for("win", "win", Some("org.example.Viewer"));
        assert_eq!(env_by_desktop, vec!["GLOBAL_VAR", "EXAMPLE_HOME"]);
    }
}
