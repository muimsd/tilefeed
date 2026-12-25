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
    /// Stopped because its source was replaced or removed.
    Cancelled,
}

impl Phase {
    pub fn finished(self) -> bool {
        matches!(self, Phase::Done | Phase::Failed | Phase::Cancelled)
    }
}

/// How a build cuts its tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// From the rows held in memory.
    Memory,
    /// Tile by tile from PostGIS: the data didn't fit its budget and the
    /// source falls back to `native`.
    PerTile,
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
    tiles: u64,
    dropped: u64,
    peak_bytes: u64,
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
                tiles: 0,
                dropped: 0,
                peak_bytes: 0,
                error: None,
                started_at: SystemTime::now(),
                finished_at: None,
            }),
            cancelled: AtomicBool::new(false),
            cancel_notify: Notify::new(),
            dirty: Mutex::new(Some(Vec::new())),
        }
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
            } else {
                f64::from(i.zooms_done) / f64::from(total)
            },
            rows: i.rows,
            tiles: i.tiles,
            features_dropped: i.dropped,
            peak_memory_mb: (i.peak_bytes as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0,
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

    pub fn set_mode(&self, mode: Mode) {
        lock(&self.inner).mode = mode;
    }

    pub fn fail(&self, error: &anyhow::Error) {
        lock(&self.inner).error = Some(format!("{error:#}"));
        self.set_phase(Phase::Failed);
    }

    pub fn set_rows(&self, rows: u64) {
        lock(&self.inner).rows = rows;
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
