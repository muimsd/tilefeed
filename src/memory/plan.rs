//! Estimating what a build will hold before it loads anything, so `auto`
//! can choose between building in memory, by chunks, or tile by tile.
//!
//! A layer's rows are counted (up to a cap; past it the planner's estimate
//! is taken) and a sample of them is loaded to measure what a row takes in
//! memory. A part of the data (a chunk's tile) is estimated from the
//! planner's row estimate for its bounds, scaled by how far off the planner
//! was for the whole layer. Estimates are counted [`SLACK`] times over, and
//! data may take only three quarters of a budget ([`data_limit`]): the rest
//! is for cutting.

use anyhow::Result;
use tracing::warn;

use super::load::{estimate_layers, planner_rows_within, LayerSize};
use super::store::Store;
use crate::config::SourceConfig;
use crate::postgis::{Bounds, PostgisReader};

/// Estimates are counted this many times over.
pub(crate) const SLACK: f64 = 1.25;

/// The share of a budget loaded data may take; the rest is for cutting.
pub(crate) fn data_limit(limit: u64) -> u64 {
    limit / 4 * 3
}

/// A source's estimated size.
#[derive(Debug, Clone)]
pub(crate) struct Estimate {
    layers: Vec<LayerSize>,
    /// Bytes the rows of a full load would take, with [`SLACK`].
    pub data: u64,
    /// Bytes any load holds however few its rows: the store's first chunks.
    pub overhead: u64,
    /// `data + overhead`.
    pub total: u64,
}

fn padded(bytes: f64) -> u64 {
    (bytes * SLACK) as u64
}

impl Estimate {
    /// The estimate of `source` (within its `bounds`), `None` when the
    /// database can't give one.
    pub async fn of(source: &SourceConfig, reader: &PostgisReader) -> Option<Estimate> {
        match estimate_layers(source, reader, configured_bounds(source)).await {
            Ok(layers) => {
                let bytes: f64 = layers.iter().map(|l| l.rows * l.bytes_per_row).sum();
                let data = (padded(bytes) as f64 * test::estimate_scale(source)) as u64;
                let overhead = Store::chunk_overhead(layers.len()) as u64;
                Some(Estimate {
                    layers,
                    data,
                    overhead,
                    total: data + overhead,
                })
            }
            Err(e) => {
                warn!(
                    "Source '{}': can't estimate its size before loading it ({:#})",
                    source.name, e
                );
                None
            }
        }
    }

    /// Bytes the rows of a load of `bounds` would take (add
    /// [`Self::overhead`] for what the load holds). A layer the planner
    /// can't estimate is taken as spread evenly over `extent`, the data's.
    pub async fn within(
        &self,
        source: &SourceConfig,
        reader: &PostgisReader,
        bounds: Bounds,
        extent: &Bounds,
    ) -> Result<u64> {
        let planned = planner_rows_within(source, reader, bounds).await?;
        let mut bytes = 0.0;
        for (layer, rows) in self.layers.iter().zip(planned) {
            let Some(rows) = rows else {
                bytes += layer.rows * share(&bounds, extent) * layer.bytes_per_row;
                continue;
            };
            // How far off the planner was for the whole layer.
            let correction = if layer.planner_rows > 0.0 {
                (layer.rows / layer.planner_rows).clamp(0.01, 100.0)
            } else {
                1.0
            };
            bytes += (rows * correction).min(layer.rows) * layer.bytes_per_row;
        }
        Ok(
            (padded(bytes) as f64 * test::estimate_scale(source) * test::chunk_scale(source))
                as u64,
        )
    }
}

/// The share of `extent`'s area within `bounds`.
fn share(bounds: &Bounds, extent: &Bounds) -> f64 {
    let w = bounds.max_lon.min(extent.max_lon) - bounds.min_lon.max(extent.min_lon);
    let h = bounds.max_lat.min(extent.max_lat) - bounds.min_lat.max(extent.min_lat);
    if w < 0.0 || h < 0.0 {
        return 0.0;
    }
    let area = (extent.max_lon - extent.min_lon) * (extent.max_lat - extent.min_lat);
    if area <= 0.0 {
        // Data on a point or a line, which `bounds` touches.
        return 1.0;
    }
    (w * h / area).min(1.0)
}

/// `[sources.memory] bounds` as bounds.
pub(crate) fn configured_bounds(source: &SourceConfig) -> Option<Bounds> {
    source.memory.bounds.map(|[w, s, e, n]| Bounds {
        min_lon: w,
        min_lat: s,
        max_lon: e,
        max_lat: n,
    })
}

/// The build's budget: `[sources.memory] memory_limit_mb`.
pub(crate) fn limit_bytes(source: &SourceConfig) -> u64 {
    test::limit(source).unwrap_or_else(|| source.memory_limit_bytes())
}

/// Test hooks: a budget below a megabyte, and an estimate made wrong on
/// purpose, for one source by name.
#[cfg(test)]
pub(crate) mod test {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use crate::config::SourceConfig;

    #[derive(Clone, Copy, Default)]
    pub(crate) struct Override {
        pub limit_bytes: Option<u64>,
        pub estimate_scale: Option<f64>,
        /// Chunks only, on top of `estimate_scale`.
        pub chunk_scale: Option<f64>,
        /// Panic in the job of this tile, `panic_times` times.
        pub panic_tile: Option<crate::tiles::TileCoord>,
        pub panic_times: u32,
        /// Each tile rendered from PostGIS takes this much longer.
        pub render_delay_ms: u64,
        /// Fail the build once this many units are committed (of this
        /// kind only, if given).
        pub fail_after_units: Option<usize>,
        pub fail_after_kind: Option<&'static str>,
        /// Panic in the build's walk (outside any tile's job), this many
        /// times.
        pub panic_walk_times: u32,
    }

    static OVERRIDES: Mutex<Option<HashMap<String, Override>>> = Mutex::new(None);

    pub(crate) fn set(source: &str, o: Override) {
        OVERRIDES
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(source.to_string(), o);
    }

    fn get(source: &SourceConfig) -> Override {
        OVERRIDES
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|m| m.get(&source.name).copied())
            .unwrap_or_default()
    }

    pub(super) fn limit(source: &SourceConfig) -> Option<u64> {
        get(source).limit_bytes
    }

    pub(super) fn estimate_scale(source: &SourceConfig) -> f64 {
        get(source).estimate_scale.unwrap_or(1.0)
    }

    pub(super) fn chunk_scale(source: &SourceConfig) -> f64 {
        get(source).chunk_scale.unwrap_or(1.0)
    }

    /// Whether the job of `tile` panics now (counting it).
    pub(crate) fn should_panic(source: &SourceConfig, tile: crate::tiles::TileCoord) -> bool {
        let mut map = OVERRIDES.lock().unwrap_or_else(|e| e.into_inner());
        let Some(o) = map.as_mut().and_then(|m| m.get_mut(&source.name)) else {
            return false;
        };
        if o.panic_tile == Some(tile) && o.panic_times > 0 {
            o.panic_times -= 1;
            return true;
        }
        false
    }

    /// Whether the walk panics now (counting it).
    pub(crate) fn walk_panics(source: &SourceConfig) -> bool {
        let mut map = OVERRIDES.lock().unwrap_or_else(|e| e.into_inner());
        let Some(o) = map.as_mut().and_then(|m| m.get_mut(&source.name)) else {
            return false;
        };
        if o.panic_walk_times > 0 {
            o.panic_walk_times -= 1;
            return true;
        }
        false
    }

    pub(crate) async fn render_delay(source: &SourceConfig) {
        let ms = get(source).render_delay_ms;
        if ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        }
    }

    /// `units` were committed: whether the build fails now.
    pub(crate) fn units_committed(source: &str, units: &[super::super::work::Unit]) -> bool {
        let mut map = OVERRIDES.lock().unwrap_or_else(|e| e.into_inner());
        let Some(o) = map.as_mut().and_then(|m| m.get_mut(source)) else {
            return false;
        };
        let kind = o.fail_after_kind;
        let units = units
            .iter()
            .filter(|u| kind.map_or(true, |k| u.kind() == k))
            .count();
        match o.fail_after_units.as_mut() {
            Some(left) if units > 0 => {
                *left = left.saturating_sub(units);
                if *left == 0 {
                    o.fail_after_units = None;
                    return true;
                }
                false
            }
            _ => false,
        }
    }
}

#[cfg(not(test))]
pub(crate) mod test {
    use crate::config::SourceConfig;

    pub(super) fn limit(_: &SourceConfig) -> Option<u64> {
        None
    }

    pub(super) fn estimate_scale(_: &SourceConfig) -> f64 {
        1.0
    }

    pub(super) fn chunk_scale(_: &SourceConfig) -> f64 {
        1.0
    }

    pub(crate) fn should_panic(_: &SourceConfig, _: crate::tiles::TileCoord) -> bool {
        false
    }

    pub(crate) fn walk_panics(_: &SourceConfig) -> bool {
        false
    }

    pub(crate) async fn render_delay(_: &SourceConfig) {}

    pub(crate) fn units_committed(_: &str, _: &[super::super::work::Unit]) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(min_lon: f64, min_lat: f64, max_lon: f64, max_lat: f64) -> Bounds {
        Bounds {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        }
    }

    #[test]
    fn unestimated_layers_spread_over_the_extent() {
        let extent = b(0.0, 0.0, 2.0, 2.0);
        assert_eq!(share(&b(0.0, 0.0, 1.0, 1.0), &extent), 0.25);
        assert_eq!(share(&b(-5.0, -5.0, 5.0, 5.0), &extent), 1.0);
        assert_eq!(share(&b(3.0, 3.0, 4.0, 4.0), &extent), 0.0);
        let point = b(1.0, 1.0, 1.0, 1.0);
        assert_eq!(share(&b(0.0, 0.0, 2.0, 2.0), &point), 1.0);
        assert_eq!(share(&b(3.0, 3.0, 4.0, 4.0), &point), 0.0);
    }
}
