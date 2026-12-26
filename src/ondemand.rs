//! Rendering tiles from PostGIS when they are requested, for sources with
//! `generation_backend = "on_demand"`.
//!
//! A rendered tile is stored in the source's MBTiles, so it is rendered once;
//! incremental updates drop the tiles a change touches and the next request
//! renders them again. Empty tiles are not stored (that would let any client
//! grow the file without bound by walking empty tiles at deep zooms): tiles
//! outside the source's `bounds` are answered without a query, and the tile
//! cache, when enabled, absorbs repeated requests for empty ones inside them.
//!
//! A rendered tile is written without `TileCache::invalidate`: it only gets
//! here on a cache miss, and the handler caches it under the generation it
//! looked up before reading, which any update since then has moved on.

use anyhow::Result;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::{OnceCell, Semaphore};

use crate::metrics::{metrics, GaugeGuard};
use crate::registry::LiveSource;
use crate::tiles::TileCoord;

/// A tile of one definition of a source, as of its store's commit count:
/// a replaced source's renders are never shared with its successor's, and a
/// request that arrives after a commit (an update, the first LISTEN's drop)
/// never joins a render that read before it, whose data it would serve and
/// cache under the newer cache generation.
type TileKey = (String, u64, u64, u8, u32, u32);
/// The outcome of one render, shared by every request that waited for it.
type Shared = Arc<OnceCell<Option<Vec<u8>>>>;

pub struct Renderer {
    /// Bounds concurrent renders over every source (`[serve]
    /// max_concurrent_renders`). Each source's own cap
    /// (`LiveSource::render_permits`, by default its pool size) is taken
    /// first, so a source whose database hangs holds at most its own share
    /// of these, and renders can't take the connections incremental updates
    /// use (the renderer reads through pools of its own).
    permits: Semaphore,
    /// The tiles being rendered: concurrent requests for one tile share one
    /// render, empty or not, instead of each querying PostGIS in turn.
    in_flight: std::sync::Mutex<HashMap<TileKey, Shared>>,
}

/// A request's claim on an in-flight render; the last one out removes the
/// entry, also when a client disconnects and its request is dropped mid-wait.
struct Claim<'a> {
    in_flight: &'a std::sync::Mutex<HashMap<TileKey, Shared>>,
    key: TileKey,
    shared: Shared,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        // Held only by the map and this claim: nobody else is waiting.
        if Arc::strong_count(&self.shared) == 2
            && in_flight
                .get(&self.key)
                .is_some_and(|s| Arc::ptr_eq(s, &self.shared))
        {
            in_flight.remove(&self.key);
        }
    }
}

/// Counts a render in the source's stats while it runs.
struct InFlight<'a>(&'a LiveSource);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0
            .stats
            .renders_in_flight
            .fetch_sub(1, Ordering::Relaxed);
    }
}

impl Renderer {
    /// A renderer running at most `max_concurrent` renders at once.
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            permits: Semaphore::new(max_concurrent.max(1)),
            in_flight: Default::default(),
        }
    }

    /// The tile at `tile`, rendering and storing it if the store lacks it.
    /// `None` means the tile is empty.
    pub async fn get_or_render(
        &self,
        source: &LiveSource,
        tile: TileCoord,
    ) -> Result<Option<Vec<u8>>> {
        let (bounds, commits) = {
            let store = source.store.lock().await;
            if let Some(data) = store.get_tile(tile.z, tile.x, tile.y)? {
                return Ok(Some(data));
            }
            (store.metadata_bounds()?, store.commit_count())
        };
        let key = (
            source.name().to_string(),
            source.version,
            commits,
            tile.z,
            tile.x,
            tile.y,
        );
        let shared = self
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_default()
            .clone();
        let claim = Claim {
            in_flight: &self.in_flight,
            key,
            shared,
        };
        // A failed render leaves the cell empty: the next waiter tries again.
        let data = claim
            .shared
            .get_or_try_init(|| self.render(source, tile, bounds, commits))
            .await?;
        Ok(data.clone())
    }

    /// Render `tile`, which the store lacked when its commit count was
    /// `commits`, and store it unless a commit came since.
    async fn render(
        &self,
        source: &LiveSource,
        tile: TileCoord,
        bounds: Option<[f64; 4]>,
        commits: u64,
    ) -> Result<Option<Vec<u8>>> {
        let name = source.name();

        if !bounds.is_some_and(|b| intersects(&tile, b)) {
            metrics().tiles_rendered.with(&[name, "empty"]).inc();
            return Ok(None);
        }
        source.store.lock().await.note_render();

        let started = std::time::Instant::now();
        let rendered = {
            // The source's own cap first: waiting on it holds nothing global.
            let _source_permit = source.render_permits.acquire().await?;
            let _permit = self.permits.acquire().await?;
            source
                .stats
                .renders_in_flight
                .fetch_add(1, Ordering::Relaxed);
            let _in_flight = InFlight(source);
            let _gauge = GaugeGuard::new(metrics().renders_in_flight.with(&[name]));
            let render = crate::generator::render_tile(&source.config, &source.reader, &tile);
            match source.render_timeout {
                Some(limit) => match tokio::time::timeout(limit, render).await {
                    Ok(result) => result,
                    Err(_) => Err(anyhow::anyhow!(
                        "rendering took longer than {}s",
                        limit.as_secs()
                    )),
                },
                None => render.await,
            }
        };
        metrics()
            .tile_render_duration
            .with(&[name])
            .observe_since(started);
        let data = match rendered {
            Ok(data) => data,
            Err(e) => {
                if crate::memory::is_panicked(&e) {
                    // Caught on the thread that cut it; answered as one.
                    tracing::error!("Source '{name}': a request's render panicked: {e:#}");
                    metrics().tile_request_panics.get().inc();
                }
                metrics().tiles_rendered.with(&[name, "failure"]).inc();
                source.stats.render_failures.fetch_add(1, Ordering::Relaxed);
                source.stats.record_error(&e);
                return Err(e);
            }
        };

        let Some(data) = data else {
            metrics().tiles_rendered.with(&[name, "empty"]).inc();
            return Ok(None);
        };

        // An update committed while we queried may have dropped this tile
        // after we read older rows, and a replaced source's renders were
        // drawn from the old definition: serve what we have, but don't keep it.
        #[cfg(test)]
        crate::updater::test::at_render_store(name).await;
        let result = {
            let store = source.store.lock().await;
            if store.commit_count() == commits && !source.is_retired() {
                store.put_tile(tile.z, tile.x, tile.y, &data)?;
                store.note_unheard(tile.z, tile.x, tile.y);
                "stored"
            } else {
                "discarded"
            }
        };
        metrics().tiles_rendered.with(&[name, result]).inc();
        Ok(Some(data))
    }
}

/// Whether a tile overlaps the data `bounds` (`[w, s, e, n]`), with the same
/// small margin native generation tiles the extent with.
fn intersects(tile: &TileCoord, [w, s, e, n]: [f64; 4]) -> bool {
    let t = tile.bounds();
    let m = crate::generator::EXTENT_MARGIN_DEG;
    t.min_lon <= e + m && t.max_lon >= w - m && t.min_lat <= n + m && t.max_lat >= s - m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_intersects_tiles_overlapping_the_bounds() {
        let paris = [2.2, 48.8, 2.5, 48.9];
        // z0 covers everything
        assert!(intersects(&TileCoord { z: 0, x: 0, y: 0 }, paris));
        // z1: Paris is in the north-east quarter (x=1, y=0)
        assert!(intersects(&TileCoord { z: 1, x: 1, y: 0 }, paris));
        assert!(!intersects(&TileCoord { z: 1, x: 0, y: 0 }, paris));
        assert!(!intersects(&TileCoord { z: 1, x: 1, y: 1 }, paris));
    }

    #[test]
    fn test_intersects_a_tile_touching_the_bounds_edge() {
        // z1 x=1 spans lon 0..180; bounds ending exactly at lon 0 touch it
        let west = [-10.0, 10.0, 0.0, 20.0];
        assert!(intersects(&TileCoord { z: 1, x: 1, y: 0 }, west));
    }
}
