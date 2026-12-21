//! Desktop entries (`.desktop` files): relaunching apps whose command line
//! cannot be replayed.
//!
//! Capture records `/proc/<pid>/cmdline`, and for most apps running it again
//! is all a relaunch needs. Some apps cannot be started that way:
//!
//! - **AppImages** run from a temporary mount (`/tmp/.mount_XXXX/...`) that
//!   is gone once the app quits. The runtime exports the image's own path
//!   as `APPIMAGE`.
//! - **Flatpaks** show the argv from inside their sandbox (`/app/bin/foo`).
//!   The sandbox sets `FLATPAK_ID` and has `/.flatpak-info`.
//! - **Steam** runs its client from a runtime set up by its launcher
//!   script, and starts games through a chain of launchers. Game windows
//!   have the class `steam_app_<id>` and the game process `SteamAppId`.
//!
//! For these, capture looks up the app's desktop entry and records the
//! command it runs ([`DesktopLaunch`], with `relaunch` set), and restore
//! runs that instead of the argv. For other windows the matching entry, if
//! any, is recorded with `relaunch` off, so the UI can offer it without
//! changing what restore does.
//!
//! The `Exec=` line is resolved at capture, with field codes expanded, so
//! the command restore runs is the one the layout shows (`shell_command`
//! stays a pure function of the layout).
//!
//! Everything here is pure except [`load_entries`], which reads the files.

use crate::model::shell_quote;
use crate::terminal::basename;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The `[Desktop Entry]` group of one desktop file, with the keys we use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DesktopEntry {
    /// Desktop file id: the path below `applications/` with `/` as `-` and
    /// without `.desktop` (`org.gnome.Nautilus`, `kde-foo`).
    pub id: String,
    /// Where the file is, for `%k`.
    pub path: String,
    pub name: String,
    /// `Exec=` with the string escapes (`\s`, `\\`, ...) undone.
    pub exec: Option<String>,
    pub icon: Option<String>,
    /// `Path=`: the directory to start in.
    pub dir: Option<String>,
    pub terminal: bool,
    pub wm_class: Option<String>,
    /// `X-Flatpak=`: the app id of an entry Flatpak exported.
    pub flatpak: Option<String>,
    pub no_display: bool,
    /// `Hidden=true`: the entry is deleted (and hides the entries of the
    /// same id in later directories).
    pub hidden: bool,
    /// `Type=Application`.
    pub application: bool,
}

/// Undo the escapes of a desktop-entry string value: `\s`, `\n`, `\t`,
/// `\r`, `\\`. Any other backslash is kept, so the quoting level of `Exec`
/// (`\"`, `\$`, ...) still sees it.
fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            _ => {
                out.push('\\');
                continue;
            }
        }
        chars.next();
    }
    out
}

/// Parse the `[Desktop Entry]` group of a desktop file. Localized keys
/// (`Name[de]`) are ignored; the first value of a key wins. `None` when the
/// file has no such group.
pub fn parse_entry(id: &str, path: &str, text: &str) -> Option<DesktopEntry> {
    let mut e = DesktopEntry {
        id: id.to_string(),
        path: path.to_string(),
        ..Default::default()
    };
    let mut seen_group = false;
    let mut in_group = false;
    let mut seen_keys = HashSet::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_group = line == "[Desktop Entry]";
            seen_group |= in_group;
            continue;
        }
        if !in_group {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        if k.contains('[') || !seen_keys.insert(k.to_string()) {
            continue;
        }
        let truthy = v == "true";
        match k {
            "Type" => e.application = v == "Application",
            "Name" => e.name = unescape(v),
            "Exec" => e.exec = Some(unescape(v)),
            "Icon" => e.icon = Some(unescape(v)),
            "Path" => e.dir = Some(unescape(v)).filter(|d| !d.is_empty()),
            "Terminal" => e.terminal = truthy,
            "StartupWMClass" => e.wm_class = Some(unescape(v)).filter(|c| !c.is_empty()),
            "X-Flatpak" => e.flatpak = Some(v.to_string()).filter(|f| !f.is_empty()),
            "NoDisplay" => e.no_display = truthy,
            "Hidden" => e.hidden = truthy,
            _ => {}
        }
    }
    seen_group.then_some(e)
}

/// Split a desktop-entry `Exec` value into words: double quotes group,
/// backslash escapes the next character inside quotes. Field codes are
/// left in place (see [`expand_exec`]).
pub fn split_exec(exec: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quoted = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                in_word = true;
            }
            '\\' if quoted => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            c if c.is_whitespace() && !quoted => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

/// The argv an entry's `Exec=` runs when launched with no files or URLs:
/// `%f %F %u %U` (and the deprecated `%d %D %n %N %v %m`) dropped, `%i`
/// as `--icon <Icon>`, `%c` as the name, `%k` as the file's path, `%%` as
/// `%`. Flatpak's file-forwarding markers (`@@`, `@@u`, `@@f`), which only
/// bracket the file arguments, are dropped too. `None` without an `Exec`.
pub fn expand_exec(e: &DesktopEntry) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for word in split_exec(e.exec.as_deref()?) {
        match word.as_str() {
            "@@" | "@@u" | "@@f" => continue,
            "%i" => {
                if let Some(icon) = e.icon.as_ref().filter(|i| !i.is_empty()) {
                    out.extend(["--icon".to_string(), icon.clone()]);
                }
                continue;
            }
            _ => {}
        }
        let mut s = String::with_capacity(word.len());
        let mut had_code = false;
        let mut chars = word.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                s.push(c);
                continue;
            }
            had_code = true;
            match chars.next() {
                Some('%') => s.push('%'),
                Some('c') => s.push_str(&e.name),
                Some('k') => s.push_str(&e.path),
                // Files, URLs, the icon inside a word, deprecated and
                // unknown codes: nothing.
                _ => {}
            }
        }
        // A word that was only field codes goes; an empty `""` stays.
        if !(had_code && s.is_empty()) {
            out.push(s);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// What kind of app a window is, as far as relaunching goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopKind {
    /// An ordinary app, its entry found by window class. Recorded for the
    /// UI only, except for a process started by D-Bus activation, which is
    /// relaunched through it.
    Class,
    /// An AppImage: relaunched through its entry, or the image file.
    AppImage,
    /// A Flatpak: relaunched through its exported entry, or `flatpak run`.
    Flatpak,
    /// A Snap package: relaunched through its desktop entry, or `snap run`.
    Snap,
    /// The Steam client.
    Steam,
    /// A Steam game, relaunched as `steam steam://rungameid/<id>`.
    SteamGame,
}

/// How to relaunch a window through its desktop entry. Recorded at capture
/// in [`crate::model::Launch::desktop`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopLaunch {
    pub kind: DesktopKind,
    /// Desktop file id. `None` when no entry was found and the command was
    /// made up instead (an AppImage's file, `flatpak run`, `steam`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The desktop file the command came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// What runs: the entry's `Exec=` with its field codes expanded.
    pub argv: Vec<String>,
    /// The entry's `Path=`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The entry's `Terminal=true`: run inside `xdg-terminal-exec`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal: bool,
    /// Relaunch with `argv` here instead of the process's argv. Set at
    /// capture when the process's argv cannot be replayed; the UI may flip
    /// it. A `command` override still wins over it.
    #[serde(default)]
    pub relaunch: bool,
}

impl DesktopLaunch {
    /// The shell command for `argv`, in `cwd`. `None` when `argv` is empty.
    /// The process's recorded environment is not set: the entry is the
    /// app's own launcher, as when started from the app menu.
    pub fn shell_command(&self) -> Option<String> {
        if self.argv.is_empty() {
            return None;
        }
        let terminal = self.terminal.then_some("xdg-terminal-exec");
        let exec = terminal
            .into_iter()
            .map(str::to_string)
            .chain(self.argv.iter().map(|a| shell_quote(a)))
            .collect::<Vec<_>>()
            .join(" ");
        Some(match &self.cwd {
            Some(cwd) => format!("cd {} && exec {exec}", shell_quote(cwd)),
            None => exec,
        })
    }

    fn from_entry(kind: DesktopKind, e: &DesktopEntry, relaunch: bool) -> Option<Self> {
        Some(DesktopLaunch {
            kind,
            id: Some(e.id.clone()),
            file: Some(e.path.clone()),
            argv: expand_exec(e)?,
            cwd: e.dir.clone(),
            terminal: e.terminal,
            relaunch,
        })
    }

    fn made_up(kind: DesktopKind, argv: Vec<String>) -> Self {
        DesktopLaunch {
            kind,
            id: None,
            file: None,
            argv,
            cwd: None,
            terminal: false,
            relaunch: true,
        }
    }
}

/// What capture knows about a window's process, for [`resolve`].
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowFacts<'a> {
    pub class: &'a str,
    pub initial_class: &'a str,
    /// argv[0] and `/proc/<pid>/exe`, where known.
    pub programs: &'a [&'a str],
    /// The process's `APPIMAGE`.
    pub appimage: Option<&'a str>,
    /// The process's `FLATPAK_ID`, or the app name from its
    /// `/.flatpak-info`.
    pub flatpak_id: Option<&'a str>,
    /// The process's `SNAP_INSTANCE_NAME` (or `SNAP_NAME`).
    pub snap_name: Option<&'a str>,
    /// The process's `SteamAppId`.
    pub steam_app_id: Option<&'a str>,
    /// The process was started by D-Bus activation
    /// (`--gapplication-service`): run again, that command line waits for
    /// an activation and shows no window.
    pub dbus_service: bool,
}

/// The Flatpak app id of the Steam client.
const STEAM_FLATPAK: &str = "com.valvesoftware.Steam";

/// Whether `path` is inside an AppImage's runtime mount (`$TMPDIR/.mount_*`)
/// or the directory `--appimage-extract-and-run` unpacks it to.
pub fn in_appimage_mount(path: &str) -> bool {
    path.contains("/.mount_") || path.contains("/appimage_extracted_")
}

/// A Steam game id from a window class `steam_app_<id>` or a `SteamAppId`
/// value. `0` (Steam's id for non-Steam games) gives nothing.
fn steam_game_id<'a>(class: &'a str, app_id_env: Option<&'a str>) -> Option<&'a str> {
    let valid = |id: &&str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && *id != "0";
    let id = class.strip_prefix("steam_app_").filter(valid);
    id.or_else(|| app_id_env.filter(valid))
}

/// Whether a program path is part of the Steam client: its binaries live
/// in `ubuntu12_32`/`ubuntu12_64` of the Steam directory, and its windows
/// are drawn by `steamwebhelper`.
fn is_steam_program(path: &str) -> bool {
    path.contains("/ubuntu12_32/")
        || path.contains("/ubuntu12_64/")
        || basename(path) == "steamwebhelper"
}

/// Entries that can be launched at all.
fn launchable(e: &DesktopEntry) -> bool {
    e.application && !e.hidden && e.exec.is_some()
}

/// The first of `entries` that is launchable and satisfies `pred`, with
/// entries shown in menus before `NoDisplay` ones (often URL handlers).
fn pick<'a>(
    entries: impl IntoIterator<Item = &'a DesktopEntry>,
    pred: impl Fn(&DesktopEntry) -> bool,
) -> Option<&'a DesktopEntry> {
    entries
        .into_iter()
        .filter(|e| launchable(e) && pred(e))
        .min_by_key(|e| e.no_display)
}

/// The entry of a window by class: `StartupWMClass`, then the desktop file
/// id, each against the class and then the initial class, exact before
/// ignoring case.
pub fn by_class<'a>(
    entries: &[&'a DesktopEntry],
    class: &str,
    initial_class: &str,
) -> Option<&'a DesktopEntry> {
    let keys: Vec<&str> = [class, initial_class]
        .into_iter()
        .filter(|k| !k.is_empty())
        .collect();
    for exact in [true, false] {
        let same = |a: &str, b: &str| {
            if exact {
                a == b
            } else {
                a.eq_ignore_ascii_case(b)
            }
        };
        for key in &keys {
            let found = pick(entries.iter().copied(), |e| {
                e.wm_class.as_deref().is_some_and(|w| same(w, key))
            })
            .or_else(|| pick(entries.iter().copied(), |e| same(&e.id, key)));
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

/// Whether an entry's `Exec` has `word` as one of its words.
fn exec_has_word(e: &DesktopEntry, word: &str) -> bool {
    e.exec
        .as_deref()
        .is_some_and(|x| split_exec(x).iter().any(|w| w == word))
}

/// Decide how a window is relaunched through a desktop entry, given every
/// entry found (in XDG precedence order, see [`load_entries`]).
///
/// The desktop entry is used (`relaunch` set) only for processes whose argv
/// cannot be replayed, checked in this order:
///
/// 1. a Steam game (`steam_app_<id>` class or `SteamAppId`): an entry that
///    runs `steam://rungameid/<id>`, else `steam steam://rungameid/<id>`
///    (`flatpak run com.valvesoftware.Steam ...` under Flatpak Steam);
/// 2. a Flatpak: its exported entry (`X-Flatpak`, or the id), by class if
///    it exports several, else `flatpak run <id>`;
/// 3. an AppImage (a program inside its mount): an entry whose `Exec` runs
///    the image (`APPIMAGE`), else the image itself; without `APPIMAGE`
///    (no readable environment), an entry by class, else nothing;
/// 4. the Steam client (class `steam`, or a program from Steam's runtime):
///    its entry by class, else `steam`.
///
/// Any other window gets its entry by class, or `None`, with `relaunch` off
/// unless the process was started by D-Bus activation (`dbus_service`: a
/// GTK app such as Nautilus opened from another app), whose command line
/// would start a service that shows no window.
pub fn resolve(w: &WindowFacts, entries: &[DesktopEntry]) -> Option<DesktopLaunch> {
    let all: Vec<&DesktopEntry> = entries.iter().filter(|e| launchable(e)).collect();
    let classes = [w.class, w.initial_class];

    if let Some(id) = classes
        .iter()
        .find_map(|c| steam_game_id(c, None))
        .or_else(|| steam_game_id("", w.steam_app_id))
    {
        let url = format!("steam://rungameid/{id}");
        if let Some(e) = pick(all.iter().copied(), |e| exec_has_word(e, &url)) {
            return DesktopLaunch::from_entry(DesktopKind::SteamGame, e, true);
        }
        let mut argv: Vec<String> = if w.flatpak_id == Some(STEAM_FLATPAK) {
            vec!["flatpak".into(), "run".into(), STEAM_FLATPAK.into()]
        } else {
            vec!["steam".into()]
        };
        argv.push(url);
        return Some(DesktopLaunch::made_up(DesktopKind::SteamGame, argv));
    }

    if let Some(app) = w.flatpak_id.filter(|f| !f.is_empty()) {
        let own: Vec<&DesktopEntry> = all
            .iter()
            .copied()
            .filter(|e| {
                e.flatpak.as_deref() == Some(app)
                    || e.id == app
                    || e.id.strip_prefix(app).is_some_and(|r| r.starts_with('.'))
            })
            .collect();
        let found = by_class(&own, w.class, w.initial_class)
            .or_else(|| pick(own.iter().copied(), |e| e.id == app))
            .or_else(|| pick(own.iter().copied(), |_| true));
        return found
            .and_then(|e| DesktopLaunch::from_entry(DesktopKind::Flatpak, e, true))
            .or_else(|| {
                Some(DesktopLaunch::made_up(
                    DesktopKind::Flatpak,
                    vec!["flatpak".into(), "run".into(), app.into()],
                ))
            });
    }

    if let Some(snap) = w.snap_name.filter(|s| !s.is_empty()) {
        let prefix = format!("{snap}_");
        let own: Vec<&DesktopEntry> = all
            .iter()
            .copied()
            .filter(|e| e.id == snap || e.id.starts_with(&prefix))
            .collect();
        let found = by_class(&own, w.class, w.initial_class)
            .or_else(|| pick(own.iter().copied(), |_| true))
            .or_else(|| by_class(&all, w.class, w.initial_class));
        return found
            .and_then(|e| DesktopLaunch::from_entry(DesktopKind::Snap, e, true))
            .or_else(|| {
                Some(DesktopLaunch::made_up(
                    DesktopKind::Snap,
                    vec!["snap".into(), "run".into(), snap.into()],
                ))
            });
    }

    // `APPIMAGE` is inherited by whatever an AppImage starts, so it only
    // counts for a process that itself runs from the image.
    if w.programs.iter().any(|p| in_appimage_mount(p)) {
        let image = w.appimage.filter(|p| !p.is_empty());
        let stale = |e: &DesktopEntry| {
            e.exec
                .as_deref()
                .is_some_and(|x| split_exec(x).iter().any(|w| in_appimage_mount(w)))
        };
        let usable: Vec<&DesktopEntry> = all.iter().copied().filter(|e| !stale(e)).collect();
        let Some(image) = image else {
            return by_class(&usable, w.class, w.initial_class)
                .and_then(|e| DesktopLaunch::from_entry(DesktopKind::AppImage, e, true));
        };
        let own: Vec<&DesktopEntry> = usable
            .iter()
            .copied()
            .filter(|e| exec_has_word(e, image))
            .collect();
        let found = by_class(&own, w.class, w.initial_class)
            .or_else(|| pick(own.iter().copied(), |_| true));
        return found
            .and_then(|e| DesktopLaunch::from_entry(DesktopKind::AppImage, e, true))
            .or_else(|| {
                Some(DesktopLaunch::made_up(
                    DesktopKind::AppImage,
                    vec![image.to_string()],
                ))
            });
    }

    let steam_class = classes.iter().any(|c| c.eq_ignore_ascii_case("steam"));
    if steam_class || w.programs.iter().any(|p| is_steam_program(p)) {
        let found = by_class(&all, w.class, w.initial_class)
            .or_else(|| pick(all.iter().copied(), |e| e.id == "steam"));
        return found
            .and_then(|e| DesktopLaunch::from_entry(DesktopKind::Steam, e, true))
            .or_else(|| {
                Some(DesktopLaunch::made_up(
                    DesktopKind::Steam,
                    vec!["steam".into()],
                ))
            });
    }

    by_class(&all, w.class, w.initial_class)
        .and_then(|e| DesktopLaunch::from_entry(DesktopKind::Class, e, w.dbus_service))
}

/// The app name in a Flatpak sandbox's `/.flatpak-info`
/// (`[Application]` `name=`).
pub fn flatpak_info_app(text: &str) -> Option<String> {
    let mut in_app = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_app = line == "[Application]";
        } else if in_app {
            if let Some(v) = line.strip_prefix("name=") {
                return Some(v.trim().to_string()).filter(|v| !v.is_empty());
            }
        }
    }
    None
}

/// Extract a Flatpak app id from `/proc/<pid>/cgroup` when `/.flatpak-info`
/// cannot be read (e.g. `0::/.../app-flatpak-org.mozilla.firefox-1234.scope`).
pub fn flatpak_id_from_cgroup(text: &str) -> Option<String> {
    for line in text.lines() {
        let Some(pos) = line.find("app-flatpak-") else {
            continue;
        };
        let rest = &line[pos + "app-flatpak-".len()..];
        let unit = rest.split('/').next().unwrap_or(rest);
        let unit = unit.strip_suffix(".scope").unwrap_or(unit);
        // Strip the trailing `-<instance>` (usually PID or random digits).
        if let Some((app, suffix)) = unit.rsplit_once('-') {
            if !app.is_empty() && !suffix.is_empty() {
                return Some(app.to_string());
            }
        }
    }
    None
}

/// Extract web app URLs from already-loaded desktop entries so capture does
/// not scan all `applications/` directories twice.
pub fn webapp_urls(entries: &[DesktopEntry]) -> Vec<String> {
    entries
        .iter()
        .filter(|e| launchable(e))
        .filter_map(|e| e.exec.as_deref().and_then(crate::browser::desktop_exec_webapp_url))
        .collect()
}

/// Directories holding `applications/`, most important first: the XDG data
/// home, the XDG data dirs, then Flatpak, Snap, and Nix export directories
/// when they are not among those already.
fn data_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".local/share")));
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let mut dirs: Vec<PathBuf> = data_home
        .clone()
        .into_iter()
        .chain(
            data_dirs
                .split(':')
                .filter(|d| !d.is_empty())
                .map(PathBuf::from),
        )
        .collect();
    let mut extra: Vec<PathBuf> = Vec::new();
    if let Some(d) = data_home {
        extra.push(d.join("flatpak/exports/share"));
    }
    extra.push(PathBuf::from("/var/lib/flatpak/exports/share"));
    extra.push(PathBuf::from("/var/lib/snapd/desktop"));
    if let Some(h) = home {
        extra.push(h.join(".nix-profile/share"));
    }
    extra.push(PathBuf::from("/run/current-system/sw/share"));
    for d in extra {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

/// Desktop files under `dir`, recursively, with their ids.
fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = read.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            walk(root, &path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("desktop") {
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel = rel.to_string_lossy();
            let id = rel.trim_end_matches(".desktop").replace('/', "-");
            out.push((id, path));
        }
    }
}

/// Every desktop entry in the data directories. Of several files with the
/// same id only the first in precedence order counts, so a user's own
/// entry (or a `Hidden=true` one) overrides the system's.
pub fn load_entries() -> Vec<DesktopEntry> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in data_dirs() {
        let root = dir.join("applications");
        let mut files = Vec::new();
        walk(&root, &root, &mut files);
        for (id, path) in files {
            if !seen.insert(id.clone()) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if let Some(e) = parse_entry(&id, &path.to_string_lossy(), &text) {
                out.push(e);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    fn entry(id: &str, text: &str) -> DesktopEntry {
        parse_entry(id, &format!("/usr/share/applications/{id}.desktop"), text).unwrap()
    }

    #[test]
    fn parses_the_desktop_entry_group_only() {
        let text = "# comment\n[Desktop Entry]\nType=Application\nName=Foo\nName[de]=Fuh\n\
                    Exec=foo %U\nExec=bar\nPath=/srv/foo\nTerminal=true\n\
                    StartupWMClass=FooWin\nNoDisplay=true\nX-Flatpak=org.foo.Foo\n\n\
                    [Desktop Action new]\nExec=foo --new\nHidden=true\n";
        let e = entry("org.foo.Foo", text);
        assert_eq!(e.name, "Foo");
        assert_eq!(e.exec.as_deref(), Some("foo %U"));
        assert_eq!(e.dir.as_deref(), Some("/srv/foo"));
        assert!(e.terminal && e.no_display && e.application && !e.hidden);
        assert_eq!(e.wm_class.as_deref(), Some("FooWin"));
        assert_eq!(e.flatpak.as_deref(), Some("org.foo.Foo"));
        assert_eq!(parse_entry("x", "x", "[Desktop Action a]\nExec=x\n"), None);
        assert!(!entry("l", "[Desktop Entry]\nType=Link\nURL=x\n").application);
    }

    #[test]
    fn string_escapes_then_exec_quoting() {
        // `\\` in the file is one backslash, which then escapes the quote.
        let e = entry(
            "q",
            "[Desktop Entry]\nType=Application\nExec=sh -c \"echo \\\\\"hi there\\\\\"\"\\sx\n",
        );
        assert_eq!(e.exec.as_deref(), Some("sh -c \"echo \\\"hi there\\\"\" x"));
        assert_eq!(
            expand_exec(&e).unwrap(),
            v(&["sh", "-c", "echo \"hi there\"", "x"])
        );
        assert_eq!(
            split_exec("\"/opt/My App/app\"  --flag \"\""),
            v(&["/opt/My App/app", "--flag", ""])
        );
    }

    #[test]
    fn field_codes() {
        let mut e = entry(
            "org.foo.Foo",
            "[Desktop Entry]\nType=Application\nName=Foo App\nIcon=foo\n\
             Exec=foo %U --name=%c %i --desktop %k --pct=100%% %f%F --x=%u\n",
        );
        assert_eq!(
            expand_exec(&e).unwrap(),
            v(&[
                "foo",
                "--name=Foo App",
                "--icon",
                "foo",
                "--desktop",
                "/usr/share/applications/org.foo.Foo.desktop",
                "--pct=100%",
                "--x="
            ])
        );
        e.icon = None;
        e.exec = Some("foo %i".into());
        assert_eq!(expand_exec(&e).unwrap(), v(&["foo"]));
        e.exec = Some("%U".into());
        assert_eq!(expand_exec(&e), None);
        // Flatpak's exported Exec.
        e.exec = Some(
            "/usr/bin/flatpak run --branch=stable --arch=x86_64 --command=foo --file-forwarding org.foo.Foo @@u %U @@".into(),
        );
        assert_eq!(
            expand_exec(&e).unwrap(),
            v(&[
                "/usr/bin/flatpak",
                "run",
                "--branch=stable",
                "--arch=x86_64",
                "--command=foo",
                "--file-forwarding",
                "org.foo.Foo"
            ])
        );
    }

    fn app(id: &str, extra: &str) -> DesktopEntry {
        entry(
            id,
            &format!("[Desktop Entry]\nType=Application\nName={id}\n{extra}\n"),
        )
    }

    fn entries() -> Vec<DesktopEntry> {
        vec![
            app("steam", "Exec=/usr/bin/steam %U"),
            app(
                "Hades",
                "Exec=steam steam://rungameid/1145360\nIcon=steam_icon_1145360",
            ),
            app(
                "org.gimp.GIMP",
                "Exec=/usr/bin/flatpak run --branch=stable --arch=x86_64 --command=gimp-2.10 --file-forwarding org.gimp.GIMP @@ %F @@\nX-Flatpak=org.gimp.GIMP\nStartupWMClass=gimp",
            ),
            app(
                "org.libreoffice.LibreOffice.writer",
                "Exec=/usr/bin/flatpak run --command=libreoffice org.libreoffice.LibreOffice --writer %U\nX-Flatpak=org.libreoffice.LibreOffice\nStartupWMClass=libreoffice-writer",
            ),
            app(
                "org.libreoffice.LibreOffice.calc",
                "Exec=/usr/bin/flatpak run --command=libreoffice org.libreoffice.LibreOffice --calc %U\nX-Flatpak=org.libreoffice.LibreOffice\nStartupWMClass=libreoffice-calc",
            ),
            app(
                "appimagekit_1234-Obsidian",
                "Exec=\"/home/u/Applications/Obsidian-1.6.7.AppImage\" %U\nStartupWMClass=obsidian",
            ),
            app(
                "stale-cursor",
                "Exec=/tmp/.mount_Cursor9x/AppRun %F\nStartupWMClass=Cursor",
            ),
            app(
                "obsidian-handler",
                "Exec=obsidian %u\nNoDisplay=true\nStartupWMClass=obsidian",
            ),
            app("obsidian", "Exec=/usr/bin/obsidian %U"),
            app("org.gnome.Nautilus", "Exec=nautilus --new-window %U"),
            app("deleted", "Exec=deleted\nHidden=true"),
        ]
    }

    fn facts<'a>(class: &'a str, programs: &'a [&'a str]) -> WindowFacts<'a> {
        WindowFacts {
            class,
            initial_class: class,
            programs,
            ..Default::default()
        }
    }

    #[test]
    fn ordinary_window_records_its_entry_without_relaunching() {
        let es = entries();
        let d = resolve(&facts("org.gnome.Nautilus", &["/usr/bin/nautilus"]), &es).unwrap();
        assert_eq!(d.kind, DesktopKind::Class);
        assert!(!d.relaunch);
        assert_eq!(d.argv, v(&["nautilus", "--new-window"]));
        // StartupWMClass before id, and shown entries before NoDisplay ones.
        let d = resolve(&facts("obsidian", &["/usr/lib/obsidian/obsidian"]), &es).unwrap();
        assert_eq!(d.id.as_deref(), Some("appimagekit_1234-Obsidian"));
        // Case-insensitive only after every exact try.
        let d = resolve(&facts("ORG.GNOME.NAUTILUS", &["/usr/bin/nautilus"]), &es).unwrap();
        assert_eq!(d.id.as_deref(), Some("org.gnome.Nautilus"));
        assert_eq!(resolve(&facts("deleted", &["/usr/bin/deleted"]), &es), None);
        assert_eq!(resolve(&facts("unknown", &["/usr/bin/x"]), &es), None);
    }

    #[test]
    fn appimage_by_its_file() {
        let es = entries();
        let w = WindowFacts {
            appimage: Some("/home/u/Applications/Obsidian-1.6.7.AppImage"),
            ..facts("obsidian", &["/tmp/.mount_ObsidXyZ/obsidian"])
        };
        let d = resolve(&w, &es).unwrap();
        assert_eq!(d.kind, DesktopKind::AppImage);
        assert!(d.relaunch);
        assert_eq!(d.id.as_deref(), Some("appimagekit_1234-Obsidian"));
        assert_eq!(
            d.shell_command().as_deref(),
            Some("/home/u/Applications/Obsidian-1.6.7.AppImage")
        );
        // No entry runs this image: the image itself.
        let w = WindowFacts {
            appimage: Some("/home/u/Downloads/Some Tool.AppImage"),
            ..facts("sometool", &["/tmp/.mount_SomeT1/usr/bin/sometool"])
        };
        let d = resolve(&w, &es).unwrap();
        assert_eq!((d.id.as_deref(), d.relaunch), (None, true));
        assert_eq!(
            d.shell_command().as_deref(),
            Some("'/home/u/Downloads/Some Tool.AppImage'")
        );
        // An ordinary app started from an AppImage inherits `APPIMAGE`; it
        // is not the AppImage.
        let w = WindowFacts {
            appimage: Some("/home/u/Downloads/Some Tool.AppImage"),
            ..facts("org.gnome.Nautilus", &["/usr/bin/nautilus"])
        };
        assert_eq!(resolve(&w, &es).unwrap().kind, DesktopKind::Class);
    }

    #[test]
    fn appimage_without_its_environment() {
        let es = entries();
        // By class, skipping an entry that points into an old mount.
        let d = resolve(&facts("obsidian", &["/tmp/.mount_ObsidXyZ/obsidian"]), &es).unwrap();
        assert_eq!(
            (d.kind, d.id.as_deref(), d.relaunch),
            (
                DesktopKind::AppImage,
                Some("appimagekit_1234-Obsidian"),
                true
            )
        );
        assert_eq!(
            resolve(&facts("Cursor", &["/tmp/.mount_Cursor7q/cursor"]), &es),
            None
        );
    }

    #[test]
    fn flatpak_by_its_id() {
        let es = entries();
        let w = WindowFacts {
            flatpak_id: Some("org.gimp.GIMP"),
            ..facts("gimp-2.10", &["/app/bin/gimp-2.10"])
        };
        let d = resolve(&w, &es).unwrap();
        assert_eq!((d.kind, d.relaunch), (DesktopKind::Flatpak, true));
        assert_eq!(
            d.shell_command().as_deref(),
            Some("/usr/bin/flatpak run --branch=stable --arch=x86_64 --command=gimp-2.10 --file-forwarding org.gimp.GIMP")
        );
        // Several entries of one app: by class.
        let w = WindowFacts {
            flatpak_id: Some("org.libreoffice.LibreOffice"),
            ..facts(
                "libreoffice-calc",
                &["/app/libreoffice/program/soffice.bin"],
            )
        };
        assert_eq!(
            resolve(&w, &es).unwrap().id.as_deref(),
            Some("org.libreoffice.LibreOffice.calc")
        );
        // Nothing exported (or not found): flatpak run.
        let w = WindowFacts {
            flatpak_id: Some("com.example.Thing"),
            ..facts("thing", &["/app/bin/thing"])
        };
        assert_eq!(
            resolve(&w, &es).unwrap().shell_command().as_deref(),
            Some("flatpak run com.example.Thing")
        );
    }

    #[test]
    fn steam_client_and_games() {
        let es = entries();
        let client = resolve(
            &facts(
                "steam",
                &["/home/u/.local/share/Steam/ubuntu12_64/steamwebhelper"],
            ),
            &es,
        )
        .unwrap();
        assert_eq!((client.kind, client.relaunch), (DesktopKind::Steam, true));
        assert_eq!(client.shell_command().as_deref(), Some("/usr/bin/steam"));
        // A Steam window with an unexpected class, by its program.
        let w = facts(
            "SteamFriends",
            &["/home/u/.local/share/Steam/ubuntu12_32/steam"],
        );
        assert_eq!(resolve(&w, &es).unwrap().kind, DesktopKind::Steam);
        // Without steam.desktop: plain `steam`.
        assert_eq!(
            resolve(&facts("steam", &["x"]), &[]).unwrap().argv,
            v(&["steam"])
        );

        // A game with a shortcut entry, and one without.
        let game = resolve(&facts("steam_app_1145360", &["/x/Hades.exe"]), &es).unwrap();
        assert_eq!(
            (game.kind, game.id.as_deref()),
            (DesktopKind::SteamGame, Some("Hades"))
        );
        assert_eq!(
            game.shell_command().as_deref(),
            Some("steam steam://rungameid/1145360")
        );
        let w = WindowFacts {
            steam_app_id: Some("570"),
            ..facts("dota2", &["/x/dota2"])
        };
        assert_eq!(
            resolve(&w, &es).unwrap().argv,
            v(&["steam", "steam://rungameid/570"])
        );
        // Under Flatpak Steam, the game comes before the Flatpak rule.
        let w = WindowFacts {
            flatpak_id: Some(STEAM_FLATPAK),
            ..facts("steam_app_570", &["/x/dota2"])
        };
        assert_eq!(
            resolve(&w, &[]).unwrap().argv,
            v(&[
                "flatpak",
                "run",
                "com.valvesoftware.Steam",
                "steam://rungameid/570"
            ])
        );
        // Id 0 (non-Steam games) and junk are not games.
        assert_eq!(resolve(&facts("steam_app_0", &["/x/y"]), &[]), None);
        let w = WindowFacts {
            steam_app_id: Some("0"),
            ..facts("other", &["/x/y"])
        };
        assert_eq!(resolve(&w, &[]), None);
    }

    #[test]
    fn dbus_activated_app_relaunches_through_its_entry() {
        let es = [entry(
            "org.gnome.Nautilus",
            "[Desktop Entry]\nType=Application\nName=Files\nExec=nautilus --new-window %U\nDBusActivatable=true\n",
        )];
        // Started from a launcher: argv replays, the entry is only recorded.
        let plain = facts("org.gnome.Nautilus", &["/usr/bin/nautilus"]);
        let d = resolve(&plain, &es).unwrap();
        assert_eq!((d.kind, d.relaunch), (DesktopKind::Class, false));
        // Started by D-Bus activation: `nautilus --gapplication-service`
        // would show no window.
        let w = WindowFacts {
            dbus_service: true,
            ..plain
        };
        let d = resolve(&w, &es).unwrap();
        assert_eq!((d.kind, d.relaunch), (DesktopKind::Class, true));
        assert_eq!(d.shell_command().as_deref(), Some("nautilus --new-window"));
        // Without an entry there is nothing better than the argv.
        assert_eq!(resolve(&w, &[]), None);
    }

    #[test]
    fn command_with_path_and_terminal() {
        let mut d = DesktopLaunch::made_up(DesktopKind::Class, v(&["htop", "-d", "10"]));
        d.terminal = true;
        d.cwd = Some("/home/u/my dir".into());
        assert_eq!(
            d.shell_command().as_deref(),
            Some("cd '/home/u/my dir' && exec xdg-terminal-exec htop -d 10")
        );
        d.argv.clear();
        assert_eq!(d.shell_command(), None);
    }

    #[test]
    fn flatpak_info() {
        let text = "[Application]\nname=org.gimp.GIMP\nruntime=runtime/org.gnome.Platform/x86_64/46\n\n[Instance]\nname=x\n";
        assert_eq!(flatpak_info_app(text).as_deref(), Some("org.gimp.GIMP"));
        assert_eq!(flatpak_info_app("[Instance]\nname=x\n"), None);
    }

    #[test]
    fn mounts() {
        assert!(in_appimage_mount("/tmp/.mount_ObsidXyZ/obsidian"));
        assert!(!in_appimage_mount("/usr/bin/obsidian"));
    }
}
