//! `encore doctor` — single-command diagnostics for Hyprland, watcher,
//! sleep/wake listener, Omarchy integration, Herdr, and recent restore logs.

use crate::{config, guard, herdr, hypr, model, store};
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
        Ok(cfg) => Check::ok(
            "Config",
            format!(
                "valid ({}) · monitor profiles={}, herdr={}",
                path.display(),
                if cfg.auto_monitor_profiles { "on" } else { "off" },
                if cfg.restore_herdr_sessions { "on" } else { "off" }
            ),
        ),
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
            if !text.contains("encore prepare-exit") {
                missing.push("clean-exit power overrides (`encore prepare-exit`)");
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

fn check_browser_prewarm() -> Check {
    let active = cmd_stdout(
        "systemctl",
        &["--user", "is-active", "omarchy-browser-prewarm.service"],
    )
    .is_some_and(|s| s == "active");
    if active {
        Check::info(
            "Browser prewarm",
            "omarchy-browser-prewarm.service active (Encore strips hidden-prewarm flags automatically; enable 'Continue where you left off' in Chrome/Chromium for multi-window tab restore)",
        )
    } else {
        Check::info(
            "Browser prewarm",
            "omarchy-browser-prewarm.service not active (enable 'Continue where you left off' in Chrome/Chromium for multi-window tab restore)",
        )
    }
}

fn check_herdr() -> Check {
    if !cmd_exists("hc") {
        return Check::info("Herdr integration", "`hc` not installed (optional)");
    }
    let status = cmd_stdout("hc", &["server", "status"]).unwrap_or_default();
    if !status.contains("running") {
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
    let mut checks = vec![
        check_hyprland(),
        check_config(),
        check_layouts_and_guards(),
        check_watcher(),
    ];
    if let Some(cfg_home) = xdg_config_home() {
        checks.push(check_post_boot_hook(&cfg_home));
        checks.push(check_omarchy_plugin(&cfg_home));
        checks.push(check_omarchy_menu_and_hypr(&cfg_home));
    }
    checks.push(check_browser_prewarm());
    checks.push(check_herdr());
    checks.push(check_restore_log());

    let ok = !checks.iter().any(|c| c.status == Severity::Fail);
    DoctorReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        ok,
        checks,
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
}
