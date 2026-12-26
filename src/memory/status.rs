//! The progress of a build, for logs, the admin API and the updater.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::Serialize;
use tokio::sync::Notify;

use crate::postgis::Bounds;
use crate::tiles::TileCoord;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Waiting for a build slot.
    Queued,
    /// Reading rows into memory.
    Loading,
    /// Cutting and writing tiles.
    Cutting,
    Done,
    Failed,
    /// Stopped because its source was replaced or removed, or tilefeed is
    /// shutting down.
    Cancelled,
    /// A pre-build not started: earlier attempts kept crashing. Tiles
    /// render on demand.
    Disabled,
}

impl Phase {
    pub fn finished(self) -> bool {
        matches!(
            self,
            Phase::Done | Phase::Failed | Phase::Cancelled | Phase::Disabled
        )
    }
}

/// How a build cuts its tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// From every row, held in memory at once.
    Memory,
    /// Region by region: each chunk's rows loaded, its tiles cut, then
    /// freed; tiles above a chunk's zoom rendered tile by tile.
    Chunked,
    /// Tile by tile from PostGIS.
    PerTile,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Memory => "memory",
            Mode::Chunked => "chunked",
            Mode::PerTile => "per_tile",
        }
    }
}

/// How the build was planned and how far its chunks got.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PlanView {
    /// Why it took its path.
    pub reason: String,
    /// The data's estimated size, before loading; `None` without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate_mb: Option<f64>,
    /// The memory the build may use.
    pub budget_mb: f64,
    /// Chunks loaded so far, out of those planned (chunked builds).
    pub chunks_done: u64,
    pub chunks_planned: u64,
    /// The shallowest and deepest zoom of a chunk cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split_zooms: Option<[u8; 2]>,
    /// Tiles rendered tile by tile from PostGIS.
    pub per_tile_tiles: u64,
    /// Times a load outgrew the budget and the build re-planned.
    pub switches: u64,
}

/// How many tiles are cut at once, and why.
#[derive(Debug, Clone, Default, Serialize)]
pub struct JobsView {
    pub jobs: usize,
    pub configured: usize,
    pub reason: String,
}

/// How the build recovers from earlier attempts that didn't finish.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RecoveryView {
    /// Attempts at the source's current definition, this one included.
    pub attempt: u32,
    /// Of the attempts before, those that crashed (or stopped short of
    /// memory) since the last one that finished.
    pub crashes: u32,
    /// How far the build stepped down because of them.
    pub step: super::crash::Step,
    /// Zooms, chunks and tiles a work file left by an earlier attempt
    /// already had, and this build didn't redo.
    pub resumed_units: u64,
    /// Tile jobs that panicked (each retried, then rendered tile by tile).
    pub panics: u64,
}

/// A snapshot of a build, as `GET /admin/sources/{id}` shows it.
#[derive(Debug, Clone, Serialize)]
pub struct BuildView {
    pub state: Phase,
    pub mode: Mode,
    /// The zooms it builds.
    pub min_zoom: u8,
    pub max_zoom: u8,
    /// The zoom being cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoom: Option<u8>,
    /// Zooms finished out of those it builds, 0 to 1.
    pub progress: f64,
    pub rows: u64,
    pub tiles: u64,
    pub features_dropped: u64,
    pub peak_memory_mb: f64,
    pub plan: PlanView,
    pub jobs: JobsView,
    pub recovery: RecoveryView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Unix seconds.
    pub started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
}

struct Inner {
    phase: Phase,
    mode: Mode,
    zoom: Option<u8>,
    zooms_done: u32,
    rows: u64,
    /// Rows of chunks already loaded and cut.
    rows_done: u64,
    tiles: u64,
    dropped: u64,
    peak_bytes: u64,
    plan: PlanView,
    jobs: JobsView,
    recovery: RecoveryView,
    error: Option<String>,
    started_at: SystemTime,
    finished_at: Option<SystemTime>,
}

/// One build's state, shared by the build, the source it builds and
/// whoever asks.
pub struct BuildStatus {
    pub min_zoom: u8,
    pub max_zoom: u8,
    inner: Mutex<Inner>,
    cancelled: AtomicBool,
    pub cancel_notify: Notify,
    /// Where data changed since the build was created: its snapshot may be
    /// older, so it doesn't write tiles there (the updater has dropped or
    /// will re-render them). `None` once the build has finished.
    dirty: Mutex<Option<Vec<Bounds>>>,
    /// Started by an admin reset ([`crate::memory::Start::reset`]): one
    /// stopped before it ends starts again with it.
    reset: AtomicBool,
}

/// The build was cancelled.
#[derive(Debug)]
pub(crate) struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the build was cancelled: its source was replaced or removed")
    }
}

impl std::error::Error for Cancelled {}

/// Bytes in MB, to one decimal.
fn mb1(bytes: u64) -> f64 {
    (bytes as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl BuildStatus {
    pub fn new(min_zoom: u8, max_zoom: u8) -> Self {
        Self {
            min_zoom,
            max_zoom,
            inner: Mutex::new(Inner {
                phase: Phase::Queued,
                mode: Mode::Memory,
                zoom: None,
                zooms_done: 0,
                rows: 0,
                rows_done: 0,
                tiles: 0,
                dropped: 0,
                peak_bytes: 0,
                plan: PlanView::default(),
                jobs: JobsView::default(),
                recovery: RecoveryView::default(),
                error: None,
                started_at: SystemTime::now(),
                finished_at: None,
            }),
            cancelled: AtomicBool::new(false),
            cancel_notify: Notify::new(),
            dirty: Mutex::new(Some(Vec::new())),
            reset: AtomicBool::new(false),
        }
    }

    pub(crate) fn note_reset(&self) {
        self.reset.store(true, Ordering::Release);
    }

    /// Whether an admin reset started it ([`Self::note_reset`]).
    pub(crate) fn is_reset(&self) -> bool {
        self.reset.load(Ordering::Acquire)
    }

    pub fn view(&self) -> BuildView {
        let i = lock(&self.inner);
        let total = u32::from(self.max_zoom - self.min_zoom) + 1;
        BuildView {
            state: i.phase,
            mode: i.mode,
            min_zoom: self.min_zoom,
            max_zoom: self.max_zoom,
            zoom: i.zoom.filter(|_| !i.phase.finished()),
            progress: if i.phase == Phase::Done {
                1.0
            } else if i.mode == Mode::Chunked && i.plan.chunks_planned > 0 {
                i.plan.chunks_done as f64 / i.plan.chunks_planned as f64
            } else {
                (f64::from(i.zooms_done) / f64::from(total)).min(1.0)
            },
            rows: i.rows_done + i.rows,
            tiles: i.tiles,
            features_dropped: i.dropped,
            peak_memory_mb: mb1(i.peak_bytes),
            plan: i.plan.clone(),
            jobs: i.jobs.clone(),
            recovery: i.recovery.clone(),
            error: i.error.clone(),
            started_at: unix_secs(i.started_at),
            finished_at: i.finished_at.map(unix_secs),
        }
    }

    pub fn phase(&self) -> Phase {
        lock(&self.inner).phase
    }

    pub fn set_phase(&self, phase: Phase) {
        let mut i = lock(&self.inner);
        if i.phase.finished() {
            return;
        }
        i.phase = phase;
        if phase.finished() {
            i.finished_at = Some(SystemTime::now());
            drop(i);
            *lock(&self.dirty) = None;
        }
    }

    pub fn mode(&self) -> Mode {
        lock(&self.inner).mode
    }

    /// The path the build takes and why.
    pub fn plan_path(&self, mode: Mode, reason: impl Into<String>) {
        let mut i = lock(&self.inner);
        i.mode = mode;
        i.plan.reason = reason.into();
    }

    pub fn set_estimate(&self, estimate: Option<u64>, budget: u64) {
        let mut i = lock(&self.inner);
        i.plan.estimate_mb = estimate.map(mb1);
        i.plan.budget_mb = mb1(budget);
    }

    /// `n` more chunks planned.
    pub fn plan_chunks(&self, n: u64) {
        lock(&self.inner).plan.chunks_planned += n;
    }

    /// A planned chunk was given up on (re-planned deeper or tile by tile).
    pub fn drop_chunk(&self) {
        let mut i = lock(&self.inner);
        i.plan.chunks_planned = i.plan.chunks_planned.saturating_sub(1);
    }

    /// A chunk of zoom `z` loaded and cut.
    pub fn chunk_done(&self, z: u8) {
        let mut i = lock(&self.inner);
        i.plan.chunks_done += 1;
        i.plan.split_zooms = Some(match i.plan.split_zooms {
            Some([a, b]) => [a.min(z), b.max(z)],
            None => [z, z],
        });
    }

    pub fn add_per_tile(&self, tiles: u64) {
        lock(&self.inner).plan.per_tile_tiles += tiles;
    }

    pub fn add_switch(&self) {
        lock(&self.inner).plan.switches += 1;
    }

    pub fn plan(&self) -> PlanView {
        lock(&self.inner).plan.clone()
    }

    pub fn set_jobs(&self, jobs: usize, configured: usize, reason: &str) {
        let mut i = lock(&self.inner);
        i.jobs.jobs = jobs;
        i.jobs.configured = configured;
        if i.jobs.reason != reason {
            i.jobs.reason = reason.to_string();
        }
    }

    /// The attempt this build is, and the step it runs at.
    pub fn set_recovery(&self, attempt: u32, crashes: u32, step: super::crash::Step) {
        let mut i = lock(&self.inner);
        i.recovery.attempt = attempt;
        i.recovery.crashes = crashes;
        i.recovery.step = step;
    }

    pub fn recovery(&self) -> RecoveryView {
        lock(&self.inner).recovery.clone()
    }

    /// `n` finished units found in the work file, not redone.
    pub fn add_resumed(&self, n: u64) {
        lock(&self.inner).recovery.resumed_units += n;
    }

    pub fn add_panic(&self) {
        lock(&self.inner).recovery.panics += 1;
    }

    /// Not started: `why`.
    pub fn disable(&self, why: String) {
        lock(&self.inner).error = Some(why);
        self.set_phase(Phase::Disabled);
    }

    pub fn fail(&self, error: &anyhow::Error) {
        lock(&self.inner).error = Some(format!("{error:#}"));
        self.set_phase(Phase::Failed);
    }

    /// Rows of the load under way.
    pub fn set_rows(&self, rows: u64) {
        lock(&self.inner).rows = rows;
    }

    /// The load under way is done with (a chunk cut, or given up on): count
    /// its rows, if `kept`, and start the next from zero.
    pub fn finish_load(&self, kept: bool) {
        let mut i = lock(&self.inner);
        if kept {
            i.rows_done += i.rows;
        }
        i.rows = 0;
    }

    pub fn set_peak(&self, bytes: u64) {
        let mut i = lock(&self.inner);
        i.peak_bytes = i.peak_bytes.max(bytes);
    }

    pub fn start_zoom(&self, z: u8) {
        lock(&self.inner).zoom = Some(z);
    }

    pub fn finish_zoom(&self) {
        lock(&self.inner).zooms_done += 1;
    }

    pub fn add_tiles(&self, tiles: u64, dropped: u64) {
        let mut i = lock(&self.inner);
        i.tiles += tiles;
        i.dropped += dropped;
    }

    pub fn tiles(&self) -> u64 {
        lock(&self.inner).tiles
    }

    /// Ask the build to stop.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.cancel_notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn check_cancelled(&self) -> Result<(), Cancelled> {
        if self.is_cancelled() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    /// Data changed in `areas`: a running build must not write tiles there
    /// from its (possibly older) snapshot. Returns whether the build was
    /// still running.
    pub fn mark_dirty(&self, areas: &[Bounds]) -> bool {
        match lock(&self.dirty).as_mut() {
            Some(dirty) => {
                dirty.extend_from_slice(areas);
                true
            }
            None => false,
        }
    }

    /// Whether a tile touches an area that changed since the build began.
    pub fn is_dirty(&self, tile: &TileCoord) -> bool {
        let dirty = lock(&self.dirty);
        let Some(areas) = dirty.as_ref() else {
            return false;
        };
        if areas.is_empty() {
            return false;
        }
        let t = tile.bounds();
        let m = crate::generator::EXTENT_MARGIN_DEG;
        areas.iter().any(|a| {
            t.min_lon <= a.max_lon + m
                && t.max_lon >= a.min_lon - m
                && t.min_lat <= a.max_lat + m
                && t.max_lat >= a.min_lat - m
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_areas_count_only_while_running() {
        let s = BuildStatus::new(0, 4);
        let paris = Bounds {
            min_lon: 2.2,
            min_lat: 48.8,
            max_lon: 2.5,
            max_lat: 48.9,
        };
        let tile = TileCoord { z: 1, x: 1, y: 0 };
        assert!(!s.is_dirty(&tile));
        assert!(s.mark_dirty(&[paris]));
        assert!(s.is_dirty(&tile));
        assert!(!s.is_dirty(&TileCoord { z: 1, x: 0, y: 1 }));
        s.set_phase(Phase::Done);
        assert!(!s.mark_dirty(&[paris]));
        assert!(!s.is_dirty(&tile));
        // A finished build stays finished
        s.set_phase(Phase::Cutting);
        assert_eq!(s.phase(), Phase::Done);
    }

    #[test]
    fn progress_counts_zooms() {
        let s = BuildStatus::new(0, 3);
        s.set_phase(Phase::Cutting);
        s.finish_zoom();
        assert_eq!(s.view().progress, 0.25);
        s.cancel();
        assert!(s.check_cancelled().is_err());
    }
}
