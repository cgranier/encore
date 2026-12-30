//! When `encore watch` writes the auto-saved `last` layout.
//!
//! `Watcher` is a pure state machine: the caller feeds it Hyprland events
//! and the current time, asks `poll` whether to take a snapshot, and hands
//! the snapshot to `decide`. Nothing here talks to Hyprland or the disk, so
//! every rule is unit-tested with an injected clock.
//!
//! The rules, in order of precedence:
//!
//! 1. Never snapshot while a restore runs, nor for `restore_settle` after
//!    one ends: launched apps have not mapped yet (issue #9).
//! 2. Snapshot once events have been quiet for `debounce`, or `max_wait`
//!    after the first unsaved event even if they never go quiet, or every
//!    `periodic` regardless (floating move/resize emits no event).
//! 3. A snapshot with no launchable window is never written: that is a
//!    logout or a close-all in progress, not a session worth restoring.
//! 4. A snapshot missing windows that `last` would relaunch is held for
//!    `shrink_grace` and written only if it is still missing them then.
//!    Hyprland exiting during the grace (logout, crash) ends the watcher
//!    first, so the shrink is never written. The deadline is fixed when the
//!    shrink is first seen and is not pushed back by events; it restarts
//!    only if even more windows go missing (a logout under way).
//! 5. A snapshot identical to `last` apart from `saved_at` and window
//!    titles is not written. Titles are only labels (restore ignores them),
//!    and a terminal with an animated title changes it every second, which
//!    would otherwise rewrite `last` every `max_wait` all day long.
//! 6. Nothing is written when the event socket closes.
//! 7. Never snapshot while the session is ending: `encore prepare-exit`
//!    has saved `last` and is asking apps to quit, and logout or power-off
//!    follows (see [`crate::guard::Ending`]). That hold expires on its own
//!    (a cancelled power-off); any windows lost by then get a full
//!    `shrink_grace` of their own afterwards (rule 4), and rule 3 still
//!    applies, so even then a session closed down to nothing is not saved.

use crate::guard::RestoreStatus;
use crate::model::{Layout, WindowEntry};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Events that change what a snapshot would contain. `windowtitle` and
/// `windowtitlev2` are left out on purpose (see rule 5); the periodic
/// snapshot picks up new titles along with any real change.
pub const INTERESTING: &[&str] = &[
    "openwindow",
    "closewindow",
    "movewindow",
    "movewindowv2",
    "changefloatingmode",
    "fullscreen",
    "pin",
    "moveworkspace",
    "moveworkspacev2",
    "renameworkspace",
    "monitoradded",
    "monitoraddedv2",
    "monitorremoved",
    "monitorremovedv2",
];

pub fn is_interesting(event: &str) -> bool {
    INTERESTING.contains(&event)
}

pub fn is_monitor_event(event: &str) -> bool {
    matches!(
        event,
        "monitoradded" | "monitoraddedv2" | "monitorremoved" | "monitorremovedv2"
    )
}

/// Parse a line from `gdbus monitor` or `dbus-monitor` watching
/// `org.freedesktop.login1.Manager.PrepareForSleep`.
/// Returns `Some(true)` when entering sleep, `Some(false)` when waking up.
pub fn parse_prepare_for_sleep(line: &str) -> Option<bool> {
    if line.contains("PrepareForSleep") {
        if line.contains("(true") || line.contains("true,") {
            return Some(true);
        }
        if line.contains("(false") || line.contains("false,") {
            return Some(false);
        }
    }
    let trimmed = line.trim();
    if trimmed == "boolean true" {
        return Some(true);
    }
    if trimmed == "boolean false" {
        return Some(false);
    }
    None
}

/// Debounced monitor-topology tracker used by `encore watch` so docking or
/// undocking a multi-monitor setup settles before checking for a saved
/// `profile-<monitors>` layout to reflow into.
#[derive(Debug, Clone)]
pub struct MonitorTracker {
    settle: Duration,
    current_key: Option<String>,
    pending_since: Option<Instant>,
    saw_remove: bool,
}

impl MonitorTracker {
    pub fn new(initial_key: Option<String>, settle: Duration) -> Self {
        Self {
            settle,
            current_key: initial_key,
            pending_since: None,
            saw_remove: false,
        }
    }

    pub fn on_event(&mut self, now: Instant, event: &str) {
        if is_monitor_event(event) {
            self.pending_since = Some(now);
            if matches!(event, "monitorremoved" | "monitorremovedv2") {
                self.saw_remove = true;
            }
        }
    }

    /// True while a monitor connect/disconnect settle window is active.
    /// Callers hold autosave during this window so the scrambled pre-reflow
    /// layout cannot overwrite the target monitor profile before reflow runs.
    pub fn pending(&self) -> bool {
        self.pending_since.is_some()
    }

    pub fn next_deadline(&self, now: Instant) -> Option<Duration> {
        let since = self.pending_since?;
        Some((since + self.settle).saturating_duration_since(now))
    }

    pub fn due(&self, now: Instant) -> bool {
        self.pending_since
            .is_some_and(|since| now.duration_since(since) >= self.settle)
    }

    /// Record the freshly observed monitor key once settled. Returns
    /// `Some(new_key)` when the topology changed from a previously known key,
    /// OR when a monitor dropped and reconnected within the settle window (so
    /// windows displaced onto another output during the drop are reflowed back
    /// before autosave can overwrite the profile).
    pub fn settle_key(&mut self, new_key: Option<String>) -> Option<String> {
        let saw_remove = std::mem::take(&mut self.saw_remove);
        self.pending_since = None;
        if let Some(key) = new_key {
            let had_prev = self.current_key.is_some();
            let changed = self.current_key.as_deref() != Some(key.as_str());
            if changed {
                self.current_key = Some(key.clone());
            }
            if had_prev && (changed || saw_remove) {
                return Some(key);
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Quiet time after the last event before a snapshot.
    pub debounce: Duration,
    /// Longest a pending change waits, however busy the event stream.
    pub max_wait: Duration,
    /// Snapshot this often even without events.
    pub periodic: Duration,
    /// How long a snapshot that lost windows is held before it is written.
    pub shrink_grace: Duration,
    /// No snapshot until this long after a restore ends.
    pub restore_settle: Duration,
    /// Next attempt after a failed capture or write.
    pub retry: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            debounce: Duration::from_secs(2),
            max_wait: Duration::from_secs(30),
            periodic: Duration::from_secs(60),
            shrink_grace: Duration::from_secs(120),
            restore_settle: Duration::from_secs(20),
            retry: Duration::from_secs(10),
        }
    }
}

/// What to do with a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Write,
    /// Same as `last` apart from `saved_at`.
    Unchanged,
    /// No launchable window: never autosaved.
    Empty,
    /// `missing` windows of `last` are gone; held for another `wait`.
    Shrinking {
        missing: usize,
        wait: Duration,
    },
}

#[derive(Debug, Clone, Copy)]
struct Shrink {
    deadline: Instant,
    /// Most windows seen missing during this grace.
    missing: usize,
}

#[derive(Debug, Clone)]
pub struct Watcher {
    timing: Timing,
    /// First event not yet covered by a snapshot.
    dirty_since: Option<Instant>,
    /// Latest such event.
    last_event: Option<Instant>,
    next_periodic: Instant,
    blocked_until: Option<Instant>,
    shrink: Option<Shrink>,
    /// The session-ending probe said yes when last consulted.
    ending: bool,
}

impl Watcher {
    /// Starts dirty: Hyprland sends no initial event, so the first snapshot
    /// is due after `debounce` (subject to every rule above).
    pub fn new(timing: Timing, now: Instant) -> Self {
        Self {
            timing,
            dirty_since: Some(now),
            last_event: Some(now),
            next_periodic: now + timing.periodic,
            blocked_until: None,
            shrink: None,
            ending: false,
        }
    }

    /// Like [`Self::new`], holding off the first snapshot for `delay`. Used at
    /// login when `last.json` already exists so `encore-watch.service` starting
    /// at `graphical-session.target` cannot overwrite `last` before the
    /// `post-boot` restore hook runs and acquires `restore.lock`.
    pub fn with_initial_delay(timing: Timing, now: Instant, delay: Duration) -> Self {
        let mut w = Self::new(timing, now);
        if !delay.is_zero() {
            w.blocked_until = Some(now + delay);
        }
        w
    }

    /// How long until the next timer fires, for dynamic socket read timeouts
    /// so an idle watcher sleeps instead of waking every 500 ms.
    pub fn next_deadline(&self, now: Instant) -> Duration {
        let mut target = self.next_periodic;
        if let Some(s) = self.shrink {
            target = target.min(s.deadline);
        }
        if let (Some(first), Some(latest)) = (self.dirty_since, self.last_event) {
            let dirty_due = (latest + self.timing.debounce).min(first + self.timing.max_wait);
            target = target.min(dirty_due);
        }
        if let Some(b) = self.blocked_until {
            if b > target {
                target = b;
            }
        }
        // When `ending` is true or a restore is active, poll gently every 5s
        // to notice when the hold lifts without spinning.
        let wait = target.saturating_duration_since(now);
        if wait.is_zero() {
            Duration::from_secs(5)
        } else {
            wait
        }
    }

    pub fn timing(&self) -> &Timing {
        &self.timing
    }

    /// Whether the last probe found the session ending (rule 7).
    pub fn ending(&self) -> bool {
        self.ending
    }

    /// Feed one event from the socket (any name; uninteresting ones are
    /// ignored, the synthetic tick included).
    pub fn event(&mut self, now: Instant, name: &str) {
        if is_interesting(name) {
            self.dirty_since.get_or_insert(now);
            self.last_event = Some(now);
        }
    }

    /// Whether a snapshot is due by the timers alone.
    pub fn due(&self, now: Instant) -> bool {
        if self.blocked_until.is_some_and(|b| now < b) {
            return false;
        }
        if now >= self.next_periodic {
            return true;
        }
        if self.shrink.is_some_and(|s| now >= s.deadline) {
            return true;
        }
        match (self.dirty_since, self.last_event) {
            (Some(first), Some(latest)) => {
                now.duration_since(latest) >= self.timing.debounce
                    || now.duration_since(first) >= self.timing.max_wait
            }
            _ => false,
        }
    }

    /// Whether to take a snapshot now. `restore` is only consulted when the
    /// timers say a snapshot is due.
    pub fn poll(&mut self, now: Instant, restore: impl FnOnce() -> RestoreStatus) -> bool {
        self.poll_session(now, || false, restore)
    }

    /// `poll`, also holding off while `ending` says the session is ending
    /// (rule 7). Both probes are only consulted when a snapshot is due.
    pub fn poll_session(
        &mut self,
        now: Instant,
        ending: impl FnOnce() -> bool,
        restore: impl FnOnce() -> RestoreStatus,
    ) -> bool {
        if !self.due(now) {
            return false;
        }
        self.ending = ending();
        if self.ending {
            // Windows are going away on purpose. Should the hold lift with
            // the session still there, a loss is judged afresh.
            self.shrink = None;
            return false;
        }
        match restore() {
            RestoreStatus::Active => false,
            RestoreStatus::Ended(ago) if ago < self.timing.restore_settle => {
                self.blocked_until = Some(now + (self.timing.restore_settle - ago));
                false
            }
            _ => true,
        }
    }

    /// Judge a snapshot against the current `last` (if any). Call after
    /// `poll` returned true and the capture succeeded.
    pub fn decide(&mut self, now: Instant, snap: &Layout, last: Option<&Layout>) -> Decision {
        self.dirty_since = None;
        self.last_event = None;
        self.next_periodic = now + self.timing.periodic;
        self.blocked_until = None;

        if launchable_count(snap) == 0 {
            // Start any grace afresh once windows come back.
            self.shrink = None;
            return Decision::Empty;
        }
        let missing = last.map_or(0, |l| missing_windows(l, snap));
        if missing == 0 {
            self.shrink = None;
        } else {
            match self.shrink {
                Some(s) if missing <= s.missing && now >= s.deadline => self.shrink = None,
                Some(s) if missing <= s.missing => {
                    return Decision::Shrinking {
                        missing,
                        wait: s.deadline - now,
                    };
                }
                _ => {
                    let grace = self.timing.shrink_grace;
                    self.shrink = Some(Shrink {
                        deadline: now + grace,
                        missing,
                    });
                    return Decision::Shrinking {
                        missing,
                        wait: grace,
                    };
                }
            }
        }
        if last.is_some_and(|l| same_content(l, snap)) {
            Decision::Unchanged
        } else {
            Decision::Write
        }
    }

    /// The capture or the write failed: try again after `retry`.
    pub fn failed(&mut self, now: Instant) {
        self.dirty_since = None;
        self.last_event = None;
        self.next_periodic = now + self.timing.retry;
    }
}

/// A window restore would relaunch (see [`crate::new_window::relaunched`]
/// for the secondary windows that are).
pub fn launchable(w: &WindowEntry) -> bool {
    crate::new_window::relaunched(w)
        && !w.disabled
        && !crate::capture::is_agent_desktop_window(w)
        && w.launch.shell_command().is_some()
}

pub fn launchable_count(l: &Layout) -> usize {
    l.windows.iter().filter(|w| launchable(w)).count()
}

fn class_key(w: &WindowEntry) -> &str {
    if w.initial_class.is_empty() {
        &w.class
    } else {
        &w.initial_class
    }
}

/// How many windows `last` would relaunch that have no counterpart (same
/// class) in `snap`. Counting per class rather than in total catches a swap
/// (one app closed, another opened) as well as a plain loss.
pub fn missing_windows(last: &Layout, snap: &Layout) -> usize {
    let mut want: HashMap<&str, usize> = HashMap::new();
    for w in last.windows.iter().filter(|w| launchable(w)) {
        *want.entry(class_key(w)).or_default() += 1;
    }
    // Any live window counts as present, secondary or not: the window is
    // there even if its process changed shape (e.g. single-instance apps).
    for w in &snap.windows {
        if let Some(n) = want.get_mut(class_key(w)) {
            *n = n.saturating_sub(1);
        }
    }
    want.values().sum()
}

/// Equal apart from `saved_at`, the name stored inside, and window titles.
pub fn same_content(a: &Layout, b: &Layout) -> bool {
    let strip = |l: &Layout| {
        let mut v = serde_json::to_value(l).unwrap_or_default();
        if let Some(o) = v.as_object_mut() {
            o.remove("saved_at");
            o.remove("name");
            if let Some(ws) = o.get_mut("windows").and_then(|w| w.as_array_mut()) {
                for w in ws.iter_mut().filter_map(|w| w.as_object_mut()) {
                    w.remove("title");
                }
            }
        }
        v
    };
    strip(a) == strip(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testutil::layout;

    const S: Duration = Duration::from_secs(1);

    fn never() -> RestoreStatus {
        RestoreStatus::Never
    }

    /// Advance in 500 ms ticks (as `encore watch` does) until `poll` says
    /// a snapshot is due or `limit` passes. Returns the elapsed time.
    fn run_until_due(w: &mut Watcher, t: &mut Instant, limit: Duration) -> Option<Duration> {
        let start = *t;
        while *t - start <= limit {
            if w.poll(*t, never) {
                return Some(*t - start);
            }
            *t += S / 2;
            w.event(*t, "_tick");
        }
        None
    }

    #[test]
    fn first_snapshot_after_debounce() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        assert!(!w.poll(t0, never));
        assert!(!w.poll(t0 + S, never));
        assert!(w.poll(t0 + 2 * S, never));
    }

    #[test]
    fn quiet_period_resets_on_each_event() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let last = layout("last", &["kitty"]);
        assert!(w.poll(t0 + 2 * S, never));
        assert_eq!(
            w.decide(t0 + 2 * S, &last, Some(&last)),
            Decision::Unchanged
        );
        w.event(t0 + 10 * S, "openwindow");
        w.event(t0 + 11 * S, "movewindowv2");
        assert!(!w.poll(t0 + 12 * S, never));
        assert!(w.poll(t0 + 13 * S, never));
    }

    #[test]
    fn uninteresting_events_do_not_dirty() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let l = layout("last", &["kitty"]);
        w.decide(t0, &l, Some(&l));
        // Seen live: an animated terminal title fires these every second.
        for name in [
            "activewindow",
            "activewindowv2",
            "workspace",
            "windowtitle",
            "windowtitlev2",
            "_tick",
        ] {
            w.event(t0 + S, name);
        }
        assert!(!w.poll(t0 + 10 * S, never));
    }

    #[test]
    fn busy_event_stream_cannot_postpone_past_max_wait() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let l = layout("last", &["kitty"]);
        w.decide(t0, &l, Some(&l));
        let mut t = t0;
        let mut due_at = None;
        // An interesting event every second, forever.
        for i in 1..=120 {
            t = t0 + i * S;
            w.event(t, "movewindowv2");
            if w.poll(t, never) {
                due_at = Some(t - t0);
                break;
            }
        }
        assert_eq!(due_at, Some(31 * S), "first event at 1 s + 30 s max wait");
        w.decide(t, &l, Some(&l));
        assert!(!w.poll(t + S, never));
    }

    #[test]
    fn periodic_snapshot_without_events() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let l = layout("last", &["kitty"]);
        w.decide(t0, &l, Some(&l));
        let mut t = t0;
        assert_eq!(run_until_due(&mut w, &mut t, 120 * S), Some(60 * S));
    }

    #[test]
    fn unchanged_apart_from_saved_at_and_titles_is_not_written() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let last = layout("last", &["kitty", "firefox"]);
        let mut snap = last.clone();
        snap.saved_at = last.saved_at + chrono::Duration::seconds(90);
        snap.name = "other".into();
        assert_eq!(w.decide(t0, &snap, Some(&last)), Decision::Unchanged);
        snap.windows[0].title = "◑ spinner frame 7".into();
        assert_eq!(w.decide(t0, &snap, Some(&last)), Decision::Unchanged);
        snap.windows[0].at = [10, 10];
        assert_eq!(w.decide(t0, &snap, Some(&last)), Decision::Write);
    }

    #[test]
    fn no_last_yet_writes_any_nonempty_snapshot() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        assert_eq!(
            w.decide(t0, &layout("last", &["kitty"]), None),
            Decision::Write
        );
    }

    #[test]
    fn empty_snapshot_is_never_written() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let last = layout("last", &["kitty"]);
        assert_eq!(
            w.decide(t0, &layout("last", &[]), Some(&last)),
            Decision::Empty
        );
        assert_eq!(w.decide(t0, &layout("last", &[]), None), Decision::Empty);
        // Only unlaunchable windows (secondary, or no command) count as empty.
        let mut snap = layout("last", &["a", "b"]);
        snap.windows[0].secondary = true;
        snap.windows[1].launch.argv.clear();
        assert_eq!(w.decide(t0 + 1000 * S, &snap, Some(&last)), Decision::Empty);
    }

    #[test]
    fn deliberate_close_is_written_after_the_grace() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let last = layout("last", &["kitty", "firefox", "code"]);
        let snap = layout("last", &["kitty", "firefox"]);
        assert!(w.poll(t0 + 2 * S, never));
        assert_eq!(
            w.decide(t0 + 2 * S, &snap, Some(&last)),
            Decision::Shrinking {
                missing: 1,
                wait: 120 * S
            }
        );
        // Events keep coming during the grace; they do not push it back.
        let mut t = t0 + 2 * S;
        let mut wrote = None;
        while t < t0 + 300 * S {
            t += S / 2;
            w.event(t, "movewindowv2");
            if w.poll(t, never) && w.decide(t, &snap, Some(&last)) == Decision::Write {
                wrote = Some(t - t0);
                break;
            }
        }
        let wrote = wrote.expect("shrink must be written eventually");
        assert!(wrote >= 122 * S && wrote <= 123 * S, "{wrote:?}");
    }

    #[test]
    fn swapped_window_counts_as_missing() {
        let last = layout("last", &["kitty", "firefox"]);
        let snap = layout("last", &["kitty", "chromium"]);
        assert_eq!(missing_windows(&last, &snap), 1);
        // Disabled or secondary entries in `last` are not expected back.
        let mut last = layout("last", &["kitty", "firefox", "firefox"]);
        last.windows[1].disabled = true;
        last.windows[2].secondary = true;
        assert_eq!(missing_windows(&last, &layout("x", &["kitty"])), 0);
        // A live secondary window still counts as present.
        let last = layout("last", &["kitty", "kitty"]);
        let mut snap = layout("x", &["kitty", "kitty"]);
        snap.windows[1].secondary = true;
        assert_eq!(missing_windows(&last, &snap), 0);
    }

    #[test]
    fn relaunched_secondary_windows_are_expected_back() {
        // Two windows of one process: the second comes back through a
        // new-window command or a command override, so losing it counts.
        let mut last = layout("last", &["org.gnome.Nautilus", "org.gnome.Nautilus"]);
        last.windows[1].secondary = true;
        let one = layout("x", &["org.gnome.Nautilus"]);
        assert_eq!(missing_windows(&last, &one), 0);
        last.windows[1].launch.new_window = Some(crate::model::NewWindow {
            argv: vec!["nautilus".into(), "--new-window".into()],
        });
        assert_eq!(missing_windows(&last, &one), 1);
        assert_eq!(launchable_count(&last), 2);
        last.windows[1].launch.new_window = None;
        last.windows[1].launch.command = Some("nautilus -w".into());
        assert_eq!(missing_windows(&last, &one), 1);
        last.windows[1].disabled = true;
        assert_eq!(missing_windows(&last, &one), 0);
    }

    #[test]
    fn reopened_window_cancels_the_grace() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let last = layout("last", &["kitty", "firefox"]);
        assert!(matches!(
            w.decide(t0, &layout("last", &["kitty"]), Some(&last)),
            Decision::Shrinking { .. }
        ));
        let mut back = last.clone();
        back.windows[1].pid = 999;
        assert_eq!(w.decide(t0 + 10 * S, &back, Some(&last)), Decision::Write);
        // A later loss starts a full grace again.
        assert_eq!(
            w.decide(t0 + 200 * S, &layout("last", &["kitty"]), Some(&last)),
            Decision::Shrinking {
                missing: 1,
                wait: 120 * S
            }
        );
    }

    /// Replays a logout: shortly after the user closed one window
    /// deliberately (so that window's grace expires mid-logout), the session
    /// closes window by window, slower than the debounce, one window refuses
    /// to close, and Hyprland lingers before the socket closes. Nothing
    /// smaller than `last` is written at any point.
    #[test]
    fn logout_closing_windows_one_by_one_writes_nothing() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let all = ["kitty", "firefox", "code", "obsidian", "spotify", "signal"];
        let last = layout("last", &all);
        // The user closed `signal`; its grace ends at 122 s.
        let mut t = t0 + 2 * S;
        assert!(w.poll(t, never));
        assert!(matches!(
            w.decide(t, &layout("last", &all[..5]), Some(&last)),
            Decision::Shrinking { .. }
        ));
        t += 115 * S;
        // Logout from 120 s: one window closes every 3 s down to one
        // stubborn window; Hyprland exits at 147 s.
        let mut open = 5;
        let end = t + 30 * S;
        while t < end {
            t += S / 2;
            if open > 1 && (t - t0).as_millis().is_multiple_of(3000) {
                open -= 1;
                w.event(t, "closewindow");
            }
            if w.poll(t, never) {
                let d = w.decide(t, &layout("last", &all[..open]), Some(&last));
                assert_ne!(d, Decision::Write, "wrote {open} windows at {:?}", t - t0);
            }
        }
    }

    #[test]
    fn restore_blocks_snapshots_until_settled() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        // Restore running: nothing, however long.
        for i in 2..100 {
            assert!(!w.poll(t0 + i * S, || RestoreStatus::Active));
        }
        // Ended 5 s ago: 15 s more to settle.
        let t = t0 + 100 * S;
        assert!(!w.poll(t, || RestoreStatus::Ended(5 * S)));
        assert!(!w.poll(t + 14 * S, || panic!("blocked: must not probe")));
        assert!(w.poll(t + 15 * S, || RestoreStatus::Ended(20 * S)));
        // A restore long ago does not block.
        let mut w = Watcher::new(Timing::default(), t0);
        assert!(w.poll(t0 + 2 * S, || RestoreStatus::Ended(3600 * S)));
    }

    /// `encore prepare-exit` at 10 s, shortly after the user closed one
    /// window on purpose (its grace would end at 122 s). Apps quit one by
    /// one, then the power-off is cancelled and the hold expires at 310 s
    /// with only some windows back. Nothing is written during the hold,
    /// although both the old grace and a whole new one pass inside it, and
    /// the smaller session is written only a full grace after the hold.
    #[test]
    fn session_ending_holds_autosave_until_it_expires() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let all = ["kitty", "firefox", "code", "obsidian", "spotify", "signal"];
        let last = layout("last", &all);
        let mut t = t0 + 2 * S;
        assert!(w.poll_session(t, || false, never));
        assert!(matches!(
            w.decide(t, &layout("last", &all[..5]), Some(&last)),
            Decision::Shrinking { .. }
        ));
        let hold_end = t0 + 310 * S;
        let ending = |t: Instant| t >= t0 + 10 * S && t < hold_end;
        let mut open = 5;
        let mut wrote = None;
        let mut probes_while_held = 0;
        while t < t0 + 600 * S {
            t += S / 2;
            let secs = (t - t0).as_secs();
            // Apps quit every 2 s from 12 s down to two windows.
            if (12..=20).contains(&secs) && (t - t0).subsec_millis() == 0 && secs.is_multiple_of(2)
            {
                open = (open - 1).max(2);
                w.event(t, "closewindow");
            }
            let held = ending(t);
            if w.poll_session(t, || held, never) {
                assert!(!held, "snapshot due while held at {secs}s");
                let snap = layout("last", &all[..open]);
                if w.decide(t, &snap, Some(&last)) == Decision::Write {
                    wrote = Some(t - t0);
                    break;
                }
            } else if held && w.ending() {
                probes_while_held += 1;
            }
        }
        assert!(probes_while_held > 0);
        let wrote = wrote.expect("the session outlived the hold, so it is saved");
        assert!(
            wrote >= 310 * S + w.timing().shrink_grace,
            "written {wrote:?}, before a full grace after the hold"
        );
        assert!(
            wrote <= 310 * S + w.timing().shrink_grace + 2 * S,
            "{wrote:?}"
        );
    }

    /// After the hold, a session closed down to no window is still never
    /// written (rule 3).
    #[test]
    fn session_ending_then_everything_closed_writes_nothing() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let last = layout("last", &["kitty", "firefox"]);
        let mut t = t0;
        while t < t0 + 900 * S {
            t += S / 2;
            let held = t < t0 + 300 * S;
            if w.poll_session(t, || held, never) {
                assert!(!held);
                assert_eq!(
                    w.decide(t, &layout("last", &[]), Some(&last)),
                    Decision::Empty
                );
            }
        }
    }

    #[test]
    fn session_ending_is_only_probed_when_due() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        assert!(!w.poll_session(t0 + S, || panic!("not due yet"), never));
        // Held: the restore marker is not consulted either.
        assert!(!w.poll_session(t0 + 2 * S, || true, || panic!("held")));
        assert!(w.ending());
        assert!(w.poll_session(t0 + 3 * S, || false, never));
        assert!(!w.ending());
    }

    #[test]
    fn restore_status_is_only_probed_when_due() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        assert!(!w.poll(t0 + S, || panic!("not due yet")));
    }

    /// Login (issue #9): the watcher starts before or during the restore and
    /// sees only some windows. `last` is not replaced while apps are still
    /// mapping, and the full session is written once they are up.
    #[test]
    fn login_restore_does_not_replace_last_with_partial_session() {
        let t0 = Instant::now();
        let mut w = Watcher::new(Timing::default(), t0);
        let all = ["kitty", "firefox", "code", "obsidian"];
        let last = layout("last", &all);
        let mut settled = None;
        let mut t = t0;
        while t < t0 + 200 * S {
            t += S / 2;
            let secs = (t - t0).as_secs();
            // Restore runs 3..6 s; apps map at 4, 8, 20 and 40 s.
            let status = match (t - t0).as_millis() {
                0..=2999 => RestoreStatus::Never,
                3000..=5999 => RestoreStatus::Active,
                ms => RestoreStatus::Ended(Duration::from_millis(ms as u64 - 6000)),
            };
            let mapped = [4, 8, 20, 40].iter().filter(|&&m| secs >= m).count();
            if [4, 8, 20, 40].contains(&secs) && (t - t0).subsec_millis() == 0 {
                w.event(t, "openwindow");
            }
            if w.poll(t, || status) {
                let snap = layout("last", &all[..mapped]);
                match w.decide(t, &snap, Some(&last)) {
                    Decision::Write => {
                        panic!("partial session ({mapped} windows) written at {secs}s")
                    }
                    Decision::Unchanged => {
                        settled = Some(secs);
                        break;
                    }
                    Decision::Empty | Decision::Shrinking { .. } => {}
                }
            }
        }
        // Debounced after the last app maps at 40 s.
        assert_eq!(settled, Some(42));
    }

    #[test]
    fn monitor_tracker_debounces_and_detects_topology_changes() {
        let t0 = Instant::now();
        let mut mt = MonitorTracker::new(Some("eDP-1".into()), 3 * S);
        assert!(!mt.pending());
        assert!(!mt.due(t0));
        mt.on_event(t0, "openwindow");
        assert!(!mt.pending());
        assert!(!mt.due(t0 + 5 * S));
        mt.on_event(t0 + S, "monitoraddedv2");
        assert!(mt.pending());
        assert!(!mt.due(t0 + 3 * S));
        assert!(mt.due(t0 + 4 * S));
        // Same topology -> no reflow.
        assert_eq!(mt.settle_key(Some("eDP-1".into())), None);
        assert!(!mt.pending());
        // New topology -> returns new key.
        mt.on_event(t0 + 10 * S, "monitoradded");
        assert!(mt.due(t0 + 13 * S));
        assert_eq!(
            mt.settle_key(Some("DP-1_eDP-1".into())).as_deref(),
            Some("DP-1_eDP-1")
        );
        // Transient drop + reconnect within the settle window (same final key)
        // still triggers reflow so displaced windows move back.
        mt.on_event(t0 + 20 * S, "monitorremovedv2");
        mt.on_event(t0 + 21 * S, "monitoraddedv2");
        assert!(mt.pending());
        assert!(!mt.due(t0 + 23 * S));
        assert!(mt.due(t0 + 24 * S));
        assert_eq!(
            mt.settle_key(Some("DP-1_eDP-1".into())).as_deref(),
            Some("DP-1_eDP-1")
        );
        // Subsequent stray monitoradded with unchanged key does NOT reflow.
        mt.on_event(t0 + 30 * S, "monitoraddedv2");
        assert!(mt.due(t0 + 33 * S));
        assert_eq!(mt.settle_key(Some("DP-1_eDP-1".into())), None);
    }

    #[test]
    fn parses_prepare_for_sleep_signals() {
        assert_eq!(
            parse_prepare_for_sleep(
                "/org/freedesktop/login1: org.freedesktop.login1.Manager.PrepareForSleep (true,)"
            ),
            Some(true)
        );
        assert_eq!(
            parse_prepare_for_sleep(
                "/org/freedesktop/login1: org.freedesktop.login1.Manager.PrepareForSleep (false,)"
            ),
            Some(false)
        );
        assert_eq!(parse_prepare_for_sleep("   boolean true"), Some(true));
        assert_eq!(parse_prepare_for_sleep("   boolean false"), Some(false));
        assert_eq!(parse_prepare_for_sleep("Monitoring signals..."), None);
    }
}
