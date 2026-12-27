//! Builds: load a source's rows, walk its tiles from min zoom down, cut
//! every tile that has data on a thread pool, and write them in batched
//! transactions.
//!
//! `generation_backend = "memory"` loads everything at once. `auto` (and
//! the pre-build of an on-demand source) first estimates the data's size,
//! then builds the same tiles in one of three ways, whichever fits its
//! budget: everything in memory; by chunks (the rows under one quadtree
//! tile loaded, every tile below it cut, then freed, one chunk at a time;
//! tiles above a chunk's zoom rendered tile by tile); or tile by tile from
//! PostGIS. A load that outgrows the budget after all is freed and the build
//! re-plans with smaller chunks or tile by tile, keeping what it wrote.
//!
//! However many tiles fit in memory at once decides how many are cut at
//! once (see [`super::jobs`]).

use std::collections::{HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use futures_util::stream::{self, StreamExt};
use futures_util::FutureExt;
use rayon::prelude::*;
use tracing::{error, info, warn};

use super::budget::{scheduler, Budget, OverBudget};
use super::crash::{self, Journal, State, Step};
use super::cut::{cut, descends, Select, ZoomPlan};
use super::jobs::{Jobs, LowMemory};
use super::load::{load, Area};
use super::plan::{self, Estimate};
use super::status::{BuildStatus, Cancelled, Mode, Phase};
use super::store::Store;
use super::work::{self, Progress, Unit};
use crate::config::{LayerConfig, MemoryFallback, SourceConfig};
use crate::mbtiles::MbtilesStore;
use crate::metrics::{metrics, GaugeGuard};
use crate::postgis::{Bounds, PostgisReader};
use crate::tiles::{children_within, expand_bounds, tiles_for_bounds, TileCoord};

/// Tiles written per transaction, at most.
const BATCH_TILES: usize = 2000;
/// Bytes of tiles written per transaction, at most (less on a small budget).
const BATCH_BYTES: u64 = 32 * 1024 * 1024;
/// Batches the writer may hold: the one it writes, two queued, one filling.
const BATCHES_HELD: u64 = 4;
/// Tiles each job cuts between two decisions on the job count.
const TILES_PER_JOB: usize = 32;
/// Tiles each job renders from PostGIS between two decisions.
const RENDERS_PER_JOB: usize = 8;
/// Chunks are tiles at least this many zooms above the max zoom: a deeper
/// one holds so few tiles that rendering them one by one costs the same.
const CHUNK_DEPTH: u8 = 2;
/// Rendering tile by tile, tiles are committed (with the units they finish)
/// at least this often, so a crash loses little.
const PER_TILE_COMMIT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(200)
} else {
    std::time::Duration::from_secs(2)
};

/// Tiles to write and the units of work they finish, in one transaction.
#[derive(Default)]
struct Batch {
    tiles: Vec<(TileCoord, Vec<u8>)>,
    units: Vec<Unit>,
}

impl Batch {
    fn is_empty(&self) -> bool {
        self.tiles.is_empty() && self.units.is_empty()
    }
}

/// The work file a build writes into (see [`super::work`]): never the file
/// a source serves.
#[derive(Clone)]
pub(crate) struct Sink {
    store: work::Shared,
    status: Arc<BuildStatus>,
    source: String,
}

impl Sink {
    fn write_locked(&self, store: &MbtilesStore, batch: &Batch) -> Result<u64> {
        self.status.check_cancelled()?;
        store.begin_transaction()?;
        let written = (|| -> Result<u64> {
            for (t, data) in &batch.tiles {
                store.put_tile(t.z, t.x, t.y, data)?;
            }
            work::record_units(store, &batch.units)?;
            Ok(batch.tiles.len() as u64)
        })();
        match written {
            Ok(n) => {
                store.commit_transaction()?;
                if plan::test::units_committed(&self.source, &batch.units) {
                    anyhow::bail!("test stop after committing units");
                }
                Ok(n)
            }
            Err(e) => {
                let _ = store.rollback_transaction();
                Err(e)
            }
        }
    }

    /// Write from a blocking thread.
    fn write_blocking(&self, batch: &Batch) -> Result<u64> {
        let store = self.store.blocking_lock();
        self.write_locked(&store, batch)
    }

    /// Write from async code.
    async fn write(&self, batch: Batch) -> Result<u64> {
        if batch.is_empty() {
            return Ok(0);
        }
        let store = self.store.lock().await;
        self.write_locked(&store, &batch)
    }

    /// Record the build's estimate scale, for a resumed attempt to start at.
    async fn set_scale(&self, scale: f64) -> Result<()> {
        let store = self.store.lock().await;
        work::set_meta(&store, "scale", &scale.to_string())
    }

    /// Record the data's extent as the file's `bounds`.
    async fn write_bounds(&self, extent: &Bounds) -> Result<()> {
        let store = self.store.lock().await;
        crate::generator::write_bounds(&store, extent)?;
        Ok(())
    }
}

/// What cutting did.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct CutStats {
    pub tiles: u64,
    pub dropped: u64,
    pub reduced: u64,
    pub oversize: u64,
}

/// The data's extent, within the configured bounds.
fn within_bounds(source: &SourceConfig, extent: Bounds) -> Option<Bounds> {
    let mut extent = extent;
    if let Some([w, s, e, n]) = source.memory.bounds {
        extent = Bounds {
            min_lon: extent.min_lon.max(w),
            min_lat: extent.min_lat.max(s),
            max_lon: extent.max_lon.min(e),
            max_lat: extent.max_lat.min(n),
        };
    }
    (extent.min_lon <= extent.max_lon && extent.min_lat <= extent.max_lat).then_some(extent)
}

/// The tiles a walk of `extent` starts from at `z`.
fn start_tiles(extent: &Bounds, z: u8) -> Vec<TileCoord> {
    tiles_for_bounds(
        &expand_bounds(extent, crate::generator::EXTENT_MARGIN_DEG),
        z,
        z,
    )
}

/// The ancestor of `t` at `z` (`z <= t.z`).
fn ancestor(t: TileCoord, z: u8) -> TileCoord {
    let d = t.z - z;
    TileCoord {
        z,
        x: t.x >> d,
        y: t.y >> d,
    }
}

/// The bytes of writer batches on a budget of `room` bytes: up to 32 MB, a
/// sixteenth of the room on a small one (at least 256 KB).
fn batch_bytes(room: u64) -> u64 {
    (room / 16).clamp(256 * 1024, BATCH_BYTES)
}

/// One walk of a store's tiles.
struct Walk<'a> {
    source: &'a SourceConfig,
    reader: &'a PostgisReader,
    store: &'a Store,
    /// Where it starts, all at `start_z`.
    start: Vec<TileCoord>,
    start_z: u8,
    max_z: u8,
    /// Children are visited only within it.
    extent: Bounds,
    status: &'a Arc<BuildStatus>,
    /// A whole build, not a chunk: each zoom is reported as progress and
    /// recorded as a unit of work.
    whole: bool,
    /// Zooms a resumed build already has (a whole build only).
    done: &'a HashSet<u8>,
}

/// A tile's cut, or `None` if its job panicked.
fn guarded_cut(
    source: &SourceConfig,
    store: &Store,
    plan: &ZoomPlan,
    tile: TileCoord,
) -> Option<Result<super::cut::Cut>> {
    std::panic::catch_unwind(AssertUnwindSafe(|| {
        if plan::test::should_panic(source, tile) {
            panic!(
                "test panic in the job of tile {}/{}/{}",
                tile.z, tile.x, tile.y
            );
        }
        cut(store, plan, tile, Select::Index)
    }))
    .ok()
}

/// A tile whose job panicked twice, rendered from PostGIS on its own
/// instead (from a blocking thread). `None` if that failed too.
fn cut_after_panics(w: &Walk<'_>, tile: TileCoord) -> Result<Option<super::cut::Cut>> {
    let name = w.source.name.as_str();
    let rendered = tokio::runtime::Handle::current().block_on(render_guarded(
        Arc::new(w.source.clone()),
        w.reader.clone(),
        tile,
        w.status.clone(),
    ))?;
    let m = metrics();
    Ok(rendered.map(|(data, _, dropped, work)| {
        m.memory_tile_panics.with(&[name, "per_tile"]).inc();
        super::cut::Cut {
            data,
            dropped,
            work,
            // Whatever the tile holds, the walk goes on below it.
            descend: true,
            ..Default::default()
        }
    }))
}

/// Cut a walk's tiles, writing them into `sink` on a thread of its own while
/// the pool cuts, as many at once as `budget` has room for.
fn cut_walk(w: Walk<'_>, budget: &mut Budget, jobs: &mut Jobs, sink: &Sink) -> Result<CutStats> {
    let sched = scheduler();
    let name = w.source.name.as_str();
    let m = metrics();
    let store_bytes = w.store.bytes() as u64;
    let max_batch = batch_bytes(budget.limit().saturating_sub(store_bytes)) as usize;
    let held = store_bytes + max_batch as u64 * BATCHES_HELD;
    let status = w.status;
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Batch>(2);
        let writer_sink = sink.clone();
        let writer = scope.spawn(move || -> Result<()> {
            for batch in rx {
                writer_sink.write_blocking(&batch)?;
            }
            Ok(())
        });
        let walked = (|| -> Result<CutStats> {
            let mut stats = CutStats::default();
            let mut level = w.start.clone();
            let mut batch = Batch::default();
            let mut batch_bytes = 0;
            for z in w.start_z..=w.max_z {
                if level.is_empty() {
                    if w.whole {
                        status.finish_zoom();
                    }
                    continue;
                }
                if w.whole {
                    status.start_zoom(z);
                }
                let plan = ZoomPlan::new(w.source, w.store, z);
                if plan::test::walk_panics(w.source) {
                    panic!("test panic in the walk at zoom {z}");
                }
                if w.whole && w.done.contains(&z) {
                    // Cut before a crash: only where to go next is needed.
                    status.check_cancelled()?;
                    let descend: Vec<TileCoord> = sched.pool().install(|| {
                        level
                            .par_iter()
                            .copied()
                            .filter(|t| descends(w.store, &plan, *t))
                            .collect()
                    });
                    status.add_resumed(1);
                    m.memory_build_resumed_units.with(&[name]).inc();
                    info!("Zoom {}: kept from the work file for source '{}'", z, name);
                    status.finish_zoom();
                    level = if z < w.max_z {
                        children_within(&descend, &w.extent)
                    } else {
                        Vec::new()
                    };
                    continue;
                }
                jobs.next_zoom();
                let started = Instant::now();
                let candidates = level.len();
                let mut zoom_stats = CutStats::default();
                let mut descend = Vec::new();
                let mut at = 0;
                while at < level.len() {
                    status.check_cancelled()?;
                    let n = jobs.reserve(budget, held, Some(status))?;
                    let tiles = &level[at..(at + n * TILES_PER_JOB).min(level.len())];
                    at += tiles.len();
                    // The pool runs at most `threads` at once; fewer jobs, at
                    // most n pieces.
                    let piece = if n >= sched.threads() {
                        1
                    } else {
                        (tiles.len() + n - 1) / n
                    };
                    let cuts: Vec<Option<Result<super::cut::Cut>>> = sched.pool().install(|| {
                        tiles
                            .par_iter()
                            .with_min_len(piece)
                            .map(|t| guarded_cut(w.source, w.store, &plan, *t))
                            .collect()
                    });
                    let (mut written, mut dropped) = (0, 0);
                    for (tile, c) in tiles.iter().zip(cuts) {
                        let c = match c {
                            Some(c) => c?,
                            None => {
                                // A panic in one tile's job: try it again, then
                                // on its own from PostGIS.
                                status.add_panic();
                                error!(
                                    "Source '{}': the job of tile {}/{}/{} panicked; trying it again",
                                    name, tile.z, tile.x, tile.y
                                );
                                match guarded_cut(w.source, w.store, &plan, *tile) {
                                    Some(c) => {
                                        m.memory_tile_panics.with(&[name, "retried"]).inc();
                                        c?
                                    }
                                    None => {
                                        status.add_panic();
                                        error!(
                                            "Source '{}': tile {}/{}/{} panicked again; rendering it on its own",
                                            name, tile.z, tile.x, tile.y
                                        );
                                        match cut_after_panics(&w, *tile)? {
                                            Some(c) => c,
                                            None => {
                                                // Left out, but not what is below
                                                // it (as tile by tile).
                                                descend.push(*tile);
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }
                        };
                        jobs.observe(c.work);
                        if c.descend {
                            descend.push(*tile);
                        }
                        dropped += c.dropped as u64;
                        if c.reduced {
                            zoom_stats.reduced += 1;
                        }
                        if c.oversize {
                            zoom_stats.oversize += 1;
                        }
                        if let Some(data) = c.data {
                            batch_bytes += data.len();
                            batch.tiles.push((*tile, data));
                            written += 1;
                        }
                        if batch.tiles.len() >= BATCH_TILES || batch_bytes >= max_batch {
                            batch_bytes = 0;
                            if tx.send(std::mem::take(&mut batch)).is_err() {
                                anyhow::bail!("the tile writer stopped");
                            }
                        }
                    }
                    zoom_stats.tiles += written;
                    zoom_stats.dropped += dropped;
                    status.add_tiles(written, dropped);
                }
                if w.whole {
                    // The zoom is finished once its last tiles are committed:
                    // with them.
                    batch.units.push(Unit::Zoom(z));
                    batch_bytes = 0;
                    if tx.send(std::mem::take(&mut batch)).is_err() {
                        anyhow::bail!("the tile writer stopped");
                    }
                }
                info!(
                    "Zoom {}: cut {} tiles ({} candidates) for source '{}' in {:.2}s{}",
                    z,
                    zoom_stats.tiles,
                    candidates,
                    name,
                    started.elapsed().as_secs_f64(),
                    if zoom_stats.dropped > 0 || zoom_stats.oversize > 0 {
                        format!(
                            "; {} tiles reduced to fit, {} features dropped, {} tiles still over the limits",
                            zoom_stats.reduced, zoom_stats.dropped, zoom_stats.oversize
                        )
                    } else {
                        String::new()
                    }
                );
                m.memory_build_tiles.with(&[name]).add(zoom_stats.tiles);
                m.memory_features_dropped
                    .with(&[name])
                    .add(zoom_stats.dropped);
                m.memory_tiles_limited
                    .with(&[name, "reduced"])
                    .add(zoom_stats.reduced);
                m.memory_tiles_limited
                    .with(&[name, "oversize"])
                    .add(zoom_stats.oversize);
                stats.tiles += zoom_stats.tiles;
                stats.dropped += zoom_stats.dropped;
                stats.reduced += zoom_stats.reduced;
                stats.oversize += zoom_stats.oversize;
                if w.whole {
                    status.finish_zoom();
                }
                level = if z < w.max_z {
                    children_within(&descend, &w.extent)
                } else {
                    Vec::new()
                };
            }
            if !batch.is_empty() && tx.send(batch).is_err() {
                anyhow::bail!("the tile writer stopped");
            }
            Ok(stats)
        })();
        drop(tx);
        let written = writer_result(writer.join());
        // The writer's error says why it stopped; the walk's only that it did.
        written.and(walked)
    })
}

/// Where a [`cut_walk`] goes: from `start` (all at `zooms.0`) down to
/// `zooms.1`, children only within `extent`.
struct Region {
    start: Vec<TileCoord>,
    zooms: (u8, u8),
    extent: Bounds,
    /// A whole build (see [`Walk::whole`]), with the zooms it already has.
    whole: Option<HashSet<u8>>,
}

/// Run [`cut_walk`] on a blocking thread, handing the budget and job count
/// back afterwards.
async fn cut_blocking(
    source: &SourceConfig,
    reader: &PostgisReader,
    store: Arc<Store>,
    region: Region,
    mut budget: Budget,
    mut jobs: Jobs,
    sink: &Sink,
) -> Result<(CutStats, Budget, Jobs)> {
    let config = source.clone();
    let reader = reader.clone();
    let sink = sink.clone();
    tokio::task::spawn_blocking(move || {
        let status = sink.status.clone();
        let done = region.whole.clone().unwrap_or_default();
        let walk = Walk {
            source: &config,
            reader: &reader,
            store: &store,
            start: region.start,
            start_z: region.zooms.0,
            max_z: region.zooms.1,
            extent: region.extent,
            status: &status,
            whole: region.whole.is_some(),
            done: &done,
        };
        let stats = cut_walk(walk, &mut budget, &mut jobs, &sink);
        stats.map(|s| (s, budget, jobs))
    })
    .await
    .map_err(|e| {
        if e.is_panic() {
            Panicked::from_join("the build's cutting", e)
        } else {
            anyhow::Error::new(e).context("the build's cutting task failed")
        }
    })?
}

fn is_over_budget(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<OverBudget>())
}

fn is_cancelled(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<Cancelled>())
}

/// Counts a build in `tilefeed_memory_builds_running` and the shared
/// reservation gauge while it runs.
struct Running(#[allow(dead_code)] GaugeGuard);

impl Running {
    fn new() -> Self {
        Self(GaugeGuard::new(metrics().memory_builds_running.get()))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        publish_reserved();
    }
}

fn publish_reserved() {
    metrics()
        .memory_reserved_bytes
        .get()
        .set(scheduler().reserved() as i64);
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Load the rows of `bounds` (all of `source`'s, within its configured
/// bounds: `None`) within `budget`, logging how it went.
async fn load_within(
    source: &SourceConfig,
    reader: &PostgisReader,
    bounds: Option<Bounds>,
    budget: &mut Budget,
    status: &BuildStatus,
) -> Result<Store> {
    let started = Instant::now();
    let area = match bounds {
        Some(b) => Area::Chunk(b),
        None => Area::All(plan::configured_bounds(source)),
    };
    let loaded = load(source, reader, area, Some(budget), Some(status)).await;
    publish_reserved();
    let m = metrics();
    m.memory_build_peak_bytes
        .with(&[&source.name])
        .set(budget.peak() as i64);
    status.set_peak(budget.peak());
    let store = loaded?;
    m.memory_build_rows.with(&[&source.name]).add(store.rows);
    status.set_rows(store.rows);
    if bounds.is_none() {
        info!(
            "Source '{}': loaded {} rows into memory in {:.2}s (peak {:.1} MB of its {:.0} MB budget)",
            source.name,
            store.rows,
            started.elapsed().as_secs_f64(),
            mb(budget.peak()),
            mb(budget.limit()),
        );
    }
    Ok(store)
}

async fn wait_cancelled(status: &BuildStatus) {
    loop {
        let notified = status.cancel_notify.notified();
        if status.is_cancelled() {
            return;
        }
        notified.await;
    }
}

fn is_low_memory(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<LowMemory>())
}

/// What a build writes, once its work file is complete.
pub(crate) enum Output {
    /// A new MBTiles at the source's `mbtiles_path`, moved into place.
    File,
    /// The store an on-demand source serves from, copied into.
    Live(work::Shared),
}

/// How a build cuts its tiles.
#[derive(Clone, Copy)]
enum How<'a> {
    /// `generation_backend = "memory"`: all at once in memory, else the
    /// source's fallback (with the Tippecanoe binary it may use).
    Memory(Option<&'a str>),
    /// `auto` and pre-builds: in memory, by chunks or tile by tile.
    Auto,
}

/// How an attempt ended, when it didn't fail.
enum Finished {
    /// The work file is complete.
    Built,
    /// A memory build that doesn't fit, for the fallback to generate.
    Fallback(anyhow::Error),
}

/// In-process attempts after a panic or a stop for memory, before a build
/// gives up (a pre-build is disabled before that).
const MAX_RETRIES: u32 = 6;

/// A tile's cutting panicked (on a blocking thread of its own): an error,
/// so a request or an update answers it as one, which a build retries as
/// the panic it was.
#[derive(Debug)]
pub(crate) struct Panicked(String);

impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Panicked {
    fn from_join(what: &str, e: tokio::task::JoinError) -> anyhow::Error {
        Panicked(format!(
            "{what} panicked: {}",
            panic_message(&e.into_panic())
        ))
        .into()
    }
}

/// The result of the tile writer's thread: its panic is the build's.
fn writer_result(joined: std::thread::Result<Result<()>>) -> Result<()> {
    joined.unwrap_or_else(|panic| {
        Err(Panicked(format!(
            "the tile writer panicked: {}",
            panic_message(&panic)
        ))
        .into())
    })
}

impl std::error::Error for Panicked {}

pub(crate) fn is_panicked(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<Panicked>().is_some())
}

fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "a panic".to_string())
}

/// Run a build of `source` into its work file and, once complete, into
/// `output`. Each attempt is journaled (see [`super::crash`]): one that
/// follows crashes steps down and waits out a backoff first, and resumes
/// the work file the last left; one that panics, or stops before running
/// out of memory, is followed by another a step down, resuming what the
/// last finished. A work file left from before this build (by another
/// process, or an earlier build in this one) is discarded: the data may
/// have changed since, which its tiles wouldn't show; `start.resume` (a
/// `generate --resume`) resumes it instead. `start.reset` starts the crash
/// count over.
async fn drive(
    source: &SourceConfig,
    reader: &PostgisReader,
    status: &Arc<BuildStatus>,
    output: &Output,
    how: How<'_>,
    start: Start,
) -> Result<()> {
    let name = source.name.as_str();
    let prebuild = matches!(output, Output::Live(_));
    let kind = if prebuild { "prebuild" } else { "build" };
    let zooms = (status.min_zoom, status.max_zoom);
    let fingerprint = crash::fingerprint(source, kind, zooms);
    let work = crash::work_path(source, kind, &fingerprint);
    crash::track(status);
    // A build of the same file before this one (cancelled, or replaced by
    // this definition) lets go of it first.
    let lock = crash::work_lock(&work);
    let _held = tokio::select! {
        held = lock.lock_owned() => held,
        _ = wait_cancelled(status) => return Err(Cancelled.into()),
    };
    // And so does another process's: its journal says running because it
    // is, and its work file is its own.
    let _os_lock = match crash::OsLock::try_acquire(&work) {
        Ok(Some(lock)) => lock,
        Ok(None) => anyhow::bail!(
            "another tilefeed process is building '{name}' into {}; not starting a second build of it",
            work.display()
        ),
        Err(e) => {
            return Err(anyhow::Error::new(e).context(format!(
                "Can't lock {}",
                crash::lock_path(&work).display()
            )))
        }
    };
    if start.reset {
        // Holding the lock: no attempt of this file records itself after.
        crash::reset(&work);
    }
    let mut fresh = !start.resume;
    let mut retries = 0;
    loop {
        let mut journal = Journal::open(name, &fingerprint, &work, prebuild);
        let step = journal.step();
        status.set_recovery(journal.attempt(), journal.crashes(), step);
        if step == Step::Disabled {
            journal.record_disabled();
            crate::mbtiles::MbtilesStore::remove_files(&work.to_string_lossy());
            let why = format!(
                "pre-build disabled after {} crashes; tiles render on demand. Change the definition, \
                 or reset it (POST /admin/sources/{name}/build/reset), to try again",
                journal.crashes()
            );
            warn!("Source '{name}': {why}");
            status.disable(why);
            return Ok(());
        }
        let wait = journal.backoff();
        if !wait.is_zero() {
            info!(
                "Source '{name}': waiting {}s before attempt {} ({})",
                wait.as_secs(),
                journal.attempt() + 1,
                step.describe()
            );
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = wait_cancelled(status) => return Err(Cancelled.into()),
            }
        }
        status.set_phase(Phase::Queued);
        let slot = tokio::select! {
            slot = scheduler().acquire() => slot,
            _ = wait_cancelled(status) => return Err(Cancelled.into()),
        };
        status.check_cancelled()?;
        let running = Running::new();
        let limit = plan::limit_bytes(source).min(scheduler().limit());
        journal.begin(step.max_jobs(scheduler().threads()), limit, status);
        // How the layers' ids are drawn, which their column types decide: a
        // work file drawn under another scheme (a column changed from
        // integer to uuid) is never resumed, or one file would mix two
        // kinds of ids.
        let ids = tokio::select! {
            ids = reader.id_schemes(&source.layers) => ids,
            _ = wait_cancelled(status) => Err(Cancelled.into()),
        };
        let ids = match ids {
            Ok(ids) => ids,
            Err(e) => {
                if is_cancelled(&e) {
                    journal.finish(State::Interrupted, None);
                } else {
                    journal.finish(State::Failed, Some(format!("{e:#}")));
                }
                return Err(e);
            }
        };
        let opened = {
            let (work, fingerprint, ids, name) = (
                work.clone(),
                fingerprint.clone(),
                ids.clone(),
                name.to_string(),
            );
            let description = if prebuild {
                format!("Pre-built by tilefeed for {name}")
            } else {
                format!("Generated by tilefeed for {name}")
            };
            tokio::task::spawn_blocking(move || {
                work::open(&work, &fingerprint, &ids, &name, &description, fresh)
            })
            .await
            .context("opening the work file failed")?
        };
        fresh = false;
        let (store, progress) = match opened {
            Ok(opened) => opened,
            Err(e) => {
                journal.finish(State::Failed, Some(format!("{e:#}")));
                return Err(e);
            }
        };
        let sink = Sink {
            store: Arc::new(tokio::sync::Mutex::new(store)),
            status: status.clone(),
            source: name.to_string(),
        };
        let result = AssertUnwindSafe(attempt(source, reader, &sink, how, step, &progress, zooms))
            .catch_unwind()
            .await;
        drop(running);
        drop(slot);
        let failed = |journal: &mut Journal, e: &anyhow::Error| {
            if is_cancelled(e) {
                journal.finish(State::Interrupted, None);
            } else {
                journal.finish(State::Failed, Some(format!("{e:#}")));
            }
        };
        match result {
            Ok(Ok(Finished::Built)) => {
                let done = finish(sink, output, &work, &source.mbtiles_path).await;
                match done {
                    Ok(()) => {
                        crash::remove_work(&work);
                        journal.remove();
                        return Ok(());
                    }
                    Err(e) => {
                        failed(&mut journal, &e);
                        return Err(e);
                    }
                }
            }
            Ok(Ok(Finished::Fallback(err))) => {
                drop(sink);
                crash::remove_work(&work);
                journal.remove();
                return fall_back(source, reader, err, how).await;
            }
            Ok(Err(e)) if is_low_memory(&e) && retries < MAX_RETRIES => {
                journal.finish(State::Stopped, Some(format!("{e:#}")));
                retries += 1;
                warn!(
                    "Source '{name}': {e:#}; trying again with {}",
                    Step::after(journal.crashes(), prebuild).describe()
                );
            }
            // A panic on a blocking thread of the build, come back as an
            // error: a crash all the same.
            Ok(Err(e)) if is_panicked(&e) => {
                journal.finish(State::Crashed, Some(format!("{e:#}")));
                if retries >= MAX_RETRIES {
                    return Err(e.context(format!(
                        "the build of '{name}' panicked {retries} times; giving up"
                    )));
                }
                status.add_panic();
                retries += 1;
                error!(
                    "Source '{name}': {e:#}; trying again with {}",
                    Step::after(journal.crashes(), prebuild).describe()
                );
            }
            Ok(Err(e)) => {
                failed(&mut journal, &e);
                return Err(e);
            }
            Err(panic) if retries < MAX_RETRIES => {
                let message = panic_message(&panic);
                journal.finish(State::Crashed, Some(message.clone()));
                status.add_panic();
                retries += 1;
                error!(
                    "Source '{name}': the build panicked ({message}); trying again with {}",
                    Step::after(journal.crashes(), prebuild).describe()
                );
            }
            Err(panic) => {
                let message = panic_message(&panic);
                journal.finish(State::Crashed, Some(message.clone()));
                return Err(anyhow::anyhow!(
                    "the build of '{name}' panicked {retries} times; giving up ({message})"
                ));
            }
        }
    }
}

/// One attempt at a build, into `sink`, at `step`, skipping what `progress`
/// says is finished.
async fn attempt(
    source: &SourceConfig,
    reader: &PostgisReader,
    sink: &Sink,
    how: How<'_>,
    step: Step,
    progress: &Progress,
    zooms: (u8, u8),
) -> Result<Finished> {
    match how {
        How::Memory(_) if step.allows_memory() => {
            memory_build(source, reader, sink, step, progress).await
        }
        How::Memory(_) => {
            info!(
                "Source '{}': not building in memory after earlier crashes; {}",
                source.name,
                step.describe()
            );
            auto_build(source, reader, sink, zooms, step, progress).await?;
            Ok(Finished::Built)
        }
        How::Auto => {
            auto_build(source, reader, sink, zooms, step, progress).await?;
            Ok(Finished::Built)
        }
    }
}

/// Hand a complete work file over: move it into place, or copy it into
/// the store its source serves from.
async fn finish(sink: Sink, output: &Output, work: &std::path::Path, target: &str) -> Result<()> {
    let Sink { store, status, .. } = sink;
    let store = Arc::try_unwrap(store)
        .map_err(|_| anyhow::anyhow!("the work file is still in use"))?
        .into_inner();
    let work = work.to_path_buf();
    match output {
        Output::File => {
            let target = target.to_string();
            tokio::task::spawn_blocking(move || work::finish_into(store, &work, &target))
                .await
                .context("moving the work file failed")?
        }
        Output::Live(live) => {
            let live = live.clone();
            tokio::task::spawn_blocking(move || {
                let copied = work::swap_into(&store, &live, &status)?;
                tracing::debug!("{copied} pre-built tiles copied from {}", work.display());
                Ok(())
            })
            .await
            .context("copying the pre-built tiles failed")?
        }
    }
}

/// A memory build that doesn't fit: fail or fall back, as its source says.
async fn fall_back(
    source: &SourceConfig,
    reader: &PostgisReader,
    e: anyhow::Error,
    how: How<'_>,
) -> Result<()> {
    let name = source.name.as_str();
    let tippecanoe_bin = match how {
        How::Memory(bin) => bin,
        How::Auto => None,
    };
    metrics().memory_builds.with(&[name, "over_budget"]).inc();
    match source.memory_fallback() {
        MemoryFallback::Fail => Err(e).with_context(|| {
            format!(
                "Source '{name}' does not fit in memory; raise memory_limit_mb, \
                 set bounds, set fallback = \"native\" or \"tippecanoe\", or use \
                 generation_backend = \"auto\""
            )
        }),
        MemoryFallback::Native => {
            warn!("Source '{name}': {e:#}; generating it with the native backend instead");
            crate::generator::generate_with_native(source, reader).await
        }
        MemoryFallback::Tippecanoe => {
            warn!("Source '{name}': {e:#}; generating it with Tippecanoe instead");
            crate::generator::generate_with_tippecanoe(source, reader, tippecanoe_bin).await
        }
    }
}

/// Build every zoom of `source` from all its rows in memory into `sink`;
/// a load over the budget is handed to the fallback.
async fn memory_build(
    source: &SourceConfig,
    reader: &PostgisReader,
    sink: &Sink,
    step: Step,
    progress: &Progress,
) -> Result<Finished> {
    let name = source.name.as_str();
    let status = &sink.status;
    let mut budget = Budget::new(plan::limit_bytes(source));
    if let Some(estimate) = Estimate::of(source, reader).await {
        status.set_estimate(Some(estimate.total), budget.limit());
        // Wait for what other builds hold rather than run into them.
        budget
            .reserve_before_loading(estimate.total, wait_cancelled(status))
            .await?;
    }
    status.set_phase(Phase::Loading);
    let data = match load_within(source, reader, None, &mut budget, status).await {
        Ok(store) => store,
        Err(e) if is_over_budget(&e) => return Ok(Finished::Fallback(e)),
        Err(e) => return Err(e),
    };
    status.set_phase(Phase::Cutting);
    let Some(extent) = data.extent.bounds().and_then(|e| within_bounds(source, e)) else {
        return Ok(Finished::Built);
    };
    sink.write_bounds(&extent).await?;
    let jobs = Jobs::new(name, step.max_jobs(scheduler().threads()));
    let (_, budget, _) = cut_blocking(
        source,
        reader,
        Arc::new(data),
        Region {
            start: start_tiles(&extent, source.min_zoom),
            zooms: (source.min_zoom, source.max_zoom),
            extent,
            whole: Some(progress.zooms.clone()),
        },
        budget,
        jobs,
        sink,
    )
    .await?;
    status.set_peak(budget.peak());
    metrics().memory_build_path.with(&[name, "memory"]).inc();
    Ok(Finished::Built)
}

/// `generation_backend = "memory"`: build every zoom of `source` in memory
/// into a new MBTiles at its `mbtiles_path`; too large for the budget, fail
/// or fall back as `fallback` says.
pub(crate) async fn generate(
    source: &SourceConfig,
    reader: &PostgisReader,
    tippecanoe_bin: Option<&str>,
    start: Start,
) -> Result<()> {
    let name = source.name.as_str();
    let started = Instant::now();
    info!(
        "Building source '{}' in memory (zoom {}-{})",
        name, source.min_zoom, source.max_zoom
    );
    let status = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
    let result = drive(
        source,
        reader,
        &status,
        &Output::File,
        How::Memory(tippecanoe_bin),
        start,
    )
    .await;
    let m = metrics();
    m.memory_build_duration.with(&[name]).observe_since(started);
    match result {
        Ok(()) => {
            m.memory_builds.with(&[name, "success"]).inc();
            info!(
                "Memory build complete for source '{}': {} tiles in {:.2}s at {}",
                name,
                status.tiles(),
                started.elapsed().as_secs_f64(),
                source.mbtiles_path
            );
            Ok(())
        }
        Err(e) => {
            m.memory_builds.with(&[name, "failure"]).inc();
            Err(e)
        }
    }
}

/// `generation_backend = "auto"`: build every zoom of `source` into a new
/// MBTiles at its `mbtiles_path`, in memory, by chunks or tile by tile.
pub(crate) async fn generate_auto(
    source: &SourceConfig,
    reader: &PostgisReader,
    start: Start,
) -> Result<()> {
    let status = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
    generate_auto_into(source, reader, status, start).await
}

/// [`generate_auto`], reporting into `status`.
pub(crate) async fn generate_auto_into(
    source: &SourceConfig,
    reader: &PostgisReader,
    status: Arc<BuildStatus>,
    start: Start,
) -> Result<()> {
    let name = source.name.as_str();
    let started = Instant::now();
    let result = drive(source, reader, &status, &Output::File, How::Auto, start).await;
    let m = metrics();
    m.memory_build_duration.with(&[name]).observe_since(started);
    let plan = status.plan();
    match result {
        Ok(()) => {
            status.set_phase(Phase::Done);
            m.memory_builds.with(&[name, "success"]).inc();
            info!(
                "Build of source '{}' complete ({}): {} tiles in {:.2}s at {}",
                name,
                describe(status.mode(), &plan),
                status.tiles(),
                started.elapsed().as_secs_f64(),
                source.mbtiles_path
            );
            Ok(())
        }
        Err(e) => {
            status.fail(&e);
            m.memory_builds.with(&[name, "failure"]).inc();
            Err(e)
        }
    }
}

/// How a build went, for its last log line.
fn describe(mode: Mode, plan: &super::status::PlanView) -> String {
    let mut s = match mode {
        Mode::Memory => "in memory".to_string(),
        Mode::Chunked => format!(
            "by chunks: {} chunks at zoom {}, {} tiles rendered tile by tile",
            plan.chunks_done,
            match plan.split_zooms {
                Some([a, b]) if a == b => a.to_string(),
                Some([a, b]) => format!("{a}-{b}"),
                None => "-".to_string(),
            },
            plan.per_tile_tiles
        ),
        Mode::PerTile => "tile by tile".to_string(),
    };
    if plan.switches > 0 {
        s.push_str(&format!(
            ", re-planned {} time(s) when a load outgrew the budget",
            plan.switches
        ));
    }
    s
}

/// Build zooms `min_z..=max_z` of `source` into `sink` in whichever way
/// fits: everything in memory, by chunks, or tile by tile, no heavier than
/// `step` allows, skipping what `progress` says is finished. A load that
/// outgrows the budget is freed and re-planned, not an error.
async fn auto_build(
    source: &SourceConfig,
    reader: &PostgisReader,
    sink: &Sink,
    (min_z, max_z): (u8, u8),
    step: Step,
    progress: &Progress,
) -> Result<()> {
    let name = source.name.as_str();
    let status = sink.status.clone();
    let m = metrics();
    let limit = plan::limit_bytes(source).min(scheduler().limit());
    let data_limit = plan::data_limit(limit);
    let mut budget = Budget::new(limit);
    let mut jobs = Jobs::new(name, step.max_jobs(scheduler().threads()));
    let estimate = Estimate::of(source, reader).await;
    status.set_estimate(estimate.as_ref().map(|e| e.total), limit);
    if let Some(e) = &estimate {
        m.memory_build_estimate_bytes
            .with(&[name])
            .set(e.total as i64);
    }
    // After crashes: say so in every plan's reason.
    let stepped = |reason: String| {
        if step == Step::Full {
            reason
        } else {
            format!(
                "{reason}; stepped down after {} earlier attempt(s) didn't finish: {}",
                status.recovery().crashes,
                step.describe()
            )
        }
    };
    // Estimates are multiplied by this; a load that proves one wrong raises
    // it (and a resumed build starts where the last one got to).
    let mut scale = progress.scale.unwrap_or(1.0);
    // Chunks are chosen as if this many times larger (deeper ones, after
    // crashes); they still reserve what they are estimated at.
    let factor = step.chunk_factor();

    if let Some(e) = estimate.as_ref().filter(|e| {
        step.allows_memory() && e.overhead + (e.data as f64 * scale) as u64 <= data_limit
    }) {
        status.plan_path(
            Mode::Memory,
            stepped(format!(
                "estimated {:.0} MB, within the {:.0} MB data may take of its {:.0} MB budget",
                mb(e.total),
                mb(data_limit),
                mb(limit)
            )),
        );
        info!(
            "Source '{}': building in memory (zoom {}-{}): {}",
            name,
            min_z,
            max_z,
            status.plan().reason
        );
        if (min_z..=max_z).all(|z| progress.zooms.contains(&z)) {
            status.add_resumed((max_z - min_z) as u64 + 1);
            return Ok(());
        }
        budget
            .reserve_before_loading(e.total, wait_cancelled(&status))
            .await?;
        status.set_phase(Phase::Loading);
        match load_within(source, reader, None, &mut budget, &status).await {
            Ok(data) => {
                status.set_phase(Phase::Cutting);
                m.memory_build_path.with(&[name, "memory"]).inc();
                let Some(extent) = data.extent.bounds().and_then(|e| within_bounds(source, e))
                else {
                    return Ok(());
                };
                sink.write_bounds(&extent).await?;
                cut_blocking(
                    source,
                    reader,
                    Arc::new(data),
                    Region {
                        start: start_tiles(&extent, min_z),
                        zooms: (min_z, max_z),
                        extent,
                        whole: Some(progress.zooms.clone()),
                    },
                    budget,
                    jobs,
                    sink,
                )
                .await?;
                return Ok(());
            }
            Err(err) if is_over_budget(&err) => {
                scale = rescale(scale, needed(&err, &budget), e.overhead, e.data);
                sink.set_scale(scale).await?;
                status.add_switch();
                status.finish_load(false);
                m.memory_build_switches.with(&[name]).inc();
                warn!(
                    "Source '{}': the load outgrew its estimate ({:#}); freed it, building by chunks instead",
                    name, err
                );
                budget.release_all();
                publish_reserved();
            }
            Err(err) => return Err(err),
        }
    }

    // By chunks, or tile by tile.
    let Some(extent) = crate::generator::data_extent(source, reader).await? else {
        return Ok(());
    };
    let Some(extent) = within_bounds(source, extent) else {
        return Ok(());
    };
    sink.write_bounds(&extent).await?;
    let deepest = max_z.saturating_sub(CHUNK_DEPTH);
    let chunkable = estimate.is_some() && max_z >= CHUNK_DEPTH && !step.per_tile_only();
    let (mode, reason) = match &estimate {
        Some(e) if chunkable && !step.allows_memory() => (
            Mode::Chunked,
            format!(
                "estimated {:.0} MB, not held at once",
                mb(e.overhead + (e.data as f64 * scale) as u64)
            ),
        ),
        Some(e) if chunkable => (
            Mode::Chunked,
            format!(
                "estimated {:.0} MB{}, over the {:.0} MB data may take of its {:.0} MB budget",
                mb(e.overhead + (e.data as f64 * scale) as u64),
                if scale > 1.0 { " (after a load outgrew it)" } else { "" },
                mb(data_limit),
                mb(limit)
            ),
        ),
        Some(_) if step.per_tile_only() => (Mode::PerTile, "tile by tile".to_string()),
        Some(_) => (
            Mode::PerTile,
            format!("the data doesn't fit its {:.0} MB budget, and zooms {min_z}-{max_z} are too few to split", mb(limit)),
        ),
        None => (Mode::PerTile, "no size estimate".to_string()),
    };
    status.plan_path(mode, stepped(reason));
    info!(
        "Source '{}': building {} (zoom {}-{}): {}",
        name,
        if mode == Mode::Chunked {
            "by chunks"
        } else {
            "tile by tile"
        },
        min_z,
        max_z,
        status.plan().reason
    );

    let starts = start_tiles(&extent, min_z);
    // The start tiles under a tile of a zoom above min zoom.
    let starts_under = |t: TileCoord| -> Vec<TileCoord> {
        starts
            .iter()
            .copied()
            .filter(|s| ancestor(*s, t.z) == t)
            .collect()
    };
    // A tile above min zoom splits into the children over start tiles.
    let split_above_min = |t: TileCoord| -> Vec<TileCoord> {
        let mut children: Vec<TileCoord> = starts_under(t)
            .into_iter()
            .map(|s| ancestor(s, t.z + 1))
            .collect();
        children.sort_by_key(|c| (c.x, c.y));
        children.dedup();
        children
    };
    let mut frontier: Vec<TileCoord> = if chunkable && min_z > 0 {
        let mut roots: Vec<TileCoord> = starts.iter().map(|s| ancestor(*s, 0)).collect();
        roots.dedup();
        roots
    } else {
        starts.clone()
    };
    let mut chunks: VecDeque<(TileCoord, u64)> = VecDeque::new();
    // Tiles whose chunk didn't fit after all: rendered one by one.
    let mut forced: HashSet<TileCoord> = progress.forced.clone();
    let concurrency = reader.max_connections().max(1);
    let est = estimate.as_ref();
    let buffer = source.memory_buffer_units();

    loop {
        status.check_cancelled()?;
        if !frontier.is_empty() {
            let level = std::mem::take(&mut frontier);
            // Which of them are chunks: tiles whose rows fit.
            let classified: Vec<(TileCoord, Option<u64>)> = stream::iter(level)
                .map(|t| {
                    let forced = forced.contains(&t);
                    async move {
                        let fits = match est {
                            Some(e) if chunkable && t.z <= deepest && !forced => {
                                let data = e
                                    .within(source, reader, chunk_bounds(t, buffer), &extent)
                                    .await?;
                                let bytes = e.overhead + (data as f64 * scale * factor) as u64;
                                (bytes <= data_limit).then_some(data)
                            }
                            _ => None,
                        };
                        Ok::<_, anyhow::Error>((t, fits))
                    }
                })
                .buffer_unordered(concurrency)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .collect::<Result<_>>()?;
            let mut render = Vec::new();
            for (t, fits) in classified {
                match fits {
                    Some(data) => {
                        status.plan_chunks(1);
                        chunks.push_back((t, data));
                    }
                    None if t.z < min_z => frontier.extend(split_above_min(t)),
                    None => render.push(t),
                }
            }
            if !render.is_empty() {
                render.sort_by_key(|t| (t.z, t.x, t.y));
                let deeper = render_tiles(
                    source,
                    reader,
                    render,
                    sink,
                    &mut budget,
                    &mut jobs,
                    progress,
                )
                .await?;
                frontier.extend(children_within(&deeper, &extent));
            }
            continue;
        }
        let Some((chunk, data)) = chunks.pop_front() else {
            break;
        };
        if progress.chunks.contains(&chunk) {
            // Cut before a crash.
            status.chunk_done(chunk.z);
            status.add_resumed(1);
            m.memory_build_resumed_units.with(&[name]).inc();
            continue;
        }
        let overhead = est.map_or(0, |e| e.overhead);
        let estimated = overhead + (data as f64 * scale) as u64;
        if overhead + (data as f64 * scale * factor) as u64 > data_limit {
            // Planned before a load raised the scale: plan it again.
            status.drop_chunk();
            frontier.push(chunk);
            continue;
        }
        // One chunk at a time: what the last one held is given back first.
        budget.release_all();
        publish_reserved();
        status.set_phase(Phase::Queued);
        budget
            .reserve_before_loading(estimated, wait_cancelled(&status))
            .await?;
        status.set_phase(Phase::Loading);
        let bounds = chunk_bounds(chunk, buffer);
        if let Some(b) = plan::configured_bounds(source) {
            if intersect(&bounds, &b).is_none() {
                status.chunk_done(chunk.z);
                continue;
            }
        }
        match load_within(source, reader, Some(bounds), &mut budget, &status).await {
            Ok(data) => {
                status.set_phase(Phase::Cutting);
                let start = if chunk.z >= min_z {
                    vec![chunk]
                } else {
                    starts_under(chunk)
                };
                let rows = data.rows;
                let (_, b, j) = cut_blocking(
                    source,
                    reader,
                    Arc::new(data),
                    Region {
                        start,
                        zooms: (chunk.z.max(min_z), max_z),
                        extent,
                        whole: None,
                    },
                    budget,
                    jobs,
                    sink,
                )
                .await?;
                budget = b;
                jobs = j;
                // Every tile of the chunk is committed: so is the chunk.
                sink.write(Batch {
                    tiles: Vec::new(),
                    units: vec![Unit::Chunk(chunk)],
                })
                .await?;
                status.finish_load(true);
                status.chunk_done(chunk.z);
                m.memory_build_chunks.with(&[name]).inc();
                tracing::debug!(
                    "Source '{}': chunk {}/{}/{} cut ({} rows)",
                    name,
                    chunk.z,
                    chunk.x,
                    chunk.y,
                    rows
                );
            }
            Err(err) if is_over_budget(&err) => {
                // The estimate was wrong: free the load, estimate higher
                // from now on, and split this chunk (or render its tile on
                // its own and re-plan below it).
                scale = rescale(scale, needed(&err, &budget), overhead, data);
                sink.set_scale(scale).await?;
                status.add_switch();
                status.drop_chunk();
                status.finish_load(false);
                m.memory_build_switches.with(&[name]).inc();
                budget.release_all();
                publish_reserved();
                warn!(
                    "Source '{}': chunk {}/{}/{} outgrew its estimate ({:#}); re-planning it smaller",
                    name, chunk.z, chunk.x, chunk.y, err
                );
                if chunk.z < min_z {
                    frontier.extend(split_above_min(chunk));
                } else {
                    forced.insert(chunk);
                    sink.write(Batch {
                        tiles: Vec::new(),
                        units: vec![Unit::Forced(chunk)],
                    })
                    .await?;
                    frontier.push(chunk);
                }
            }
            Err(err) => return Err(err),
        }
    }
    let plan = status.plan();
    if status.mode() == Mode::Chunked && plan.chunks_planned == 0 {
        status.plan_path(
            Mode::PerTile,
            format!("{}; no chunk fits, even at zoom {deepest}", plan.reason),
        );
    }
    m.memory_build_path
        .with(&[name, status.mode().as_str()])
        .inc();
    Ok(())
}

/// What a load that went over budget had reached.
fn needed(e: &anyhow::Error, budget: &Budget) -> u64 {
    e.chain()
        .find_map(|c| c.downcast_ref::<OverBudget>())
        .map_or(budget.peak(), |o| o.needed)
}

/// The scale for estimates once a load estimated at `overhead + data *
/// scale` bytes reached `reached` before it was stopped: at least twice the
/// last, and at least what the load showed (which is less than it would
/// have taken).
fn rescale(scale: f64, reached: u64, overhead: u64, data: u64) -> f64 {
    let shown = reached.saturating_sub(overhead) as f64 / data.max(1) as f64;
    (scale * 2.0).max(shown)
}

fn intersect(a: &Bounds, b: &Bounds) -> Option<Bounds> {
    let i = Bounds {
        min_lon: a.min_lon.max(b.min_lon),
        min_lat: a.min_lat.max(b.min_lat),
        max_lon: a.max_lon.min(b.max_lon),
        max_lat: a.max_lat.min(b.max_lat),
    };
    (i.min_lon <= i.max_lon && i.min_lat <= i.max_lat).then_some(i)
}

/// What a chunk loads: the rows drawn across its tile with the clip buffer
/// around it (`buffer` tile units of 4096 at the chunk's zoom), which holds
/// every tile below with its own buffer. By bounding box (see
/// [`super::load::mercator_box`]), so a long segment crossing the chunk is
/// loaded however far its line in degrees passes from it.
fn chunk_bounds(t: TileCoord, buffer: f64) -> Bounds {
    super::load::mercator_box(t, buffer / f64::from(crate::mvt::EXTENT))
}

/// What rendering a tile from PostGIS gave: the tile, whether any row
/// came back, the features its size limits dropped, the memory it took.
type Rendered = (Option<Vec<u8>>, bool, usize, usize);

/// [`render`] in a task of its own, so a panic ends only it: tried again
/// once, then given up on (`None`), counted and logged.
async fn render_guarded(
    source: Arc<SourceConfig>,
    reader: PostgisReader,
    tile: TileCoord,
    status: Arc<BuildStatus>,
) -> Result<Option<Rendered>> {
    let name = source.name.clone();
    let m = metrics();
    for round in 0..2 {
        let (s, r) = (source.clone(), reader.clone());
        let rendered = tokio::spawn(async move { render(&s, &r, tile).await }).await;
        // A panic in the render itself, or in its cutting.
        let panicked = match &rendered {
            Ok(Err(e)) => is_panicked(e),
            Err(e) => e.is_panic(),
            Ok(Ok(_)) => false,
        };
        match rendered {
            Ok(result) if !panicked => {
                if round > 0 {
                    m.memory_tile_panics.with(&[&name, "retried"]).inc();
                }
                return result.map(Some);
            }
            _ if panicked => {
                status.add_panic();
                error!(
                    "Source '{}': rendering tile {}/{}/{} panicked{}",
                    name,
                    tile.z,
                    tile.x,
                    tile.y,
                    if round == 0 {
                        "; trying it again"
                    } else {
                        " again; leaving it out"
                    }
                );
            }
            Err(e) => return Err(e).context("the tile's render task failed"),
            Ok(_) => unreachable!("handled above"),
        }
    }
    m.memory_tile_panics.with(&[&name, "skipped"]).inc();
    Ok(None)
}

/// Render `tiles` one by one from PostGIS, as many at once as memory (and
/// the pool) allows, and write them with the units they finish. Tiles
/// `progress` has are not rendered again. Returns the tiles to descend
/// from, as the native backend decides it.
async fn render_tiles(
    source: &SourceConfig,
    reader: &PostgisReader,
    tiles: Vec<TileCoord>,
    sink: &Sink,
    budget: &mut Budget,
    jobs: &mut Jobs,
    progress: &Progress,
) -> Result<Vec<TileCoord>> {
    let name = source.name.as_str();
    let status = sink.status.clone();
    let shared = Arc::new(source.clone());
    // Progress counts zooms until a chunk is planned (then chunks).
    let zoom_progress = status.plan().chunks_planned == 0;
    let connections = reader.max_connections().max(1);
    let mut descend = Vec::new();
    let mut batch = Batch::default();
    let mut committed = Instant::now();
    let mut written = 0;
    let mut resumed = 0;
    let mut zoom = None;
    let mut at = 0;
    status.set_phase(Phase::Cutting);
    budget.release_all();
    while at < tiles.len() {
        status.check_cancelled()?;
        let z = tiles[at].z;
        if zoom != Some(z) {
            if zoom_progress && zoom.is_some() {
                status.finish_zoom();
            }
            status.start_zoom(z);
            zoom = Some(z);
            jobs.next_zoom();
        }
        let n = jobs.reserve(budget, 0, Some(&status))?.min(connections);
        let end = tiles[at..]
            .iter()
            .position(|t| t.z != z)
            .map_or(tiles.len(), |p| at + p)
            .min(at + n * RENDERS_PER_JOB);
        let slice = &tiles[at..end];
        at = end;
        let active = source.tile_layers_at_zoom(z);
        let pending: Vec<&LayerConfig> = source
            .layers
            .iter()
            .filter(|l| source.layer_zoom_range(l).0 > z)
            .collect();
        let (active, pending) = (&active, &pending);
        let mut results = stream::iter(slice.iter().copied().map(|tile| {
            let (shared, status) = (shared.clone(), status.clone());
            async move {
                if let Some(&deeper) = progress.tiles.get(&tile) {
                    // Rendered before a crash.
                    return Ok::<_, anyhow::Error>((tile, None, deeper, 0, 0, true));
                }
                let Some((data, rows, dropped, work)) =
                    render_guarded(shared, reader.clone(), tile, status).await?
                else {
                    // Left out after panics: go on below it.
                    return Ok((tile, None, true, 0, 0, false));
                };
                let deeper = rows
                    || crate::generator::has_unthinned_features(reader, active, &tile).await?
                    || crate::generator::any_layer_has_features(reader, pending, &tile).await?;
                Ok((tile, data, deeper, dropped, work, false))
            }
        }))
        .buffer_unordered(n);
        while let Some(result) = results.next().await {
            let (tile, data, deeper, dropped, work, kept) = result?;
            jobs.observe(work);
            if deeper && tile.z < status.max_zoom {
                descend.push(tile);
            }
            if kept {
                resumed += 1;
                continue;
            }
            if let Some(data) = data {
                batch.tiles.push((tile, data));
            }
            batch.units.push(Unit::Tile(tile, deeper));
            status.add_tiles(0, dropped as u64);
        }
        drop(results);
        if batch.tiles.len() >= BATCH_TILES
            || (!batch.is_empty() && committed.elapsed() >= PER_TILE_COMMIT)
        {
            let n = sink.write(std::mem::take(&mut batch)).await?;
            status.add_tiles(n, 0);
            written += n;
            committed = Instant::now();
        }
    }
    let n = sink.write(batch).await?;
    status.add_tiles(n, 0);
    written += n;
    if zoom_progress && zoom.is_some() {
        status.finish_zoom();
    }
    budget.release_all();
    status.add_per_tile(tiles.len() as u64);
    if resumed > 0 {
        status.add_resumed(resumed);
        metrics()
            .memory_build_resumed_units
            .with(&[name])
            .add(resumed);
    }
    metrics().memory_build_tiles.with(&[name]).add(written);
    Ok(descend)
}

/// Pre-build zooms `min_zoom..=prebuild_max_zoom` of an on-demand source
/// into a work file, reporting into `status`: in memory, by chunks or tile
/// by tile, as `auto` does; then copy the tiles into `store`, the store the
/// source serves from. Waits for a build slot first; stops as soon as
/// `status` is cancelled.
pub(crate) async fn prebuild(
    source: &SourceConfig,
    reader: &PostgisReader,
    store: work::Shared,
    status: Arc<BuildStatus>,
) -> Result<()> {
    prebuild_with(source, reader, store, status, Start::default()).await
}

/// How a build starts.
#[derive(Debug, Clone, Copy, Default)]
pub struct Start {
    /// Resume a work file an earlier build left, rather than discard it
    /// (`generate --resume`: the operator knows the data hasn't changed).
    pub resume: bool,
    /// Start the crash count over (an admin reset).
    pub reset: bool,
}

/// [`prebuild`], started as `start` says.
pub(crate) async fn prebuild_with(
    source: &SourceConfig,
    reader: &PostgisReader,
    store: work::Shared,
    status: Arc<BuildStatus>,
    start: Start,
) -> Result<()> {
    let name = source.name.as_str();
    let started = Instant::now();
    info!(
        "Pre-building source '{}' (zoom {}-{}); deeper zooms render on demand",
        name, status.min_zoom, status.max_zoom
    );
    let result = drive(
        source,
        reader,
        &status,
        &Output::Live(store),
        How::Auto,
        start,
    )
    .await;
    let m = metrics();
    m.memory_build_duration.with(&[name]).observe_since(started);
    match &result {
        Ok(()) if status.phase() == Phase::Disabled => {}
        Ok(()) => {
            status.set_phase(Phase::Done);
            m.memory_builds.with(&[name, "success"]).inc();
            info!(
                "Pre-build of source '{}' complete ({}): {} tiles at zoom {}-{}",
                name,
                describe(status.mode(), &status.plan()),
                status.tiles(),
                status.min_zoom,
                status.max_zoom
            );
        }
        Err(e) if is_cancelled(e) => {
            status.set_phase(Phase::Cancelled);
            m.memory_builds.with(&[name, "cancelled"]).inc();
            info!("Pre-build of source '{}' cancelled", name);
        }
        Err(e) => {
            status.fail(e);
            m.memory_builds.with(&[name, "failure"]).inc();
            warn!("Pre-build of source '{}' failed: {:#}", name, e);
        }
    }
    result
}

/// One tile from PostGIS, drawn by the memory encoder: the tile, whether
/// any row came back, how many features its size limits dropped, and the
/// memory it took (its rows and the cutting).
async fn render(
    source: &SourceConfig,
    reader: &PostgisReader,
    tile: TileCoord,
) -> Result<Rendered> {
    plan::test::render_delay(source).await;
    if let Some(b) = plan::configured_bounds(source) {
        // A build cuts no tile outside its bounds.
        if intersect(&tile.bounds(), &b).is_none() {
            return Ok((None, false, 0, 0));
        }
    }
    let store = load(source, reader, Area::Tile(tile), None, None).await?;
    // Rows come by bounding box: those touching the tile have hits.
    let touched = store
        .layers
        .iter()
        .any(|l| l.rows.iter().any(|r| r.hits != 0));
    if !touched {
        return Ok((None, false, 0, store.bytes()));
    }
    let plan = ZoomPlan::new(source, &store, tile.z);
    let held = store.bytes();
    let panics = plan::test::should_panic(source, tile);
    let cutting = tokio::task::spawn_blocking(move || {
        if panics {
            panic!("test panic cutting tile {}/{}/{}", tile.z, tile.x, tile.y);
        }
        cut(&store, &plan, tile, Select::Hits)
    })
    .await;
    let cut = match cutting {
        Ok(cut) => cut?,
        Err(e) if e.is_panic() => return Err(Panicked::from_join("cutting the tile", e)),
        Err(e) => return Err(e).context("the tile's cutting task failed"),
    };
    if cut.dropped > 0 {
        metrics()
            .memory_features_dropped
            .with(&[&source.name])
            .add(cut.dropped as u64);
    }
    Ok((cut.data, true, cut.dropped, held + cut.work))
}

/// One tile of a source drawn by the memory encoder, from PostGIS: on-demand
/// renders and incremental updates. `None` when the tile is empty.
pub(crate) async fn render_tile(
    source: &SourceConfig,
    reader: &PostgisReader,
    tile: &TileCoord,
) -> Result<Option<Vec<u8>>> {
    Ok(render(source, reader, *tile).await?.0)
}

/// Start pre-building an on-demand source with `prebuild_max_zoom` in the
/// background. Tiles not built yet render on demand meanwhile. `None` for a
/// source that doesn't pre-build.
pub(crate) fn spawn_prebuild(live: &Arc<crate::registry::LiveSource>) -> Option<Arc<BuildStatus>> {
    spawn_prebuild_with(live, Start::default())
}

/// Start `serve`'s pre-builds, into the stores just prepared; their tiles
/// render on demand meanwhile. With a listener (`listen`), each starts once
/// it LISTENs on the source's channel
/// ([`crate::registry::LiveSource::prebuild_when_heard`]): a build that read
/// the tables before would miss the changes made until then, which nobody
/// announces.
pub(crate) fn start_prebuilds(registry: &crate::registry::Registry, listen: bool) {
    for live in registry.list() {
        if !listen {
            spawn_prebuild(&live);
        } else if live.config.prebuild_max_zoom().is_some() {
            live.prebuild_when_heard();
        }
    }
}

/// [`spawn_prebuild`], started as `start` says.
pub(crate) fn spawn_prebuild_with(
    live: &Arc<crate::registry::LiveSource>,
    start: Start,
) -> Option<Arc<BuildStatus>> {
    let max = live.config.prebuild_max_zoom()?;
    let status = Arc::new(BuildStatus::new(live.config.min_zoom, max));
    if start.reset {
        status.note_reset();
    }
    live.set_build(status.clone());
    if live.is_retired() {
        status.cancel();
    }
    let source = live.clone();
    let build = status.clone();
    tokio::spawn(async move {
        let generating = source.status.generating();
        let started = std::time::Instant::now();
        let result = prebuild_with(
            &source.config,
            &source.reader,
            source.store.clone(),
            build.clone(),
            start,
        )
        .await;
        drop(generating);
        if result.is_ok() && build.phase() == Phase::Done {
            source.status.generated(crate::status::Generated {
                at: std::time::SystemTime::now(),
                duration: started.elapsed(),
            });
        }
    });
    Some(status)
}

/// The work file a pre-build of `source` uses, `None` for a source that
/// doesn't pre-build.
pub(crate) fn prebuild_work(source: &SourceConfig) -> Option<std::path::PathBuf> {
    let max = source.prebuild_max_zoom()?;
    let fingerprint = crash::fingerprint(source, "prebuild", (source.min_zoom, max));
    Some(crash::work_path(source, "prebuild", &fingerprint))
}

/// Delete what a generation of `source` (a `memory` or `auto` one) left:
/// its work file and journal.
pub(crate) fn remove_build_work(source: &SourceConfig) {
    let fingerprint = crash::fingerprint(source, "build", (source.min_zoom, source.max_zoom));
    let work = crash::work_path(source, "build", &fingerprint);
    if crash::remove_unless_in_use(&work, true) == crash::Removal::InUse {
        info!(
            "Source '{}': leaving {}, which another process is building into",
            source.name,
            work.display()
        );
    }
}

/// [`remove_build_work`], keeping the journal: an attempt that crashed
/// (an OOM kill, say) still steps the next build of the same output down.
pub(crate) fn remove_build_work_file(source: &SourceConfig) {
    let fingerprint = crash::fingerprint(source, "build", (source.min_zoom, source.max_zoom));
    let work = crash::work_path(source, "build", &fingerprint);
    if crash::remove_unless_in_use(&work, false) == crash::Removal::InUse {
        info!(
            "Source '{}': leaving {}, which another process is building into",
            source.name,
            work.display()
        );
    }
}

/// At startup: delete the work files an earlier run left for config source
/// `source` (never resumed: the data may have changed since), keeping their
/// journals, so a definition that kept crashing still steps down. With
/// `keep_builds` (`generate --resume`), a generation's work file stays.
pub(crate) fn remove_stale_work(source: &SourceConfig, keep_builds: bool) {
    let mut works = Vec::new();
    if let Some(max) = source.prebuild_max_zoom() {
        let fingerprint = crash::fingerprint(source, "prebuild", (source.min_zoom, max));
        works.push(crash::work_path(source, "prebuild", &fingerprint));
    }
    if !keep_builds
        && matches!(
            source.generation_backend,
            crate::config::GenerationBackend::Memory | crate::config::GenerationBackend::Auto
        )
    {
        let zooms = (source.min_zoom, source.max_zoom);
        let fingerprint = crash::fingerprint(source, "build", zooms);
        works.push(crash::work_path(source, "build", &fingerprint));
    }
    for work in works {
        let removal = crash::remove_unless_in_use(&work, false);
        if removal == crash::Removal::InUse {
            info!(
                "Source '{}': leaving the work file {}, which another tilefeed process is building into",
                source.name,
                work.display()
            );
        }
        if removal == crash::Removal::Removed {
            info!(
                "Source '{}': removed the work file {} an earlier run left; building afresh \
                 (`generate --resume` resumes a generation's, if the data hasn't changed since)",
                source.name,
                work.display()
            );
        }
    }
}

/// Delete a pre-build's work file and journal once no build holds them.
pub(crate) async fn discard_work(work: std::path::PathBuf) {
    let lock = crash::work_lock(&work);
    let _held = lock.lock().await;
    if crash::remove_unless_in_use(&work, true) == crash::Removal::InUse {
        info!(
            "Leaving {}, which another tilefeed process is building into",
            work.display()
        );
    }
}

/// Start an on-demand source's pre-build over after an admin reset: its
/// crash count back to zero, a new build in the background.
pub(crate) fn reset_prebuild(live: &Arc<crate::registry::LiveSource>) -> Option<Arc<BuildStatus>> {
    spawn_prebuild_with(
        live,
        Start {
            reset: true,
            ..Start::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `memory` source generating into `dir`, on a database that refuses
    /// connections.
    fn generated(dir: &std::path::Path) -> (SourceConfig, PostgisReader) {
        let toml = format!(
            "name = \"t\"\nmbtiles_path = {:?}\nmin_zoom = 0\nmax_zoom = 4\n\
             generation_backend = \"memory\"\n[[layers]]\nname = \"l\"\ntable = \"l\"\n",
            dir.join("out.mbtiles").to_string_lossy()
        );
        let source: SourceConfig = config::Config::builder()
            .add_source(config::File::from_str(&toml, config::FileFormat::Toml))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap();
        let db = crate::config::DatabaseConfig {
            host: "127.0.0.1".into(),
            port: 1,
            user: "u".into(),
            password: String::new(),
            password_env: None,
            dbname: "d".into(),
            pool_size: Some(1),
            sslmode: crate::config::SslMode::Disable,
            sslrootcert: None,
            statement_timeout_ms: None,
            application_name: None,
            jit: false,
        };
        (source, PostgisReader::lazy(&db).unwrap())
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tilefeed-build-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn a_work_file_another_process_holds_is_left_alone() {
        let d = temp_dir("held");
        let (source, reader) = generated(&d);
        let fingerprint = crash::fingerprint(&source, "build", (0, 4));
        let work = crash::work_path(&source, "build", &fingerprint);
        // Another process's build, running: its work file and its journal.
        std::fs::write(&work, b"theirs").unwrap();
        let mut theirs = Journal::open("t", &fingerprint, &work, false);
        theirs.begin(4, 0, &BuildStatus::new(0, 4));
        std::mem::forget(theirs);
        // (An flock is held per open file: one taken here holds off this
        // process too, as it would another.)
        let held = crash::OsLock::try_acquire(&work)
            .unwrap()
            .expect("the lock");

        // A start doesn't delete it...
        remove_stale_work(&source, false);
        remove_build_work(&source);
        discard_work(work.clone()).await;
        assert_eq!(std::fs::read(&work).unwrap(), b"theirs");
        // ...nor does a build start into it and count its attempt a crash.
        let e = generate(&source, &reader, None, Start::default())
            .await
            .unwrap_err();
        assert!(
            format!("{e:#}").contains("another tilefeed process"),
            "{e:#}"
        );
        let stored: crash::Record =
            serde_json::from_slice(&std::fs::read(crash::journal_path(&work)).unwrap()).unwrap();
        assert_eq!((stored.state, stored.crashes), (crash::State::Running, 0));

        drop(held);
        assert!(!crash::lock_path(&work).exists());
        remove_stale_work(&source, false);
        assert!(!work.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A panic in a spawned task, blocking (a tile's cut) or async, unwinds
    /// into a `JoinError` and the runtime goes on. release.yml runs this on
    /// the release toolchain too.
    #[tokio::test]
    async fn a_task_panic_is_a_panic_of_the_build() {
        let joined = tokio::task::spawn_blocking(|| -> Result<()> { panic!("cut on fire") }).await;
        let e = Panicked::from_join("cutting the tile", joined.unwrap_err());
        assert!(is_panicked(&e), "{e:#}");
        assert!(format!("{e:#}").contains("cut on fire"), "{e:#}");

        let joined = tokio::spawn(async { panic!("render on fire") }).await;
        let e = Panicked::from_join("rendering the tile", joined.unwrap_err());
        assert!(format!("{e:#}").contains("render on fire"), "{e:#}");

        assert_eq!(tokio::spawn(async { 7 }).await.unwrap(), 7);
    }

    #[test]
    fn a_writer_panic_is_a_panic_of_the_build() {
        let joined = std::thread::spawn(|| -> Result<()> { panic!("disk on fire") }).join();
        let e = writer_result(joined).unwrap_err();
        assert!(is_panicked(&e), "{e:#}");
        assert!(format!("{e:#}").contains("disk on fire"), "{e:#}");
    }

    #[test]
    fn chunks_load_their_tile_and_its_buffer() {
        let t = TileCoord { z: 4, x: 8, y: 5 };
        let b = t.bounds();
        let c = chunk_bounds(t, 80.0);
        let margin = (b.max_lon - b.min_lon) * 80.0 / 4096.0;
        assert!((b.min_lon - c.min_lon - margin).abs() < 1e-5);
        // The buffer in Mercator, in tile rows.
        let row = |lat: f64| crate::tiles::lonlat_to_world(0.0, lat).1 * 16.0;
        let pad = 80.0 / 4096.0;
        assert!((row(c.max_lat) - (5.0 - pad)).abs() < 1e-6);
        assert!((row(c.min_lat) - (6.0 + pad)).abs() < 1e-6);
        let world = chunk_bounds(TileCoord { z: 0, x: 0, y: 0 }, 80.0);
        assert_eq!(
            (world.min_lon, world.min_lat, world.max_lon, world.max_lat),
            (-180.0, -90.0, 180.0, 90.0)
        );
        // Edge rows reach the pole: latitudes past Mercator's are drawn there.
        let south = chunk_bounds(TileCoord { z: 3, x: 2, y: 7 }, 0.0);
        let north = chunk_bounds(TileCoord { z: 3, x: 2, y: 0 }, 0.0);
        assert_eq!((south.min_lat, north.max_lat), (-90.0, 90.0));
    }

    #[test]
    fn a_load_over_budget_raises_the_estimates() {
        // Estimated 1 MB of data, stopped at 2 MB past a 1 MB overhead: at
        // least 1x what it showed, and twice the last scale.
        assert_eq!(rescale(1.0, 2 << 20, 1 << 20, 1 << 20), 2.0);
        assert_eq!(rescale(1.0, 11 << 20, 1 << 20, 1 << 20), 10.0);
        assert_eq!(rescale(8.0, 2 << 20, 1 << 20, 1 << 20), 16.0);
        assert_eq!(rescale(1.0, 0, 1 << 20, 0), 2.0);
    }

    #[test]
    fn ancestors_and_batches() {
        let t = TileCoord { z: 6, x: 37, y: 22 };
        assert_eq!(ancestor(t, 4), TileCoord { z: 4, x: 9, y: 5 });
        assert_eq!(ancestor(t, 6), t);
        assert_eq!(batch_bytes(1 << 40), BATCH_BYTES);
        assert_eq!(batch_bytes(64 << 20), 4 << 20);
        assert_eq!(batch_bytes(0), 256 << 10);
    }
}
