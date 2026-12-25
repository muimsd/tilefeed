//! Builds: load a source once, walk its tiles from min zoom down, cut every
//! tile that has data on a thread pool, and write them in batched
//! transactions.

use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use futures_util::stream::{self, StreamExt};
use rayon::prelude::*;
use tracing::{info, warn};

use super::budget::{scheduler, Budget, OverBudget};
use super::cut::{cut, Select, ZoomPlan};
use super::load::{load, Area};
use super::status::{BuildStatus, Cancelled, Mode, Phase};
use super::store::Store;
use crate::config::{LayerConfig, MemoryFallback, SourceConfig};
use crate::mbtiles::MbtilesStore;
use crate::metrics::{metrics, GaugeGuard};
use crate::postgis::{Bounds, PostgisReader};
use crate::tiles::{children_within, expand_bounds, tiles_for_bounds, TileCoord};

/// Tiles written per transaction, at most.
const BATCH_TILES: usize = 2000;
/// Bytes of tiles written per transaction, at most.
const BATCH_BYTES: usize = 32 * 1024 * 1024;

type Batch = Vec<(TileCoord, Vec<u8>)>;

/// Where cut tiles are written.
pub(crate) trait Sink: Send {
    fn write(&mut self, batch: Batch) -> Result<()>;
}

/// A new MBTiles file, written by a full build.
struct FileSink(MbtilesStore);

impl Sink for FileSink {
    fn write(&mut self, batch: Batch) -> Result<()> {
        self.0.begin_transaction()?;
        for (t, data) in &batch {
            if let Err(e) = self.0.put_tile(t.z, t.x, t.y, data) {
                let _ = self.0.rollback_transaction();
                return Err(e);
            }
        }
        self.0.commit_transaction()
    }
}

/// The store an on-demand source serves from, written by a pre-build while
/// it serves. Tiles where data changed since the build began are left out:
/// they are cut from an older snapshot, and the updater has seen to them.
struct LiveSink {
    store: Arc<tokio::sync::Mutex<MbtilesStore>>,
    status: Arc<BuildStatus>,
}

impl LiveSink {
    fn write_locked(&self, store: &MbtilesStore, batch: &Batch) -> Result<()> {
        self.status.check_cancelled()?;
        store.begin_transaction()?;
        for (t, data) in batch {
            if self.status.is_dirty(t) {
                continue;
            }
            if let Err(e) = store.put_tile(t.z, t.x, t.y, data) {
                let _ = store.rollback_transaction();
                return Err(e);
            }
        }
        // Not an update: on-demand renders running now read data at least
        // as new as the build's, so they may still store what they render.
        store.commit_build_transaction()
    }
}

impl Sink for LiveSink {
    fn write(&mut self, batch: Batch) -> Result<()> {
        let store = self.store.blocking_lock();
        self.write_locked(&store, &batch)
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

/// Where the walk goes: the data's extent, within the configured bounds.
fn walk_extent(source: &SourceConfig, store: &Store) -> Option<Bounds> {
    let mut extent = store.extent.bounds()?;
    if let Some([w, s, e, n]) = source.memory.bounds {
        extent = Bounds {
            min_lon: extent.min_lon.max(w),
            min_lat: extent.min_lat.max(s),
            max_lon: extent.max_lon.min(e),
            max_lat: extent.max_lat.min(n),
        };
        if extent.min_lon > extent.max_lon || extent.min_lat > extent.max_lat {
            return None;
        }
    }
    Some(extent)
}

/// Walk and cut zooms `min_z..=max_z` of `store` over `extent`, writing into
/// `sink` on a thread of its own while the pool cuts.
fn cut_walk(
    source: &SourceConfig,
    store: &Store,
    (min_z, max_z): (u8, u8),
    extent: &Bounds,
    status: Option<&BuildStatus>,
    mut sink: impl Sink,
) -> Result<CutStats> {
    let sched = scheduler();
    let chunk = (sched.threads() * 16).max(64);
    let name = source.name.as_str();
    let m = metrics();
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Batch>(2);
        let writer = scope.spawn(move || -> Result<()> {
            for batch in rx {
                sink.write(batch)?;
            }
            Ok(())
        });
        let walked = (|| -> Result<CutStats> {
            let mut stats = CutStats::default();
            let mut level = tiles_for_bounds(
                &expand_bounds(extent, crate::generator::EXTENT_MARGIN_DEG),
                min_z,
                min_z,
            );
            let mut batch: Batch = Vec::new();
            let mut batch_bytes = 0;
            for z in min_z..=max_z {
                if level.is_empty() {
                    if let Some(status) = status {
                        status.finish_zoom();
                    }
                    continue;
                }
                if let Some(status) = status {
                    status.start_zoom(z);
                }
                let started = Instant::now();
                let plan = ZoomPlan::new(source, store, z);
                let candidates = level.len();
                let mut zoom_stats = CutStats::default();
                let mut descend = Vec::new();
                for tiles in level.chunks(chunk) {
                    if let Some(status) = status {
                        status.check_cancelled()?;
                    }
                    let cuts = sched.pool().install(|| {
                        tiles
                            .par_iter()
                            .map(|t| cut(store, &plan, *t, Select::Index))
                            .collect::<Result<Vec<_>>>()
                    })?;
                    let (mut written, mut dropped) = (0, 0);
                    for (tile, c) in tiles.iter().zip(cuts) {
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
                        if batch.len() >= BATCH_TILES || batch_bytes >= BATCH_BYTES {
                            batch_bytes = 0;
                            if tx.send(std::mem::take(&mut batch)).is_err() {
                                anyhow::bail!("the tile writer stopped");
                            }
                        }
                    }
                    zoom_stats.tiles += written;
                    zoom_stats.dropped += dropped;
                    if let Some(status) = status {
                        status.add_tiles(written, dropped);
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
                if let Some(status) = status {
                    status.finish_zoom();
                }
                level = if z < max_z {
                    children_within(&descend, extent)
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

/// Load `source` within its budget, logging how it went.
async fn load_all(
    source: &SourceConfig,
    reader: &PostgisReader,
    budget: &mut Budget,
    status: Option<&BuildStatus>,
) -> Result<Store> {
    let started = Instant::now();
    let loaded = load(
        source,
        reader,
        Area::All(source.memory.bounds.map(|[w, s, e, n]| Bounds {
            min_lon: w,
            min_lat: s,
            max_lon: e,
            max_lat: n,
        })),
        Some(budget),
        status,
    )
    .await;
    publish_reserved();
    metrics()
        .memory_build_peak_bytes
        .with(&[&source.name])
        .set(budget.peak() as i64);
    if let Some(status) = status {
        status.set_peak(budget.peak());
    }
    let store = loaded?;
    metrics()
        .memory_build_rows
        .with(&[&source.name])
        .add(store.rows);
    if let Some(status) = status {
        status.set_rows(store.rows);
    }
    info!(
        "Source '{}': loaded {} rows into memory in {:.2}s (peak {:.1} MB of its {:.0} MB budget)",
        source.name,
        store.rows,
        started.elapsed().as_secs_f64(),
        mb(budget.peak()),
        mb(source.memory_limit_bytes()),
    );
    Ok(store)
}

/// `generation_backend = "memory"`: build every zoom of `source` into a new
/// MBTiles at its `mbtiles_path`.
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
    let mut budget = Budget::new(source.memory_limit_bytes());
    let store = match load_all(source, reader, &mut budget, None).await {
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
                         set bounds, or set fallback = \"native\" or \"tippecanoe\""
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

    let extent = walk_extent(source, &store);
    let path = source.mbtiles_path.clone();
    let config = source.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<CutStats> {
        let mbtiles = MbtilesStore::create(&path)?;
        mbtiles.write_default_metadata(
            &config.name,
            &format!("Generated by tilefeed for {}", config.name),
        )?;
        let Some(extent) = extent else {
            return Ok(CutStats::default());
        };
        crate::generator::write_bounds(&mbtiles, &extent)?;
        cut_walk(
            &config,
            &store,
            (config.min_zoom, config.max_zoom),
            &extent,
            None,
            FileSink(mbtiles),
        )
    })
    .await
    .context("the build's cutting task failed")?;
    drop(budget);
    drop(running);
    drop(slot);
    let m = metrics();
    m.memory_build_duration.with(&[name]).observe_since(started);
    match result {
        Ok(stats) => {
            m.memory_builds.with(&[name, "success"]).inc();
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

/// Pre-build zooms `min_zoom..=prebuild_max_zoom` of an on-demand source
/// into the store it serves from, reporting into `status`. Waits for a
/// build slot first; stops as soon as `status` is cancelled.
pub(crate) async fn prebuild(
    source: &SourceConfig,
    reader: &PostgisReader,
    store: Arc<tokio::sync::Mutex<MbtilesStore>>,
    status: Arc<BuildStatus>,
) -> Result<()> {
    let name = source.name.as_str();
    let result = prebuild_inner(source, reader, store, &status).await;
    let m = metrics();
    match &result {
        Ok(()) => {
            status.set_phase(Phase::Done);
            m.memory_builds.with(&[name, "success"]).inc();
            info!(
                "Pre-build of source '{}' complete: {} tiles at zoom {}-{}",
                name,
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
            let result = if is_over_budget(e) {
                "over_budget"
            } else {
                "failure"
            };
            m.memory_builds.with(&[name, result]).inc();
            warn!("Pre-build of source '{}' failed: {:#}", name, e);
        }
    }
    result
}

async fn prebuild_inner(
    source: &SourceConfig,
    reader: &PostgisReader,
    store: Arc<tokio::sync::Mutex<MbtilesStore>>,
    status: &Arc<BuildStatus>,
) -> Result<()> {
    let name = source.name.as_str();
    let zooms = (status.min_zoom, status.max_zoom);
    let slot = tokio::select! {
        slot = scheduler().acquire() => slot,
        _ = wait_cancelled(status) => return Err(Cancelled.into()),
    };
    status.check_cancelled()?;
    let started = Instant::now();
    let running = Running::new();
    status.set_phase(Phase::Loading);
    info!(
        "Pre-building source '{}' in memory (zoom {}-{}); deeper zooms render on demand",
        name, zooms.0, zooms.1
    );
    let mut budget = Budget::new(source.memory_limit_bytes());
    let loaded = load_all(source, reader, &mut budget, Some(status)).await;
    let result = match loaded {
        Ok(data) => {
            status.set_phase(Phase::Cutting);
            let extent = walk_extent(source, &data);
            let config = source.clone();
            let sink = LiveSink {
                store,
                status: status.clone(),
            };
            let status = status.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                if let Some(extent) = extent {
                    cut_walk(&config, &data, zooms, &extent, Some(&status), sink)?;
                }
                Ok(())
            })
            .await
            .context("the build's cutting task failed")?
        }
        Err(e) if is_over_budget(&e) && source.memory_fallback() == MemoryFallback::Native => {
            drop(budget);
            drop(running);
            drop(slot);
            warn!("Source '{name}': {e:#}; pre-building it tile by tile from PostGIS instead");
            status.set_mode(Mode::PerTile);
            status.set_phase(Phase::Cutting);
            let result = per_tile_walk(source, reader, &store, status).await;
            metrics()
                .memory_build_duration
                .with(&[name])
                .observe_since(started);
            return result;
        }
        Err(e) => Err(e),
    };
    drop(budget);
    drop(running);
    drop(slot);
    metrics()
        .memory_build_duration
        .with(&[name])
        .observe_since(started);
    result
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

/// A pre-build that doesn't fit in memory: the same tiles, each loaded from
/// PostGIS on its own, the walk deciding where to descend as the native
/// backend does.
async fn per_tile_walk(
    source: &SourceConfig,
    reader: &PostgisReader,
    store: &Arc<tokio::sync::Mutex<MbtilesStore>>,
    status: &Arc<BuildStatus>,
) -> Result<()> {
    let name = source.name.as_str();
    let Some(extent) = crate::generator::data_extent(source, reader).await? else {
        return Ok(());
    };
    let extent = match source.memory.bounds {
        Some([w, s, e, n]) => Bounds {
            min_lon: extent.min_lon.max(w),
            min_lat: extent.min_lat.max(s),
            max_lon: extent.max_lon.min(e),
            max_lat: extent.max_lat.min(n),
        },
        None => extent,
    };
    if extent.min_lon > extent.max_lon || extent.min_lat > extent.max_lat {
        return Ok(());
    }
    let concurrency = reader.max_connections().max(1);
    let (min_z, max_z) = (status.min_zoom, status.max_zoom);
    let mut level = tiles_for_bounds(
        &expand_bounds(&extent, crate::generator::EXTENT_MARGIN_DEG),
        min_z,
        min_z,
    );
    for z in min_z..=max_z {
        if level.is_empty() {
            status.finish_zoom();
            continue;
        }
        status.start_zoom(z);
        let active = source.tile_layers_at_zoom(z);
        let pending: Vec<&LayerConfig> = source
            .layers
            .iter()
            .filter(|l| source.layer_zoom_range(l).0 > z)
            .collect();
        let (active, pending) = (&active, &pending);
        let mut results = stream::iter(level.into_iter().map(|tile| async move {
            let (data, rows, dropped) = render(source, reader, tile).await?;
            let descend = rows
                || crate::generator::has_unthinned_features(reader, active, &tile).await?
                || crate::generator::any_layer_has_features(reader, pending, &tile).await?;
            Ok::<_, anyhow::Error>((tile, data, descend, dropped))
        }))
        .buffer_unordered(concurrency);
        let mut descend = Vec::new();
        let mut batch: Batch = Vec::new();
        let mut tiles = 0;
        while let Some(result) = results.next().await {
            status.check_cancelled()?;
            let (tile, data, deeper, dropped) = result?;
            if deeper {
                descend.push(tile);
            }
            if let Some(data) = data {
                batch.push((tile, data));
            }
            status.add_tiles(0, dropped as u64);
            if batch.len() >= BATCH_TILES {
                tiles += write_live(store, status, std::mem::take(&mut batch)).await?;
            }
        }
        drop(results);
        tiles += write_live(store, status, batch).await?;
        metrics().memory_build_tiles.with(&[name]).add(tiles);
        info!(
            "Zoom {}: rendered {} tiles tile by tile for source '{}'",
            z, tiles, name
        );
        status.finish_zoom();
        level = if z < max_z {
            children_within(&descend, &extent)
        } else {
            Vec::new()
        };
    }
    Ok(())
}

async fn write_live(
    store: &Arc<tokio::sync::Mutex<MbtilesStore>>,
    status: &Arc<BuildStatus>,
    batch: Batch,
) -> Result<u64> {
    if batch.is_empty() {
        return Ok(0);
    }
    let n = batch.len() as u64;
    let sink = LiveSink {
        store: store.clone(),
        status: status.clone(),
    };
    let guard = store.lock().await;
    sink.write_locked(&guard, &batch)?;
    status.add_tiles(n, 0);
    Ok(n)
}

/// One tile from PostGIS, drawn by the memory encoder: the tile, whether
/// any row came back, and how many features its size limits dropped.
async fn render(
    source: &SourceConfig,
    reader: &PostgisReader,
    tile: TileCoord,
) -> Result<(Option<Vec<u8>>, bool, usize)> {
    let store = load(source, reader, Area::Tile(tile), None, None).await?;
    if store.rows == 0 {
        return Ok((None, false, 0));
    }
    let plan = ZoomPlan::new(source, &store, tile.z);
    let cut = tokio::task::spawn_blocking(move || cut(&store, &plan, tile, Select::Hits))
        .await
        .context("the tile's cutting task failed")??;
    if cut.dropped > 0 {
        metrics()
            .memory_features_dropped
            .with(&[&source.name])
            .add(cut.dropped as u64);
    }
    Ok((cut.data, true, cut.dropped))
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
