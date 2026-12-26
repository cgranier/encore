//! `encore doctor` — single-command diagnostics for Hyprland, watcher,
//! sleep/wake listener, Omarchy integration, Herdr, and recent restore logs.

use crate::{capture, config, gecko, guard, herdr, hypr, model, profile, store};
use serde::Serialize;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Ok,
    Warn,
    Fail,
    Info,
}

impl Severity {
    pub fn symbol(self) -> &'static str {
        match self {
            Severity::Ok => "✓",
            Severity::Warn => "!",
            Severity::Fail => "✗",
            Severity::Info => "i",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub status: Severity,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl Check {
    fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: Severity::Ok,
            detail: detail.into(),
            hint: None,
        }
    }

    fn warn(
        name: impl Into<String>,
        detail: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            status: Severity::Warn,
            detail: detail.into(),
            hint: Some(hint.into()),
        }
    }

    fn fail(
        name: impl Into<String>,
        detail: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            status: Severity::Fail,
            detail: detail.into(),
            hint: Some(hint.into()),
        }
    }

    fn info(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: Severity::Info,
            detail: detail.into(),
            hint: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub version: String,
    pub ok: bool,
    pub checks: Vec<Check>,
}

impl DoctorReport {
    pub fn has_failures(&self) -> bool {
        self.checks.iter().any(|c| c.status == Severity::Fail)
    }
}

fn xdg_config_home() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg));
        }
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".config"))
}

fn cmd_exists(bin: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

fn cmd_stdout(bin: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(bin).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn check_hyprland() -> Check {
    if std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .ok()
        .filter(|s| !s.is_empty())
        .is_none()
    {
        return Check::fail(
            "Hyprland IPC",
            "HYPRLAND_INSTANCE_SIGNATURE is not set",
            "Run `encore doctor` from inside an active Hyprland session.",
        );
    }
    let version = cmd_stdout("hyprctl", &["version"])
        .and_then(|s| {
            s.lines()
                .next()
                .map(|l| l.split(" built ").next().unwrap_or(l).trim().to_string())
        })
        .unwrap_or_else(|| "Hyprland".into());
    match (hypr::monitors(), hypr::clients()) {
        (Ok(mons), Ok(clients)) => {
            let key = model::monitor_profile_key_from_names(mons.iter().map(|m| m.name.as_str()))
                .unwrap_or_else(|| "none".into());
            Check::ok(
                "Hyprland IPC",
                format!(
                    "{version} · {} monitor(s) [`{key}`] · {} live window(s)",
                    mons.len(),
                    clients.len()
                ),
            )
        }
        (Err(e), _) | (_, Err(e)) => Check::fail(
            "Hyprland IPC",
            format!("socket query failed: {e}"),
            "Ensure Hyprland is running and $XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock is reachable.",
        ),
    }
}

fn check_config() -> Check {
    let path = config::config_path();
    if !path.exists() {
        return Check::ok(
            "Config",
            format!("using built-in defaults ({} not created yet)", path.display()),
        );
    }
    match config::Config::load_from(&path) {
        Ok(cfg) => {
            let mut extras = Vec::new();
            if cfg.restore_stagger_ms != 250 {
                extras.push(format!("stagger={}ms", cfg.restore_stagger_ms));
            }
            if cfg.post_boot_delay_secs > 0 {
                extras.push(format!("post-boot delay={}s", cfg.post_boot_delay_secs));
            }
            let extra_str = if extras.is_empty() {
                String::new()
            } else {
                format!(" · {}", extras.join(", "))
            };
            Check::ok(
                "Config",
                format!(
                    "valid ({}) · monitor profiles={}, herdr={}{extra_str}",
                    path.display(),
                    if cfg.auto_monitor_profiles { "on" } else { "off" },
                    if cfg.restore_herdr_sessions { "on" } else { "off" }
                ),
            )
        }
        Err(e) => Check::fail(
            "Config",
            format!("invalid TOML: {e:#}"),
            format!("Fix syntax errors in {}", path.display()),
        ),
    }
}

fn check_layouts_and_guards() -> Check {
    let Ok(layouts) = store::list() else {
        return Check::warn(
            "Saved layouts",
            "could not read layouts directory",
            format!("Check permissions on {}", store::state_dir().display()),
        );
    };
    let profiles = layouts
        .iter()
        .filter(|l| store::is_profile_layout(&l.name))
        .count();
    let last_layout = layouts.iter().find(|l| l.name == store::AUTO);
    let last_detail = last_layout
        .map(|l| format!("`last` has {} window(s)", l.windows.len()))
        .unwrap_or_else(|| "no `last` layout saved yet".into());

    let restore_active = guard::restore_status() == guard::RestoreStatus::Active;
    let instance = guard::hyprland_instance();
    let ending = matches!(
        guard::ending_status(instance.as_deref()),
        guard::Ending::Active(_)
    );
    if restore_active || ending {
        return Check::warn(
            "Saved layouts",
            format!(
                "{} layout(s) ({profiles} monitor profile(s)); {last_detail}; guard active (restore={restore_active}, session_ending={ending})",
                layouts.len()
            ),
            "Wait for an active restore/logout to finish; stale markers expire automatically.",
        );
    }
    if last_layout.is_none() {
        return Check::warn(
            "Saved layouts",
            format!("{} layout(s); {last_detail}", layouts.len()),
            "Run `encore save` or ensure `encore-watch.service` is active.",
        );
    }
    Check::ok(
        "Saved layouts",
        format!(
            "{} layout(s) ({profiles} monitor profile(s)) · {last_detail}",
            layouts.len()
        ),
    )
}

fn check_watcher() -> Check {
    let lock_live = guard::watcher_running();
    let systemd_state = cmd_stdout("systemctl", &["--user", "is-active", "encore-watch.service"])
        .unwrap_or_else(|| "inactive".into());
    let sleep_tool = if cmd_exists("gdbus") {
        Some("gdbus")
    } else if cmd_exists("dbus-monitor") {
        Some("dbus-monitor")
    } else {
        None
    };

    if lock_live {
        match sleep_tool {
            Some(tool) => Check::ok(
                "Watcher & sleep monitor",
                format!(
                    "running (systemd: {systemd_state}) · PrepareForSleep via `{tool}`"
                ),
            ),
            None => Check::warn(
                "Watcher & sleep monitor",
                format!("running (systemd: {systemd_state}), but neither `gdbus` nor `dbus-monitor` is installed"),
                "Install `glib2` (`gdbus`) or `dbus` (`dbus-monitor`) for automatic sleep/wake reflow.",
            ),
        }
    } else {
        Check::fail(
            "Watcher & sleep monitor",
            format!("not running (systemd: {systemd_state})"),
            "Enable and start it: `systemctl --user enable --now encore-watch.service`",
        )
    }
}

fn check_post_boot_hook(cfg_home: &Path) -> Check {
    let dir = cfg_home.join("omarchy").join("hooks").join("post-boot.d");
    let expected = dir.join("post-boot-restore.sh");
    if expected.exists() {
        let exec = fs::metadata(&expected)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        if exec {
            return Check::ok(
                "Post-boot hook",
                format!("installed and executable ({})", expected.display()),
            );
        }
        return Check::warn(
            "Post-boot hook",
            format!("present but not executable ({})", expected.display()),
            format!("Run `chmod +x {}` or `encore-setup`.", expected.display()),
        );
    }
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Ok(text) = fs::read_to_string(entry.path()) {
                if text.contains("encore restore") {
                    return Check::ok(
                        "Post-boot hook",
                        format!("custom hook found ({})", entry.path().display()),
                    );
                }
            }
        }
    }
    Check::warn(
        "Post-boot hook",
        format!("not found in {}", dir.display()),
        "Run `encore-setup` (or `omarchy hook install post-boot /usr/share/encore/omarchy/post-boot-restore.sh`).",
    )
}

fn check_omarchy_plugin(cfg_home: &Path) -> Check {
    let manifest = cfg_home
        .join("omarchy")
        .join("plugins")
        .join("cgranier.encore")
        .join("manifest.json");
    if !manifest.exists() {
        return Check::warn(
            "Omarchy bar widget",
            format!("`cgranier.encore` not installed at {}", manifest.display()),
            "Run `encore-setup` to install and enable the top-bar widget.",
        );
    }
    let ver = fs::read_to_string(&manifest)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("version").and_then(|s| s.as_str()).map(str::to_string))
        .unwrap_or_else(|| "unknown".into());
    let cur = env!("CARGO_PKG_VERSION");
    if ver != "unknown" && ver != cur {
        return Check::warn(
            "Omarchy bar widget",
            format!("`cgranier.encore` v{ver} installed (Encore CLI is v{cur})"),
            "Run `encore doctor --fix` or `encore-setup` to update the bar widget.",
        );
    }
    Check::ok("Omarchy bar widget", format!("`cgranier.encore` v{ver} installed"))
}

fn check_omarchy_menu_and_hypr(cfg_home: &Path) -> Check {
    let menu = cfg_home
        .join("omarchy")
        .join("extensions")
        .join("omarchy-menu.jsonc");
    let hypr_lua = cfg_home.join("hypr").join("hyprland.lua");

    let mut missing = Vec::new();
    match fs::read_to_string(&menu) {
        Ok(text) => {
            if !text.contains("\"encore\"") {
                missing.push("menu row (`\"encore\"`)");
            }
            if !text.contains("encore prepare-exit") && !text.contains("encore-menu exit") {
                missing.push("clean-exit power overrides (`encore-menu exit` / `encore prepare-exit`)");
            }
        }
        Err(_) => missing.push("omarchy-menu.jsonc"),
    }
    let has_float = fs::read_to_string(&hypr_lua)
        .map(|t| t.contains("encore-ui"))
        .unwrap_or(false);
    if !has_float {
        missing.push("floating `encore-ui` rule in hyprland.lua");
    }

    if missing.is_empty() {
        Check::ok(
            "Omarchy menu & window rule",
            "menu row, clean-exit hooks, and floating `encore-ui` rule all configured",
        )
    } else {
        Check::warn(
            "Omarchy menu & window rule",
            format!("missing: {}", missing.join(", ")),
            "Run `encore-setup` to add missing Omarchy menu entries and window rules.",
        )
    }
}

fn discover_gecko_profiles(cfg_home: &Path, home: Option<&Path>) -> Vec<(String, PathBuf)> {
    let mut roots: Vec<(&str, PathBuf)> = vec![
        ("Firefox", cfg_home.join("mozilla/firefox")),
        ("Zen", cfg_home.join("zen")),
        ("LibreWolf", cfg_home.join("librewolf")),
    ];
    if let Some(h) = home {
        roots.push(("Firefox", h.join(".mozilla/firefox")));
        roots.push(("Zen", h.join(".zen")));
        roots.push(("LibreWolf", h.join(".librewolf")));
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (name, root) in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_dir() || !p.join("prefs.js").is_file() || !p.join("places.sqlite").is_file() {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            if seen.insert(p.clone()) {
                out.push((format!("{name} ({dir_name})"), p));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Collect browser family names currently used in live Hyprland windows or saved
/// layouts so `encore doctor` doesn't nag users about unused browsers whose old
/// config directories happen to remain in `~/.config`.
fn active_browser_families() -> std::collections::HashSet<&'static str> {
    let mut classes = Vec::new();
    if let Ok(clients) = hypr::clients() {
        for c in clients {
            classes.push(c.class);
            classes.push(c.initial_class);
        }
    }
    if let Ok(layouts) = store::list() {
        for l in layouts {
            for w in l.windows {
                classes.push(w.class);
                classes.push(w.initial_class);
            }
        }
    }
    let mut used = std::collections::HashSet::new();
    for raw in classes {
        let low = raw.to_ascii_lowercase();
        if low.contains("google-chrome") || low.starts_with("chrome-") {
            used.insert("Google Chrome");
        }
        if low == "chromium" || low.starts_with("chromium-") {
            used.insert("Chromium");
        }
        if low.contains("brave") {
            used.insert("Brave");
        }
        if low.contains("vivaldi") {
            used.insert("Vivaldi");
        }
        if low.contains("edge") {
            used.insert("Microsoft Edge");
        }
        if low.contains("opera") {
            used.insert("Opera");
        }
        if low.contains("helium") {
            used.insert("Helium");
        }
        if low.contains("firefox") {
            used.insert("Firefox");
        }
        if low == "zen" || low.starts_with("zen-") || low.contains("zen-browser") {
            used.insert("Zen");
        }
        if low.contains("librewolf") {
            used.insert("LibreWolf");
        }
    }
    used
}

fn check_browser_restore(cfg_home: Option<&Path>) -> Check {
    check_browser_restore_for(cfg_home, &active_browser_families())
}

fn check_browser_restore_for(
    cfg_home: Option<&Path>,
    active_families: &std::collections::HashSet<&'static str>,
) -> Check {
    let prewarm_active = cmd_stdout(
        "systemctl",
        &["--user", "is-active", "omarchy-browser-prewarm.service"],
    )
    .is_some_and(|s| s == "active");

    let mut ready = Vec::new();
    let mut needs_setting = Vec::new();

    if let Some(cfg) = cfg_home {
        let filter_active = !active_families.is_empty();
        for a in profile::audit_installed_chromium_browsers(cfg) {
            if filter_active && !active_families.contains(a.browser.as_str()) {
                continue;
            }
            let label = format!("{} ({})", a.browser, a.profile);
            if a.enabled {
                ready.push(label);
            } else {
                needs_setting.push(label);
            }
        }
        let home = std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .map(PathBuf::from);
        for (label, dir) in discover_gecko_profiles(cfg, home.as_deref()) {
            let family = label.split(" (").next().unwrap_or("");
            if filter_active && !active_families.contains(family) {
                continue;
            }
            if gecko::session_restore_enabled(&dir) {
                ready.push(label);
            } else {
                needs_setting.push(label);
            }
        }
    }

    let prewarm_note = if prewarm_active {
        " · omarchy-browser-prewarm active (handled automatically)"
    } else {
        ""
    };

    if !needs_setting.is_empty() {
        return Check::warn(
            "Browser tab restore",
            format!(
                "{} not set to reopen previous tabs{prewarm_note}",
                needs_setting.join(", ")
            ),
            "Enable 'Continue where you left off' (Chromium) or 'Open previous windows and tabs' (Firefox/Zen), or run `encore doctor --fix` while your browser is closed.",
        );
    }
    if !ready.is_empty() {
        return Check::ok(
            "Browser tab restore",
            format!("reopens tabs for {}{prewarm_note}", ready.join(", ")),
        );
    }
    Check::info(
        "Browser tab restore",
        format!("no active browser profiles detected yet{prewarm_note}"),
    )
}

fn check_herdr() -> Check {
    if !cmd_exists("hc") {
        return Check::info("Herdr integration", "`hc` not installed (optional)");
    }
    let status = cmd_stdout("hc", &["server", "status"]).unwrap_or_default();
    if !herdr::parse_server_running(&status) {
        return Check::info(
            "Herdr integration",
            "`hc` installed, herdr-core server not currently running",
        );
    }
    let live_count = cmd_stdout("hc", &["ls", "--json"])
        .map(|j| herdr::parse_hc_ls(&j).len())
        .unwrap_or(0);
    Check::ok(
        "Herdr integration",
        format!("herdr-core running · {live_count} local live pane(s)"),
    )
}

/// Inspect the tail of `restore.log` for recent failure/error lines.
pub fn scan_restore_log(text: &str) -> (usize, Vec<String>) {
    let lines: Vec<&str> = text.lines().collect();
    let tail = if lines.len() > 40 {
        &lines[lines.len() - 40..]
    } else {
        &lines[..]
    };
    let issues: Vec<String> = tail
        .iter()
        .filter(|l| {
            let low = l.to_ascii_lowercase();
            low.contains("failed:") || low.contains("error:") || low.contains("could not ")
        })
        .map(|l| l.trim().to_string())
        .collect();
    (lines.len(), issues)
}

fn check_restore_log() -> Check {
    let path = store::state_dir().join("restore.log");
    let Ok(text) = fs::read_to_string(&path) else {
        return Check::info(
            "Restore log",
            format!("no log yet at {} (created on first post-boot restore)", path.display()),
        );
    };
    let (total_lines, issues) = scan_restore_log(&text);
    if issues.is_empty() {
        Check::ok(
            "Restore log",
            format!("clean ({total_lines} lines in {})", path.display()),
        )
    } else {
        let sample = issues.last().cloned().unwrap_or_default();
        Check::warn(
            "Restore log",
            format!("{} recent issue(s) in {} (latest: {sample})", issues.len(), path.display()),
            format!("Inspect {}", path.display()),
        )
    }
}

/// Run all diagnostic checks and return a structured report.
pub fn run() -> DoctorReport {
    let cfg_home = xdg_config_home();
    let mut checks = vec![
        check_hyprland(),
        check_config(),
        check_layouts_and_guards(),
        check_watcher(),
    ];
    if let Some(cfg) = cfg_home.as_deref() {
        checks.push(check_post_boot_hook(cfg));
        checks.push(check_omarchy_plugin(cfg));
        checks.push(check_omarchy_menu_and_hypr(cfg));
    }
    checks.push(check_browser_restore(cfg_home.as_deref()));
    checks.push(check_herdr());
    checks.push(check_restore_log());

    let ok = !checks.iter().any(|c| c.status == Severity::Fail);
    DoctorReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        ok,
        checks,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FixAction {
    pub name: String,
    pub applied: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FixReport {
    pub actions: Vec<FixAction>,
    pub report: DoctorReport,
}

/// Remove orphaned atomic-write temp files (`*.tmp` / `.*.tmp`) from a layouts
/// directory. Returns how many were removed.
pub fn clean_stale_layout_temps(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".tmp") && entry.path().is_file() && fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Attempt safe, idempotent automatic repairs for common issues reported by
/// [`run`], then re-run diagnostics and return both the actions taken and the
/// refreshed report.
pub fn fix() -> FixReport {
    let before = run();
    let mut actions = Vec::new();

    // 1. Clean orphaned temp files in layouts dir.
    let cleaned = clean_stale_layout_temps(&store::layouts_dir());
    if cleaned > 0 {
        actions.push(FixAction {
            name: "Clean stale temp files".into(),
            applied: true,
            detail: format!("removed {cleaned} stale temp file(s)"),
        });
    }

    // 2. If any Omarchy integration check (hook, plugin, menu/rule) warned or
    // failed, re-run `encore-setup` when available.
    let needs_setup = before.checks.iter().any(|c| {
        matches!(c.status, Severity::Warn | Severity::Fail)
            && matches!(
                c.name.as_str(),
                "Post-boot hook" | "Omarchy bar widget" | "Omarchy menu & window rule"
            )
    });
    if needs_setup {
        if cmd_exists("encore-setup") {
            match Command::new("encore-setup").output() {
                Ok(out) if out.status.success() => actions.push(FixAction {
                    name: "Refresh Omarchy integration".into(),
                    applied: true,
                    detail: "ran `encore-setup` successfully".into(),
                }),
                Ok(out) => {
                    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    actions.push(FixAction {
                        name: "Refresh Omarchy integration".into(),
                        applied: false,
                        detail: format!("`encore-setup` exited with {}: {err}", out.status),
                    });
                }
                Err(e) => actions.push(FixAction {
                    name: "Refresh Omarchy integration".into(),
                    applied: false,
                    detail: format!("could not run `encore-setup`: {e}"),
                }),
            }
        } else {
            actions.push(FixAction {
                name: "Refresh Omarchy integration".into(),
                applied: false,
                detail: "`encore-setup` not found on PATH".into(),
            });
        }
    }

    // 3. Ensure `encore-watch.service` is enabled and running if stopped.
    if !guard::watcher_running() {
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        match Command::new("systemctl")
            .args(["--user", "enable", "--now", "encore-watch.service"])
            .output()
        {
            Ok(out) if out.status.success() => actions.push(FixAction {
                name: "Start watcher service".into(),
                applied: true,
                detail: "enabled and started `encore-watch.service`".into(),
            }),
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                actions.push(FixAction {
                    name: "Start watcher service".into(),
                    applied: false,
                    detail: format!("systemctl failed: {err}"),
                });
            }
            Err(e) => actions.push(FixAction {
                name: "Start watcher service".into(),
                applied: false,
                detail: format!("could not run systemctl: {e}"),
            }),
        }
    }

    // 4. Capture an initial `last` snapshot if none exists yet and Hyprland is live.
    if store::load(store::AUTO).is_err()
        && std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .ok()
            .filter(|s| !s.is_empty())
            .is_some()
    {
        match capture::snapshot(store::AUTO).and_then(|l| {
            let count = l.windows.len();
            if count == 0 {
                anyhow::bail!("no open windows to snapshot yet");
            }
            store::save(&l)?;
            Ok(count)
        }) {
            Ok(count) => actions.push(FixAction {
                name: "Capture initial layout".into(),
                applied: true,
                detail: format!("saved {count} live window(s) to `last`"),
            }),
            Err(e) => actions.push(FixAction {
                name: "Capture initial layout".into(),
                applied: false,
                detail: format!("skipped: {e}"),
            }),
        }
    }

    // 5. Enable "Continue where you left off" on any closed active Chromium-family
    // profile that doesn't have it enabled yet.
    if let Some(cfg) = xdg_config_home() {
        let active = active_browser_families();
        let filter_active = !active.is_empty();
        for a in profile::audit_installed_chromium_browsers(&cfg) {
            if a.enabled || (filter_active && !active.contains(a.browser.as_str())) {
                continue;
            }
            let label = format!("{} ({})", a.browser, a.profile);
            match profile::enable_chromium_restore_on_startup(&a.user_data_dir, &a.prefs_path) {
                Ok(true) => actions.push(FixAction {
                    name: format!("Enable tab restore for {label}"),
                    applied: true,
                    detail: "set `session.restore_on_startup = 1` in Preferences".into(),
                }),
                Ok(false) => actions.push(FixAction {
                    name: format!("Enable tab restore for {label}"),
                    applied: false,
                    detail: "browser is currently open — close it and re-run `encore doctor --fix`, or turn on 'Continue where you left off' in browser Settings".into(),
                }),
                Err(e) => actions.push(FixAction {
                    name: format!("Enable tab restore for {label}"),
                    applied: false,
                    detail: format!("could not update Preferences: {e}"),
                }),
            }
        }
    }

    FixReport {
        actions,
        report: run(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_restore_log_for_recent_errors() {
        let clean = "launched 5 window(s) from `last`\n  arranged workspace 1: ok\n";
        let (n, issues) = scan_restore_log(clean);
        assert_eq!(n, 2);
        assert!(issues.is_empty());

        let dirty = "launched 5 window(s)\n  failed: ghostty — not found\n  error: socket closed\n";
        let (_, issues) = scan_restore_log(dirty);
        assert_eq!(issues.len(), 2);
        assert!(issues[0].contains("ghostty"));
    }

    #[test]
    fn cleans_stale_layout_temp_files_only() {
        let dir = std::env::temp_dir().join(format!("encore-doctor-tmp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("last.json"), "{}").unwrap();
        fs::write(dir.join(".last.json.123.tmp"), "{}").unwrap();
        fs::write(dir.join("orphan.tmp"), "{}").unwrap();

        assert_eq!(clean_stale_layout_temps(&dir), 2);
        assert!(dir.join("last.json").exists());
        assert!(!dir.join(".last.json.123.tmp").exists());
        assert!(!dir.join("orphan.tmp").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn browser_restore_check_warns_when_disabled_and_passes_when_enabled() {
        let dir = std::env::temp_dir().join(format!("encore-doctor-browser-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let prefs = dir.join("google-chrome/Default/Preferences");
        fs::create_dir_all(prefs.parent().unwrap()).unwrap();
        fs::write(&prefs, r#"{"session":{"restore_on_startup":5}}"#).unwrap();

        let empty = std::collections::HashSet::new();
        let warn = check_browser_restore_for(Some(&dir), &empty);
        assert_eq!(warn.status, Severity::Warn);
        assert!(warn.detail.contains("Google Chrome (Default)"));

        // Unused browser families are ignored when the user's active browser is different.
        let mut brave_only = std::collections::HashSet::new();
        brave_only.insert("Brave");
        let info = check_browser_restore_for(Some(&dir), &brave_only);
        assert_eq!(info.status, Severity::Info);

        fs::write(&prefs, r#"{"session":{"restore_on_startup":1}}"#).unwrap();
        let ok = check_browser_restore_for(Some(&dir), &empty);
        assert_eq!(ok.status, Severity::Ok);
        assert!(ok.detail.contains("Google Chrome (Default)"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
