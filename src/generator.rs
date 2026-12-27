use anyhow::{bail, Context, Result};
use futures_util::stream::{self, StreamExt};
use std::collections::{HashMap, HashSet};
use tracing::info;

use crate::config::{DerivedGeomType, GenerationBackend, LayerConfig, SourceConfig, TileLayer};
use crate::mbtiles::MbtilesStore;
use crate::mvt;
use crate::postgis::PostgisReader;
use crate::tiles::{children_within, expand_bounds, tiles_for_bounds, union_bounds, TileCoord};

/// Generate MBTiles for a single source using the configured backend
pub async fn generate_source(
    source: &SourceConfig,
    reader: &PostgisReader,
    tippecanoe_bin: Option<&str>,
    ogr2ogr_bin: Option<&str>,
) -> Result<()> {
    generate_source_with(
        source,
        reader,
        tippecanoe_bin,
        ogr2ogr_bin,
        crate::memory::Start::default(),
    )
    .await
}

/// [`generate_source`]; a `memory` or `auto` build starts as `start` says.
pub async fn generate_source_with(
    source: &SourceConfig,
    reader: &PostgisReader,
    tippecanoe_bin: Option<&str>,
    ogr2ogr_bin: Option<&str>,
    start: crate::memory::Start,
) -> Result<()> {
    // A regeneration is how a changed table is picked up: don't prefilter
    // its queries with an SRID looked up before the change.
    reader.forget_columns();
    match source.generation_backend {
        GenerationBackend::Tippecanoe => {
            generate_with_tippecanoe(source, reader, tippecanoe_bin).await
        }
        GenerationBackend::Gdal => generate_with_gdal(source, reader, ogr2ogr_bin).await,
        GenerationBackend::Native => generate_with_native(source, reader).await,
        GenerationBackend::OnDemand => prepare_on_demand(source, reader).await,
        GenerationBackend::Memory => {
            crate::memory::generate(source, reader, tippecanoe_bin, start).await
        }
        GenerationBackend::Auto => crate::memory::generate_auto(source, reader, start).await,
    }
}

/// "Generation" for an on-demand source: an empty MBTiles with its metadata,
/// `bounds` included. Tiles rendered by an earlier run are dropped with the old
/// file, since the data may have changed while nothing was listening.
async fn prepare_on_demand(source: &SourceConfig, reader: &PostgisReader) -> Result<()> {
    let store = MbtilesStore::create(&source.mbtiles_path)?;
    store.write_default_metadata(
        &source.name,
        &format!("Rendered on demand by tilefeed for {}", source.name),
    )?;
    if let Some(extent) = data_extent(source, reader).await? {
        write_bounds(&store, &extent)?;
    }
    info!(
        "Source '{}' renders tiles on demand (zoom {}-{}); prepared {}",
        source.name, source.min_zoom, source.max_zoom, source.mbtiles_path
    );
    Ok(())
}

/// Union of every layer's extent in EPSG:4326, or `None` when no layer has rows.
/// Derived geometries lie within their source geometry, except points from a
/// label_point_column, which get_layer_extent also covers.
pub(crate) async fn data_extent(
    source: &SourceConfig,
    reader: &PostgisReader,
) -> Result<Option<crate::postgis::Bounds>> {
    let mut extent: Option<crate::postgis::Bounds> = None;
    for layer in &source.layers {
        if let Some(b) = reader.get_layer_extent(layer).await? {
            extent = Some(match extent {
                Some(e) => union_bounds(&e, &b),
                None => b,
            });
        }
    }
    Ok(extent)
}

/// The MBTiles `bounds` metadata, as Tippecanoe writes it. TileJSON (and the
/// map preview) read it to know where the data is.
pub(crate) fn write_bounds(store: &MbtilesStore, extent: &crate::postgis::Bounds) -> Result<()> {
    store.set_metadata(
        "bounds",
        &format!(
            "{},{},{},{}",
            extent.min_lon, extent.min_lat, extent.max_lon, extent.max_lat
        ),
    )
}

/// Encode one tile from PostGIS: every layer (and derived layer) whose zoom
/// range covers it. `None` when the tile has no features.
///
/// Shared by incremental updates and on-demand rendering, so a tile looks the
/// same however it was produced.
pub async fn render_tile(
    source: &SourceConfig,
    reader: &PostgisReader,
    tile: &TileCoord,
) -> Result<Option<Vec<u8>>> {
    let started = std::time::Instant::now();
    let result = render_tile_with_encoder(source, reader, tile).await;
    crate::metrics::metrics()
        .tile_render_zoom_duration
        .with(&[&tile.z.to_string()])
        .observe_since(started);
    result
}

async fn render_tile_with_encoder(
    source: &SourceConfig,
    reader: &PostgisReader,
    tile: &TileCoord,
) -> Result<Option<Vec<u8>>> {
    if source.uses_memory_encoder() {
        return crate::memory::render_tile(source, reader, tile).await;
    }
    let tile_layers = source.tile_layers_at_zoom(tile.z);
    // A tile of a Tippecanoe or GDAL file (redrawn by an update) draws the
    // points in its buffer, as the generator drew them, or icons and labels
    // beside its edges are cut off.
    let buffer = source.generator_buffer().map_or(Vec::new(), |share| {
        crate::tiles::buffered_bounds(
            &tile.bounds(),
            tile.z,
            share,
            source.generator_buffer_wraps(),
        )
    });
    let features = fetch_tile_features(reader, tile, &tile_layers, &buffer).await?;
    if features.is_empty() {
        return Ok(None);
    }
    let layer_configs: HashMap<String, &LayerConfig> =
        source.layers.iter().map(|l| (l.name.clone(), l)).collect();
    mvt::encode_tile_layers(
        tile,
        &features,
        &layer_configs,
        &reduced_layers(&tile_layers),
    )
}

/// Names of the tile layers whose tiny lines and polygons are dropped
/// (and the rest simplified) at this zoom.
fn reduced_layers(tile_layers: &[TileLayer<'_>]) -> HashSet<String> {
    tile_layers
        .iter()
        .filter(|tl| tl.reduce)
        .map(|tl| tl.name.clone())
        .collect()
}

/// Whether any of the tile's thinned layers has a row in it before point
/// thinning. Thinning keeps a tile's first point, so a tile with points
/// comes back with some; asked only of a tile that came back empty, this
/// keeps a first point chosen wrong from costing the tile's whole subtree
/// (one point at one zoom instead).
pub(crate) async fn has_unthinned_features(
    reader: &PostgisReader,
    tile_layers: &[TileLayer<'_>],
    tile: &TileCoord,
) -> Result<bool> {
    let thinned: Vec<&LayerConfig> = tile_layers
        .iter()
        .filter(|tl| tl.derived.is_none() && tl.point_keep.is_some())
        .map(|tl| tl.layer)
        .collect();
    any_layer_has_features(reader, &thinned, tile).await
}

/// Record a source's full generation (at startup or after a watched file
/// changed) in the generation metrics.
pub fn record_generation(source: &str, started: std::time::Instant, result: &Result<()>) {
    let m = crate::metrics::metrics();
    m.generate_duration.with(&[source]).observe_since(started);
    m.generate_total
        .with(&[source, crate::metrics::result_label(result)])
        .inc();
}

/// Check if a required external binary is available on PATH or at the given path
pub fn check_binary(name: &str, custom_path: Option<&str>) -> Result<()> {
    let bin = custom_path.unwrap_or(name);
    match std::process::Command::new(bin)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Ok(()), // some tools return non-zero for --version but still exist
        Err(_) => bail!("'{}' not found. Is {} installed and in PATH?", bin, name),
    }
}

/// Validate that all required external tools are available for the configured backends
pub fn check_required_tools(
    sources: &[SourceConfig],
    tippecanoe_bin: Option<&str>,
    ogr2ogr_bin: Option<&str>,
) -> Result<()> {
    // A memory build that falls back to Tippecanoe needs it too.
    let needs_tippecanoe = sources.iter().any(|s| {
        matches!(s.generation_backend, GenerationBackend::Tippecanoe)
            || (matches!(s.generation_backend, GenerationBackend::Memory)
                && s.memory_fallback() == crate::config::MemoryFallback::Tippecanoe)
    });
    let needs_gdal = sources
        .iter()
        .any(|s| matches!(s.generation_backend, GenerationBackend::Gdal));

    if needs_tippecanoe {
        check_binary("tippecanoe", tippecanoe_bin)?;
    }
    if needs_gdal {
        check_binary("ogr2ogr", ogr2ogr_bin)?;
    }
    Ok(())
}

/// One layer (original or derived) exported to a GeoJSON temp file.
struct ExportedLayer {
    name: String,
    path: String,
    /// The layer's zoom range when narrower than the source's. Derived layers
    /// inherit their parent's.
    zoom_override: Option<(u8, u8)>,
}

/// Export all layers (including derived) to GeoJSON temp files.
///
/// With `stamp_tippecanoe_zoom`, features of a layer with its own zoom range carry
/// Tippecanoe's per-feature `"tippecanoe": {"minzoom", "maxzoom"}` object.
async fn export_all_layers(
    source: &SourceConfig,
    reader: &PostgisReader,
    temp_dir: &std::path::Path,
    stamp_tippecanoe_zoom: bool,
) -> Result<Vec<ExportedLayer>> {
    let mut geojson_files: Vec<ExportedLayer> = Vec::new();

    for layer in &source.layers {
        let zoom_override = source.layer_zoom_override(layer);
        // Only the bounds the layer sets are stamped: a layer with just
        // min_zoom keeps following the tileset upward (e.g. with
        // --extend-zooms-if-still-dropping).
        let stamp = zoom_override
            .filter(|_| stamp_tippecanoe_zoom)
            .map(|_| (layer.min_zoom, layer.max_zoom));
        // Original layer
        let geojson_path = temp_dir
            .join(format!("{}.geojson", layer.name))
            .to_string_lossy()
            .to_string();

        reader
            .export_layer_geojson(layer, &geojson_path, stamp)
            .await?;
        geojson_files.push(ExportedLayer {
            name: layer.name.clone(),
            path: geojson_path,
            zoom_override,
        });

        // Derived label point layers (one, or several with `label_points`)
        for (label_name, method) in layer.label_point_layers() {
            let label_path = temp_dir
                .join(format!("{}.geojson", label_name))
                .to_string_lossy()
                .to_string();

            reader
                .export_derived_layer_geojson(
                    layer,
                    DerivedGeomType::LabelPoint(method),
                    &label_path,
                    stamp,
                )
                .await?;
            geojson_files.push(ExportedLayer {
                name: label_name,
                path: label_path,
                zoom_override,
            });
        }

        // Derived boundary lines layer
        if layer.generate_boundary_lines {
            let boundary_name = format!("{}_boundary", layer.name);
            let boundary_path = temp_dir
                .join(format!("{}.geojson", boundary_name))
                .to_string_lossy()
                .to_string();

            reader
                .export_derived_layer_geojson(
                    layer,
                    DerivedGeomType::BoundaryLine,
                    &boundary_path,
                    stamp,
                )
                .await?;
            geojson_files.push(ExportedLayer {
                name: boundary_name,
                path: boundary_path,
                zoom_override,
            });
        }
    }

    Ok(geojson_files)
}

/// Clean up temp files
/// A directory of its own for one generation's GeoJSON exports, removed
/// with everything in it when dropped: after the generation, and also when
/// it fails or is cancelled. Two generations of one source running at once
/// (a watched file's and a catch-up's) never share one.
struct ExportDir(std::path::PathBuf);

impl ExportDir {
    async fn create(source: &str) -> Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        remove_stale_exports(source);
        let dir = std::env::temp_dir().join(format!(
            "tilefeed-export-{source}-{}-{}-{}",
            std::process::id(),
            run_token(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        tokio::fs::create_dir_all(&dir).await?;
        Ok(Self(dir))
    }
}

impl Drop for ExportDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// This process's run, fixed once: when it started, in nanoseconds since
/// the epoch. Export directories carry it beside the pid, since a pid alone
/// doesn't tell runs apart: in a container tilefeed is PID 1 every time,
/// and a restarted container keeps its `/tmp`.
fn run_token() -> u64 {
    static RUN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *RUN.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64)
    })
}

/// Remove the export directories of `source` (`{pid}-{run}-{n}`) that a
/// process no longer running left (killed, out of memory: `Drop` never
/// ran): one whose pid isn't running, or is this process's but whose run
/// isn't (an earlier run under the same pid, as PID 1 in a restarted
/// container). This run's own, and those of any other process still
/// running (another tilefeed on the same machine), are left alone. Called
/// before each export and at startup.
pub(crate) fn remove_stale_exports(source: &str) {
    let prefix = format!("tilefeed-export-{source}-");
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(rest) = file_name.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
            continue;
        };
        // `{pid}-{run}-{n}`, three numbers only: a longer source name that
        // starts with this one (`a` and `a-b`, `a-1`) has more parts.
        let parts: Vec<&str> = rest.split('-').collect();
        let [pid, run, n] = parts[..] else {
            continue;
        };
        let (Ok(pid), Ok(run), Ok(_)) = (pid.parse::<u32>(), run.parse::<u64>(), n.parse::<u64>())
        else {
            continue;
        };
        let stale = if pid == std::process::id() {
            run != run_token()
        } else {
            !process_running(pid)
        };
        if !stale {
            continue;
        }
        if std::fs::remove_dir_all(entry.path()).is_ok() {
            info!(
                "Removed {}, GeoJSON exports left by a tilefeed process that is gone",
                entry.path().display()
            );
        }
    }
}

/// Whether a process `pid` exists (when unsure, yes).
fn process_running(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return true;
        };
        if pid <= 0 {
            return true;
        }
        // Signal 0 only checks: EPERM means it exists under another user.
        // SAFETY: kill(2) with signal 0 sends nothing.
        let r = unsafe { libc::kill(pid, 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

// ---------------------------------------------------------------------------
// Tippecanoe backend
// ---------------------------------------------------------------------------

pub(crate) async fn generate_with_tippecanoe(
    source: &SourceConfig,
    reader: &PostgisReader,
    tippecanoe_bin: Option<&str>,
) -> Result<()> {
    let temp_dir = ExportDir::create(&source.name).await?;
    let geojson_files = export_all_layers(source, reader, &temp_dir.0, true).await?;

    let bin = tippecanoe_bin.unwrap_or("tippecanoe");
    let mut cmd = tokio::process::Command::new(bin);
    // A generation dropped before it finishes (shutdown, a catch-up given
    // up) must not leave Tippecanoe writing its output.
    cmd.kill_on_drop(true);
    cmd.arg("-o").arg(&source.mbtiles_path);
    cmd.arg("--force");
    cmd.arg("--minimum-zoom").arg(source.min_zoom.to_string());
    cmd.arg("--maximum-zoom").arg(source.max_zoom.to_string());

    let tc = &source.tippecanoe;

    if tc.no_tile_size_limit.unwrap_or(true) {
        cmd.arg("--no-tile-size-limit");
    }
    if tc.drop_densest_as_needed == Some(true) {
        cmd.arg("--drop-densest-as-needed");
    }
    if tc.drop_fraction_as_needed == Some(true) {
        cmd.arg("--drop-fraction-as-needed");
    }
    if tc.drop_smallest_as_needed == Some(true) {
        cmd.arg("--drop-smallest-as-needed");
    }
    if tc.coalesce_densest_as_needed == Some(true) {
        cmd.arg("--coalesce-densest-as-needed");
    }
    if tc.extend_zooms_if_still_dropping == Some(true) {
        cmd.arg("--extend-zooms-if-still-dropping");
    }
    if let Some(rate) = tc.drop_rate {
        cmd.arg("--drop-rate").arg(rate.to_string());
    }
    if let Some(bz) = tc.base_zoom {
        cmd.arg("--base-zoom").arg(bz.to_string());
    }
    if let Some(s) = tc.simplification {
        cmd.arg("--simplification").arg(s.to_string());
    }
    if tc.detect_shared_borders == Some(true) {
        cmd.arg("--detect-shared-borders");
    }
    if tc.no_tiny_polygon_reduction == Some(true) {
        cmd.arg("--no-tiny-polygon-reduction");
    }
    if tc.no_feature_limit == Some(true) {
        cmd.arg("--no-feature-limit");
    }
    if tc.no_tile_compression == Some(true) {
        cmd.arg("--no-tile-compression");
    }
    if let Some(b) = tc.buffer {
        cmd.arg("--buffer").arg(b.to_string());
    }
    if let Some(d) = tc.full_detail {
        cmd.arg("--full-detail").arg(d.to_string());
    }
    if let Some(d) = tc.low_detail {
        cmd.arg("--low-detail").arg(d.to_string());
    }
    if let Some(d) = tc.minimum_detail {
        cmd.arg("--minimum-detail").arg(d.to_string());
    }
    if let Some(extra) = &tc.extra_args {
        for arg in extra {
            cmd.arg(arg);
        }
    }

    for layer in &geojson_files {
        cmd.arg("--named-layer")
            .arg(format!("{}:{}", layer.name, layer.path));
    }

    info!("Running Tippecanoe for source '{}': {:?}", source.name, cmd);

    let output = cmd.output().await.context(format!(
        "Failed to run '{}'. Is it installed and in PATH?",
        bin
    ))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Tippecanoe failed for source '{}': {}", source.name, stderr);
    }

    info!(
        "MBTiles generated for source '{}' at {}",
        source.name, source.mbtiles_path
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// GDAL (ogr2ogr) backend
// ---------------------------------------------------------------------------

async fn generate_with_gdal(
    source: &SourceConfig,
    reader: &PostgisReader,
    ogr2ogr_bin: Option<&str>,
) -> Result<()> {
    let temp_dir = ExportDir::create(&source.name).await?;
    let geojson_files = export_all_layers(source, reader, &temp_dir.0, false).await?;

    // GDAL's ogr2ogr can write MBTiles directly from GeoJSON inputs
    // We merge all layers into a single MBTiles using ogr2ogr
    let mbtiles_path = &source.mbtiles_path;

    // Remove existing file so ogr2ogr creates fresh
    let _ = tokio::fs::remove_file(mbtiles_path).await;

    for (i, exported) in geojson_files.iter().enumerate() {
        let layer_name = &exported.name;
        let bin = ogr2ogr_bin.unwrap_or("ogr2ogr");
        let mut cmd = tokio::process::Command::new(bin);
        cmd.kill_on_drop(true);

        if i == 0 {
            // First layer: create the MBTiles
            cmd.arg("-f").arg("MBTiles");
        } else {
            // Subsequent layers: append
            cmd.arg("-f").arg("MBTiles").arg("-update").arg("-append");
        }

        cmd.arg(mbtiles_path);
        cmd.arg(&exported.path);

        // Layer naming
        cmd.arg("-nln").arg(layer_name);

        // Zoom range
        cmd.arg("-dsco").arg(format!("MINZOOM={}", source.min_zoom));
        cmd.arg("-dsco").arg(format!("MAXZOOM={}", source.max_zoom));

        // Per-layer zoom range, narrower than the dataset's
        cmd.args(gdal_layer_zoom_args(exported.zoom_override));

        // MVT format
        cmd.arg("-dsco").arg("TYPE=overlay");

        info!(
            "Running ogr2ogr for layer '{}' in source '{}': {:?}",
            layer_name, source.name, cmd
        );

        let output = cmd.output().await.context(format!(
            "Failed to run '{}'. Is GDAL installed and in PATH?",
            bin
        ))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "ogr2ogr failed for layer '{}' in source '{}': {}",
                layer_name,
                source.name,
                stderr
            );
        }
    }

    info!(
        "MBTiles generated via GDAL for source '{}' at {}",
        source.name, source.mbtiles_path
    );

    Ok(())
}

/// `-lco MINZOOM=… -lco MAXZOOM=…` for a layer with its own zoom range. These are
/// the MBTiles/MVT drivers' layer creation options; without them the layer spans
/// the dataset's `MINZOOM`/`MAXZOOM`.
fn gdal_layer_zoom_args(zoom_override: Option<(u8, u8)>) -> Vec<String> {
    match zoom_override {
        Some((min, max)) => vec![
            "-lco".to_string(),
            format!("MINZOOM={}", min),
            "-lco".to_string(),
            format!("MAXZOOM={}", max),
        ],
        None => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Native Rust backend (no external dependencies)
// ---------------------------------------------------------------------------

pub(crate) async fn generate_with_native(
    source: &SourceConfig,
    reader: &PostgisReader,
) -> Result<()> {
    info!(
        "Generating MBTiles natively for source '{}' (zoom {}-{})",
        source.name, source.min_zoom, source.max_zoom
    );

    let store = MbtilesStore::create(&source.mbtiles_path)?;
    store.write_default_metadata(
        &source.name,
        &format!("Generated by tilefeed for {}", source.name),
    )?;

    // Build layer configs map for encode_tile_with_config
    let layer_configs: HashMap<String, &crate::config::LayerConfig> =
        source.layers.iter().map(|l| (l.name.clone(), l)).collect();

    // Only tiles intersecting the data extent can hold features.
    let Some(extent) = data_extent(source, reader).await? else {
        info!(
            "Native generation complete for source '{}': no features, 0 tiles at {}",
            source.name, source.mbtiles_path
        );
        return Ok(());
    };
    write_bounds(&store, &extent)?;
    // A small margin so features touching the extent edge still reach the
    // neighbouring tile whose border they touch, as a full scan would.
    let extent = expand_bounds(&extent, EXTENT_MARGIN_DEG);
    info!(
        "Data extent for source '{}': [{:.6}, {:.6}, {:.6}, {:.6}]",
        source.name, extent.min_lon, extent.min_lat, extent.max_lon, extent.max_lat
    );

    let concurrency = reader.max_connections().max(1);
    let mut total_tiles = 0u64;

    // Walk the quadtree top-down: every tile in the extent at min_zoom, then
    // only children of tiles that had data. A child's envelope lies inside its
    // parent's, so an empty parent implies empty children, for every layer.
    // A layer that starts deeper than the current zoom is not encoded yet, but
    // a cheap existence check for it still decides where to descend, so the
    // walk never has to fall back to scanning a whole extent.
    let mut level = tiles_for_bounds(&extent, source.min_zoom, source.min_zoom);
    for z in source.min_zoom..=source.max_zoom {
        if level.is_empty() {
            break;
        }
        let candidates = level.len();
        let layer_configs = &layer_configs;
        // Both depend only on z: computed once per zoom, not per tile.
        let active = source.tile_layers_at_zoom(z);
        let pending: Vec<&LayerConfig> = source
            .layers
            .iter()
            .filter(|l| source.layer_zoom_range(l).0 > z)
            .collect();
        let (active, pending) = (&active, &pending);
        let reduced = reduced_layers(active);
        let reduced = &reduced;
        let mut results = stream::iter(level.into_iter().map(|tile| async move {
            let features = fetch_tile_features(reader, &tile, active, &[]).await?;
            let encoded = if features.is_empty() {
                None
            } else {
                mvt::encode_tile_layers(&tile, &features, layer_configs, reduced)?
            };
            // Descend wherever there is data, whether or not any of it is
            // drawn in this tile: rows came back (even if every one was
            // reduced away), thinned points exist, or a deeper layer starts.
            let expand = !features.is_empty()
                || has_unthinned_features(reader, active, &tile).await?
                || any_layer_has_features(reader, pending, &tile).await?;
            Ok::<_, anyhow::Error>((tile, encoded, expand))
        }))
        .buffer_unordered(concurrency);

        let mut zoom_tiles = 0u64;
        let mut expand = Vec::new();
        while let Some(result) = results.next().await {
            let (tile, encoded, descend) = result?;
            if let Some(tile_data) = encoded {
                store.put_tile(tile.z, tile.x, tile.y, &tile_data)?;
                zoom_tiles += 1;
            }
            if descend {
                expand.push(tile);
            }
        }
        drop(results);

        info!(
            "Zoom {}: generated {} tiles ({} candidates) for source '{}'",
            z, zoom_tiles, candidates, source.name
        );
        total_tiles += zoom_tiles;

        level = if z < source.max_zoom {
            children_within(&expand, &extent)
        } else {
            Vec::new()
        };
    }

    info!(
        "Native generation complete for source '{}': {} tiles at {}",
        source.name, total_tiles, source.mbtiles_path
    );

    Ok(())
}

/// Margin (degrees, ~10 cm) added around the data extent before tiling.
pub const EXTENT_MARGIN_DEG: f64 = 1e-6;

/// Query the given tile layers (those active at the tile's zoom) for one tile.
async fn fetch_tile_features(
    reader: &PostgisReader,
    tile: &TileCoord,
    tile_layers: &[TileLayer<'_>],
    buffer: &[crate::postgis::Bounds],
) -> Result<HashMap<String, Vec<crate::postgis::FeatureData>>> {
    let bounds = tile.bounds();
    let mut features_by_layer: HashMap<String, Vec<crate::postgis::FeatureData>> = HashMap::new();

    for tl in tile_layers {
        let features = match tl.derived {
            None => {
                reader
                    .get_features_in_buffered_bounds(tl.layer, &bounds, tl.point_keep, buffer)
                    .await?
            }
            Some(derived) => {
                reader
                    .get_derived_features_in_buffered_bounds(
                        tl.layer,
                        derived,
                        &bounds,
                        tl.point_keep,
                        buffer,
                    )
                    .await?
            }
        };
        if !features.is_empty() {
            features_by_layer.insert(tl.name.clone(), features);
        }
    }

    Ok(features_by_layer)
}

/// Whether any of `layers` has a feature (or label point) in the tile. Used for
/// layers that start deeper, to decide which tiles the walk descends into.
pub(crate) async fn any_layer_has_features(
    reader: &PostgisReader,
    layers: &[&LayerConfig],
    tile: &TileCoord,
) -> Result<bool> {
    let bounds = tile.bounds();
    for layer in layers {
        if reader.layer_has_features_in_bounds(layer, &bounds).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Export directories a killed process left go before the next export
    /// (and at startup); a live process's, this one's, and another
    /// source's stay.
    #[cfg(unix)]
    #[test]
    fn exports_left_by_a_dead_process_are_removed() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let tmp = std::env::temp_dir();
        let dir = |name: String| {
            let d = tmp.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("parks.geojson"), b"{}").unwrap();
            d
        };
        let me = std::process::id();
        let run = run_token();
        let gone = dir(format!("tilefeed-export-gen_stale-{dead}-{run}-0"));
        let mine = dir(format!("tilefeed-export-gen_stale-{me}-{run}-7"));
        // This pid, an earlier run (PID 1 in a restarted container).
        let earlier = dir(format!("tilefeed-export-gen_stale-{me}-{}-7", run - 1));
        // pid 1 always runs (and belongs to another user)
        let live = dir("tilefeed-export-gen_stale-1-5-0".to_string());
        let other = dir(format!("tilefeed-export-gen_stale-b-{dead}-{run}-0"));
        let numbered = dir(format!("tilefeed-export-gen_stale-2-{dead}-{run}-0"));
        remove_stale_exports("gen_stale");
        assert!(!gone.exists(), "a dead process's exports stay");
        assert!(
            !earlier.exists(),
            "an earlier run under this pid kept its exports"
        );
        assert!(mine.exists(), "this run's exports removed");
        assert!(live.exists(), "a running process's exports removed");
        assert!(
            other.exists() && numbered.exists(),
            "another source's removed"
        );
        for d in [mine, live, other, numbered] {
            let _ = std::fs::remove_dir_all(d);
        }
    }
    /// An export directory carries this process's pid and run, so a later
    /// run under the same pid takes it for an earlier one's.
    #[tokio::test]
    async fn an_export_dir_names_this_run() {
        let dir = ExportDir::create("gen_run").await.unwrap();
        let name = dir.0.file_name().unwrap().to_str().unwrap().to_string();
        let rest = name.strip_prefix("tilefeed-export-gen_run-").unwrap();
        let parts: Vec<&str> = rest.split('-').collect();
        assert_eq!(parts.len(), 3, "{name}");
        assert_eq!(parts[0], std::process::id().to_string(), "{name}");
        assert_eq!(parts[1], run_token().to_string(), "{name}");
        remove_stale_exports("gen_run");
        assert!(dir.0.exists(), "this run's own export removed");
    }

    use crate::config::*;

    fn sample_source(backend: GenerationBackend) -> SourceConfig {
        SourceConfig {
            name: "test".to_string(),
            mbtiles_path: "/tmp/test.mbtiles".to_string(),
            min_zoom: 0,
            max_zoom: 4,
            generation_backend: backend,
            watch_files: vec![],
            layers: vec![],
            tippecanoe: TippecanoeConfig::default(),
            database: None,
            channel: None,
            max_concurrent_renders: None,
            memory: Default::default(),
            build_dir: None,
        }
    }

    #[test]
    fn test_gdal_layer_zoom_args_none_without_override() {
        assert!(gdal_layer_zoom_args(None).is_empty());
    }

    #[test]
    fn test_gdal_layer_zoom_args_with_override() {
        assert_eq!(
            gdal_layer_zoom_args(Some((10, 14))),
            vec!["-lco", "MINZOOM=10", "-lco", "MAXZOOM=14"]
        );
    }

    #[test]
    fn test_check_binary_found() {
        assert!(check_binary("echo", None).is_ok());
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn test_check_binary_custom_path() {
        assert!(check_binary("echo", Some("/bin/echo")).is_ok());
    }

    #[test]
    fn test_check_binary_not_found() {
        let result = check_binary("nonexistent_tool_xyz_12345", None);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("nonexistent_tool_xyz_12345"));
    }

    #[test]
    fn test_check_required_tools_native_needs_nothing() {
        let sources = vec![sample_source(GenerationBackend::Native)];
        assert!(check_required_tools(&sources, None, None).is_ok());
    }

    #[test]
    fn test_check_required_tools_tippecanoe_missing() {
        let sources = vec![sample_source(GenerationBackend::Tippecanoe)];
        let result = check_required_tools(&sources, Some("nonexistent_xyz_12345"), None);
        assert!(result.is_err());
    }

    #[test]
    fn test_check_required_tools_gdal_missing() {
        let sources = vec![sample_source(GenerationBackend::Gdal)];
        let result = check_required_tools(&sources, None, Some("nonexistent_xyz_12345"));
        assert!(result.is_err());
    }

    #[test]
    fn test_check_required_tools_memory_needs_tippecanoe_only_to_fall_back_to_it() {
        let mut source = sample_source(GenerationBackend::Memory);
        assert!(
            check_required_tools(&[source.clone()], Some("nonexistent_xyz_12345"), None).is_ok()
        );
        source.memory.fallback = Some(crate::config::MemoryFallback::Tippecanoe);
        assert!(check_required_tools(&[source], Some("nonexistent_xyz_12345"), None).is_err());
    }

    #[test]
    fn test_check_required_tools_skips_unneeded() {
        // Native backend should not check for tippecanoe or ogr2ogr
        let sources = vec![sample_source(GenerationBackend::Native)];
        assert!(
            check_required_tools(&sources, Some("nonexistent_xyz"), Some("nonexistent_xyz"))
                .is_ok()
        );
    }
}
