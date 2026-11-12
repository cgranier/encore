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

use crate::store;
use anyhow::{bail, Context, Result};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

pub const RESTORE_LOCK: &str = "restore.lock";
pub const WATCH_LOCK: &str = "watch.lock";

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

/// Held by the single running `encore watch`.
pub struct WatchLock {
    _file: File,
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
