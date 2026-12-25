//! Gecko-family browser support (Firefox, Zen Browser, LibreWolf, Floorp,
//! Waterfox, Mullvad Browser).
//!
//! Mirrors Chromium-family support in [`crate::browser`]:
//! - Detects active profile directories from `argv` (`--profile`, `-profile`)
//!   or live `/proc/<pid>/fd/*` symlinks (`.parentlock` / `places.sqlite`),
//!   covering both XDG (`~/.config/mozilla/firefox/...`) and legacy
//!   (`~/.mozilla/firefox/...`, `~/.zen/...`, `~/.librewolf/...`) paths.
//! - Checks `<profile>/prefs.js` (and `user.js`) for
//!   `browser.startup.page == 3` ("Open previous windows and tabs"). When
//!   enabled, Encore treats secondary windows of the same Gecko process as
//!   session-restored (launching once instead of opening extra blank windows)
//!   and relies on title-settling placement to route each window to its saved
//!   workspace and monitor.
//! - Cleans relaunch argv (stripping `--new-window`, `--browser`, `--new-tab`,
//!   and stale URLs) and preserves `--profile <dir>` when running a non-default
//!   or multi-profile instance.

use crate::terminal::unwrap_program_name;
use std::fs;
use std::path::{Path, PathBuf};

/// Executable basenames belonging to Gecko-family browsers.
const GECKO_BINARIES: &[&str] = &[
    "firefox",
    "firefox-bin",
    "firefox-esr",
    "firefox-developer-edition",
    "firefox-nightly",
    "zen",
    "zen-bin",
    "zen-browser",
    "zen-twilight",
    "zen-twilight-bin",
    "zen-alpha",
    "zen-beta",
    "librewolf",
    "librewolf-bin",
    "floorp",
    "floorp-bin",
    "waterfox",
    "waterfox-bin",
    "mullvad-browser",
];

/// Whether any candidate program name belongs to a Gecko-family browser.
pub fn is_gecko_browser(programs: &[&str]) -> bool {
    programs.iter().any(|p| {
        let base = unwrap_program_name(p).to_ascii_lowercase();
        GECKO_BINARIES.contains(&base.as_str())
    })
}

/// Extract `--profile <dir>` / `--profile=<dir>` / `-profile <dir>` from argv.
pub fn profile_from_argv(argv: &[String]) -> Option<PathBuf> {
    let mut i = 1;
    while i < argv.len() {
        let a = argv[i].as_str();
        if let Some(rest) = a
            .strip_prefix("--profile=")
            .or_else(|| a.strip_prefix("-profile="))
        {
            if !rest.is_empty() {
                return Some(PathBuf::from(rest));
            }
        } else if matches!(a, "--profile" | "-profile") {
            if let Some(val) = argv.get(i + 1).filter(|v| !v.is_empty() && !v.starts_with('-')) {
                return Some(PathBuf::from(val));
            }
            i += 1;
        }
        i += 1;
    }
    None
}

/// Extract the active Gecko profile directory from `/proc/<pid>/fd/*` symlink
/// targets. Every running Gecko browser holds an open FD on
/// `<profile-dir>/.parentlock` (and `places.sqlite`).
pub fn profile_from_fd_targets<'a>(targets: impl IntoIterator<Item = &'a str>) -> Option<PathBuf> {
    let mut from_places: Option<PathBuf> = None;
    let mut from_other_db: Option<PathBuf> = None;
    for target in targets {
        if let Some(dir) = target.strip_suffix("/.parentlock") {
            if !dir.is_empty() {
                return Some(PathBuf::from(dir));
            }
        }
        if from_places.is_none() {
            if let Some(dir) = target
                .strip_suffix("/places.sqlite")
                .or_else(|| target.strip_suffix("/places.sqlite-wal"))
            {
                if !dir.is_empty() {
                    from_places = Some(PathBuf::from(dir));
                }
            }
        }
        if from_other_db.is_none() {
            if let Some(dir) = target
                .strip_suffix("/cookies.sqlite")
                .or_else(|| target.strip_suffix("/favicons.sqlite"))
            {
                if !dir.is_empty() {
                    from_other_db = Some(PathBuf::from(dir));
                }
            }
        }
    }
    from_places.or(from_other_db)
}

/// Detect the active profile directory of a running Gecko process `pid`.
pub fn detect_profile_dir(pid: i32, argv: &[String]) -> Option<PathBuf> {
    if let Some(p) = profile_from_argv(argv) {
        return Some(p);
    }
    if pid <= 0 {
        return None;
    }
    let dir = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    let targets: Vec<String> = dir
        .flatten()
        .filter_map(|e| fs::read_link(e.path()).ok())
        .filter_map(|p| p.into_os_string().into_string().ok())
        .collect();
    profile_from_fd_targets(targets.iter().map(String::as_str))
}

/// Parse `user_pref("browser.startup.page", <n>);` from Firefox `prefs.js` or
/// `user.js` text. Returns `Some(3)` when "Open previous windows and tabs" is
/// enabled.
pub fn parse_startup_page_pref(text: &str) -> Option<i32> {
    let mut found = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("user_pref(") {
            continue;
        }
        let Some(rest) = trimmed
            .strip_prefix("user_pref(\"browser.startup.page\"")
            .or_else(|| trimmed.strip_prefix("user_pref('browser.startup.page'"))
        else {
            continue;
        };
        let Some((_, after_comma)) = rest.split_once(',') else {
            continue;
        };
        let digits: String = after_comma
            .trim()
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        if let Ok(n) = digits.parse::<i32>() {
            found = Some(n);
        }
    }
    found
}

/// Whether the Gecko profile at `profile_dir` has session restore enabled
/// (`browser.startup.page == 3`). Checks `user.js` over `prefs.js` (matching
/// Gecko's precedence).
pub fn session_restore_enabled(profile_dir: &Path) -> bool {
    let from_user = fs::read_to_string(profile_dir.join("user.js"))
        .ok()
        .and_then(|t| parse_startup_page_pref(&t));
    if let Some(val) = from_user {
        return val == 3;
    }
    fs::read_to_string(profile_dir.join("prefs.js"))
        .ok()
        .and_then(|t| parse_startup_page_pref(&t))
        == Some(3)
}

/// Build a clean primary relaunch `argv` for a Gecko browser:
/// - Strips transient window/tab launch flags (`--new-window`, `--browser`,
///   `--new-tab`, `-url`) and positional URLs (`http://`, `https://`, `data:`).
/// - Preserves any explicit `-P` / `--profile` flag, and appends `--profile
///   <dir>` when `force_profile` is provided and no profile flag is already
///   present in `argv`.
pub fn relaunch_argv(argv: &[String], force_profile: Option<&Path>) -> Vec<String> {
    relaunch_argv_with_options(argv, force_profile, false)
}

/// Like [`relaunch_argv`], additionally appending `--new-instance` when
/// `new_instance` is true (used when 2+ distinct Gecko profiles are open in
/// the same session so the second profile never hands off to the first via
/// Gecko's D-Bus/Wayland remote protocol).
pub fn relaunch_argv_with_options(
    argv: &[String],
    force_profile: Option<&Path>,
    new_instance: bool,
) -> Vec<String> {
    let Some((program, args)) = argv.split_first() else {
        return Vec::new();
    };
    let mut out = vec![program.clone()];
    let mut has_profile_flag = false;
    let mut has_isolation_flag = false;
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(
            a.as_str(),
            "--new-window" | "-new-window" | "--new-tab" | "-new-tab" | "-url" | "--url"
        ) {
            skip_next = true;
            continue;
        }
        if matches!(a.as_str(), "--browser" | "-browser") {
            continue;
        }
        if a.starts_with("--new-window=")
            || a.starts_with("--new-tab=")
            || a.starts_with("--url=")
            || (!a.starts_with('-') && (a.contains("://") || a.starts_with("data:")))
        {
            continue;
        }
        if matches!(a.as_str(), "-P" | "-p" | "--profile" | "-profile")
            || a.starts_with("--profile=")
            || a.starts_with("-profile=")
        {
            has_profile_flag = true;
        }
        if matches!(
            a.as_str(),
            "--new-instance" | "-new-instance" | "--no-remote" | "-no-remote"
        ) {
            has_isolation_flag = true;
        }
        out.push(a.clone());
    }
    if !has_profile_flag {
        if let Some(dir) = force_profile {
            if let Some(s) = dir.to_str().filter(|s| !s.is_empty()) {
                out.push("--profile".into());
                out.push(s.to_string());
            }
        }
    }
    if new_instance && !has_isolation_flag {
        out.push("--new-instance".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn recognizes_gecko_family_only() {
        assert!(is_gecko_browser(&["/usr/lib/firefox/firefox"]));
        assert!(is_gecko_browser(&["zen-browser"]));
        assert!(is_gecko_browser(&["librewolf"]));
        assert!(is_gecko_browser(&["floorp"]));
        assert!(!is_gecko_browser(&["google-chrome"]));
        assert!(!is_gecko_browser(&["zeditor"]));
    }

    #[test]
    fn extracts_profile_from_parentlock_and_places() {
        let fds = [
            "/home/u/.config/mozilla/firefox/abc.default-release/places.sqlite",
            "/home/u/.config/mozilla/firefox/abc.default-release/.parentlock",
        ];
        assert_eq!(
            profile_from_fd_targets(fds),
            Some(PathBuf::from(
                "/home/u/.config/mozilla/firefox/abc.default-release"
            ))
        );
        assert_eq!(
            profile_from_fd_targets(["/home/u/.zen/xyz.Default/places.sqlite-wal"]),
            Some(PathBuf::from("/home/u/.zen/xyz.Default"))
        );
    }

    #[test]
    fn parses_startup_page_pref_with_last_write_wins() {
        let prefs = r#"
user_pref("browser.startup.homepage", "about:home");
user_pref("browser.startup.page", 1);
user_pref("browser.startup.page", 3);
"#;
        assert_eq!(parse_startup_page_pref(prefs), Some(3));
        assert_eq!(
            parse_startup_page_pref(r#"user_pref("browser.startup.page", 1);"#),
            Some(1)
        );
        assert_eq!(parse_startup_page_pref(""), None);
    }

    #[test]
    fn cleans_relaunch_argv_and_injects_profile_when_requested() {
        let cleaned = relaunch_argv(
            &v(&[
                "/usr/lib/firefox/firefox",
                "--new-window",
                "https://example.com",
                "--browser",
                "https://another.example",
            ]),
            Some(Path::new("/home/u/.mozilla/firefox/work")),
        );
        assert_eq!(
            cleaned,
            v(&[
                "/usr/lib/firefox/firefox",
                "--profile",
                "/home/u/.mozilla/firefox/work"
            ])
        );

        // Already has -P: do not duplicate with --profile.
        let kept = relaunch_argv(
            &v(&["firefox", "-P", "work", "https://example.com"]),
            Some(Path::new("/home/u/.mozilla/firefox/work")),
        );
        assert_eq!(kept, v(&["firefox", "-P", "work"]));

        // Multi-profile mode injects --new-instance (without duplicating --no-remote).
        let multi = relaunch_argv_with_options(
            &v(&["/opt/zen-browser-bin/zen-bin"]),
            Some(Path::new("/home/u/.zen/work")),
            true,
        );
        assert_eq!(
            multi,
            v(&[
                "/opt/zen-browser-bin/zen-bin",
                "--profile",
                "/home/u/.zen/work",
                "--new-instance"
            ])
        );
        let multi_kept = relaunch_argv_with_options(
            &v(&["zen-bin", "-P", "personal", "--no-remote"]),
            Some(Path::new("/home/u/.zen/personal")),
            true,
        );
        assert_eq!(
            multi_kept,
            v(&["zen-bin", "-P", "personal", "--no-remote"])
        );
    }
}
