//! Cross-process coordination through `flock`ed files in the state dir.
//!
//! A lock dies with the process that holds it, so a crashed restore or
//! watcher never leaves a stale lock behind; the files themselves are only
//! anchors and may stay on disk forever.
//!
//! - `restore.lock`: held shared by every running restore (`RestoreGuard`).
//!   Its mtime is stamped when a restore starts and ends, so the watcher can
//!   tell how long ago the last one finished.
//! - `watch.lock`: held exclusively by the one running `encore watch`.
//! - `session-ending`: written by `encore prepare-exit` once it has saved
//!   `last`, holding the Hyprland instance signature. Not a lock: the
//!   command exits before the session does. The watcher writes nothing
//!   while it names the watcher's own Hyprland instance and is younger than
//!   [`ENDING_EXPIRY`]; a marker from an earlier session, or one older than
//!   that (a cancelled logout or power-off), is ignored, and a watcher
//!   removes such a stale marker when it starts.

use crate::store;
use anyhow::{bail, Context, Result};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

pub const RESTORE_LOCK: &str = "restore.lock";
pub const WATCH_LOCK: &str = "watch.lock";
pub const ENDING_MARKER: &str = "session-ending";

/// How long a `session-ending` marker holds off autosave. Logout, reboot
/// and shutdown end the session within seconds of `encore prepare-exit`;
/// this only bounds how long a cancelled one keeps autosave paused.
pub const ENDING_EXPIRY: Duration = Duration::from_secs(5 * 60);

pub(crate) fn open_lock(dir: &Path, name: &str) -> Result<File> {
    store::ensure_dir(dir)?;
    let path = dir.join(name);
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))
}

/// Marks a restore in progress for as long as it lives. `encore watch` does
/// not autosave while any guard is held, nor for a settle period after.
pub struct RestoreGuard {
    file: File,
}

impl RestoreGuard {
    pub fn acquire() -> Result<Self> {
        Self::acquire_in(&store::state_dir())
    }

    pub fn acquire_in(dir: &Path) -> Result<Self> {
        let file = open_lock(dir, RESTORE_LOCK)?;
        // Shared: concurrent restores do not block each other. The watcher
        // only probes with a non-blocking exclusive lock it drops at once.
        file.lock_shared().context("locking the restore marker")?;
        // Stamp the start too, so a restore killed before `drop` still
        // reads as recent.
        let _ = file.set_modified(SystemTime::now());
        Ok(Self { file })
    }
}

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        let _ = self.file.set_modified(SystemTime::now());
        let _ = self.file.unlock();
    }
}

/// What the watcher knows about restores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreStatus {
    /// No restore has ever run (no marker file).
    Never,
    /// A restore holds the guard right now.
    Active,
    /// The last restore ended (or was killed) this long ago.
    Ended(Duration),
}

pub fn restore_status() -> RestoreStatus {
    restore_status_in(&store::state_dir(), SystemTime::now())
}

pub fn restore_status_in(dir: &Path, now: SystemTime) -> RestoreStatus {
    // Open read-only and never create: probing must not need write access.
    let Ok(file) = File::open(dir.join(RESTORE_LOCK)) else {
        return RestoreStatus::Never;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
        }
        Err(TryLockError::WouldBlock) => return RestoreStatus::Active,
        // Locking unsupported here: fall back to the timestamp alone.
        Err(TryLockError::Error(_)) => {}
    }
    match file.metadata().and_then(|m| m.modified()) {
        // An mtime in the future (clock step) counts as just now.
        Ok(t) => RestoreStatus::Ended(now.duration_since(t).unwrap_or(Duration::ZERO)),
        Err(_) => RestoreStatus::Never,
    }
}

/// The Hyprland instance this process talks to, if known.
pub fn hyprland_instance() -> Option<String> {
    std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .ok()
        .filter(|s| !s.is_empty())
}

/// What a `session-ending` marker says to a process of a given instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// No marker.
    Absent,
    /// This session is ending: marked this long ago, for this instance.
    Active(Duration),
    /// A marker from another Hyprland instance (an earlier session), or
    /// older than [`ENDING_EXPIRY`].
    Stale,
}

/// Mark the session of `instance` as ending, as of now. Written atomically
/// through a temp file so a concurrent watcher never reads a truncated file.
pub fn mark_ending_in(dir: &Path, instance: &str) -> Result<()> {
    store::ensure_dir(dir)?;
    let path = dir.join(ENDING_MARKER);
    let tmp = dir.join(format!(".{ENDING_MARKER}.{}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let _ = fs::remove_file(&tmp);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        writeln!(file, "{instance}")?;
        file.sync_all()?;
        let _ = file.set_modified(SystemTime::now());
        fs::rename(&tmp, &path)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    Ok(())
}

pub fn ending_status(instance: Option<&str>) -> Ending {
    ending_status_in(&store::state_dir(), SystemTime::now(), instance)
}

pub fn ending_status_in(dir: &Path, now: SystemTime, instance: Option<&str>) -> Ending {
    let path = dir.join(ENDING_MARKER);
    let Ok(text) = fs::read_to_string(&path) else {
        return Ending::Absent;
    };
    let Ok(modified) = fs::metadata(&path).and_then(|m| m.modified()) else {
        return Ending::Absent;
    };
    // An mtime in the future (clock step) counts as just now.
    let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
    let ours = instance.is_some_and(|i| text.trim() == i);
    if ours && age < ENDING_EXPIRY {
        Ending::Active(age)
    } else {
        Ending::Stale
    }
}

/// Remove the marker if it is stale for `instance`; an active one is kept.
/// Returns whether one was removed.
pub fn clear_stale_ending_in(dir: &Path, now: SystemTime, instance: Option<&str>) -> bool {
    ending_status_in(dir, now, instance) == Ending::Stale
        && fs::remove_file(dir.join(ENDING_MARKER)).is_ok()
}

/// Held by the single running `encore watch`.
pub struct WatchLock {
    _file: File,
}

/// Whether an `encore watch` instance holds `watch.lock` right now.
pub fn watcher_running() -> bool {
    watcher_running_in(&store::state_dir())
}

pub fn watcher_running_in(dir: &Path) -> bool {
    let Ok(file) = File::open(dir.join(WATCH_LOCK)) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => false,
    }
}

impl WatchLock {
    pub fn acquire() -> Result<Self> {
        Self::acquire_in(&store::state_dir())
    }

    pub fn acquire_in(dir: &Path) -> Result<Self> {
        let mut file = open_lock(dir, WATCH_LOCK)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let pid = fs::read_to_string(dir.join(WATCH_LOCK)).unwrap_or_default();
                let pid = pid.trim();
                if pid.is_empty() {
                    bail!("another `encore watch` is already running");
                }
                bail!("another `encore watch` is already running (pid {pid})");
            }
            Err(TryLockError::Error(e)) => return Err(e).context("locking the watcher lock file"),
        }
        // Informational only; the lock, not the pid, decides.
        file.set_len(0)?;
        writeln!(file, "{}", std::process::id())?;
        Ok(Self { _file: file })
    }
}

impl Drop for WatchLock {
    fn drop(&mut self) {
        // Explicitly release the `flock` on the open file description so a
        // transient pre-`exec` child process forked in another thread cannot
        // keep the lock alive after `WatchLock` is dropped.
        let _ = self._file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testutil::TempDir;

    #[test]
    fn only_one_watcher_at_a_time() {
        let tmp = TempDir::new();
        let first = WatchLock::acquire_in(tmp.path()).unwrap();
        let err = WatchLock::acquire_in(tmp.path())
            .err()
            .expect("second watcher must fail");
        assert!(
            format!("{err}").contains(&std::process::id().to_string()),
            "{err}"
        );
        drop(first);
        // A lock file left behind by a dead watcher is not a lock.
        assert!(tmp.path().join(WATCH_LOCK).exists());
        WatchLock::acquire_in(tmp.path()).unwrap();
    }

    #[test]
    fn ending_marker_holds_only_its_own_session_and_expires() {
        let tmp = TempDir::new();
        let dir = tmp.path();
        let now = SystemTime::now();
        assert_eq!(ending_status_in(dir, now, Some("abc")), Ending::Absent);
        assert!(!clear_stale_ending_in(dir, now, Some("abc")));

        mark_ending_in(dir, "abc").unwrap();
        match ending_status_in(dir, SystemTime::now(), Some("abc")) {
            Ending::Active(age) => assert!(age < Duration::from_secs(5), "{age:?}"),
            other => panic!("{other:?}"),
        }
        // Still active shortly before the expiry, and then kept on clearing.
        let soon = SystemTime::now() + ENDING_EXPIRY - Duration::from_secs(10);
        assert!(matches!(
            ending_status_in(dir, soon, Some("abc")),
            Ending::Active(_)
        ));
        assert!(!clear_stale_ending_in(dir, soon, Some("abc")));
        assert!(dir.join(ENDING_MARKER).exists());

        // The next login runs another Hyprland instance.
        let now = SystemTime::now();
        assert_eq!(ending_status_in(dir, now, Some("xyz")), Ending::Stale);
        assert_eq!(ending_status_in(dir, now, None), Ending::Stale);

        // A cancelled logout: expired, then cleared at the next watch start.
        let later = SystemTime::now() + ENDING_EXPIRY + Duration::from_secs(1);
        assert_eq!(ending_status_in(dir, later, Some("abc")), Ending::Stale);
        assert!(clear_stale_ending_in(dir, later, Some("abc")));
        assert!(!dir.join(ENDING_MARKER).exists());
        assert_eq!(ending_status_in(dir, later, Some("abc")), Ending::Absent);

        // Marking again starts afresh.
        mark_ending_in(dir, "abc").unwrap();
        mark_ending_in(dir, "abc").unwrap();
        assert!(matches!(
            ending_status_in(dir, SystemTime::now(), Some("abc")),
            Ending::Active(_)
        ));
    }

    #[test]
    fn restore_status_follows_the_guard() {
        let tmp = TempDir::new();
        let dir = tmp.path();
        assert_eq!(
            restore_status_in(dir, SystemTime::now()),
            RestoreStatus::Never
        );
        let a = RestoreGuard::acquire_in(dir).unwrap();
        // Concurrent restores share the guard.
        let b = RestoreGuard::acquire_in(dir).unwrap();
        assert_eq!(
            restore_status_in(dir, SystemTime::now()),
            RestoreStatus::Active
        );
        drop(a);
        assert_eq!(
            restore_status_in(dir, SystemTime::now()),
            RestoreStatus::Active
        );
        drop(b);
        match restore_status_in(dir, SystemTime::now()) {
            RestoreStatus::Ended(ago) => assert!(ago < Duration::from_secs(5), "{ago:?}"),
            other => panic!("{other:?}"),
        }
        // A stale marker reads as an old restore, never as an active one.
        let later = SystemTime::now() + Duration::from_secs(3600);
        match restore_status_in(dir, later) {
            RestoreStatus::Ended(ago) => assert!(ago >= Duration::from_secs(3595), "{ago:?}"),
            other => panic!("{other:?}"),
        }
    }
}
