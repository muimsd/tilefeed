use anyhow::{Context, Result};
use futures_util::StreamExt;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant};
use tokio_postgres::AsyncMessage;
use tracing::{error, info, warn};

use crate::cache::TileCache;
use crate::config::AppConfig;
use crate::events::EventSender;
use crate::mbtiles::MbtilesStore;
use crate::metrics::metrics;
use crate::postgis::{Bounds, PostgisReader};
use crate::registry::{LiveSource, Registry};
use crate::storage::StoragePublisher;
use crate::tiles::{tile_ranges_for_bounds, tiles_for_bounds, TileCoord, TileRange};

#[derive(Debug, Clone)]
struct UpdateEvent {
    layer_name: String,
    feature_id: i64,
    old_bounds: Option<Bounds>,
}

/// Where an applied update is reported: publishing, webhooks/SSE, tile cache.
#[derive(Clone, Default)]
pub struct UpdateOutputs {
    pub publisher: Option<Arc<StoragePublisher>>,
    pub event_tx: Option<EventSender>,
    pub cache: Option<Arc<TileCache>>,
}

/// Start the LISTEN/NOTIFY listener for incremental tile updates with auto-reconnect.
///
/// One connection (to `[updates] listen_database`, else `[database]`)
/// LISTENs on the channels of every source in `registry`, following it as
/// sources come and go. Each notification goes to the sources on its channel
/// that have its layer, and each source applies its updates in a task of its
/// own, so a source whose database is slow delays only its own updates.
pub async fn start_listener(
    config: Arc<AppConfig>,
    registry: Arc<Registry>,
    outputs: UpdateOutputs,
) -> Result<()> {
    let listen_db = match &config.updates.listen_database {
        Some(db) => db
            .resolve(&config.database)
            .context("[updates] listen_database")?,
        None => config.database.clone(),
    };
    // Config sources on `[database]` update through this pool; the others
    // through their own.
    let workers = Workers::new(
        config.clone(),
        PostgisReader::lazy(&config.database)?,
        outputs,
    );
    let mut retry_count: u32 = 0;
    let max_retry_delay_secs: u64 = 60;

    loop {
        // The listener only stops when the connection is gone. A real shutdown
        // aborts this task instead, so neither outcome here means "we are done":
        // returning would end the process, taking the HTTP tile server with it.
        let reason = match run_listener(&listen_db, &registry, &workers).await {
            Ok(()) => "listener stopped without an error".to_string(),
            Err(e) => format!("{:#}", e),
        };
        registry.listener.set_connected(false);

        retry_count += 1;
        metrics().listener_reconnects.get().inc();
        let delay_secs = (2u64.pow(retry_count.min(6))).min(max_retry_delay_secs);
        error!(
            "Listener connection lost: {}. Reconnecting in {}s (attempt {})...",
            reason, delay_secs, retry_count
        );
        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
    }
}

/// Collect a debounced batch of notifications.
///
/// Returns `Err` when the channel closes: the source's worker is no longer
/// wanted (its source was removed).
async fn next_batch<T>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<T>,
    debounce_ms: u64,
) -> Result<Vec<T>> {
    let first = rx.recv().await.context("notification channel closed")?;
    let mut batch = vec![first];

    let deadline = Instant::now() + Duration::from_millis(debounce_ms);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(n)) => batch.push(n),
            // Timed out, or the channel closed mid-window: hand back what we have
            // and let the next call surface the closure.
            _ => break,
        }
    }

    Ok(batch)
}

async fn run_listener(
    listen_db: &crate::config::DatabaseConfig,
    registry: &Arc<Registry>,
    workers: &Workers,
) -> Result<()> {
    let tls = crate::pgtls::make_tls_connector(listen_db)?;
    let (client, mut connection) = listen_db.pg_config().connect(tls).await.with_context(|| {
        format!(
            "Failed to connect for LISTEN/NOTIFY (sslmode={})",
            listen_db.sslmode.as_str()
        )
    })?;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<tokio_postgres::Notification>();

    let pump = tokio::spawn(async move {
        let mut stream = futures_util::stream::poll_fn(move |cx| connection.poll_message(cx));

        while let Some(msg) = stream.next().await {
            match msg {
                Ok(AsyncMessage::Notification(n)) => {
                    if tx.send(n).is_err() {
                        break;
                    }
                }
                Ok(AsyncMessage::Notice(notice)) => {
                    info!("PostgreSQL notice: {}", notice.message());
                }
                Ok(_) => {}
                Err(e) => {
                    error!("PostgreSQL connection error: {}", e);
                    break;
                }
            }
        }
    });
    // Dropping the client alone leaves the pump running while a query is
    // still in flight; it must stop with this connection.
    let _pump = AbortOnDrop(pump);

    let mut changes = registry.subscribe();
    let mut listening = BTreeSet::new();
    sync_channels(&client, registry, &mut listening).await?;
    registry.listener.set_connected(true);

    loop {
        tokio::select! {
            notification = rx.recv() => {
                let notification = notification.context("PostgreSQL notification channel closed")?;
                workers.dispatch(registry, &notification);
            }
            changed = changes.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                sync_channels(&client, registry, &mut listening).await?;
                workers.prune(registry);
            }
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// LISTEN on every source's channel, and UNLISTEN those no source uses any
/// more. `listening` is what this connection listens on.
async fn sync_channels(
    client: &tokio_postgres::Client,
    registry: &Registry,
    listening: &mut BTreeSet<String>,
) -> Result<()> {
    let wanted = registry.channels();
    // Channel names are validated as plain lowercase identifiers, so quoting
    // is enough.
    for channel in wanted.difference(listening) {
        client
            .execute(&format!("LISTEN \"{channel}\""), &[])
            .await
            .with_context(|| format!("Failed to LISTEN on {channel}"))?;
        info!("Listening for {} notifications on PostgreSQL", channel);
    }
    for channel in listening.difference(&wanted) {
        client
            .execute(&format!("UNLISTEN \"{channel}\""), &[])
            .await
            .with_context(|| format!("Failed to UNLISTEN {channel}"))?;
        info!(
            "No source uses channel {} any more; stopped listening",
            channel
        );
    }
    *listening = wanted;
    registry.listener.set_channels(listening);
    Ok(())
}

/// Applies each source's updates in a task of its own, debounced per source.
struct Workers {
    shared: Arc<WorkerShared>,
    queues: std::sync::Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<UpdateEvent>>>,
}

struct WorkerShared {
    config: Arc<AppConfig>,
    /// For config sources on `[database]`.
    default_reader: PostgisReader,
    outputs: UpdateOutputs,
}

impl Workers {
    fn new(config: Arc<AppConfig>, default_reader: PostgisReader, outputs: UpdateOutputs) -> Self {
        Self {
            shared: Arc::new(WorkerShared {
                config,
                default_reader,
                outputs,
            }),
            queues: Default::default(),
        }
    }

    /// Route a notification to the sources on its channel that have its layer.
    fn dispatch(&self, registry: &Arc<Registry>, notification: &tokio_postgres::Notification) {
        let payload = notification.payload();
        let event = match parse_notification(payload) {
            Ok(event) => event,
            Err(e) => {
                metrics().notifications.with(&["invalid_payload"]).inc();
                warn!("Invalid notification payload '{}': {}", payload, e);
                return;
            }
        };
        let sources = registry.route(notification.channel(), &event.layer_name);
        if sources.is_empty() {
            metrics().notifications.with(&["unknown_layer"]).inc();
            warn!(
                "Unknown layer '{}' on channel {}, not in any source",
                event.layer_name,
                notification.channel()
            );
            return;
        }
        metrics().notifications.with(&["routed"]).inc();
        let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        for source in sources {
            let name = source.name().to_string();
            let event = event.clone();
            let event = match queues.get(&name) {
                Some(tx) => match tx.send(event) {
                    Ok(()) => continue,
                    Err(e) => e.0,
                },
                None => event,
            };
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let _ = tx.send(event);
            queues.insert(name.clone(), tx);
            tokio::spawn(source_worker(
                self.shared.clone(),
                registry.clone(),
                name,
                rx,
            ));
        }
    }

    /// Stop the workers of removed sources.
    fn prune(&self, registry: &Registry) {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|name, _| registry.get(name).is_some());
    }
}

/// How often a failed batch is tried again (with the notifications that
/// arrived meanwhile) before its changes are given up on.
const UPDATE_RETRIES: u32 = 3;

/// Apply one source's notifications, batch by batch, until it is removed.
async fn source_worker(
    shared: Arc<WorkerShared>,
    registry: Arc<Registry>,
    name: String,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<UpdateEvent>,
) {
    let debounce_ms = shared.config.updates.debounce_ms.unwrap_or(200);
    let mut retry: Vec<UpdateEvent> = Vec::new();
    let mut failures = 0;
    loop {
        let events = if retry.is_empty() {
            match next_batch(&mut rx, debounce_ms).await {
                Ok(events) => events,
                Err(_) => return,
            }
        } else {
            let mut events = std::mem::take(&mut retry);
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
            events
        };
        // The source as it is now: a replaced source's updates go to its
        // successor.
        let Some(mut source) = registry.get(&name) else {
            return;
        };
        let result = loop {
            let result = apply_batch(&shared, &source, &events).await;
            // Replaced while the batch ran: what it wrote went to the old
            // definition (or a store the new one no longer reads), and a tile
            // the new one rendered meanwhile may predate the change. Apply the
            // batch again to the successor.
            if !source.is_retired() {
                break result;
            }
            match registry.get(&name) {
                Some(next) if next.version != source.version => {
                    info!(
                        "Source '{}' was replaced while updating; applying the batch to the new definition",
                        name
                    );
                    source = next;
                }
                _ => break result,
            }
        };
        match result {
            Ok(()) => failures = 0,
            Err(e) => {
                metrics().update_errors.with(&[&name]).inc();
                source
                    .stats
                    .update_failures
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                source.stats.record_error(&e);
                failures += 1;
                if failures <= UPDATE_RETRIES {
                    let wait = Duration::from_secs(1 << (failures - 1));
                    error!(
                        "Failed to update source '{}', retrying in {}s: {:#}",
                        name,
                        wait.as_secs(),
                        e
                    );
                    retry = events;
                    tokio::time::sleep(wait).await;
                } else {
                    failures = 0;
                    error!(
                        "Failed to update source '{}', giving up on {} change(s): {:#}",
                        name,
                        events.len(),
                        e
                    );
                }
            }
        }
    }
}

/// Apply `events` to `source` once, with its metrics.
async fn apply_batch(
    shared: &WorkerShared,
    source: &LiveSource,
    events: &[UpdateEvent],
) -> Result<()> {
    let name = source.name();
    info!(
        "Processing batch of {} notification(s) for source '{}'",
        events.len(),
        name
    );
    let reader = source.update_reader().unwrap_or(&shared.default_reader);
    let events: Vec<&UpdateEvent> = events.iter().collect();
    let started = std::time::Instant::now();
    let result = update_source(
        &shared.config,
        reader,
        &source.config,
        &source.store,
        &shared.outputs,
        &events,
    )
    .await;
    metrics()
        .update_duration
        .with(&[name])
        .observe_since(started);
    metrics().update_batches.with(&[name]).inc();
    result
}

fn parse_notification(payload: &str) -> Result<UpdateEvent> {
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(payload) {
        let layer_name = json["layer"]
            .as_str()
            .context("Missing 'layer' in notification")?
            .to_string();
        let feature_id = json["id"]
            .as_i64()
            .context("Missing 'id' in notification")?;

        // The trigger sends nulls when the old geometry was NULL. Anything but
        // four numbers forming a box is no old location at all — defaulting
        // the gaps to 0 would regenerate (and announce) tiles at 0,0.
        let old_bounds = json.get("old_bounds").and_then(|ob| {
            let field = |k: &str| ob[k].as_f64().filter(|v| v.is_finite());
            let bounds = Bounds {
                min_lon: field("min_lon")?,
                min_lat: field("min_lat")?,
                max_lon: field("max_lon")?,
                max_lat: field("max_lat")?,
            };
            (bounds.min_lon <= bounds.max_lon && bounds.min_lat <= bounds.max_lat).then_some(bounds)
        });

        return Ok(UpdateEvent {
            layer_name,
            feature_id,
            old_bounds,
        });
    }

    let parts: Vec<&str> = payload.splitn(2, ':').collect();
    if parts.len() != 2 {
        anyhow::bail!("Expected format 'layer:id' or JSON");
    }

    Ok(UpdateEvent {
        layer_name: parts[0].to_string(),
        feature_id: parts[1].parse()?,
        old_bounds: None,
    })
}

/// Update a single source's MBTiles with affected tiles
async fn update_source(
    config: &AppConfig,
    reader: &PostgisReader,
    source: &crate::config::SourceConfig,
    mbtiles: &Arc<Mutex<MbtilesStore>>,
    outputs: &UpdateOutputs,
    events: &[&UpdateEvent],
) -> Result<()> {
    let publisher = outputs.publisher.as_ref();
    let event_tx = outputs.event_tx.as_ref();
    let cache = outputs.cache.as_ref();
    let on_demand = source.renders_on_demand();
    let mut all_affected: Vec<TileCoord> = Vec::new();
    let mut areas: Vec<crate::events::ChangedArea> = Vec::new();

    // Current bounds of every changed feature, one query per layer: a batch
    // of hundreds of rows would otherwise be hundreds of round trips.
    let mut ids_by_layer: HashMap<&str, Vec<i64>> = HashMap::new();
    for event in events {
        if source.find_layer(&event.layer_name).is_some() {
            ids_by_layer
                .entry(event.layer_name.as_str())
                .or_default()
                .push(event.feature_id);
        }
    }
    let mut current: HashMap<&str, HashMap<i64, Bounds>> = HashMap::new();
    for (layer_name, mut ids) in ids_by_layer {
        ids.sort_unstable();
        ids.dedup();
        let layer = source.find_layer(layer_name).unwrap();
        current.insert(layer_name, reader.get_feature_bounds(layer, &ids).await?);
    }

    for event in events {
        let layer = match source.find_layer(&event.layer_name) {
            Some(l) => l,
            None => continue,
        };

        let (min_zoom, max_zoom) = source.layer_zoom_range(layer);
        let mut record = |bounds: &Bounds| {
            // On-demand sources work on ranges: a big area at deep zooms is
            // millions of tiles, almost none of them ever rendered.
            if !on_demand {
                all_affected.extend(affected_tiles(source, layer, bounds));
            }
            areas.push(crate::events::ChangedArea::new(bounds, min_zoom, max_zoom));
        };

        if let Some(bounds) = current
            .get(event.layer_name.as_str())
            .and_then(|b| b.get(&event.feature_id))
        {
            record(bounds);
        }

        if let Some(ref old_bounds) = event.old_bounds {
            record(old_bounds);
        }
    }

    let affected: usize;
    let zooms: std::collections::HashSet<u8>;
    if on_demand {
        let mut ranges: Vec<TileRange> = areas
            .iter()
            .flat_map(|a| {
                let [w, s, e, n] = a.bbox;
                let bounds = Bounds {
                    min_lon: w,
                    min_lat: s,
                    max_lon: e,
                    max_lat: n,
                };
                tile_ranges_for_bounds(&bounds, a.min_zoom, a.max_zoom)
            })
            .collect();
        // An edit in place has the same old and new bounds
        ranges.sort_by_key(|r| (r.z, r.x_min, r.x_max, r.y_min, r.y_max));
        ranges.dedup();
        if ranges.is_empty() {
            info!("No affected tiles for source '{}'", source.name);
            return Ok(());
        }
        // Dropping the tiles is enough: the server renders them afresh the
        // next time they are requested.
        let deleted = drop_tile_ranges(source, mbtiles, cache, &ranges, &areas).await?;
        affected = ranges.iter().map(|r| r.tile_count() as usize).sum();
        zooms = ranges.iter().map(|r| r.z).collect();
        info!(
            "Dropped {} rendered tile(s) for on-demand source '{}'",
            deleted, source.name
        );
    } else {
        all_affected.sort_by_key(|t| (t.z, t.x, t.y));
        all_affected.dedup();
        if all_affected.is_empty() {
            info!("No affected tiles for source '{}'", source.name);
            return Ok(());
        }
        // A watched-file regeneration swapping in a new file while we encode
        // would be overwritten by tiles drawn before it: encode again.
        let mut attempt = 1;
        loop {
            let replacements = mbtiles.lock().await.replacement_count();
            let encoded = regenerate_tiles(config, reader, source, &all_affected).await;
            let expect = (attempt < 3).then_some(replacements);
            if write_tiles(source, mbtiles, cache, &encoded, &areas, expect).await? {
                break;
            }
            attempt += 1;
            info!(
                "Source '{}' was regenerated while updating; encoding again",
                source.name
            );
        }
        affected = all_affected.len();
        zooms = all_affected.iter().map(|t| t.z).collect();
    }

    if let Some(publisher) = publisher {
        if config.publish.publish_on_update_enabled() {
            // Fold the WAL into the file, or a copy of it misses this batch
            mbtiles.lock().await.checkpoint()?;
            publisher
                .publish_mbtiles(&source.mbtiles_path, "incremental-update")
                .await?;
        }
    }

    info!(
        "Batch update complete for source '{}' ({} tiles)",
        source.name, affected
    );

    // Emit event for webhooks and SSE
    if let Some(event_tx) = event_tx {
        let layers: Vec<String> = events
            .iter()
            .map(|e| e.layer_name.clone())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let _ = event_tx.send(
            crate::events::TileEvent::update_complete(
                source.name.clone(),
                affected,
                &zooms,
                source.max_zoom,
                layers,
            )
            .with_areas(areas),
        );
    }

    Ok(())
}

/// Write re-encoded tiles (deleting those now empty) and widen `bounds`, in
/// one transaction, then clear exactly those tiles from the server's cache.
/// Writes nothing and returns false if the store's contents were replaced
/// since `replacements` (the count the tiles were encoded after).
async fn write_tiles(
    source: &crate::config::SourceConfig,
    mbtiles: &Arc<Mutex<MbtilesStore>>,
    cache: Option<&Arc<TileCache>>,
    encoded: &[(TileCoord, Option<Vec<u8>>)],
    areas: &[crate::events::ChangedArea],
    replacements: Option<u64>,
) -> Result<bool> {
    let written = encoded.iter().filter(|(_, d)| d.is_some()).count();
    let deleted = encoded.len() - written;

    // Write to MBTiles under lock (no .await while holding)
    let store = mbtiles.lock().await;
    if replacements.is_some_and(|r| r != store.replacement_count()) {
        return Ok(false);
    }
    in_transaction(&store, || {
        for (coord, data) in encoded {
            match data {
                None => store.delete_tile(coord.z, coord.x, coord.y)?,
                Some(tile_data) => store.put_tile(coord.z, coord.x, coord.y, tile_data)?,
            }
        }
        // Keep `bounds` covering the data, for TileJSON and the map preview
        store.widen_bounds(areas.iter().map(|a| a.bbox), false)
    })?;
    drop(store);

    // Clear the old versions of exactly these tiles from the server's cache.
    // After the commit, so a request that misses reads the new tile; the
    // cache's generation check drops any read that started before it.
    if let Some(cache) = cache {
        let cleared = cache.invalidate(&source.name, encoded.iter().map(|(c, _)| (c.z, c.x, c.y)));
        if cleared > 0 {
            info!(
                "Cleared {} cached tile(s) for source '{}'",
                cleared, source.name
            );
        }
    }

    metrics()
        .tiles_written
        .with(&[&source.name])
        .add(written as u64);
    metrics()
        .tiles_deleted
        .with(&[&source.name])
        .add(deleted as u64);
    Ok(true)
}

/// Delete an on-demand source's stored tiles in `ranges` and widen (or
/// create) its `bounds`, in one transaction, then clear the ranges from the
/// server's cache (empty tiles included: a new feature may fill one).
/// Returns how many stored tiles were deleted.
async fn drop_tile_ranges(
    source: &crate::config::SourceConfig,
    mbtiles: &Arc<Mutex<MbtilesStore>>,
    cache: Option<&Arc<TileCache>>,
    ranges: &[TileRange],
    areas: &[crate::events::ChangedArea],
) -> Result<usize> {
    let store = mbtiles.lock().await;
    let mut deleted = 0;
    in_transaction(&store, || {
        for range in ranges {
            deleted += store.delete_tile_range(range)?;
        }
        store.widen_bounds(areas.iter().map(|a| a.bbox), true)
    })?;
    drop(store);

    if let Some(cache) = cache {
        cache.invalidate_ranges(&source.name, ranges);
    }
    metrics()
        .tiles_deleted
        .with(&[&source.name])
        .add(deleted as u64);
    Ok(deleted)
}

/// Run `f` in a transaction: committed if it succeeds, rolled back if not.
fn in_transaction(store: &MbtilesStore, f: impl FnOnce() -> Result<()>) -> Result<()> {
    store.begin_transaction()?;
    if let Err(e) = f() {
        let _ = store.rollback_transaction();
        return Err(e);
    }
    store.commit_transaction()
}

/// Re-encode `tiles` from PostGIS, concurrently. Tiles that fail are logged,
/// counted and left out, so they keep their previous contents.
async fn regenerate_tiles(
    config: &AppConfig,
    reader: &PostgisReader,
    source: &crate::config::SourceConfig,
    tiles: &[TileCoord],
) -> Vec<(TileCoord, Option<Vec<u8>>)> {
    info!(
        "Regenerating {} unique tiles for source '{}'",
        tiles.len(),
        source.name
    );

    // Regenerate tiles concurrently (bounded concurrency)
    let worker_count = config.updates.worker_concurrency.unwrap_or(8).max(1);
    let semaphore = Arc::new(tokio::sync::Semaphore::new(worker_count));
    let mut handles = Vec::new();

    for tile_coord in tiles.iter().copied() {
        let sem = semaphore.clone();
        let src = source.clone();
        let rdr = reader.clone();

        let handle = tokio::spawn(async move {
            let _permit = sem.acquire().await.unwrap();
            crate::generator::render_tile(&src, &rdr, &tile_coord).await
        });
        handles.push((tile_coord, handle));
    }

    // Collect the results; failed tiles are logged and left as they were
    let mut encoded: Vec<(TileCoord, Option<Vec<u8>>)> = Vec::new();
    for (coord, handle) in handles {
        match handle.await {
            Ok(Ok(data)) => encoded.push((coord, data)),
            Ok(Err(e)) => {
                metrics().tile_encode_errors.with(&[&source.name]).inc();
                error!("Failed to regenerate tile {:?}: {}", coord, e);
            }
            Err(e) => {
                metrics().tile_encode_errors.with(&[&source.name]).inc();
                error!("Task panicked for tile {:?}: {}", coord, e);
            }
        }
    }

    encoded
}

/// Tiles a change to `layer` within `bounds` can alter: only those at the zooms
/// the layer (and its derived layers) is encoded at.
fn affected_tiles(
    source: &crate::config::SourceConfig,
    layer: &crate::config::LayerConfig,
    bounds: &Bounds,
) -> Vec<TileCoord> {
    let (min_zoom, max_zoom) = source.layer_zoom_range(layer);
    tiles_for_bounds(bounds, min_zoom, max_zoom)
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- next_batch tests ---

    #[tokio::test]
    async fn test_next_batch_errors_when_channel_closes() {
        // A closed channel means the PostgreSQL connection task died. Reporting
        // that as a clean stop ends `start_listener`, which in `serve` ends the
        // process and takes the HTTP tile server down with it.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        drop(tx);

        let result = next_batch(&mut rx, 10).await;
        assert!(
            result.is_err(),
            "a closed channel must not look like a clean stop"
        );
    }

    #[tokio::test]
    async fn test_next_batch_collects_within_debounce_window() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        tx.send("a".to_string()).unwrap();
        tx.send("b".to_string()).unwrap();
        tx.send("c".to_string()).unwrap();

        let batch = next_batch(&mut rx, 50).await.unwrap();
        assert_eq!(batch, vec!["a", "b", "c"]);
    }

    #[tokio::test]
    async fn test_next_batch_returns_pending_items_when_channel_closes_mid_window() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        tx.send("only".to_string()).unwrap();
        drop(tx);

        // What arrived before the closure is still processed...
        let batch = next_batch(&mut rx, 50).await.unwrap();
        assert_eq!(batch, vec!["only"]);
        // ...and the closure surfaces on the next call
        assert!(next_batch(&mut rx, 50).await.is_err());
    }

    // --- per-layer zoom range ---

    fn zoom_source() -> crate::config::SourceConfig {
        let cfg: crate::config::SourceConfig = toml_source(
            r#"
            name = "s"
            mbtiles_path = "/tmp/s.mbtiles"
            min_zoom = 0
            max_zoom = 14

            [[layers]]
            name = "everywhere"
            table = "a"

            [[layers]]
            name = "detail"
            table = "b"
            min_zoom = 10
            generate_label_points = true
            "#,
        );
        cfg.validate_layer_zooms().unwrap();
        cfg
    }

    fn toml_source(src: &str) -> crate::config::SourceConfig {
        config::Config::builder()
            .add_source(config::File::from_str(src, config::FileFormat::Toml))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap()
    }

    fn small_bounds() -> Bounds {
        Bounds {
            min_lon: 10.0,
            min_lat: 50.0,
            max_lon: 10.001,
            max_lat: 50.001,
        }
    }

    #[test]
    fn test_affected_tiles_stay_within_layer_zoom_range() {
        let source = zoom_source();
        let detail = source.find_layer("detail").unwrap();

        let tiles = affected_tiles(&source, detail, &small_bounds());
        let zooms: std::collections::BTreeSet<u8> = tiles.iter().map(|t| t.z).collect();
        assert_eq!(zooms, (10..=14).collect());
    }

    #[test]
    fn test_affected_tiles_without_layer_range_cover_source_range() {
        let source = zoom_source();
        let everywhere = source.find_layer("everywhere").unwrap();

        let tiles = affected_tiles(&source, everywhere, &small_bounds());
        let zooms: std::collections::BTreeSet<u8> = tiles.iter().map(|t| t.z).collect();
        assert_eq!(zooms, (0..=14).collect());
    }

    #[test]
    fn test_regenerated_tiles_only_encode_layers_in_range() {
        // regenerate_single_tile queries and encodes exactly `tile_layers_at_zoom(z)`,
        // so a tile below a layer's min_zoom never gains it or its derived layers.
        let source = zoom_source();
        let names = |z: u8| -> Vec<String> {
            source
                .tile_layers_at_zoom(z)
                .into_iter()
                .map(|tl| tl.name)
                .collect()
        };
        assert_eq!(names(9), vec!["everywhere"]);
        assert_eq!(names(10), vec!["everywhere", "detail", "detail_labels"]);
        assert_eq!(names(14), vec!["everywhere", "detail", "detail_labels"]);
    }

    // --- parse_notification tests ---

    #[test]
    fn test_parse_notification_json_minimal() {
        let payload = r#"{"layer": "buildings", "id": 42}"#;
        let event = parse_notification(payload).unwrap();
        assert_eq!(event.layer_name, "buildings");
        assert_eq!(event.feature_id, 42);
        assert!(event.old_bounds.is_none());
    }

    #[test]
    fn test_parse_notification_json_with_old_bounds() {
        let payload = r#"{"layer": "roads", "id": 7, "old_bounds": {"min_lon": -0.5, "min_lat": 51.0, "max_lon": 0.5, "max_lat": 52.0}}"#;
        let event = parse_notification(payload).unwrap();
        assert_eq!(event.layer_name, "roads");
        assert_eq!(event.feature_id, 7);
        let bounds = event.old_bounds.unwrap();
        assert!((bounds.min_lon - (-0.5)).abs() < 1e-6);
        assert!((bounds.min_lat - 51.0).abs() < 1e-6);
        assert!((bounds.max_lon - 0.5).abs() < 1e-6);
        assert!((bounds.max_lat - 52.0).abs() < 1e-6);
    }

    #[test]
    fn test_parse_notification_simple_format() {
        let payload = "water:123";
        let event = parse_notification(payload).unwrap();
        assert_eq!(event.layer_name, "water");
        assert_eq!(event.feature_id, 123);
        assert!(event.old_bounds.is_none());
    }

    #[test]
    fn test_parse_notification_simple_negative_id() {
        let event = parse_notification("layer:-1").unwrap();
        assert_eq!(event.feature_id, -1);
    }

    #[test]
    fn test_parse_notification_invalid_format() {
        let result = parse_notification("no_colon_here");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_notification_invalid_id() {
        let result = parse_notification("layer:not_a_number");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_notification_json_missing_layer() {
        let payload = r#"{"id": 42}"#;
        let result = parse_notification(payload);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_notification_json_missing_id() {
        let payload = r#"{"layer": "test"}"#;
        let result = parse_notification(payload);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_notification_empty_string() {
        let result = parse_notification("");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_notification_json_large_id() {
        let payload = r#"{"layer": "test", "id": 9999999999}"#;
        let event = parse_notification(payload).unwrap();
        assert_eq!(event.feature_id, 9999999999);
    }

    #[test]
    fn test_parse_notification_json_old_bounds_partial() {
        // A partial or null box (old geometry was NULL) is no old location,
        // not a box at 0,0.
        for payload in [
            r#"{"layer": "test", "id": 1, "old_bounds": {"min_lon": 5.0}}"#,
            r#"{"layer": "test", "id": 1, "old_bounds": {"min_lon": null, "min_lat": null, "max_lon": null, "max_lat": null}}"#,
            r#"{"layer": "test", "id": 1, "old_bounds": {"min_lon": 5, "min_lat": 0, "max_lon": 1, "max_lat": 1}}"#,
        ] {
            assert!(
                parse_notification(payload).unwrap().old_bounds.is_none(),
                "{payload}"
            );
        }
    }
}
