//! What each source's updates are doing, for the admin API
//! (`GET /admin/sources`, `GET /admin/sources/{id}`) and `GET /status` on
//! the tile port. Kept in memory, in atomics and one short lock, and never
//! held across an `.await`, so reading it costs nothing.
//!
//! `pending_updates` is the number of notifications a source has heard and
//! not drawn yet, each counted once per source it is routed to, duplicates
//! included. Each one carries a [`Pending`] from the moment it is routed;
//! dropping it is what takes it off the count, so whatever way a
//! notification leaves the worker (drawn, given up on after its retries, its
//! source removed, the process stopping) it stops counting. A notification
//! is pending while it:
//! - waits in its source's queue or out the debounce (`[updates]
//!   debounce_ms`), or is in a batch being drawn;
//! - waits for a retry of its failed batch;
//! - waits with the low-zoom changes held back (`low_zoom_debounce_ms`) for
//!   their flush, when it had any;
//! - is held while its source regenerates after a lost listener connection,
//!   or was let go by that catch-up (past its limit, or given up on): then it
//!   counts until the catch-up that reads it from the database is done.
//!
//! A notification whose layer no source has, or whose payload doesn't
//! parse, is never counted, and nor is a sync (below).
//!
//! `last_sync` is the last sync notification (`{"sync": "<token>"}`) the
//! source reached: one is reached once every notification heard before it
//! is applied to the source's tiles, or given up on. `complete` says
//! whether, since the source's tiles were opened, none was given up on, no
//! tile failed to render and no catch-up after a lost listener connection
//! was needed ([`crate::mbtiles::MbtilesStore::note_missed`]).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// What a source is doing, the most telling first: see [`SourceStatus::view`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Nothing pending, nothing running.
    Idle,
    /// Notifications pending (`pending_updates` > 0).
    Updating,
    /// A full generation is running: a `watch_files` regeneration, or a
    /// pre-build (`[sources.memory] prebuild_max_zoom`).
    Generating,
    /// Catching up after the listener lost its connection: regenerating,
    /// redrawing its stored tiles, or applying the updates held meanwhile.
    CatchingUp,
}

/// The part of a status a replaced source's successor shares: the
/// notifications counted for the old definition are applied to the new one
/// (see `updater::source_worker`), so they are still waiting.
#[derive(Default)]
struct Shared {
    pending: AtomicU64,
    generating: AtomicU32,
    catching_up: AtomicBool,
    /// Unix milliseconds of the last notification heard; 0 for none.
    last_change_ms: AtomicU64,
}

#[derive(Debug, Default, Clone, Copy)]
struct History {
    /// When the last incremental update finished, and the tiles it drew.
    last_update: Option<(SystemTime, u64)>,
    /// When the last full generation finished, and how long it took.
    last_generate: Option<(SystemTime, Duration)>,
}

/// One source's status. A source replaced through the admin API keeps its
/// status when the new definition keeps its tiles (the same file, or an
/// on-demand source that draws the same); otherwise the new definition gets
/// a [`successor`](Self::successor).
#[derive(Default)]
pub struct SourceStatus {
    shared: Arc<Shared>,
    history: Mutex<History>,
    /// The last sync reached ([`Self::synced`]).
    last_sync: Mutex<Option<SyncView>>,
}

/// The last sync notification a source reached, as the status shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncView {
    /// The sync's `sync` value, as it was sent.
    pub token: String,
    /// When it was reached.
    pub at: String,
    /// Nothing missed since the source's tiles were opened (see the module
    /// docs): with it, the tiles hold every change committed before the
    /// sync's NOTIFY.
    pub complete: bool,
}

/// Notifications counted in `pending_updates` until this is dropped.
#[derive(Default)]
pub struct Pending(Vec<(Arc<Shared>, u64)>);

impl Pending {
    /// Count `other`'s notifications here (an update held once for several
    /// notifications of one row is pending for all of them).
    pub fn absorb(&mut self, mut other: Pending) {
        for (shared, n) in other.0.drain(..) {
            match self.0.iter_mut().find(|(s, _)| Arc::ptr_eq(s, &shared)) {
                Some((_, m)) => *m += n,
                None => self.0.push((shared, n)),
            }
        }
    }

    /// The notifications counted.
    #[cfg(test)]
    pub fn count(&self) -> u64 {
        self.0.iter().map(|(_, n)| n).sum()
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        for (shared, n) in self.0.drain(..) {
            shared.pending.fetch_sub(n, Ordering::AcqRel);
        }
    }
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n: u64 = self.0.iter().map(|(_, n)| n).sum();
        write!(f, "Pending({n})")
    }
}

/// A generation running, until dropped.
pub struct Generating(Arc<Shared>);

impl Drop for Generating {
    fn drop(&mut self) {
        self.0.generating.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A finished full generation, as startup reports it.
#[derive(Debug, Clone, Copy)]
pub struct Generated {
    pub at: SystemTime,
    pub duration: Duration,
}

/// A status as the admin API and `GET /status` show it. Times are RFC 3339
/// in UTC with milliseconds; `null` when it never happened in this process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusView {
    pub state: State,
    pub pending_updates: u64,
    pub last_change_at: Option<String>,
    pub last_update_at: Option<String>,
    pub last_update_tiles: Option<u64>,
    pub last_generate_at: Option<String>,
    pub last_generate_ms: Option<u64>,
    pub last_sync: Option<SyncView>,
}

impl SourceStatus {
    pub fn new() -> Self {
        Self::default()
    }

    /// The status of a definition that replaces this one with new tiles:
    /// the waiting notifications, the last change and what is running carry
    /// over; the update and generation times start afresh.
    pub fn successor(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            history: Mutex::new(History::default()),
            last_sync: Mutex::new(None),
        }
    }

    /// A notification for one of the source's layers was heard: it is
    /// pending until the returned [`Pending`] is dropped.
    pub fn heard(&self) -> Pending {
        self.shared
            .last_change_ms
            .store(unix_ms(SystemTime::now()), Ordering::Release);
        self.shared.pending.fetch_add(1, Ordering::AcqRel);
        Pending(vec![(self.shared.clone(), 1)])
    }

    /// An incremental update finished, drawing `tiles` (for an on-demand
    /// source: dropping the rendered tiles in that many tile places).
    /// Recorded before the notifications it drew stop counting.
    pub fn updated(&self, tiles: usize) {
        self.history().last_update = Some((SystemTime::now(), tiles as u64));
    }

    /// Sync `token` was reached: every notification heard before it is
    /// applied or given up on. `complete` as in [`SyncView`].
    pub fn synced(&self, token: &str, complete: bool) {
        *self.last_sync.lock().unwrap_or_else(|e| e.into_inner()) = Some(SyncView {
            token: token.to_string(),
            at: rfc3339(SystemTime::now()),
            complete,
        });
    }

    /// A full generation finished.
    pub fn generated(&self, generated: Generated) {
        self.history().last_generate = Some((generated.at, generated.duration));
    }

    /// A full generation starts; it runs until the guard is dropped.
    pub fn generating(&self) -> Generating {
        self.shared.generating.fetch_add(1, Ordering::AcqRel);
        Generating(self.shared.clone())
    }

    /// The source owes a catch-up after a lost listener connection, or no
    /// longer does.
    pub fn set_catching_up(&self, on: bool) {
        self.shared.catching_up.store(on, Ordering::Release);
    }

    pub fn pending(&self) -> u64 {
        self.shared.pending.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub fn state(&self) -> State {
        self.state_with(self.pending())
    }

    /// The state with `pending` notifications: `catching_up` over
    /// `generating` over `updating` (anything pending) over `idle`.
    fn state_with(&self, pending: u64) -> State {
        if self.shared.catching_up.load(Ordering::Acquire) {
            State::CatchingUp
        } else if self.shared.generating.load(Ordering::Acquire) > 0 {
            State::Generating
        } else if pending > 0 {
            State::Updating
        } else {
            State::Idle
        }
    }

    pub fn view(&self) -> StatusView {
        // The count first: an update records its time before its
        // notifications stop counting, so a count of 0 comes with the time.
        // The state from the same count, so `updating` never shows 0.
        let pending_updates = self.pending();
        let state = self.state_with(pending_updates);
        let history = *self.history();
        let last_change = self.shared.last_change_ms.load(Ordering::Acquire);
        StatusView {
            state,
            pending_updates,
            last_change_at: (last_change > 0)
                .then(|| rfc3339(UNIX_EPOCH + Duration::from_millis(last_change))),
            last_update_at: history.last_update.map(|(at, _)| rfc3339(at)),
            last_update_tiles: history.last_update.map(|(_, tiles)| tiles),
            last_generate_at: history.last_generate.map(|(at, _)| rfc3339(at)),
            last_generate_ms: history
                .last_generate
                .map(|(_, d)| d.as_millis().min(u128::from(u64::MAX)) as u64),
            last_sync: self
                .last_sync
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        }
    }

    fn history(&self) -> std::sync::MutexGuard<'_, History> {
        self.history.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64)
}

/// `t` as RFC 3339 in UTC, to the millisecond: `2026-12-26T09:30:00.250Z`.
pub fn rfc3339(t: SystemTime) -> String {
    let since = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    let of_day = secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60,
        since.subsec_millis()
    )
}

/// The proleptic Gregorian date `days` after 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_rfc3339_utc() {
        let at = |s: u64, ms: u64| rfc3339(UNIX_EPOCH + Duration::from_millis(s * 1000 + ms));
        assert_eq!(at(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(at(951_782_400, 5), "2000-02-29T00:00:00.005Z");
        assert_eq!(at(1_798_243_200, 250), "2026-12-26T00:00:00.250Z");
        assert_eq!(at(4_107_542_399, 999), "2100-02-28T23:59:59.999Z");
    }

    #[test]
    fn a_notification_is_pending_until_its_ticket_goes() {
        let status = SourceStatus::new();
        assert_eq!(status.view().state, State::Idle);
        assert_eq!(status.view().last_change_at, None);
        let one = status.heard();
        let two = status.heard();
        assert_eq!(status.pending(), 2);
        assert_eq!(status.state(), State::Updating);
        assert!(status.view().last_change_at.is_some());
        drop(one);
        assert_eq!(status.pending(), 1);
        drop(two);
        assert_eq!(status.pending(), 0);
        assert_eq!(status.state(), State::Idle);
    }

    #[test]
    fn absorbed_tickets_count_until_the_one_holding_them_goes() {
        let status = SourceStatus::new();
        let mut held = status.heard();
        for _ in 0..3 {
            held.absorb(status.heard());
        }
        assert_eq!(held.count(), 4);
        assert_eq!(status.pending(), 4);
        // Another status's tickets are kept apart, and released too.
        let other = SourceStatus::new();
        held.absorb(other.heard());
        assert_eq!((status.pending(), other.pending()), (4, 1));
        let mut empty = Pending::default();
        empty.absorb(held);
        assert_eq!((status.pending(), other.pending()), (4, 1));
        drop(empty);
        assert_eq!((status.pending(), other.pending()), (0, 0));
    }

    #[test]
    fn a_successor_shares_what_waits_and_starts_its_history_afresh() {
        let status = SourceStatus::new();
        status.updated(7);
        status.generated(Generated {
            at: SystemTime::now(),
            duration: Duration::from_millis(1500),
        });
        let waiting = status.heard();
        let view = status.view();
        assert_eq!(view.last_update_tiles, Some(7));
        assert_eq!(view.last_generate_ms, Some(1500));

        let next = status.successor();
        let view = next.view();
        assert_eq!(view.pending_updates, 1, "still waiting, for the new one");
        assert!(view.last_change_at.is_some());
        assert_eq!(view.last_update_at, None);
        assert_eq!(view.last_generate_at, None);
        drop(waiting);
        assert_eq!(next.pending(), 0);
    }

    #[test]
    fn the_state_tells_the_most_telling() {
        let status = SourceStatus::new();
        let waiting = status.heard();
        assert_eq!(status.state(), State::Updating);
        let generation = status.generating();
        assert_eq!(status.state(), State::Generating);
        status.set_catching_up(true);
        assert_eq!(status.state(), State::CatchingUp);
        status.set_catching_up(false);
        drop(generation);
        assert_eq!(status.state(), State::Updating);
        drop(waiting);
        assert_eq!(status.state(), State::Idle);
    }

    #[test]
    fn the_view_serializes_every_field() {
        let status = SourceStatus::new();
        let json = serde_json::to_value(status.view()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "state": "idle",
                "pending_updates": 0,
                "last_change_at": null,
                "last_update_at": null,
                "last_update_tiles": null,
                "last_generate_at": null,
                "last_generate_ms": null,
                "last_sync": null,
            })
        );
        status.updated(3);
        let json = serde_json::to_value(status.view()).unwrap();
        assert_eq!(json["last_update_tiles"], 3);
        assert!(json["last_update_at"].as_str().unwrap().ends_with('Z'));
        status.synced("deploy-1", false);
        let json = serde_json::to_value(status.view()).unwrap();
        assert_eq!(json["last_sync"]["token"], "deploy-1");
        assert_eq!(json["last_sync"]["complete"], false);
        assert!(json["last_sync"]["at"].as_str().unwrap().ends_with('Z'));
        // A definition with new tiles starts without one.
        assert_eq!(status.successor().view().last_sync, None);
    }
}
