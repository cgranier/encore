//! Chromium-family browsers: one process owns every window, normal browser
//! windows and `--app=<url>` web app windows alike, so the process argv alone
//! cannot relaunch each window. Capture classifies each window by its class
//! and records what it needs; `relaunch_argv` builds that window's command.
//!
//! Web app windows get a class Chromium derives from the URL:
//! `<prefix>-<host>_<path>-<profile>`, with `/` in the path replaced by `_`
//! (e.g. `https://x.com/` -> `chrome-x.com__-Default`). The URL is recovered,
//! most exact first, from the process's own `--app=` (when it encodes to the
//! window's class), from the desktop files that launch web apps (Omarchy's
//! `omarchy-launch-webapp <url>` or a plain `--app=<url>`), and finally by
//! decoding the class. Decoding is lossy: the scheme is assumed to be
//! https, port, query and fragment are not in the class at all, and an `_`
//! that was in the path comes back as `/`.
//!
//! Pure; `capture` reads the files and the process.

use serde::{Deserialize, Serialize};

/// Executable file names of Chromium-family browsers. Electron apps embed
/// Chromium too but have their own executables and are left alone.
const BROWSERS: &[&str] = &[
    "chromium",
    "chromium-browser",
    "ungoogled-chromium",
    "chrome",
    "google-chrome",
    "google-chrome-stable",
    "google-chrome-beta",
    "google-chrome-unstable",
    "google-chrome-canary",
    "brave",
    "brave-browser",
    "brave-browser-beta",
    "brave-browser-nightly",
    "brave-origin",
    "msedge",
    "microsoft-edge",
    "microsoft-edge-stable",
    "microsoft-edge-beta",
    "microsoft-edge-dev",
    "vivaldi",
    "vivaldi-bin",
    "vivaldi-stable",
    "vivaldi-snapshot",
    "opera",
    "opera-beta",
    "opera-developer",
    "helium",
    "helium-browser",
    "thorium",
    "thorium-browser",
];

pub fn is_chromium_browser(program_names: &[&str]) -> bool {
    program_names
        .iter()
        .any(|n| BROWSERS.contains(&crate::terminal::unwrap_program_name(n)))
}

/// Default user-data directory of the browser at `program` (an executable
/// path), relative to the config home Chromium uses (`$CHROME_CONFIG_HOME`,
/// else `$XDG_CONFIG_HOME`, else `~/.config`). `None` for a program that is
/// not a known browser. Release channels share an executable name and differ
/// in the directory it is installed in (`/opt/google/chrome-beta/chrome`),
/// so the parent directory decides the channel where there is one.
pub fn default_user_data_dir(program: &str) -> Option<&'static str> {
    let path = program.trim_end_matches(" (deleted)");
    let name = crate::terminal::unwrap_program_name(path);
    let parent = path
        .rsplit_once('/')
        .map(|(dir, _)| crate::terminal::basename(dir))
        .unwrap_or("");
    let dir = match name {
        "chromium" | "chromium-browser" | "ungoogled-chromium" => "chromium",
        "google-chrome-beta" => "google-chrome-beta",
        "google-chrome-unstable" | "google-chrome-canary" => "google-chrome-unstable",
        "chrome" | "google-chrome" | "google-chrome-stable" => match parent {
            "chrome-beta" => "google-chrome-beta",
            "chrome-unstable" => "google-chrome-unstable",
            p if p.starts_with("helium") => "net.imput.helium",
            _ => "google-chrome",
        },
        "brave-browser-beta" => "BraveSoftware/Brave-Browser-Beta",
        "brave-browser-nightly" => "BraveSoftware/Brave-Browser-Nightly",
        "brave" | "brave-browser" => match parent {
            "brave-beta" => "BraveSoftware/Brave-Browser-Beta",
            "brave-nightly" => "BraveSoftware/Brave-Browser-Nightly",
            _ => "BraveSoftware/Brave-Browser",
        },
        "brave-origin" => match parent {
            "brave-origin-beta" => "BraveSoftware/Brave-Origin-Beta",
            "brave-origin-nightly" => "BraveSoftware/Brave-Origin-Nightly",
            _ => "BraveSoftware/Brave-Origin",
        },
        "microsoft-edge-beta" => "microsoft-edge-beta",
        "microsoft-edge-dev" => "microsoft-edge-dev",
        "msedge" | "microsoft-edge" | "microsoft-edge-stable" => match parent {
            "msedge-beta" => "microsoft-edge-beta",
            "msedge-dev" => "microsoft-edge-dev",
            _ => "microsoft-edge",
        },
        "vivaldi-snapshot" => "vivaldi-snapshot",
        "vivaldi" | "vivaldi-bin" | "vivaldi-stable" => match parent {
            "vivaldi-snapshot" => "vivaldi-snapshot",
            _ => "vivaldi",
        },
        "opera" => "opera",
        "opera-beta" => "opera-beta",
        "opera-developer" => "opera-developer",
        "helium" | "helium-browser" => "net.imput.helium",
        "thorium" | "thorium-browser" => "thorium",
        _ => return None,
    };
    Some(dir)
}

/// Where a web app URL came from, most exact first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UrlSource {
    /// The browser process's own `--app=` argument.
    Process,
    /// A desktop file that launches this web app.
    Desktop,
    /// Decoded from the window class (lossy).
    Class,
}

/// What a window of a Chromium-family browser is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserWindow {
    /// An ordinary browser window. The browser's own session restore brings
    /// its tabs back, so one launch per profile is enough.
    Normal,
    /// `--app=<url>` window.
    WebApp {
        url: String,
        url_source: UrlSource,
        /// Profile directory from the class, when it is not `Default`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    /// Installed web app (`--app-id=<id>`).
    InstalledApp {
        app_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
}

/// A web app class split into its parts.
#[derive(Debug, PartialEq, Eq)]
pub struct AppClass<'a> {
    pub prefix: &'a str,
    /// `<host>_<path with / as _>`, or a 32-letter installed app id.
    pub app_name: &'a str,
    pub profile: &'a str,
}

/// Split `chrome-x.com__-Default` into prefix, app name and profile.
/// Ordinary browser classes (`chromium`, `brave-browser`, `google-chrome`)
/// have no app name and give `None`.
pub fn parse_app_class(class: &str) -> Option<AppClass<'_>> {
    // Installed Chromium PWAs sometimes report `crx_<32-char-id>` without a
    // browser prefix or profile suffix.
    if let Some(id) = class.strip_prefix("crx_") {
        if is_app_id(id) {
            return Some(AppClass {
                prefix: "crx",
                app_name: id,
                profile: "Default",
            });
        }
    }
    let (prefix, rest) = class.split_once('-')?;
    if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let (app_name, profile) = rest.rsplit_once('-')?;
    if app_name.is_empty() || profile.is_empty() {
        return None;
    }
    let is_url_app = app_name.split_once('_').is_some_and(|(host, _)| {
        !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    });
    if is_url_app || is_app_id(app_name) {
        Some(AppClass {
            prefix,
            app_name,
            profile,
        })
    } else {
        None
    }
}

/// Chromium extension/app ids are 32 letters from `a` to `p`.
fn is_app_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// The app name Chromium derives from a URL: host, `_`, then the path with
/// characters that are illegal in file names replaced by `_`.
pub fn app_name_for_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty() {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = match host.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host,
    };
    if host.is_empty() {
        return None;
    }
    let after = &rest[end..];
    let path_end = after.find(['?', '#']).unwrap_or(after.len());
    let path = if after[..path_end].is_empty() {
        "/"
    } else {
        &after[..path_end]
    };
    let path: String = path
        .chars()
        .map(|c| {
            if "/\\:*?\"<>|".contains(c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    Some(format!("{}_{path}", host.to_ascii_lowercase()))
}

/// Best-effort URL from a class app name (lossy, see the module docs).
pub fn url_from_app_name(app_name: &str) -> Option<String> {
    let (host, path) = app_name.split_once('_')?;
    let scheme = if host == "localhost" || host == "127.0.0.1" || host == "::1" {
        "http"
    } else {
        "https"
    };
    Some(format!("{scheme}://{host}{}", path.replace('_', "/")))
}

/// Extract a web app URL from an already-unescaped desktop `Exec=` string.
pub fn desktop_exec_webapp_url(exec: &str) -> Option<String> {
    let args = split_exec(exec);
    if let Some(url) = args.iter().find_map(|a| a.strip_prefix("--app=")) {
        return Some(url.to_string());
    }
    if let Some(pos) = args
        .iter()
        .position(|a| crate::terminal::basename(a) == "omarchy-launch-webapp")
    {
        return args.get(pos + 1).filter(|u| u.contains("://")).cloned();
    }
    if let Some(pos) = args
        .iter()
        .position(|a| crate::terminal::basename(a) == "omarchy-launch-or-focus-webapp")
    {
        return args.get(pos + 2).filter(|u| u.contains("://")).cloned();
    }
    None
}

/// The URL from a desktop file's `Exec=` line, if it launches a web app.
pub fn desktop_webapp_url(desktop: &str) -> Option<String> {
    let exec = desktop
        .lines()
        .skip_while(|l| l.trim() != "[Desktop Entry]")
        .take_while(|l| l.trim() == "[Desktop Entry]" || !l.trim_start().starts_with('['))
        .find_map(|l| l.strip_prefix("Exec="))?;
    desktop_exec_webapp_url(exec)
}

/// Split a desktop-entry `Exec` value: double quotes group, backslash escapes
/// inside quotes, field codes (`%u`, `%F`, ...) dropped.
fn split_exec(exec: &str) -> Vec<String> {
    let mut out = crate::desktop::split_exec(exec);
    out.retain(|a| !(a.len() == 2 && a.starts_with('%')));
    out
}

/// Classify one window of a Chromium-family browser.
/// `process_argv` is the browser's argv; `desktop_urls` are web app URLs
/// from desktop files.
pub fn classify(class: &str, process_argv: &[String], desktop_urls: &[String]) -> BrowserWindow {
    let Some(app) = parse_app_class(class) else {
        return BrowserWindow::Normal;
    };
    let profile = (app.profile != "Default").then(|| app.profile.to_string());
    if is_app_id(app.app_name) {
        return BrowserWindow::InstalledApp {
            app_id: app.app_name.to_string(),
            profile,
        };
    }
    let encodes_to_class = |url: &&String| app_name_for_url(url).as_deref() == Some(app.app_name);
    let from_process: Vec<String> = process_argv
        .iter()
        .filter_map(|a| a.strip_prefix("--app="))
        .map(str::to_string)
        .collect();
    let (url, url_source) = if let Some(u) = from_process.iter().find(encodes_to_class) {
        (u.clone(), UrlSource::Process)
    } else if let Some(u) = desktop_urls.iter().find(encodes_to_class) {
        (u.clone(), UrlSource::Desktop)
    } else {
        match url_from_app_name(app.app_name) {
            Some(u) => (u, UrlSource::Class),
            None => return BrowserWindow::Normal,
        }
    };
    BrowserWindow::WebApp {
        url,
        url_source,
        profile,
    }
}

/// `CHROME_DESKTOP` for relaunching a normal browser window of class
/// `class`. Distribution launchers (`/usr/bin/chromium` on Arch,
/// `google-chrome-stable`, `brave-browser`, ...) set it to their desktop file
/// before running the real binary, and on Wayland the browser takes its
/// windows' class from it (`chromium.desktop` gives `chromium`); without it
/// Chromium falls back to `chromium-browser`. Web app windows get a class
/// from their URL and are left alone. `None` when the class is not a plain
/// lowercase file name, as an X11 class like `Chromium` would be.
pub fn desktop_env(class: &str, window: &BrowserWindow) -> Option<(&'static str, String)> {
    let plain = !class.is_empty()
        && !class.starts_with('.')
        && class
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c));
    (*window == BrowserWindow::Normal && plain)
        .then(|| ("CHROME_DESKTOP", format!("{class}.desktop")))
}

/// Flags that suppress opening a window or keep a hidden prewarmed browser
/// alive (e.g. Omarchy's `omarchy-browser-prewarm.service`, which starts
/// Chrome with `--no-startup-window --keep-alive-for-test`). Replaying them
/// on restore causes both normal browser launches and `--app=` hand-offs to
/// open no window at all.
const STRIPPED_FLAGS: &[&str] = &[
    "--no-startup-window",
    "--keep-alive-for-test",
    "--silent-launch",
    "--refresh-platform-policy",
];

/// The argv that reopens one window: the browser's argv without any
/// `--app=`/`--app-id=`, URL arguments, or hidden-prewarm flags it was
/// started with, plus this window's own.
pub fn relaunch_argv(argv: &[String], window: &BrowserWindow) -> Vec<String> {
    let Some((program, args)) = argv.split_first() else {
        return Vec::new();
    };
    let target_profile = match window {
        BrowserWindow::Normal => None,
        BrowserWindow::WebApp { profile, .. } | BrowserWindow::InstalledApp { profile, .. } => {
            profile.as_deref()
        }
    };
    let mut out = vec![program.clone()];
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(a.as_str(), "--app" | "--app-id") {
            skip_next = true;
            continue;
        }
        if target_profile.is_some() && a == "--profile-directory" {
            skip_next = true;
            continue;
        }
        if STRIPPED_FLAGS.contains(&a.as_str())
            || a.starts_with("--app=")
            || a.starts_with("--app-id=")
            || (target_profile.is_some() && a.starts_with("--profile-directory="))
            || (!a.starts_with('-') && a.contains("://"))
        {
            continue;
        }
        out.push(a.clone());
    }
    match window {
        BrowserWindow::Normal => {}
        BrowserWindow::WebApp { url, .. } => {
            out.push(format!("--app={url}"));
        }
        BrowserWindow::InstalledApp { app_id, .. } => {
            out.push(format!("--app-id={app_id}"));
        }
    }
    if let Some(p) = target_profile {
        out.push(format!("--profile-directory={p}"));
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
    fn detects_browsers_not_electron() {
        assert!(is_chromium_browser(&["/usr/lib/chromium/chromium"]));
        assert!(is_chromium_browser(&["/opt/google/chrome/chrome"]));
        assert!(is_chromium_browser(&["/opt/brave.com/brave/brave"]));
        assert!(is_chromium_browser(&["/opt/microsoft/msedge/msedge"]));
        assert!(is_chromium_browser(&["/opt/vivaldi/vivaldi-bin"]));
        assert!(!is_chromium_browser(&[
            "/usr/lib/claude-desktop/claude-desktop"
        ]));
        assert!(!is_chromium_browser(&["/opt/Grok Bot/grok-bot"]));
        assert!(!is_chromium_browser(&[
            "/usr/lib/electron36/electron",
            "/usr/lib/code/out/cli.js"
        ]));
    }

    #[test]
    fn default_user_data_dirs() {
        let d = default_user_data_dir;
        assert_eq!(d("/usr/lib/chromium/chromium"), Some("chromium"));
        assert_eq!(d("chromium"), Some("chromium"));
        assert_eq!(d("/opt/google/chrome/chrome"), Some("google-chrome"));
        assert_eq!(
            d("/opt/google/chrome-beta/chrome"),
            Some("google-chrome-beta")
        );
        assert_eq!(
            d("/opt/google/chrome-unstable/chrome"),
            Some("google-chrome-unstable")
        );
        assert_eq!(
            d("/opt/brave.com/brave/brave"),
            Some("BraveSoftware/Brave-Browser")
        );
        assert_eq!(
            d("/opt/brave.com/brave-beta/brave"),
            Some("BraveSoftware/Brave-Browser-Beta")
        );
        assert_eq!(d("/opt/microsoft/msedge/msedge"), Some("microsoft-edge"));
        assert_eq!(
            d("/opt/microsoft/msedge-dev/msedge"),
            Some("microsoft-edge-dev")
        );
        assert_eq!(d("/opt/vivaldi/vivaldi-bin"), Some("vivaldi"));
        assert_eq!(d("/usr/lib/chromium/chromium (deleted)"), Some("chromium"));
        assert_eq!(d("/usr/bin/firefox"), None);
        assert_eq!(d(""), None);
    }

    #[test]
    fn app_class_parsing() {
        assert_eq!(
            parse_app_class("chrome-x.com__-Default"),
            Some(AppClass {
                prefix: "chrome",
                app_name: "x.com__",
                profile: "Default"
            })
        );
        assert_eq!(
            parse_app_class("brave-discord.com__channels_@me-Profile 1")
                .map(|a| (a.app_name, a.profile)),
            Some(("discord.com__channels_@me", "Profile 1"))
        );
        assert_eq!(
            parse_app_class("chrome-abcdefghijklmnopabcdefghijklmnop-Default").map(|a| a.app_name),
            Some("abcdefghijklmnopabcdefghijklmnop")
        );
        for normal in [
            "chromium",
            "Chromium",
            "google-chrome",
            "brave-browser",
            "microsoft-edge",
            "Vivaldi-stable",
            "chromium-browser",
        ] {
            assert_eq!(parse_app_class(normal), None, "{normal}");
        }
    }

    #[test]
    fn url_to_class_encoding() {
        // Matches what Chromium and the Omarchy desktop files produce.
        assert_eq!(
            app_name_for_url("https://x.com/").as_deref(),
            Some("x.com__")
        );
        assert_eq!(
            app_name_for_url("https://maps.google.com").as_deref(),
            Some("maps.google.com__")
        );
        assert_eq!(
            app_name_for_url("https://discord.com/channels/@me").as_deref(),
            Some("discord.com__channels_@me")
        );
        assert_eq!(
            app_name_for_url("https://App.Hey.com:443/x?y=1#z").as_deref(),
            Some("app.hey.com__x")
        );
        assert_eq!(app_name_for_url("not a url"), None);
    }

    #[test]
    fn class_to_url_decoding_is_lossy() {
        assert_eq!(
            url_from_app_name("x.com__").as_deref(),
            Some("https://x.com/")
        );
        assert_eq!(
            url_from_app_name("discord.com__channels_@me").as_deref(),
            Some("https://discord.com/channels/@me")
        );
        // An underscore in the original path cannot be told apart from `/`.
        assert_eq!(
            url_from_app_name("example.com__a_b").as_deref(),
            Some("https://example.com/a/b")
        );
    }

    #[test]
    fn desktop_file_urls() {
        let omarchy = "[Desktop Entry]\nName=X\nExec=omarchy-launch-webapp https://x.com/\nStartupWMClass=chrome-x.com__-Default\n";
        assert_eq!(
            desktop_webapp_url(omarchy).as_deref(),
            Some("https://x.com/")
        );
        let quoted =
            "[Desktop Entry]\nExec=omarchy-launch-webapp \"https://teams.cloud.microsoft/\"\n";
        assert_eq!(
            desktop_webapp_url(quoted).as_deref(),
            Some("https://teams.cloud.microsoft/")
        );
        let plain = "[Desktop Entry]\nExec=chromium --new-window --app=https://a.example/x %U\n";
        assert_eq!(
            desktop_webapp_url(plain).as_deref(),
            Some("https://a.example/x")
        );
        let handler = "[Desktop Entry]\nExec=omarchy-webapp-handler-hey %u\n";
        assert_eq!(desktop_webapp_url(handler), None);
        let action_only = "[Desktop Entry]\nExec=foo\n\n[Desktop Action new]\nExec=chromium --app=https://b.example/\n";
        assert_eq!(desktop_webapp_url(action_only), None);
    }

    #[test]
    fn classify_prefers_exact_sources() {
        let argv = v(&[
            "/usr/lib/chromium/chromium",
            "--ozone-platform=wayland",
            "--app=https://x.com/",
        ]);
        let desktop = v(&[
            "https://maps.google.com/",
            "https://discord.com/channels/@me",
        ]);
        assert_eq!(classify("chromium", &argv, &desktop), BrowserWindow::Normal);
        assert_eq!(
            classify("chrome-x.com__-Default", &argv, &desktop),
            BrowserWindow::WebApp {
                url: "https://x.com/".into(),
                url_source: UrlSource::Process,
                profile: None
            }
        );
        assert_eq!(
            classify("chrome-discord.com__channels_@me-Default", &argv, &desktop),
            BrowserWindow::WebApp {
                url: "https://discord.com/channels/@me".into(),
                url_source: UrlSource::Desktop,
                profile: None
            }
        );
        assert_eq!(
            classify("chrome-app.hey.com__-Profile 2", &argv, &desktop),
            BrowserWindow::WebApp {
                url: "https://app.hey.com/".into(),
                url_source: UrlSource::Class,
                profile: Some("Profile 2".into())
            }
        );
        assert_eq!(
            classify(
                "chrome-abcdefghijklmnopabcdefghijklmnop-Default",
                &argv,
                &desktop
            ),
            BrowserWindow::InstalledApp {
                app_id: "abcdefghijklmnopabcdefghijklmnop".into(),
                profile: None
            }
        );
    }

    #[test]
    fn per_window_commands() {
        let argv = v(&[
            "/usr/lib/chromium/chromium",
            "--ozone-platform=wayland",
            "--app=https://x.com/",
            "https://example.org/",
        ]);
        assert_eq!(
            relaunch_argv(&argv, &BrowserWindow::Normal),
            v(&["/usr/lib/chromium/chromium", "--ozone-platform=wayland"])
        );
        let maps = BrowserWindow::WebApp {
            url: "https://maps.google.com/".into(),
            url_source: UrlSource::Desktop,
            profile: None,
        };
        assert_eq!(
            relaunch_argv(&argv, &maps),
            v(&[
                "/usr/lib/chromium/chromium",
                "--ozone-platform=wayland",
                "--app=https://maps.google.com/"
            ])
        );
        let other_profile = BrowserWindow::InstalledApp {
            app_id: "a".repeat(32),
            profile: Some("Profile 1".into()),
        };
        assert_eq!(
            relaunch_argv(&v(&["chrome"]), &other_profile),
            v(&[
                "chrome",
                &format!("--app-id={}", "a".repeat(32)),
                "--profile-directory=Profile 1"
            ])
        );
        assert!(relaunch_argv(&[], &BrowserWindow::Normal).is_empty());

        let prewarmed = v(&[
            "/opt/google/chrome/chrome",
            "--ozone-platform=wayland",
            "--no-first-run",
            "--no-startup-window",
            "--keep-alive-for-test",
            "--silent-launch",
            "--refresh-platform-policy",
        ]);
        assert_eq!(
            relaunch_argv(&prewarmed, &BrowserWindow::Normal),
            v(&[
                "/opt/google/chrome/chrome",
                "--ozone-platform=wayland",
                "--no-first-run",
            ])
        );
        assert_eq!(
            relaunch_argv(&prewarmed, &maps),
            v(&[
                "/opt/google/chrome/chrome",
                "--ozone-platform=wayland",
                "--no-first-run",
                "--app=https://maps.google.com/",
            ])
        );

        // Multi-profile WebApp replaces an existing --profile-directory=.
        let with_default_profile = v(&[
            "/opt/google/chrome/chrome",
            "--profile-directory=Default",
            "--no-first-run",
        ]);
        let work_app = BrowserWindow::WebApp {
            url: "https://mail.example.com/".into(),
            url_source: UrlSource::Desktop,
            profile: Some("Profile 2".into()),
        };
        assert_eq!(
            relaunch_argv(&with_default_profile, &work_app),
            v(&[
                "/opt/google/chrome/chrome",
                "--no-first-run",
                "--app=https://mail.example.com/",
                "--profile-directory=Profile 2",
            ])
        );

        // Omarchy launch-or-focus-webapp and localhost http:// decoding.
        assert_eq!(
            desktop_exec_webapp_url("omarchy-launch-or-focus-webapp Hub https://hub.local/").as_deref(),
            Some("https://hub.local/")
        );
        assert_eq!(
            url_from_app_name("localhost__app").as_deref(),
            Some("http://localhost/app")
        );
        assert_eq!(
            default_user_data_dir("/opt/helium-browser/chrome"),
            Some("net.imput.helium")
        );
        assert_eq!(default_user_data_dir("/usr/bin/opera"), Some("opera"));
    }

    #[test]
    fn desktop_env_from_class() {
        let n = BrowserWindow::Normal;
        assert_eq!(
            desktop_env("chromium", &n),
            Some(("CHROME_DESKTOP", "chromium.desktop".into()))
        );
        assert_eq!(
            desktop_env("google-chrome", &n),
            Some(("CHROME_DESKTOP", "google-chrome.desktop".into()))
        );
        // Already the fallback class: the same class again.
        assert_eq!(
            desktop_env("chromium-browser", &n).map(|(_, v)| v),
            Some("chromium-browser.desktop".into())
        );
        for odd in ["", "Chromium", "a/b", ".hidden", "with space"] {
            assert_eq!(desktop_env(odd, &n), None, "{odd}");
        }
        let app = BrowserWindow::WebApp {
            url: "https://x.com/".into(),
            url_source: UrlSource::Process,
            profile: None,
        };
        assert_eq!(desktop_env("chrome-x.com__-Default", &app), None);
    }
}
