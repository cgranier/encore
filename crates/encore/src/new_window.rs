//! Commands that ask a running app for another window.
//!
//! Most apps that show several windows run them all in one process, and
//! relaunching that process's command line brings back one window. For the
//! apps in this table, capture records on each later window of the process
//! (each `secondary` one) a command that opens one more window, and restore
//! runs it once the first window is up (see [`crate::restore`]).
//!
//! The command opens a plain new window. Reopening what each window showed
//! would need it to be known per window at capture, and it is not for the
//! apps here: a window shares its process's command line and working
//! directory with the others, and `hyprctl clients` gives only a title,
//! which holds a display name (Nautilus shows a folder's name, not its
//! path) that cannot be turned back into a path reliably.

use crate::config::{class_matches, Config};
use crate::model::{NewWindow, WindowEntry};

/// Built-in commands, as (class pattern, argv). Only apps whose flag was
/// checked against the app itself or its source:
///
/// - Nautilus: `nautilus --help` lists `-w, --new-window  Always open a new
///   window for browsing specified URIs`; its desktop file's "New Window"
///   action runs `nautilus --new-window`. The window class is the app id,
///   `org.gnome.Nautilus`. Nautilus does not reopen windows by itself.
/// - Firefox: `--browser` opens a browser window
///   (`BrowserContentHandler.sys.mjs`: `handleFlag("browser")` calls
///   `openBrowserWindow`), and a running Firefox is handed the command line
///   of a second `firefox`. Not `--new-window`, which expects a URL there
///   (`handleFlagWithParam("new-window")`).
pub const BUILTIN: &[(&str, &[&str])] = &[
    ("org.gnome.Nautilus", &["nautilus", "--new-window"]),
    ("folio", &["folio"]),
    ("org.kde.dolphin", &["dolphin", "--new-window"]),
    ("thunar", &["thunar"]),
    ("nemo", &["nemo"]),
    ("org.gnome.TextEditor", &["gnome-text-editor", "--new-window"]),
    ("dev.zed.Zed", &["zeditor", "--new"]),
    ("code", &["code", "--new-window"]),
    ("Code", &["code", "--new-window"]),
    ("code-oss", &["code-oss", "--new-window"]),
    ("cursor", &["cursor", "--new-window"]),
    ("Cursor", &["cursor", "--new-window"]),
    ("codium", &["codium", "--new-window"]),
    ("VSCodium", &["codium", "--new-window"]),
    ("windsurf", &["windsurf", "--new-window"]),
    ("Windsurf", &["windsurf", "--new-window"]),
    ("sublime_text", &["subl", "-n"]),
    ("firefox", &["firefox", "--browser"]),
    ("zen", &["zen-browser", "--new-window"]),
    ("librewolf", &["librewolf", "--new-window"]),
];

/// How well `pattern` fits `class`: `None` for no match, otherwise higher
/// is better (an exact pattern over any `prefix*`, a longer prefix over a
/// shorter one).
fn fit(pattern: &str, class: &str) -> Option<usize> {
    if class.is_empty() || !class_matches(pattern, class) {
        None
    } else if pattern.ends_with('*') {
        Some(pattern.len() - 1)
    } else {
        Some(usize::MAX)
    }
}

/// The best fitting entry of `table` for a window's class or initial class.
fn best<'a, S: AsRef<str> + 'a>(
    table: impl IntoIterator<Item = (&'a str, &'a [S])>,
    class: &str,
    initial_class: &str,
) -> Option<&'a [S]> {
    let mut out: Option<(usize, &[S])> = None;
    for (p, argv) in table {
        if let Some(f) = fit(p, class).max(fit(p, initial_class)) {
            // On a tie the first entry stays.
            if out.is_none_or(|(g, _)| f > g) {
                out = Some((f, argv));
            }
        }
    }
    out.map(|(_, argv)| argv)
}

/// The command that opens another window of an app, by window class: the
/// config's `new_window_commands` first, then [`BUILTIN`]. A config entry
/// with an empty command turns the matching built-in off.
pub fn command_for(cfg: &Config, class: &str, initial_class: &str) -> Option<Vec<String>> {
    let user = cfg
        .new_window_commands
        .iter()
        .map(|(p, argv)| (p.as_str(), argv.as_slice()));
    if let Some(argv) = best(user, class, initial_class) {
        return (!argv.is_empty()).then(|| argv.to_vec());
    }
    best(BUILTIN.iter().copied(), class, initial_class)
        .map(|argv| argv.iter().map(|s| s.to_string()).collect())
}

/// Record a new-window command on each secondary window of an app in the
/// table. Terminal and browser windows are left alone: those are never
/// secondary (terminals, web apps) or come back through the browser's own
/// session restore (a browser's normal windows).
pub fn assign(windows: &mut [WindowEntry], cfg: &Config) {
    for w in windows.iter_mut() {
        if !w.secondary
            || w.launch.terminal.is_some()
            || w.launch.browser.is_some()
            || w.launch.new_window.is_some()
        {
            continue;
        }
        w.launch.new_window =
            command_for(cfg, &w.class, &w.initial_class).map(|argv| NewWindow { argv });
    }
}

/// Whether restore launches this entry's own window (a disabled entry or one
/// with no command aside). A secondary window is launched when it has a
/// new-window command or a user `command` override; otherwise it is left to
/// the window that shares its process. `encore watch` uses the same rule to
/// decide which windows are expected back.
pub fn relaunched(w: &WindowEntry) -> bool {
    !w.secondary || w.launch.command.is_some() || w.launch.new_window.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::BrowserWindow;
    use crate::model::Launch;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    fn cfg(toml: &str) -> Config {
        Config::parse(toml).unwrap()
    }

    #[test]
    fn builtins_by_class() {
        let c = Config::default();
        assert_eq!(
            command_for(&c, "org.gnome.Nautilus", "org.gnome.Nautilus"),
            Some(v(&["nautilus", "--new-window"]))
        );
        assert_eq!(
            command_for(&c, "firefox", ""),
            Some(v(&["firefox", "--browser"]))
        );
        // Whole-class match, case-sensitive.
        assert_eq!(command_for(&c, "Firefox", ""), None);
        assert_eq!(command_for(&c, "firefoxdeveloperedition", ""), None);
        assert_eq!(command_for(&c, "com.anthropic.Claude", ""), None);
        // The initial class is enough.
        assert_eq!(
            command_for(&c, "renamed", "org.gnome.Nautilus"),
            Some(v(&["nautilus", "--new-window"]))
        );
    }

    #[test]
    fn config_adds_overrides_and_disables() {
        let c = cfg(r#"
            [new_window_commands]
            "code" = ["code", "--new-window"]
            "dev.zed.*" = ["zeditor", "--new"]
            "dev.zed.Zed-Preview" = ["zeditor-preview", "--new"]
            "org.gnome.Nautilus" = ["nautilus", "-w"]
            "firefox" = []
        "#);
        assert_eq!(
            command_for(&c, "code", "code"),
            Some(v(&["code", "--new-window"]))
        );
        // The exact pattern wins over the prefix.
        assert_eq!(
            command_for(&c, "dev.zed.Zed-Preview", ""),
            Some(v(&["zeditor-preview", "--new"]))
        );
        assert_eq!(
            command_for(&c, "dev.zed.Zed", ""),
            Some(v(&["zeditor", "--new"]))
        );
        assert_eq!(
            command_for(&c, "org.gnome.Nautilus", ""),
            Some(v(&["nautilus", "-w"]))
        );
        assert_eq!(command_for(&c, "firefox", ""), None);
    }

    #[test]
    fn longer_prefix_wins() {
        let c = cfg(r#"
            [new_window_commands]
            "app*" = ["a"]
            "app.long*" = ["b"]
        "#);
        assert_eq!(command_for(&c, "app.longer", ""), Some(v(&["b"])));
        assert_eq!(command_for(&c, "app.x", ""), Some(v(&["a"])));
        assert_eq!(command_for(&c, "", ""), None);
    }

    fn entry(class: &str, pid: i32, secondary: bool) -> WindowEntry {
        WindowEntry {
            class: class.into(),
            initial_class: class.into(),
            pid,
            secondary,
            launch: Launch {
                argv: v(&["/usr/bin/x"]),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn assign_only_to_secondary_windows_of_known_apps() {
        let mut browser = entry("firefox", 3, true);
        browser.launch.browser = Some(BrowserWindow::Normal);
        let mut ws = vec![
            entry("org.gnome.Nautilus", 1, false),
            entry("org.gnome.Nautilus", 1, true),
            entry("com.anthropic.Claude", 2, true),
            browser,
            entry("firefox", 4, true),
        ];
        assign(&mut ws, &Config::default());
        let cmds: Vec<Option<String>> = ws
            .iter()
            .map(|w| w.launch.new_window.as_ref().map(|n| n.argv.join(" ")))
            .collect();
        assert_eq!(
            cmds,
            vec![
                None,
                Some("nautilus --new-window".into()),
                None,
                None,
                Some("firefox --browser".into())
            ]
        );
        let flags: Vec<bool> = ws.iter().map(relaunched).collect();
        assert_eq!(flags, vec![true, true, false, false, true]);
    }

    #[test]
    fn command_override_makes_a_secondary_window_relaunched() {
        let mut w = entry("com.anthropic.Claude", 2, true);
        assert!(!relaunched(&w));
        w.launch.command = Some("claude-desktop".into());
        assert!(relaunched(&w));
    }
}
