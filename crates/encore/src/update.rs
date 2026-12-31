//! Cached GitHub release update checking, 1-click Arch package self-update,
//! and launching the user's default coding agent with the Encore skill.

use crate::store;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

pub const REPO: &str = "cgranier/encore";
pub const RELEASES_URL: &str = "https://github.com/cgranier/encore/releases";
pub const CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);

pub const DEFAULT_AGENT_PROMPT: &str = "Use the encore skill. Run `encore doctor` and `encore status --json`, summarize my current Encore setup and saved layouts, highlight any warnings or improvements, and ask how I'd like to configure, organize, save, switch, or troubleshoot my layouts.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub current: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    pub update_available: bool,
    pub release_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<DateTime<Utc>>,
    pub cached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedRelease {
    latest: String,
    release_url: String,
    checked_at: DateTime<Utc>,
}

/// Parse a semantic version like `0.3.1` or `v0.4.0-rc1` into `(major, minor, patch)`.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().trim_start_matches(['v', 'V']);
    let core = clean.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

/// Whether `latest` is strictly newer than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_semver(latest), parse_semver(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

fn cache_path() -> PathBuf {
    store::state_dir().join("update-check.json")
}

fn read_cache() -> Option<CachedRelease> {
    let text = fs::read_to_string(cache_path()).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_cache(entry: &CachedRelease) {
    let path = cache_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(entry) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

fn info_from_cache(c: &CachedRelease) -> UpdateInfo {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let latest_clean = c.latest.trim_start_matches(['v', 'V']).to_string();
    let update_available = is_newer(&latest_clean, &current);
    UpdateInfo {
        current,
        latest: Some(latest_clean),
        update_available,
        release_url: c.release_url.clone(),
        checked_at: Some(c.checked_at),
        cached: true,
        error: None,
    }
}

/// Return cached update status with zero network I/O (used by `encore status --json`).
pub fn cached_status() -> UpdateInfo {
    if let Some(c) = read_cache() {
        return info_from_cache(&c);
    }
    UpdateInfo {
        current: env!("CARGO_PKG_VERSION").to_string(),
        latest: None,
        update_available: false,
        release_url: RELEASES_URL.to_string(),
        checked_at: None,
        cached: true,
        error: None,
    }
}

/// Check GitHub Releases for a newer Encore version, using a 6-hour on-disk
/// cache unless `force` is true.
pub fn check_update(force: bool) -> UpdateInfo {
    let now = Utc::now();
    if !force {
        if let Some(c) = read_cache() {
            let age = (now - c.checked_at).to_std().unwrap_or(CACHE_TTL);
            if age < CACHE_TTL {
                return info_from_cache(&c);
            }
        }
    }

    let current = env!("CARGO_PKG_VERSION").to_string();
    let api_url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let ua = format!("encore/{current}");
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "5",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            &format!("User-Agent: {ua}"),
            &api_url,
        ])
        .output();

    let Ok(out) = out else {
        return UpdateInfo {
            current,
            latest: None,
            update_available: false,
            release_url: RELEASES_URL.to_string(),
            checked_at: Some(now),
            cached: false,
            error: Some("curl not available".into()),
        };
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return UpdateInfo {
            current,
            latest: None,
            update_available: false,
            release_url: RELEASES_URL.to_string(),
            checked_at: Some(now),
            cached: false,
            error: Some(if stderr.is_empty() {
                "could not reach GitHub Releases".into()
            } else {
                stderr
            }),
        };
    }

    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return UpdateInfo {
            current,
            latest: None,
            update_available: false,
            release_url: RELEASES_URL.to_string(),
            checked_at: Some(now),
            cached: false,
            error: Some("invalid JSON from GitHub Releases API".into()),
        };
    };
    let Some(tag) = val.get("tag_name").and_then(|v| v.as_str()) else {
        return UpdateInfo {
            current,
            latest: None,
            update_available: false,
            release_url: RELEASES_URL.to_string(),
            checked_at: Some(now),
            cached: false,
            error: Some("no tag_name in release response".into()),
        };
    };
    let latest_clean = tag.trim().trim_start_matches(['v', 'V']).to_string();
    let release_url = val
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{RELEASES_URL}/tag/v{latest_clean}"));

    let entry = CachedRelease {
        latest: latest_clean.clone(),
        release_url: release_url.clone(),
        checked_at: now,
    };
    write_cache(&entry);

    let update_available = is_newer(&latest_clean, &current);
    UpdateInfo {
        current,
        latest: Some(latest_clean),
        update_available,
        release_url,
        checked_at: Some(now),
        cached: false,
        error: None,
    }
}

/// Download, SHA256-verify, and install the latest Arch Linux `.pkg.tar.zst`
/// release from GitHub, then run `encore-setup`.
pub fn run_self_update() -> Result<()> {
    let info = check_update(true);
    if let Some(err) = &info.error {
        bail!("update check failed: {err}");
    }
    let Some(latest) = &info.latest else {
        bail!("could not determine latest Encore release");
    };
    if !info.update_available {
        println!("Encore v{} is already up to date.", info.current);
        return Ok(());
    }

    let arch = std::env::consts::ARCH;
    let pkg_name = format!("encore-session-{latest}-1-{arch}.pkg.tar.zst");
    let base_url = format!("https://github.com/{REPO}/releases/download/v{latest}");
    let tmp_dir = create_private_update_dir().context("creating private update directory")?;

    let pkg_path = tmp_dir.join(&pkg_name);
    let sums_path = tmp_dir.join("SHA256SUMS");

    println!("==> Downloading {pkg_name} (v{} -> v{latest})", info.current);
    let dl_pkg = Command::new("curl")
        .args(["-fL", "--progress-bar", "-o"])
        .arg(&pkg_path)
        .arg(format!("{base_url}/{pkg_name}"))
        .status()
        .context("running curl to download package")?;
    if !dl_pkg.success() {
        let _ = fs::remove_dir_all(&tmp_dir);
        bail!("failed to download {base_url}/{pkg_name}");
    }

    let dl_sums = Command::new("curl")
        .args(["-fsSL", "-o"])
        .arg(&sums_path)
        .arg(format!("{base_url}/SHA256SUMS"))
        .status()
        .context("running curl to download SHA256SUMS")?;
    if !dl_sums.success() {
        let _ = fs::remove_dir_all(&tmp_dir);
        bail!("failed to download {base_url}/SHA256SUMS");
    }

    println!("==> Verifying SHA256 checksum");
    let verify = Command::new("sha256sum")
        .args(["-c", "SHA256SUMS"])
        .current_dir(&tmp_dir)
        .status()
        .context("running sha256sum")?;
    if !verify.success() {
        let _ = fs::remove_dir_all(&tmp_dir);
        bail!("SHA256 verification failed for {pkg_name}");
    }

    println!("==> Installing {pkg_name}");
    let pkg_str = pkg_path.to_string_lossy().into_owned();
    let pacman_cmd = format!("pacman -U --noconfirm {pkg_str}");
    // Inform Omarchy's polkit agent if available.
    let _ = Command::new("omarchy-shell")
        .args([
            "-q",
            "omarchy.polkit",
            "expect",
            &pacman_cmd,
            &format!("Encore needs to install update v{latest} ({pkg_name})."),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let install = Command::new("pkexec")
        .args(["pacman", "-U", "--noconfirm", &pkg_str])
        .status()
        .context("running pkexec pacman -U")?;
    let _ = fs::remove_dir_all(&tmp_dir);
    if !install.success() {
        bail!("pacman installation failed or was cancelled");
    }

    println!("==> Running encore-setup");
    let setup = Command::new("encore-setup")
        .status()
        .context("running encore-setup")?;
    if !setup.success() {
        bail!("package installed, but `encore-setup` exited with {setup}; run `encore-setup` manually");
    }
    println!("Updated Encore to v{latest}!");
    Ok(())
}

/// Create an exclusive `0o700` directory with an unpredictable name inside
/// `$XDG_RUNTIME_DIR` (falling back to `temp_dir`) so another local user cannot
/// pre-create or race the downloaded package before `pkexec pacman -U`.
fn create_private_update_dir() -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;

    let parent = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);

    let pid = std::process::id();
    for attempt in 0..32u64 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = parent.join(format!("encore-update-{pid}-{nanos:x}-{attempt}"));
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    bail!("could not allocate a unique private update directory")
}

fn cmd_exists(bin: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

/// Launch the user's default coding agent seeded with the Encore skill and a
/// proactive prompt. Uses Omarchy's native `omarchy-agent-prompt` when present,
/// falling back to spawning an installed CLI agent inside a terminal.
pub fn launch_agent(custom_prompt: Option<&str>) -> Result<()> {
    let prompt = custom_prompt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_AGENT_PROMPT);

    if cmd_exists("omarchy-agent-prompt") {
        Command::new("omarchy-agent-prompt")
            .arg(prompt)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("launching omarchy-agent-prompt")?;
        return Ok(());
    }

    // Fallback for non-Omarchy Hyprland systems: find an installed agent CLI
    // and open it inside an available terminal emulator.
    let agent_cmd: Option<Vec<String>> = if cmd_exists("agy") {
        Some(vec!["agy".into(), "-i".into(), prompt.into()])
    } else if cmd_exists("claude") {
        Some(vec!["claude".into(), prompt.into()])
    } else if cmd_exists("codex") {
        Some(vec!["codex".into(), prompt.into()])
    } else if cmd_exists("opencode") {
        Some(vec![
            "opencode".into(),
            "--prompt".into(),
            prompt.into(),
        ])
    } else {
        None
    };
    let Some(argv) = agent_cmd else {
        return Err(anyhow!(
            "no coding agent found (install agy, claude, codex, or opencode, or set a default via `omarchy default agent`)"
        ));
    };

    let term = std::env::var("TERMINAL")
        .ok()
        .filter(|t| !t.is_empty() && cmd_exists(t))
        .or_else(|| {
            ["foot", "ghostty", "kitty", "alacritty"]
                .into_iter()
                .find(|t| cmd_exists(t))
                .map(str::to_string)
        })
        .ok_or_else(|| anyhow!("no terminal emulator found to host the agent"))?;

    let mut cmd = Command::new(&term);
    if term.contains("ghostty") || term.contains("alacritty") {
        cmd.arg("-e");
    }
    cmd.args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("launching agent in {term}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_compares_semvers() {
        assert_eq!(parse_semver("0.3.1"), Some((0, 3, 1)));
        assert_eq!(parse_semver("v0.4.0"), Some((0, 4, 0)));
        assert_eq!(parse_semver("v1.2.3-rc1"), Some((1, 2, 3)));
        assert!(is_newer("0.4.0", "0.3.1"));
        assert!(is_newer("v0.3.2", "0.3.1"));
        assert!(!is_newer("0.3.1", "0.3.1"));
        assert!(!is_newer("0.3.0", "0.3.1"));
    }
}
