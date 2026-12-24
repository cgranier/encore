//! Mark Chromium-family profiles as cleanly exited before a relaunch.
//!
//! Restore leaves a browser's normal windows and tabs to the browser's own
//! session restore. Chromium records how each profile was last left in
//! `profile.exit_type` in the profile's `Preferences` file: it writes
//! `Crashed` when it starts and `Normal` when it shuts down cleanly
//! (`SessionEnded` when the session ends under it). After a reboot, logout
//! or crash the value is usually still `Crashed`, and the browser then shows
//! the "Restore pages?" bubble instead of reopening the tabs. Setting it to
//! `Normal` before the relaunch makes the browser restore them silently.
//! `profile.exit_type` is the only key involved: the older boolean
//! `profile.exited_cleanly` is no longer read (current Chromium does not
//! contain the string), and the `exited_cleanly` in `Local State` belongs
//! to the metrics code, not to session restore.
//!
//! The file is only touched while no browser uses its user-data directory.
//! A running browser holds the `SingletonLock` symlink there
//! (`<hostname>-<pid>`) and rewrites `Preferences` from memory, so an edit
//! would be lost at best. See [`in_use`] for how a lock is judged stale.
//!
//! Edits are atomic (a temporary file in the same directory, renamed over
//! the original, with the original's permissions) and minimal: only the
//! value's characters change. A file that does not parse, or does not have
//! the expected shape, is left alone.
//!
//! Only profiles set to "Continue where you left off"
//! (`session.restore_on_startup` is 1) are marked. With any other startup
//! setting a cleanly exited browser opens its start page only, so the
//! bubble is worth keeping there: it is the offer to restore the tabs.

use crate::browser;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The value Chromium writes on a clean shutdown.
const CLEAN: &str = "Normal";
/// Values that are rewritten to [`CLEAN`]. Anything else is left alone, in
/// case a future Chromium gives it a meaning of its own.
const UNCLEAN: &[&str] = &["Crashed", "SessionEnded"];
/// `session.restore_on_startup` for "Continue where you left off": the only
/// startup setting with which a cleanly exited browser reopens its tabs.
const CONTINUE: i64 = 1;

/// Effective `session.restore_on_startup` preference from a Chromium `Preferences`
/// document. Modern signed-in Chrome/Chromium stores synced startup settings
/// under `/account_values/session/restore_on_startup` (taking precedence over
/// local `/session/restore_on_startup` in Chromium's `DualLayerUserPrefStore`).
fn restore_on_startup_value(root: &Value) -> Option<i64> {
    root.pointer("/account_values/session/restore_on_startup")
        .and_then(Value::as_i64)
        .or_else(|| {
            root.pointer("/session/restore_on_startup")
                .and_then(Value::as_i64)
        })
}

/// Base directory of Chromium's default user-data directories:
/// `$CHROME_CONFIG_HOME`, else `$XDG_CONFIG_HOME`, else `~/.config`, as in
/// Chromium's `chrome_paths_linux.cc`.
pub fn chromium_config_home() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    var("CHROME_CONFIG_HOME")
        .or_else(|| var("XDG_CONFIG_HOME"))
        .or_else(|| var("HOME").map(|h| h.join(".config")))
}

/// The user-data directory a browser started with `argv` (in `cwd`) uses:
/// its `--user-data-dir=`, made absolute against `cwd` as Chromium does, or
/// the browser's default under `config_home`. Chromium takes the last
/// occurrence of a switch.
pub fn user_data_dir(argv: &[String], cwd: Option<&str>, config_home: &Path) -> Option<PathBuf> {
    let program = argv.first()?;
    let given = argv
        .iter()
        .skip(1)
        .rev()
        .find_map(|a| a.strip_prefix("--user-data-dir="));
    match given {
        Some("") => None,
        Some(dir) if dir.starts_with('/') => Some(PathBuf::from(dir)),
        Some(dir) => cwd
            .filter(|c| c.starts_with('/'))
            .map(|c| Path::new(c).join(dir)),
        None => browser::default_user_data_dir(program).map(|d| config_home.join(d)),
    }
}

/// `<hostname>-<pid>` from a `SingletonLock` target. The hostname may itself
/// contain `-`.
pub fn parse_singleton_lock(target: &str) -> Option<(&str, i32)> {
    let (host, pid) = target.rsplit_once('-')?;
    let pid: i32 = pid.parse().ok()?;
    (!host.is_empty() && pid > 0).then_some((host, pid))
}

/// What is known about the process a lock names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pid {
    /// No such process.
    Gone,
    /// Alive, running this executable.
    Exe(String),
    /// Alive, but its executable cannot be read.
    Unknown,
}

/// Whether a `SingletonLock` with target `target` means the user-data
/// directory is in use. Like Chromium itself, a lock is stale when it names
/// this host and a process that is gone or is not a browser (its pid was
/// reused after a reboot). Anything that cannot be judged counts as in use:
/// an unreadable target, another host (a shared home directory), our own
/// hostname unknown, or a live process whose executable cannot be read.
/// `program` is the browser about to be launched, for one that is not in
/// the built-in list. `Some(why)` when in use.
pub fn lock_in_use(
    target: &str,
    hostname: Option<&str>,
    program: &str,
    pid_state: impl Fn(i32) -> Pid,
) -> Option<String> {
    let Some((host, pid)) = parse_singleton_lock(target) else {
        return Some(format!(
            "SingletonLock points at `{target}`, which is not <host>-<pid>"
        ));
    };
    match hostname {
        None => return Some("SingletonLock exists and this host's name is unknown".into()),
        Some(h) if h != host => {
            return Some(format!(
                "SingletonLock is held by host `{host}` (pid {pid})"
            ))
        }
        Some(_) => {}
    }
    match pid_state(pid) {
        Pid::Gone => None,
        Pid::Unknown => Some(format!("SingletonLock is held by live pid {pid}")),
        Pid::Exe(exe) => {
            let exe = exe.trim_end_matches(" (deleted)");
            let name = crate::terminal::basename(exe);
            let same = !name.is_empty() && name == crate::terminal::basename(program);
            (same || browser::is_chromium_browser(&[exe]))
                .then(|| format!("SingletonLock is held by running {name} (pid {pid})"))
        }
    }
}

/// The first process in `procs` (pid, argv, cwd) that is a browser using
/// `dir`, compared after resolving symlinks. Catches a browser whose lock is
/// missing or names another host.
pub fn process_using(
    dir: &Path,
    procs: &[(i32, Vec<String>, Option<String>)],
    config_home: &Path,
) -> Option<i32> {
    let want = canonical(dir);
    let mut cache: HashMap<PathBuf, PathBuf> = HashMap::new();
    procs.iter().find_map(|(pid, argv, cwd)| {
        let program = argv.first()?;
        if !browser::is_chromium_browser(&[program.as_str()]) {
            return None;
        }
        let theirs = user_data_dir(argv, cwd.as_deref(), config_home)?;
        let resolved = cache.entry(theirs).or_insert_with_key(|p| canonical(p));
        (*resolved == want).then_some(*pid)
    })
}

fn canonical(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Snapshot of live Chromium-family browser processes `(pid, argv, cwd)`.
/// Filters by `/proc/<pid>/exe` before reading `cmdline` and `cwd` so
/// unrelated processes do not incur extra syscalls.
pub fn live_browser_processes() -> Vec<(i32, Vec<String>, Option<String>)> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(|pid| {
            let exe = fs::read_link(format!("/proc/{pid}/exe"))
                .ok()
                .map(|p| p.to_string_lossy().into_owned())?;
            let exe_clean = exe.trim_end_matches(" (deleted)");
            if !browser::is_chromium_browser(&[exe_clean]) {
                return None;
            }
            let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            let argv = crate::capture::split_cmdline(&raw, Some(exe_clean));
            let cwd = fs::read_link(format!("/proc/{pid}/cwd"))
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            (!argv.is_empty()).then_some((pid, argv, cwd))
        })
        .collect()
}

/// Whether a browser is using `dir`, checked two ways: its `SingletonLock`
/// (see [`lock_in_use`]) and the live processes (see [`process_using`]).
/// `Some(why)` when it is, or when that cannot be ruled out.
pub fn in_use(dir: &Path, program: &str, config_home: &Path) -> Option<String> {
    in_use_with_procs(dir, program, config_home, &live_browser_processes())
}

/// Like [`in_use`], reusing a pre-fetched [`live_browser_processes`] snapshot.
pub fn in_use_with_procs(
    dir: &Path,
    program: &str,
    config_home: &Path,
    procs: &[(i32, Vec<String>, Option<String>)],
) -> Option<String> {
    let lock = dir.join("SingletonLock");
    match fs::read_link(&lock) {
        Ok(target) => {
            let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty());
            if let Some(why) = lock_in_use(
                &target.to_string_lossy(),
                hostname.as_deref(),
                program,
                pid_state,
            ) {
                return Some(why);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        // Not a symlink, or unreadable: not Chromium's lock as we know it.
        Err(e) => return Some(format!("cannot read {}: {e}", lock.display())),
    }
    process_using(dir, procs, config_home)
        .map(|pid| format!("a browser using it is running (pid {pid})"))
}

/// Whether a browser process using `dir` is running: the ordinary reason a
/// directory is left alone, not worth a note in the restore report.
pub fn browser_running(dir: &Path, config_home: &Path) -> bool {
    process_using(dir, &live_browser_processes(), config_home).is_some()
}

fn pid_state(pid: i32) -> Pid {
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    if !proc_dir.exists() {
        return Pid::Gone;
    }
    match fs::read_link(proc_dir.join("exe")) {
        Ok(exe) => Pid::Exe(exe.to_string_lossy().into_owned()),
        Err(_) => Pid::Unknown,
    }
}

/// `Preferences` files of the profiles in a user-data directory: those of
/// its subdirectories that have one (`Default`, `Profile 1`, ...). That
/// covers every profile `Local State` lists, plus any it has lost track of.
/// Internal Chromium directories (`System Profile`, `Guest Profile`) are
/// skipped. Sorted, so reports come out in a stable order. A missing
/// directory (the browser never ran) has none.
pub fn profile_preferences(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            !matches!(
                e.file_name().to_str(),
                Some("System Profile" | "Guest Profile")
            )
        })
        .map(|e| e.path().join("Preferences"))
        .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
        .collect();
    out.sort();
    Ok(out)
}

/// What [`mark_text`] decided for one `Preferences` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// Already `Normal`, or no `exit_type` at all (Chromium reads a missing
    /// value as a clean exit).
    Clean,
    /// Rewrite the file to `text`; `was` is the previous value.
    Marked { was: String, text: String },
    /// Left alone, with why.
    Skip(String),
}

/// Set `profile.exit_type` to `Normal` in the text of a `Preferences` file.
/// Only the value's characters change when the value can be found in the
/// text unambiguously (checked by parsing the result); otherwise the file
/// is written out again by serde_json, which keeps its content but not its
/// key order or spacing (Chromium rewrites the whole file on its next save
/// anyway).
pub fn mark_text(text: &str) -> Edit {
    let mut root: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return Edit::Skip(format!("not JSON ({e})")),
    };
    let Some(profile) = root.get_mut("profile") else {
        return Edit::Skip("no `profile` object".into());
    };
    let Some(profile) = profile.as_object_mut() else {
        return Edit::Skip("`profile` is not an object".into());
    };
    let was = match profile.get("exit_type") {
        None => return Edit::Clean,
        Some(Value::String(s)) if s == CLEAN => return Edit::Clean,
        Some(Value::String(s)) if UNCLEAN.contains(&s.as_str()) => s.clone(),
        Some(other) => return Edit::Skip(format!("unexpected exit_type {other}")),
    };
    // With any other startup setting a `Normal` exit makes the browser open
    // its start page and nothing else, and the "Restore pages?" bubble that
    // `Crashed` brings is then the only offer to get the tabs back.
    if restore_on_startup_value(&root) != Some(CONTINUE) {
        return Edit::Skip(
            "the profile is not set to continue where you left off, so the browser's own restore prompt is kept"
                .into(),
        );
    }
    let Some(profile) = root.get_mut("profile").and_then(Value::as_object_mut) else {
        return Edit::Skip("`profile` is not an object".into());
    };
    profile.insert("exit_type".into(), Value::String(CLEAN.into()));
    let text = replace_in_place(text, &was, &root)
        .or_else(|| serde_json::to_string(&root).ok())
        .expect("a parsed JSON value serializes");
    Edit::Marked { was, text }
}

/// `text` with one `"exit_type": "<was>"` changed to `"Normal"`, if that
/// gives exactly `expected`. Tries each occurrence, since another object
/// might have an `exit_type` key too.
fn replace_in_place(text: &str, was: &str, expected: &Value) -> Option<String> {
    let key = "\"exit_type\"";
    let old = serde_json::to_string(was).ok()?;
    let new = serde_json::to_string(CLEAN).ok()?;
    text.match_indices(key).find_map(|(i, _)| {
        let after_key = text[i + key.len()..].trim_start();
        let value = after_key.strip_prefix(':')?.trim_start();
        if !value.starts_with(&old) {
            return None;
        }
        let start = text.len() - value.len();
        let candidate = format!("{}{new}{}", &text[..start], &text[start + old.len()..]);
        (serde_json::from_str::<Value>(&candidate).ok().as_ref() == Some(expected))
            .then_some(candidate)
    })
}

/// Replace `path` with `contents` atomically: write a temporary file next to
/// it with the same permissions, flush it to disk, and rename it over
/// `path`. A crash leaves either the old file or the new one, never half of
/// one (Chromium writes `Preferences` the same way).
pub fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    let dir = path
        .parent()
        .with_context(|| format!("{} has no directory", path.display()))?;
    let name = path
        .file_name()
        .with_context(|| format!("{} has no file name", path.display()))?;
    let tmp = dir.join(format!(
        ".{}.encore-{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let result = (|| -> Result<()> {
        // A leftover from an encore that died mid-write.
        let _ = fs::remove_file(&tmp);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.set_permissions(meta.permissions())
            .with_context(|| format!("setting permissions on {}", tmp.display()))?;
        f.write_all(contents)
            .and_then(|()| f.sync_all())
            .with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("renaming over {}", path.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    } else if let Ok(d) = fs::File::open(dir) {
        // Persist the rename itself; best effort.
        let _ = d.sync_all();
    }
    result
}

/// What happened to one profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Set to `Normal` (or would be, in a dry run); `was` is the old value.
    Marked { prefs: PathBuf, was: String },
    /// Nothing to do.
    Clean { prefs: PathBuf },
    /// Left alone or failed, with why.
    NotMarked { prefs: PathBuf, why: String },
}

/// Mark every profile in the user-data directory `dir` of the browser
/// `program` as cleanly exited, unless a browser is using it. With
/// `dry_run`, only report what would be done. `Err(why)` when the whole
/// directory was left alone.
pub fn mark_clean_exit(
    dir: &Path,
    program: &str,
    config_home: &Path,
    dry_run: bool,
) -> std::result::Result<Vec<Outcome>, String> {
    mark_clean_exit_with_procs(dir, program, config_home, &live_browser_processes(), dry_run)
}

/// Like [`mark_clean_exit`], reusing a pre-fetched [`live_browser_processes`]
/// snapshot so multiple user-data directories do not re-scan `/proc`.
pub fn mark_clean_exit_with_procs(
    dir: &Path,
    program: &str,
    config_home: &Path,
    procs: &[(i32, Vec<String>, Option<String>)],
    dry_run: bool,
) -> std::result::Result<Vec<Outcome>, String> {
    if let Some(why) = in_use_with_procs(dir, program, config_home, procs) {
        return Err(format!(
            "browser profiles in {} left alone: {why}",
            dir.display()
        ));
    }
    let prefs = profile_preferences(dir).map_err(|e| format!("{e:#}"))?;
    Ok(prefs.into_iter().map(|p| mark_file(&p, dry_run)).collect())
}

/// Mark one `Preferences` file (see [`mark_text`]).
pub fn mark_file(prefs: &Path, dry_run: bool) -> Outcome {
    let prefs = prefs.to_path_buf();
    let text = match fs::read_to_string(&prefs) {
        Ok(t) => t,
        Err(e) => {
            return Outcome::NotMarked {
                prefs,
                why: format!("cannot read it: {e}"),
            }
        }
    };
    match mark_text(&text) {
        Edit::Clean => Outcome::Clean { prefs },
        Edit::Skip(why) => Outcome::NotMarked { prefs, why },
        Edit::Marked { was, text } => {
            if dry_run {
                return Outcome::Marked { prefs, was };
            }
            match write_atomic(&prefs, text.as_bytes()) {
                Ok(()) => Outcome::Marked { prefs, was },
                Err(e) => Outcome::NotMarked {
                    prefs,
                    why: format!("{e:#}"),
                },
            }
        }
    }
}

/// Audit result for one Chromium-family profile's `session.restore_on_startup`
/// preference (`1` = "Continue where you left off").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserRestoreAudit {
    pub browser: String,
    pub profile: String,
    pub user_data_dir: PathBuf,
    pub prefs_path: PathBuf,
    pub enabled: bool,
    pub current_value: Option<i64>,
}

const KNOWN_CHROMIUM_DIRS: &[(&str, &str)] = &[
    ("Google Chrome", "google-chrome"),
    ("Chromium", "chromium"),
    ("Brave", "BraveSoftware/Brave-Browser"),
    ("Vivaldi", "vivaldi"),
    ("Microsoft Edge", "microsoft-edge"),
    ("Opera", "opera"),
    ("Helium", "net.imput.helium"),
];

/// Inspect installed Chromium-family profiles under `cfg_home` (typically
/// `~/.config`) to check whether "Continue where you left off" is enabled.
pub fn audit_installed_chromium_browsers(cfg_home: &Path) -> Vec<BrowserRestoreAudit> {
    let mut out = Vec::new();
    for (display, rel) in KNOWN_CHROMIUM_DIRS {
        let user_data_dir = cfg_home.join(rel);
        let Ok(prefs_files) = profile_preferences(&user_data_dir) else {
            continue;
        };
        for prefs_path in prefs_files {
            let profile = prefs_path
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Default".into());
            let Ok(text) = fs::read_to_string(&prefs_path) else {
                continue;
            };
            let Ok(root) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let val = restore_on_startup_value(&root);
            out.push(BrowserRestoreAudit {
                browser: (*display).to_string(),
                profile,
                user_data_dir: user_data_dir.clone(),
                prefs_path,
                enabled: val == Some(CONTINUE),
                current_value: val,
            });
        }
    }
    out
}

/// Enable "Continue where you left off" (`session.restore_on_startup = 1`) in
/// a Chromium-family `Preferences` file, refusing to edit while the browser's
/// `SingletonLock` or a live browser process is using `user_data_dir`.
/// Returns `Ok(true)` if modified, `Ok(false)` if already enabled or skipped
/// because the browser is running.
pub fn enable_chromium_restore_on_startup(user_data_dir: &Path, prefs: &Path) -> Result<bool> {
    let lock = user_data_dir.join("SingletonLock");
    match fs::read_link(&lock) {
        Ok(target) => {
            let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty());
            if lock_in_use(
                &target.to_string_lossy(),
                hostname.as_deref(),
                "",
                pid_state,
            )
            .is_some()
            {
                return Ok(false);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Ok(false),
    }
    let text = fs::read_to_string(prefs)
        .with_context(|| format!("reading {}", prefs.display()))?;
    let mut root: Value = serde_json::from_str(&text)
        .with_context(|| format!("parsing {}", prefs.display()))?;
    if restore_on_startup_value(&root) == Some(CONTINUE) {
        return Ok(false);
    }
    let obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("Preferences root is not a JSON object"))?;
    let session = obj
        .entry("session".to_string())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !session.is_object() {
        *session = Value::Object(serde_json::Map::new());
    }
    if let Some(s) = session.as_object_mut() {
        s.insert("restore_on_startup".into(), Value::from(CONTINUE));
    }
    if let Some(account_session) = obj
        .get_mut("account_values")
        .and_then(Value::as_object_mut)
        .and_then(|av| av.get_mut("session"))
        .and_then(Value::as_object_mut)
    {
        if account_session.contains_key("restore_on_startup") {
            account_session.insert("restore_on_startup".into(), Value::from(CONTINUE));
        }
    }
    let updated = serde_json::to_string(&root).context("serializing Preferences")?;
    write_atomic(prefs, updated.as_bytes())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    /// A fresh, empty directory under the system temp dir.
    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "encore-profile-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Shaped like a real Chromium `Preferences` file: compact JSON, with an
    /// unrelated `exit_type` key elsewhere.
    const CRASHED: &str = r#"{"NewTabPage":{"prev_navigation_time":"13438980798276558"},"extensions":{"x":{"exit_type":"Crashed"}},"profile":{"avatar_index":26,"content_settings":{"a":1.5},"exit_type":"Crashed","name":"Person 1"},"session":{"restore_on_startup":1},"zoom":{"z":-0.25}}"#;

    #[test]
    fn user_data_dir_from_argv_or_default() {
        let home = Path::new("/home/u/.config");
        assert_eq!(
            user_data_dir(&v(&["/usr/lib/chromium/chromium", "--foo"]), None, home),
            Some(PathBuf::from("/home/u/.config/chromium"))
        );
        assert_eq!(
            user_data_dir(
                &v(&[
                    "/usr/lib/chromium/chromium",
                    "--user-data-dir=/a",
                    "--user-data-dir=/srv/b"
                ]),
                None,
                home
            ),
            Some(PathBuf::from("/srv/b"))
        );
        assert_eq!(
            user_data_dir(&v(&["chromium", "--user-data-dir=rel"]), Some("/w"), home),
            Some(PathBuf::from("/w/rel"))
        );
        assert_eq!(
            user_data_dir(&v(&["chromium", "--user-data-dir=rel"]), None, home),
            None
        );
        assert_eq!(
            user_data_dir(&v(&["chromium", "--user-data-dir="]), None, home),
            None
        );
        // Not a known browser and no directory given.
        assert_eq!(user_data_dir(&v(&["/usr/bin/firefox"]), None, home), None);
        assert_eq!(user_data_dir(&[], None, home), None);
    }

    #[test]
    fn singleton_lock_targets() {
        assert_eq!(parse_singleton_lock("nodex-4798"), Some(("nodex", 4798)));
        assert_eq!(
            parse_singleton_lock("my-laptop-12"),
            Some(("my-laptop", 12))
        );
        assert_eq!(parse_singleton_lock("nodex"), None);
        assert_eq!(parse_singleton_lock("-12"), None);
        assert_eq!(parse_singleton_lock("nodex-x"), None);
        assert_eq!(parse_singleton_lock("nodex-0"), None);
    }

    #[test]
    fn lock_judgement() {
        let chromium = "/usr/lib/chromium/chromium";
        let exe = |e: &str| {
            let e = e.to_string();
            move |_| Pid::Exe(e.clone())
        };
        // Stale: the process is gone, or the pid now belongs to something else.
        assert_eq!(
            lock_in_use("nodex-4798", Some("nodex"), chromium, |_| Pid::Gone),
            None
        );
        assert_eq!(
            lock_in_use("nodex-4798", Some("nodex"), chromium, exe("/usr/bin/bash")),
            None
        );
        // Held.
        assert!(lock_in_use("nodex-4798", Some("nodex"), chromium, exe(chromium)).is_some());
        assert!(lock_in_use(
            "nodex-4798",
            Some("nodex"),
            chromium,
            exe("/usr/lib/chromium/chromium (deleted)")
        )
        .is_some());
        // A browser not in the built-in list, recognised by the program itself.
        assert!(lock_in_use(
            "nodex-1",
            Some("nodex"),
            "/opt/odd/oddbrowser",
            exe("/opt/odd/oddbrowser")
        )
        .is_some());
        // Cannot be judged: counts as in use.
        assert!(lock_in_use("nodex-4798", Some("nodex"), chromium, |_| Pid::Unknown).is_some());
        assert!(lock_in_use("other-4798", Some("nodex"), chromium, |_| Pid::Gone).is_some());
        assert!(lock_in_use("nodex-4798", None, chromium, |_| Pid::Gone).is_some());
        assert!(lock_in_use("garbage", Some("nodex"), chromium, |_| Pid::Gone).is_some());
    }

    #[test]
    fn processes_using_a_directory() {
        let home = temp_dir("home");
        let chromium_dir = home.join("chromium");
        fs::create_dir_all(&chromium_dir).unwrap();
        let procs = vec![
            (10, v(&["/usr/bin/bash"]), None),
            (
                11,
                v(&["/usr/lib/chromium/chromium", "--user-data-dir=/elsewhere"]),
                None,
            ),
            (
                12,
                v(&["/usr/lib/chromium/chromium", "--type=renderer"]),
                None,
            ),
        ];
        assert_eq!(process_using(&chromium_dir, &procs, &home), Some(12));
        assert_eq!(
            process_using(Path::new("/elsewhere"), &procs, &home),
            Some(11)
        );
        assert_eq!(process_using(&home.join("vivaldi"), &procs, &home), None);
        assert_eq!(process_using(&chromium_dir, &procs[..2], &home), None);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn marks_only_the_value() {
        let Edit::Marked { was, text } = mark_text(CRASHED) else {
            panic!("expected a change");
        };
        assert_eq!(was, "Crashed");
        assert_eq!(
            text,
            CRASHED.replace(
                r#""exit_type":"Crashed","name""#,
                r#""exit_type":"Normal","name""#
            )
        );
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["profile"]["exit_type"], "Normal");
        assert_eq!(v["extensions"]["x"]["exit_type"], "Crashed");

        let spaced = "{ \"profile\" : { \"exit_type\" :  \"SessionEnded\" }, \"session\": {\"restore_on_startup\": 1} }";
        assert_eq!(
            mark_text(spaced),
            Edit::Marked {
                was: "SessionEnded".into(),
                text: "{ \"profile\" : { \"exit_type\" :  \"Normal\" }, \"session\": {\"restore_on_startup\": 1} }".into()
            }
        );
    }

    #[test]
    fn falls_back_to_reserializing() {
        // The value is written with an escape, so the text edit cannot find it.
        let escaped =
            r#"{"profile":{"exit_type":"Cr\u0061shed"},"session":{"restore_on_startup":1}}"#;
        let Edit::Marked { was, text } = mark_text(escaped) else {
            panic!("expected a change");
        };
        assert_eq!(was, "Crashed");
        assert_eq!(
            text,
            r#"{"profile":{"exit_type":"Normal"},"session":{"restore_on_startup":1}}"#
        );
    }

    #[test]
    fn leaves_clean_and_odd_files_alone() {
        assert_eq!(
            mark_text(r#"{"profile":{"exit_type":"Normal"}}"#),
            Edit::Clean
        );
        assert_eq!(mark_text(r#"{"profile":{"name":"x"}}"#), Edit::Clean);
        for odd in [
            "",
            "{\"profile\":",
            "[1,2]",
            r#"{"other":{}}"#,
            r#"{"profile":"x"}"#,
            r#"{"profile":{"exit_type":3}}"#,
            r#"{"profile":{"exit_type":"SomethingNew"}}"#,
            // Not "continue where you left off": the bubble is kept.
            r#"{"profile":{"exit_type":"Crashed"}}"#,
            r#"{"profile":{"exit_type":"Crashed"},"session":{"restore_on_startup":5}}"#,
            r#"{"profile":{"exit_type":"Crashed"},"session":{"restore_on_startup":"1"}}"#,
        ] {
            assert!(matches!(mark_text(odd), Edit::Skip(_)), "{odd}");
        }
    }

    #[test]
    fn atomic_write_keeps_permissions() {
        let dir = temp_dir("write");
        let path = dir.join("Preferences");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        write_atomic(&path, b"new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        // No temporary file left behind.
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("Preferences")]);
        // A symlink is not replaced by a file.
        let link = dir.join("Link");
        symlink(&path, &link).unwrap();
        assert!(write_atomic(&link, b"x").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A fabricated user-data directory with three profiles in three states.
    fn fake_user_data_dir() -> PathBuf {
        let dir = temp_dir("udd");
        for (profile, prefs) in [
            ("Default", CRASHED),
            ("Profile 1", r#"{"profile":{"exit_type":"Normal"}}"#),
            ("Profile 2", "not json"),
        ] {
            fs::create_dir_all(dir.join(profile)).unwrap();
            let p = dir.join(profile).join("Preferences");
            fs::write(&p, prefs).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        }
        // Not profiles.
        fs::create_dir_all(dir.join("Crash Reports")).unwrap();
        fs::write(dir.join("Local State"), "{}").unwrap();
        dir
    }

    #[test]
    fn marks_a_user_data_directory() {
        let dir = fake_user_data_dir();
        let home = dir.join("no-config-home");
        let prog = "/usr/lib/chromium/chromium";
        assert_eq!(
            profile_preferences(&dir).unwrap(),
            vec![
                dir.join("Default/Preferences"),
                dir.join("Profile 1/Preferences"),
                dir.join("Profile 2/Preferences"),
            ]
        );

        // A dry run reports but writes nothing.
        let dry = mark_clean_exit(&dir, prog, &home, true).unwrap();
        assert_eq!(
            dry[0],
            Outcome::Marked {
                prefs: dir.join("Default/Preferences"),
                was: "Crashed".into()
            }
        );
        assert_eq!(
            fs::read_to_string(dir.join("Default/Preferences")).unwrap(),
            CRASHED
        );

        let out = mark_clean_exit(&dir, prog, &home, false).unwrap();
        assert_eq!(out[0], dry[0]);
        assert_eq!(
            out[1],
            Outcome::Clean {
                prefs: dir.join("Profile 1/Preferences")
            }
        );
        assert!(matches!(&out[2], Outcome::NotMarked { .. }));
        let default = dir.join("Default/Preferences");
        let v: Value = serde_json::from_str(&fs::read_to_string(&default).unwrap()).unwrap();
        assert_eq!(v["profile"]["exit_type"], "Normal");
        assert_eq!(
            fs::metadata(&default).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_to_string(dir.join("Profile 2/Preferences")).unwrap(),
            "not json"
        );
        // Again: nothing left to do.
        let again = mark_clean_exit(&dir, prog, &home, false).unwrap();
        assert!(matches!(&again[0], Outcome::Clean { .. }));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn locked_directory_is_left_alone() {
        let dir = fake_user_data_dir();
        let home = dir.join("no-config-home");
        // Held by another host: cannot be judged from here, so in use.
        symlink("some-other-host-4798", dir.join("SingletonLock")).unwrap();
        let err = mark_clean_exit(&dir, "/usr/lib/chromium/chromium", &home, false).unwrap_err();
        assert!(err.contains("some-other-host"), "{err}");
        assert_eq!(
            fs::read_to_string(dir.join("Default/Preferences")).unwrap(),
            CRASHED
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stale_lock_of_a_dead_process_is_ignored() {
        let Some(host) = fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .map(|h| h.trim().to_string())
        else {
            return;
        };
        let dir = fake_user_data_dir();
        let home = dir.join("no-config-home");
        // pid_max is at most 2^22, so this pid cannot exist.
        symlink(format!("{host}-2147483647"), dir.join("SingletonLock")).unwrap();
        let out = mark_clean_exit(&dir, "/usr/lib/chromium/chromium", &home, false).unwrap();
        assert!(matches!(&out[0], Outcome::Marked { .. }));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_directory_has_no_profiles() {
        let base = temp_dir("gone");
        assert!(profile_preferences(&base.join("never-ran"))
            .unwrap()
            .is_empty());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn audits_and_enables_chromium_restore_on_startup() {
        let base = temp_dir("audit-restore");
        let chrome_def = base.join("google-chrome/Default");
        fs::create_dir_all(&chrome_def).unwrap();
        let prefs = chrome_def.join("Preferences");
        fs::write(&prefs, r#"{"profile":{"exit_type":"Normal"},"session":{"restore_on_startup":5}}"#).unwrap();

        let audits = audit_installed_chromium_browsers(&base);
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].browser, "Google Chrome");
        assert_eq!(audits[0].profile, "Default");
        assert!(!audits[0].enabled);
        assert_eq!(audits[0].current_value, Some(5));

        let changed = enable_chromium_restore_on_startup(&audits[0].user_data_dir, &prefs).unwrap();
        assert!(changed);

        let audits_after = audit_installed_chromium_browsers(&base);
        assert!(audits_after[0].enabled);
        assert_eq!(audits_after[0].current_value, Some(1));

        // Second call is a no-op.
        assert!(!enable_chromium_restore_on_startup(&audits[0].user_data_dir, &prefs).unwrap());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn recognizes_account_values_restore_on_startup() {
        // Signed-in Chrome stores "Continue where you left off" under
        // /account_values/session/restore_on_startup without a top-level /session key.
        let account_crashed = r#"{"profile":{"exit_type":"Crashed"},"account_values":{"session":{"restore_on_startup":1}}}"#;
        assert!(matches!(mark_text(account_crashed), Edit::Marked { .. }));

        // Account value overrides a stale top-level local value in both directions.
        let account_enables = r#"{"profile":{"exit_type":"Crashed"},"session":{"restore_on_startup":5},"account_values":{"session":{"restore_on_startup":1}}}"#;
        assert!(matches!(mark_text(account_enables), Edit::Marked { .. }));

        let account_disables = r#"{"profile":{"exit_type":"Crashed"},"session":{"restore_on_startup":1},"account_values":{"session":{"restore_on_startup":5}}}"#;
        assert!(matches!(mark_text(account_disables), Edit::Skip(_)));

        let base = temp_dir("audit-account-values");
        let chrome_def = base.join("google-chrome/Default");
        fs::create_dir_all(&chrome_def).unwrap();
        let prefs = chrome_def.join("Preferences");
        fs::write(&prefs, account_crashed).unwrap();

        let audits = audit_installed_chromium_browsers(&base);
        assert_eq!(audits.len(), 1);
        assert!(audits[0].enabled);
        assert_eq!(audits[0].current_value, Some(1));
        assert!(!enable_chromium_restore_on_startup(&audits[0].user_data_dir, &prefs).unwrap());

        // Enabling when disabled in account_values updates account_values as well
        // so re-auditing reports enabled and a second call is idempotent.
        fs::write(&prefs, account_disables).unwrap();
        let audits = audit_installed_chromium_browsers(&base);
        assert_eq!(audits.len(), 1);
        assert!(!audits[0].enabled);
        assert_eq!(audits[0].current_value, Some(5));
        assert!(enable_chromium_restore_on_startup(&audits[0].user_data_dir, &prefs).unwrap());

        let audits = audit_installed_chromium_browsers(&base);
        assert_eq!(audits.len(), 1);
        assert!(audits[0].enabled);
        assert_eq!(audits[0].current_value, Some(1));
        assert!(!enable_chromium_restore_on_startup(&audits[0].user_data_dir, &prefs).unwrap());
        let updated = fs::read_to_string(&prefs).unwrap();
        assert!(matches!(mark_text(&updated), Edit::Marked { .. }));

        fs::remove_dir_all(&base).unwrap();
    }
}
