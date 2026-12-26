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
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use futures_util::stream::{self, StreamExt};
use rayon::prelude::*;
use tracing::{info, warn};

use super::budget::{scheduler, Budget, OverBudget};
use super::cut::{cut, Select, ZoomPlan};
use super::jobs::Jobs;
use super::load::{load, Area};
use super::plan::{self, Estimate};
use super::status::{BuildStatus, Cancelled, Mode, Phase};
use super::store::Store;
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

type Batch = Vec<(TileCoord, Vec<u8>)>;

/// The MBTiles a build writes into: a new file (`generate`), or the store an
/// on-demand source serves from (a pre-build, `live`). A live build leaves
/// out tiles where data changed since it began: they are cut from an older
/// snapshot, and the updater has seen to them.
#[derive(Clone)]
pub(crate) struct Sink {
    store: Arc<tokio::sync::Mutex<MbtilesStore>>,
    status: Arc<BuildStatus>,
    live: bool,
}

impl Sink {
    fn write_locked(&self, store: &MbtilesStore, batch: &Batch) -> Result<u64> {
        self.status.check_cancelled()?;
        store.begin_transaction()?;
        let mut n = 0;
        for (t, data) in batch {
            if self.live && self.status.is_dirty(t) {
                continue;
            }
            if let Err(e) = store.put_tile(t.z, t.x, t.y, data) {
                let _ = store.rollback_transaction();
                return Err(e);
            }
            n += 1;
        }
        if self.live {
            // Not an update: on-demand renders running now read data at
            // least as new as the build's, so they may still store theirs.
            store.commit_build_transaction()?;
        } else {
            store.commit_transaction()?;
        }
        Ok(n)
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

    /// Record the data's extent as the file's `bounds` (a new file only: a
    /// live store's bounds only ever widen, as updates widen them).
    async fn write_bounds(&self, extent: &Bounds) -> Result<()> {
        if !self.live {
            let store = self.store.lock().await;
            crate::generator::write_bounds(&store, extent)?;
        }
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
    store: &'a Store,
    /// Where it starts, all at `start_z`.
    start: Vec<TileCoord>,
    start_z: u8,
    max_z: u8,
    /// Children are visited only within it.
    extent: Bounds,
    status: &'a BuildStatus,
    /// Report each zoom as progress (a whole build, not a chunk).
    zoom_progress: bool,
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
            let mut batch: Batch = Vec::new();
            let mut batch_bytes = 0;
            for z in w.start_z..=w.max_z {
                if level.is_empty() {
                    if w.zoom_progress {
                        status.finish_zoom();
                    }
                    continue;
                }
                if w.zoom_progress {
                    status.start_zoom(z);
                }
                jobs.next_zoom();
                let started = Instant::now();
                let plan = ZoomPlan::new(w.source, w.store, z);
                let candidates = level.len();
                let mut zoom_stats = CutStats::default();
                let mut descend = Vec::new();
                let mut at = 0;
                while at < level.len() {
                    status.check_cancelled()?;
                    let n = jobs.reserve(budget, held, Some(status));
                    let tiles = &level[at..(at + n * TILES_PER_JOB).min(level.len())];
                    at += tiles.len();
                    // The pool runs at most `threads` at once; fewer jobs, at
                    // most n pieces.
                    let piece = if n >= sched.threads() {
                        1
                    } else {
                        (tiles.len() + n - 1) / n
                    };
                    let cuts = sched.pool().install(|| {
                        tiles
                            .par_iter()
                            .with_min_len(piece)
                            .map(|t| cut(w.store, &plan, *t, Select::Index))
                            .collect::<Result<Vec<_>>>()
                    })?;
                    let (mut written, mut dropped) = (0, 0);
                    for (tile, c) in tiles.iter().zip(cuts) {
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
                            batch.push((*tile, data));
                            written += 1;
                        }
                        if batch.len() >= BATCH_TILES || batch_bytes >= max_batch {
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
                if w.zoom_progress {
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
        let written = writer.join().expect("the tile writer does not panic");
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
    /// Report each zoom as progress (a whole build, not a chunk).
    zoom_progress: bool,
}

/// Run [`cut_walk`] on a blocking thread, handing the budget and job count
/// back afterwards.
async fn cut_blocking(
    source: &SourceConfig,
    store: Arc<Store>,
    region: Region,
    mut budget: Budget,
    mut jobs: Jobs,
    sink: &Sink,
) -> Result<(CutStats, Budget, Jobs)> {
    let config = source.clone();
    let sink = sink.clone();
    tokio::task::spawn_blocking(move || {
        let status = sink.status.clone();
        let walk = Walk {
            source: &config,
            store: &store,
            start: region.start,
            start_z: region.zooms.0,
            max_z: region.zooms.1,
            extent: region.extent,
            status: &status,
            zoom_progress: region.zoom_progress,
        };
        let stats = cut_walk(walk, &mut budget, &mut jobs, &sink);
        stats.map(|s| (s, budget, jobs))
    })
    .await
    .context("the build's cutting task failed")?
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
    let area = Area::All(bounds.or_else(|| plan::configured_bounds(source)));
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

/// A new MBTiles at the source's `mbtiles_path`, with its metadata.
async fn create_file(source: &SourceConfig) -> Result<Arc<tokio::sync::Mutex<MbtilesStore>>> {
    let path = source.mbtiles_path.clone();
    let name = source.name.clone();
    let store = tokio::task::spawn_blocking(move || -> Result<MbtilesStore> {
        let mbtiles = MbtilesStore::create(&path)?;
        mbtiles.write_default_metadata(&name, &format!("Generated by tilefeed for {name}"))?;
        Ok(mbtiles)
    })
    .await
    .context("creating the MBTiles failed")??;
    Ok(Arc::new(tokio::sync::Mutex::new(store)))
}

/// `generation_backend = "memory"`: build every zoom of `source` in memory
/// into a new MBTiles at its `mbtiles_path`; too large for the budget, fail
/// or fall back as `fallback` says.
pub(crate) async fn generate(
    source: &SourceConfig,
    reader: &PostgisReader,
    tippecanoe_bin: Option<&str>,
) -> Result<()> {
    let name = source.name.as_str();
    let started = Instant::now();
    info!(
        "Building source '{}' in memory (zoom {}-{})",
        name, source.min_zoom, source.max_zoom
    );
    let slot = scheduler().acquire().await;
    let running = Running::new();
    let status = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
    let mut budget = Budget::new(plan::limit_bytes(source));
    if let Some(estimate) = Estimate::of(source, reader).await {
        status.set_estimate(Some(estimate.total), budget.limit());
        // Wait for what other builds hold rather than run into them.
        budget
            .reserve_before_loading(estimate.total, std::future::pending())
            .await?;
    }
    let data = match load_within(source, reader, None, &mut budget, &status).await {
        Ok(store) => store,
        Err(e) if is_over_budget(&e) => {
            drop(budget);
            drop(running);
            drop(slot);
            metrics().memory_builds.with(&[name, "over_budget"]).inc();
            return match source.memory_fallback() {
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
            };
        }
        Err(e) => {
            metrics().memory_builds.with(&[name, "failure"]).inc();
            return Err(e);
        }
    };
    let result = async {
        let file = create_file(source).await?;
        let sink = Sink {
            store: file,
            status: status.clone(),
            live: false,
        };
        let Some(extent) = data.extent.bounds().and_then(|e| within_bounds(source, e)) else {
            return Ok(CutStats::default());
        };
        sink.write_bounds(&extent).await?;
        let jobs = Jobs::new(name, scheduler().threads());
        let (stats, budget, _) = cut_blocking(
            source,
            Arc::new(data),
            Region {
                start: start_tiles(&extent, source.min_zoom),
                zooms: (source.min_zoom, source.max_zoom),
                extent,
                zoom_progress: true,
            },
            budget,
            jobs,
            &sink,
        )
        .await?;
        status.set_peak(budget.peak());
        Ok::<_, anyhow::Error>(stats)
    }
    .await;
    drop(running);
    drop(slot);
    let m = metrics();
    m.memory_build_duration.with(&[name]).observe_since(started);
    match result {
        Ok(stats) => {
            m.memory_builds.with(&[name, "success"]).inc();
            m.memory_build_path.with(&[name, "memory"]).inc();
            info!(
                "Memory build complete for source '{}': {} tiles in {:.2}s at {}",
                name,
                stats.tiles,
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
pub(crate) async fn generate_auto(source: &SourceConfig, reader: &PostgisReader) -> Result<()> {
    let status = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
    generate_auto_into(source, reader, status).await
}

/// [`generate_auto`], reporting into `status`.
pub(crate) async fn generate_auto_into(
    source: &SourceConfig,
    reader: &PostgisReader,
    status: Arc<BuildStatus>,
) -> Result<()> {
    let name = source.name.as_str();
    let started = Instant::now();
    let slot = scheduler().acquire().await;
    let running = Running::new();
    let result = async {
        let sink = Sink {
            store: create_file(source).await?,
            status: status.clone(),
            live: false,
        };
        auto_build(source, reader, &sink, (source.min_zoom, source.max_zoom)).await
    }
    .await;
    drop(running);
    drop(slot);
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
/// fits: everything in memory, by chunks, or tile by tile. A load that
/// outgrows the budget is freed and re-planned, not an error.
async fn auto_build(
    source: &SourceConfig,
    reader: &PostgisReader,
    sink: &Sink,
    (min_z, max_z): (u8, u8),
) -> Result<()> {
    let name = source.name.as_str();
    let status = sink.status.clone();
    let m = metrics();
    let limit = plan::limit_bytes(source).min(scheduler().limit());
    let data_limit = plan::data_limit(limit);
    let mut budget = Budget::new(limit);
    let mut jobs = Jobs::new(name, scheduler().threads());
    let estimate = Estimate::of(source, reader).await;
    status.set_estimate(estimate.as_ref().map(|e| e.total), limit);
    if let Some(e) = &estimate {
        m.memory_build_estimate_bytes
            .with(&[name])
            .set(e.total as i64);
    }
    // Estimates are multiplied by this; a load that proves one wrong raises it.
    let mut scale = 1.0f64;

    if let Some(e) = estimate.as_ref().filter(|e| e.total <= data_limit) {
        status.plan_path(
            Mode::Memory,
            format!(
                "estimated {:.0} MB, within the {:.0} MB data may take of its {:.0} MB budget",
                mb(e.total),
                mb(data_limit),
                mb(limit)
            ),
        );
        info!(
            "Source '{}': building in memory (zoom {}-{}): {}",
            name,
            min_z,
            max_z,
            status.plan().reason
        );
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
                    Arc::new(data),
                    Region {
                        start: start_tiles(&extent, min_z),
                        zooms: (min_z, max_z),
                        extent,
                        zoom_progress: true,
                    },
                    budget,
                    jobs,
                    sink,
                )
                .await?;
                return Ok(());
            }
            Err(err) if is_over_budget(&err) => {
                scale = rescale(1.0, needed(&err, &budget), e.overhead, e.data);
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
    let chunkable = estimate.is_some() && max_z >= CHUNK_DEPTH;
    let (mode, reason) = match &estimate {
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
        Some(_) => (
            Mode::PerTile,
            format!("the data doesn't fit its {:.0} MB budget, and zooms {min_z}-{max_z} are too few to split", mb(limit)),
        ),
        None => (Mode::PerTile, "no size estimate".to_string()),
    };
    status.plan_path(mode, reason);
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
    let mut forced: HashSet<TileCoord> = HashSet::new();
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
                                let bytes = e.overhead + (data as f64 * scale) as u64;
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
                let deeper =
                    render_tiles(source, reader, render, sink, &mut budget, &mut jobs).await?;
                frontier.extend(children_within(&deeper, &extent));
            }
            continue;
        }
        let Some((chunk, data)) = chunks.pop_front() else {
            break;
        };
        let overhead = est.map_or(0, |e| e.overhead);
        let estimated = overhead + (data as f64 * scale) as u64;
        if estimated > data_limit {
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
        let bounds = match plan::configured_bounds(source) {
            Some(b) => match intersect(&bounds, &b) {
                Some(i) => i,
                None => {
                    status.chunk_done(chunk.z);
                    continue;
                }
            },
            None => bounds,
        };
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
                    Arc::new(data),
                    Region {
                        start,
                        zooms: (chunk.z.max(min_z), max_z),
                        extent,
                        zoom_progress: false,
                    },
                    budget,
                    jobs,
                    sink,
                )
                .await?;
                budget = b;
                jobs = j;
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

/// What a chunk loads: the rows touching its tile, with the clip buffer
/// around it (`buffer` tile units of 4096 at the chunk's zoom).
fn chunk_bounds(t: TileCoord, buffer: f64) -> Bounds {
    let b = t.bounds();
    let margin = (b.max_lon - b.min_lon) * buffer / f64::from(crate::mvt::EXTENT);
    let e = expand_bounds(&b, margin + crate::generator::EXTENT_MARGIN_DEG);
    Bounds {
        min_lon: e.min_lon.max(-180.0),
        min_lat: e.min_lat.max(-90.0),
        max_lon: e.max_lon.min(180.0),
        max_lat: e.max_lat.min(90.0),
    }
}

/// Render `tiles` one by one from PostGIS, as many at once as memory (and
/// the pool) allows, and write them. Returns the tiles to descend from, as
/// the native backend decides it.
async fn render_tiles(
    source: &SourceConfig,
    reader: &PostgisReader,
    tiles: Vec<TileCoord>,
    sink: &Sink,
    budget: &mut Budget,
    jobs: &mut Jobs,
) -> Result<Vec<TileCoord>> {
    let name = source.name.as_str();
    let status = sink.status.clone();
    // Progress counts zooms until a chunk is planned (then chunks).
    let zoom_progress = status.plan().chunks_planned == 0;
    let connections = reader.max_connections().max(1);
    let mut descend = Vec::new();
    let mut batch: Batch = Vec::new();
    let mut written = 0;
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
        let n = jobs.reserve(budget, 0, Some(&status)).min(connections);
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
        let mut results = stream::iter(slice.iter().copied().map(|tile| async move {
            let (data, rows, dropped, work) = render(source, reader, tile).await?;
            let deeper = rows
                || crate::generator::has_unthinned_features(reader, active, &tile).await?
                || crate::generator::any_layer_has_features(reader, pending, &tile).await?;
            Ok::<_, anyhow::Error>((tile, data, deeper, dropped, work))
        }))
        .buffer_unordered(n);
        while let Some(result) = results.next().await {
            let (tile, data, deeper, dropped, work) = result?;
            jobs.observe(work);
            if deeper && tile.z < status.max_zoom {
                descend.push(tile);
            }
            if let Some(data) = data {
                batch.push((tile, data));
            }
            status.add_tiles(0, dropped as u64);
        }
        drop(results);
        if batch.len() >= BATCH_TILES {
            let n = sink.write(std::mem::take(&mut batch)).await?;
            status.add_tiles(n, 0);
            written += n;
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
    metrics().memory_build_tiles.with(&[name]).add(written);
    Ok(descend)
}

/// Pre-build zooms `min_zoom..=prebuild_max_zoom` of an on-demand source
/// into the store it serves from, reporting into `status`: in memory, by
/// chunks or tile by tile, as `auto` does. Waits for a build slot first;
/// stops as soon as `status` is cancelled.
pub(crate) async fn prebuild(
    source: &SourceConfig,
    reader: &PostgisReader,
    store: Arc<tokio::sync::Mutex<MbtilesStore>>,
    status: Arc<BuildStatus>,
) -> Result<()> {
    let name = source.name.as_str();
    let started = Instant::now();
    let result = async {
        let slot = tokio::select! {
            slot = scheduler().acquire() => slot,
            _ = wait_cancelled(&status) => return Err(Cancelled.into()),
        };
        status.check_cancelled()?;
        let _running = Running::new();
        info!(
            "Pre-building source '{}' (zoom {}-{}); deeper zooms render on demand",
            name, status.min_zoom, status.max_zoom
        );
        let sink = Sink {
            store,
            status: status.clone(),
            live: true,
        };
        let result = auto_build(source, reader, &sink, (status.min_zoom, status.max_zoom)).await;
        drop(slot);
        result
    }
    .await;
    let m = metrics();
    m.memory_build_duration.with(&[name]).observe_since(started);
    match &result {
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
) -> Result<(Option<Vec<u8>>, bool, usize, usize)> {
    if let Some(b) = plan::configured_bounds(source) {
        // A build cuts no tile outside its bounds.
        if intersect(&tile.bounds(), &b).is_none() {
            return Ok((None, false, 0, 0));
        }
    }
    let store = load(source, reader, Area::Tile(tile), None, None).await?;
    if store.rows == 0 {
        return Ok((None, false, 0, store.bytes()));
    }
    let plan = ZoomPlan::new(source, &store, tile.z);
    let held = store.bytes();
    let cut = tokio::task::spawn_blocking(move || cut(&store, &plan, tile, Select::Hits))
        .await
        .context("the tile's cutting task failed")??;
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
/// background, into the store it serves from. Tiles not built yet render on
/// demand meanwhile. `None` for a source that doesn't pre-build.
pub(crate) fn spawn_prebuild(live: &Arc<crate::registry::LiveSource>) -> Option<Arc<BuildStatus>> {
    let max = live.config.prebuild_max_zoom()?;
    let status = Arc::new(BuildStatus::new(live.config.min_zoom, max));
    live.set_build(status.clone());
    if live.is_retired() {
        status.cancel();
    }
    let source = live.clone();
    let build = status.clone();
    tokio::spawn(async move {
        let _ = prebuild(&source.config, &source.reader, source.store.clone(), build).await;
    });
    Some(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_load_their_tile_and_its_buffer() {
        let t = TileCoord { z: 4, x: 8, y: 5 };
        let b = t.bounds();
        let c = chunk_bounds(t, 80.0);
        let margin = (b.max_lon - b.min_lon) * 80.0 / 4096.0;
        assert!((b.min_lon - c.min_lon - margin).abs() < 1e-5);
        assert!(c.max_lat > b.max_lat && c.min_lat < b.min_lat);
        let world = chunk_bounds(TileCoord { z: 0, x: 0, y: 0 }, 80.0);
        assert_eq!((world.min_lon, world.max_lon), (-180.0, 180.0));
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
