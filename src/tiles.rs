use crate::postgis::Bounds;

/// A tile coordinate (z, x, y) in TMS or XYZ scheme
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq)]
pub struct TileCoord {
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

impl TileCoord {
    /// Get the bounding box of this tile in EPSG:4326 (lon/lat)
    pub fn bounds(&self) -> Bounds {
        let n = (1u64 << self.z) as f64;
        let min_lon = (self.x as f64 / n) * 360.0 - 180.0;
        let max_lon = ((self.x + 1) as f64 / n) * 360.0 - 180.0;

        let min_lat_rad = std::f64::consts::PI * (1.0 - 2.0 * (self.y + 1) as f64 / n);
        let max_lat_rad = std::f64::consts::PI * (1.0 - 2.0 * self.y as f64 / n);

        let min_lat = min_lat_rad.sinh().atan().to_degrees();
        let max_lat = max_lat_rad.sinh().atan().to_degrees();

        Bounds {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        }
    }
}

/// Convert a longitude to tile X coordinate at a given zoom
fn lon_to_tile_x(lon: f64, zoom: u8) -> u32 {
    let n = (1u64 << zoom) as f64;
    ((lon + 180.0) / 360.0 * n).floor() as u32
}

/// Convert a latitude to tile Y coordinate at a given zoom (XYZ scheme).
/// Latitudes past the Web Mercator square land in its edge rows. Unclamped,
/// `tan` flips sign just past ±90°, so the data extent grown by
/// `EXTENT_MARGIN_DEG` around data reaching a pole (-90.000001°) would put
/// the south pole in row 0 and the north pole in the bottom row.
fn lat_to_tile_y(lat: f64, zoom: u8) -> u32 {
    let n = (1u64 << zoom) as f64;
    let (_, y) = lonlat_to_world(0.0, lat);
    (y * n).floor() as u32
}

/// Inclusive XYZ tile range `(x_min, x_max, y_min, y_max)` covering `bounds` at `zoom`.
/// Coordinates outside the Web Mercator square are clamped to the edge tiles.
pub fn tile_range_for_bounds(bounds: &Bounds, zoom: u8) -> (u32, u32, u32, u32) {
    let max_tile = (1u32 << zoom) - 1;
    let x_min = lon_to_tile_x(bounds.min_lon, zoom).min(max_tile);
    let x_max = lon_to_tile_x(bounds.max_lon, zoom).min(max_tile);
    // Note: lat_to_tile_y is inverted (higher lat = lower y)
    let y_min = lat_to_tile_y(bounds.max_lat, zoom).min(max_tile);
    let y_max = lat_to_tile_y(bounds.min_lat, zoom).min(max_tile);
    (x_min, x_max, y_min, y_max)
}

/// An inclusive block of XYZ tiles at one zoom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileRange {
    pub z: u8,
    pub x_min: u32,
    pub x_max: u32,
    pub y_min: u32,
    pub y_max: u32,
}

impl TileRange {
    pub fn contains(&self, z: u8, x: u32, y: u32) -> bool {
        z == self.z
            && (self.x_min..=self.x_max).contains(&x)
            && (self.y_min..=self.y_max).contains(&y)
    }

    /// How many tiles the range holds.
    pub fn tile_count(&self) -> u64 {
        (self.x_max - self.x_min + 1) as u64 * (self.y_max - self.y_min + 1) as u64
    }
}

/// The tiles intersecting `bounds` at each zoom, as one range per zoom:
/// `tiles_for_bounds` without listing them, for areas too big to enumerate.
pub fn tile_ranges_for_bounds(bounds: &Bounds, min_zoom: u8, max_zoom: u8) -> Vec<TileRange> {
    (min_zoom..=max_zoom)
        .map(|z| {
            let (x_min, x_max, y_min, y_max) = tile_range_for_bounds(bounds, z);
            TileRange {
                z,
                x_min,
                x_max,
                y_min,
                y_max,
            }
        })
        .collect()
}

/// Get all tiles that intersect the given bounding box at the specified zoom levels
pub fn tiles_for_bounds(bounds: &Bounds, min_zoom: u8, max_zoom: u8) -> Vec<TileCoord> {
    let mut tiles = Vec::new();

    for z in min_zoom..=max_zoom {
        let (x_min, x_max, y_min, y_max) = tile_range_for_bounds(bounds, z);
        for x in x_min..=x_max {
            for y in y_min..=y_max {
                tiles.push(TileCoord { z, x, y });
            }
        }
    }

    tiles
}

/// [`tiles_for_bounds`], with `bounds` grown at each zoom by `buffer` (a
/// share of a tile at that zoom) on every side: the tiles that draw a
/// feature in `bounds` within their buffer too. With `wrap`, a buffer
/// reaching past ±180° goes on from the other side of the map, as
/// Tippecanoe draws it: a point at 179.999° is in the buffer of the
/// westernmost tiles too. North and south the square's edge rows end it.
pub fn tiles_for_buffered_bounds(
    bounds: &Bounds,
    min_zoom: u8,
    max_zoom: u8,
    buffer: f64,
    wrap: bool,
) -> Vec<TileCoord> {
    let (west, north) = lonlat_to_world(bounds.min_lon, bounds.max_lat);
    let (east, south) = lonlat_to_world(bounds.max_lon, bounds.min_lat);
    let mut tiles = Vec::new();
    for z in min_zoom..=max_zoom {
        let n = 1i64 << z;
        // Saturating cast: far past the square is far past it.
        let cell = |w: f64| (w * n as f64).floor() as i64;
        let edge = |c: i64| c.clamp(0, n - 1) as u32;
        let m = buffer / n as f64;
        // 180° is the last column's east edge, not the first column: the
        // column it is in, then as far as the buffer reaches past it.
        let east_cell = cell(east).min(n - 1);
        let x_max = if m > 0.0 {
            cell(east + m).max(east_cell)
        } else {
            east_cell
        };
        let (x_min, x_max) = (cell(west - m).min(n - 1), x_max);
        let xs: Vec<u32> = if !wrap {
            (edge(x_min)..=edge(x_max)).collect()
        } else if x_max - x_min + 1 >= n {
            (0..n as u32).collect()
        } else {
            let mut xs: Vec<u32> = (x_min..=x_max).map(|x| x.rem_euclid(n) as u32).collect();
            xs.sort_unstable();
            xs
        };
        for &x in &xs {
            for y in edge(cell(north - m))..=edge(cell(south + m)) {
                tiles.push(TileCoord { z, x, y });
            }
        }
    }
    tiles
}

/// `bounds` grown by `buffer` (a share of a tile at zoom `z`) on every side:
/// where the tiles at `z` and deeper ([`tiles_for_buffered_bounds`]) draw a
/// feature in `bounds`. With `wrap`, a buffer past ±180° goes on from the
/// other side: two or three boxes then, none crossing the antimeridian.
/// North and south it ends at Web Mercator's edge, or at `bounds`' own past it.
pub fn buffered_bounds(bounds: &Bounds, z: u8, buffer: f64, wrap: bool) -> Vec<Bounds> {
    let m = buffer / (1u64 << z) as f64;
    let (west, north) = lonlat_to_world(bounds.min_lon, bounds.max_lat);
    let (east, south) = lonlat_to_world(bounds.max_lon, bounds.min_lat);
    let lon = |x: f64| x * 360.0 - 180.0;
    let lat = |y: f64| {
        (std::f64::consts::PI * (1.0 - 2.0 * y.clamp(0.0, 1.0)))
            .sinh()
            .atan()
            .to_degrees()
    };
    let (min_lat, max_lat) = (
        bounds.min_lat.min(lat(south + m)),
        bounds.max_lat.max(lat(north - m)),
    );
    let (min_lon, max_lon) = (lon(west - m), lon(east + m));
    let lons = if wrap && max_lon - min_lon >= 360.0 {
        vec![(-180.0, 180.0)]
    } else {
        let mut lons = vec![(min_lon.max(-180.0), max_lon.min(180.0))];
        if wrap && min_lon < -180.0 {
            lons.push((min_lon + 360.0, 180.0));
        }
        if wrap && max_lon > 180.0 {
            lons.push((-180.0, max_lon - 360.0));
        }
        lons
    };
    lons.into_iter()
        .map(|(min_lon, max_lon)| Bounds {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        })
        .collect()
}

/// Smallest bounds containing both `a` and `b`.
pub fn union_bounds(a: &Bounds, b: &Bounds) -> Bounds {
    Bounds {
        min_lon: a.min_lon.min(b.min_lon),
        min_lat: a.min_lat.min(b.min_lat),
        max_lon: a.max_lon.max(b.max_lon),
        max_lat: a.max_lat.max(b.max_lat),
    }
}

/// Grow `bounds` by `margin` degrees on every side.
pub fn expand_bounds(bounds: &Bounds, margin: f64) -> Bounds {
    Bounds {
        min_lon: bounds.min_lon - margin,
        min_lat: bounds.min_lat - margin,
        max_lon: bounds.max_lon + margin,
        max_lat: bounds.max_lat + margin,
    }
}

/// Next quadtree level for a top-down walk: the children of `parents` (all at
/// the same zoom) that intersect `extent`, sorted and de-duplicated.
///
/// A child tile's envelope is contained in its parent's, so a child can only
/// hold features if its parent does — expanding only non-empty parents never
/// skips a tile with data.
pub fn children_within(parents: &[TileCoord], extent: &Bounds) -> Vec<TileCoord> {
    let mut out = Vec::with_capacity(parents.len() * 4);
    let Some(first) = parents.first() else {
        return out;
    };
    let z = first.z + 1;
    let (x_min, x_max, y_min, y_max) = tile_range_for_bounds(extent, z);
    for p in parents {
        debug_assert_eq!(p.z + 1, z, "parents must share one zoom level");
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            let (x, y) = (p.x * 2 + dx, p.y * 2 + dy);
            if (x_min..=x_max).contains(&x) && (y_min..=y_max).contains(&y) {
                out.push(TileCoord { z, x, y });
            }
        }
    }
    out.sort_by_key(|t| (t.x, t.y));
    out.dedup();
    out
}

/// Latitude where the Web Mercator square ends (tile y 0 and 2^z - 1).
pub const MAX_MERCATOR_LAT: f64 = 85.051_128_779_806_59;

/// A longitude and latitude in Web Mercator "world" coordinates: x and y in
/// [0, 1] across the whole square, y growing southwards, as tile x and y do
/// (`tile.x = floor(x * 2^z)`). Latitudes past the square are clamped to it.
pub fn lonlat_to_world(lon: f64, lat: f64) -> (f64, f64) {
    let x = (lon + 180.0) / 360.0;
    let lat = lat.clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT).to_radians();
    let y = (1.0 - lat.tan().asinh() / std::f64::consts::PI) / 2.0;
    (x, y)
}

/// Where a point at world coordinates `(x, y)` (see [`lonlat_to_world`])
/// comes in the order Tippecanoe reads features: the quadkey of its cell,
/// 31 bits of each axis, longitude bit before latitude bit. The first point
/// of a tile in this order is never thinned away
/// ([`crate::postgis::first_point_sql`] is the same in SQL).
pub fn tile_order(x: f64, y: f64) -> u64 {
    let cell = |v: f64| (v * WORLD_CELLS).floor().clamp(0.0, WORLD_CELLS - 1.0) as u64;
    (spread_bits(cell(x)) << 1) | spread_bits(cell(y))
}

/// Cells along each axis of the world square in [`tile_order`].
const WORLD_CELLS: f64 = 2_147_483_648.0;

/// `v` (up to 32 bits) with a zero bit between each of its bits.
pub fn spread_bits(v: u64) -> u64 {
    let mut v = v & 0xffff_ffff;
    v = (v | (v << 16)) & 0x0000_ffff_0000_ffff;
    v = (v | (v << 8)) & 0x00ff_00ff_00ff_00ff;
    v = (v | (v << 4)) & 0x0f0f_0f0f_0f0f_0f0f;
    v = (v | (v << 2)) & 0x3333_3333_3333_3333;
    (v | (v << 1)) & 0x5555_5555_5555_5555
}

/// World coordinates (see [`lonlat_to_world`]) in the units of `tile`:
/// 0..extent across it, y down. Not rounded.
pub fn world_to_tile_units(wx: f64, wy: f64, tile: &TileCoord, extent: u32) -> (f64, f64) {
    let n = (1u64 << tile.z) as f64;
    let e = f64::from(extent);
    (
        (wx * n - f64::from(tile.x)) * e,
        (wy * n - f64::from(tile.y)) * e,
    )
}

/// A longitude and latitude as integer coordinates in `tile` (0..extent, y
/// down), in Web Mercator: what an MVT holds. Truncated, as positions inside
/// the tile always were.
pub fn world_to_tile_coords(lon: f64, lat: f64, tile: &TileCoord, extent: u32) -> (i32, i32) {
    let (wx, wy) = lonlat_to_world(lon, lat);
    let (x, y) = world_to_tile_units(wx, wy, tile, extent);
    (x as i32, y as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn lisbon() -> Bounds {
        // Extent of the demo "parcels" table
        Bounds {
            min_lon: -9.16,
            min_lat: 38.71,
            max_lon: -9.1301,
            max_lat: 38.7339,
        }
    }

    #[test]
    fn test_tile_range_for_small_bbox_is_tiny() {
        let b = lisbon();
        let (x0, x1, y0, y1) = tile_range_for_bounds(&b, 10);
        // The bbox straddles the x=485/486 boundary at z10
        assert_eq!((x0, x1), (485, 486));
        assert_eq!(y0, y1);
        let (x0, x1, y0, y1) = tile_range_for_bounds(&b, 15);
        // ~0.03deg wide at z15 is a handful of tiles, not 2^15 squared
        assert!(x1 - x0 < 4, "x range {}..{}", x0, x1);
        assert!(y1 - y0 < 4, "y range {}..{}", y0, y1);
        // Every tile in the range intersects the bbox
        for t in tiles_for_bounds(&b, 15, 15) {
            let tb = t.bounds();
            assert!(tb.min_lon <= b.max_lon && tb.max_lon >= b.min_lon);
            assert!(tb.min_lat <= b.max_lat && tb.max_lat >= b.min_lat);
        }
    }

    #[test]
    fn test_tile_ranges_match_tiles_for_bounds() {
        let b = lisbon();
        let ranges = tile_ranges_for_bounds(&b, 8, 14);
        let tiles = tiles_for_bounds(&b, 8, 14);
        assert_eq!(ranges.len(), 7);
        assert_eq!(
            ranges.iter().map(TileRange::tile_count).sum::<u64>(),
            tiles.len() as u64
        );
        for t in &tiles {
            assert!(ranges.iter().any(|r| r.contains(t.z, t.x, t.y)), "{t:?}");
        }
        let r = ranges[0];
        assert!(!r.contains(r.z + 1, r.x_min, r.y_min));
        assert!(!r.contains(r.z, r.x_max + 1, r.y_min));
    }

    #[test]
    fn test_tile_range_clamps_out_of_range_coords() {
        let b = Bounds {
            min_lon: -200.0,
            min_lat: -90.0,
            max_lon: 200.0,
            max_lat: 90.0,
        };
        assert_eq!(tile_range_for_bounds(&b, 3), (0, 7, 0, 7));
    }

    #[test]
    fn test_union_and_expand_bounds() {
        let a = Bounds {
            min_lon: 0.0,
            min_lat: 0.0,
            max_lon: 1.0,
            max_lat: 1.0,
        };
        let b = Bounds {
            min_lon: -2.0,
            min_lat: 0.5,
            max_lon: 0.5,
            max_lat: 3.0,
        };
        let u = union_bounds(&a, &b);
        assert_eq!(
            (u.min_lon, u.min_lat, u.max_lon, u.max_lat),
            (-2.0, 0.0, 1.0, 3.0)
        );
        let e = expand_bounds(&a, 0.5);
        assert_eq!(
            (e.min_lon, e.min_lat, e.max_lon, e.max_lat),
            (-0.5, -0.5, 1.5, 1.5)
        );
    }

    #[test]
    fn test_children_within_matches_full_range_scan() {
        // Walking the quadtree from every tile at z10 must reach exactly the
        // tiles a flat scan of the extent finds at each deeper zoom.
        let b = lisbon();
        let mut level = tiles_for_bounds(&b, 10, 10);
        for z in 11..=15u8 {
            level = children_within(&level, &b);
            let mut flat = tiles_for_bounds(&b, z, z);
            flat.sort_by_key(|t| (t.x, t.y));
            assert_eq!(level, flat, "zoom {}", z);
        }
    }

    #[test]
    fn test_children_within_only_expands_given_parents() {
        let world = Bounds {
            min_lon: -180.0,
            min_lat: -85.0,
            max_lon: 180.0,
            max_lat: 85.0,
        };
        let parents = [TileCoord { z: 1, x: 1, y: 0 }];
        let kids = children_within(&parents, &world);
        assert_eq!(
            kids,
            vec![
                TileCoord { z: 2, x: 2, y: 0 },
                TileCoord { z: 2, x: 2, y: 1 },
                TileCoord { z: 2, x: 3, y: 0 },
                TileCoord { z: 2, x: 3, y: 1 },
            ]
        );
        // Children are geometrically inside the parent
        let pb = parents[0].bounds();
        for k in &kids {
            let kb = k.bounds();
            assert!(kb.min_lon >= pb.min_lon && kb.max_lon <= pb.max_lon);
            assert!(kb.min_lat >= pb.min_lat && kb.max_lat <= pb.max_lat);
        }
        assert!(children_within(&[], &world).is_empty());
    }

    #[test]
    fn test_children_within_filters_by_extent() {
        let b = lisbon();
        let parent = tiles_for_bounds(&b, 10, 10);
        assert_eq!(parent.len(), 2);
        // Only the first parent: its children never spill into the second's
        let kids = children_within(&parent[..1], &b);
        assert!(!kids.is_empty() && kids.len() <= 4);
        for k in &kids {
            assert_eq!(k.x / 2, parent[0].x);
        }
        let (x0, x1, y0, y1) = tile_range_for_bounds(&b, 11);
        for k in &kids {
            assert!((x0..=x1).contains(&k.x) && (y0..=y1).contains(&k.y));
        }
    }

    #[test]
    fn test_tile_bounds_roundtrip() {
        let tile = TileCoord { z: 0, x: 0, y: 0 };
        let bounds = tile.bounds();
        assert!((bounds.min_lon - (-180.0)).abs() < 1e-6);
        assert!((bounds.max_lon - 180.0).abs() < 1e-6);
    }

    #[test]
    fn test_tiles_for_bounds() {
        // A small area around London
        let bounds = Bounds {
            min_lon: -0.2,
            min_lat: 51.4,
            max_lon: 0.0,
            max_lat: 51.6,
        };
        let tiles = tiles_for_bounds(&bounds, 10, 10);
        assert!(!tiles.is_empty());
        for t in &tiles {
            assert_eq!(t.z, 10);
        }
    }

    #[test]
    fn test_tiles_for_bounds_zoom_0() {
        // At zoom 0, the entire world is one tile
        let bounds = Bounds {
            min_lon: -10.0,
            min_lat: -10.0,
            max_lon: 10.0,
            max_lat: 10.0,
        };
        let tiles = tiles_for_bounds(&bounds, 0, 0);
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].z, 0);
        assert_eq!(tiles[0].x, 0);
        assert_eq!(tiles[0].y, 0);
    }

    #[test]
    fn test_tiles_for_bounds_multiple_zooms() {
        let bounds = Bounds {
            min_lon: 0.0,
            min_lat: 0.0,
            max_lon: 1.0,
            max_lat: 1.0,
        };
        let tiles = tiles_for_bounds(&bounds, 0, 2);
        // Should contain tiles at zoom 0, 1, and 2
        assert!(tiles.iter().any(|t| t.z == 0));
        assert!(tiles.iter().any(|t| t.z == 1));
        assert!(tiles.iter().any(|t| t.z == 2));
    }

    #[test]
    fn test_tile_order_is_tippecanoes_quadkey() {
        assert_eq!(spread_bits(0b1011), 0b100_0101);
        assert_eq!(spread_bits(0xffff_ffff), 0x5555_5555_5555_5555);
        // Longitude bit before latitude bit: west before east, then north
        // before south, at every level.
        let nw = tile_order(0.1, 0.1);
        let sw = tile_order(0.1, 0.9);
        let ne = tile_order(0.9, 0.1);
        let se = tile_order(0.9, 0.9);
        assert!(nw < sw && sw < ne && ne < se);
        assert!(tile_order(0.4, 0.9) < tile_order(0.6, 0.0));
        // Within a quadrant the same, one level down.
        assert!(tile_order(0.1, 0.4) < tile_order(0.3, 0.1));
        // Past the square: its edge cells.
        assert_eq!(tile_order(-1.0, -1.0), 0);
        assert_eq!(tile_order(2.0, 2.0), tile_order(1.0, 1.0));
        assert_eq!(tile_order(1.0, 1.0), (1 << 62) - 1);
    }

    #[test]
    fn test_tiles_for_buffered_bounds() {
        let point = |lon: f64, lat: f64| Bounds {
            min_lon: lon,
            min_lat: lat,
            max_lon: lon,
            max_lat: lat,
        };
        // In the middle of its tile: the buffer reaches no neighbour.
        let mid = tile_at_test(11.25, 0.0, 3);
        let b = mid.bounds();
        let centre = point((b.min_lon + b.max_lon) / 2.0, (b.min_lat + b.max_lat) / 2.0);
        assert_eq!(
            tiles_for_buffered_bounds(&centre, 3, 3, 0.02, true),
            vec![mid]
        );
        assert_eq!(
            tiles_for_buffered_bounds(&centre, 0, 6, 0.0, true),
            tiles_for_bounds(&centre, 0, 6)
        );
        // 1% of a tile from its west edge: the tile west of it too, within
        // a 2% buffer, not 0.5%.
        let near = point(b.min_lon + (b.max_lon - b.min_lon) * 0.01, centre.min_lat);
        let west = TileCoord {
            x: mid.x - 1,
            ..mid
        };
        assert_eq!(
            tiles_for_buffered_bounds(&near, 3, 3, 0.02, true),
            vec![west, mid]
        );
        assert_eq!(
            tiles_for_buffered_bounds(&near, 3, 3, 0.005, true),
            vec![mid]
        );
        // The square's edges hold, unless wrapping.
        let corner = point(-180.0, 85.0511);
        assert_eq!(
            tiles_for_buffered_bounds(&corner, 2, 2, 0.5, false),
            vec![TileCoord { z: 2, x: 0, y: 0 }]
        );
        // Wrapped, the buffer goes on past ±180° (not past the poles), as
        // Tippecanoe draws a point at 179.999° in x = 0 and one at -179.999°
        // in the last column.
        let tile = |z: u8, x: u32, y: u32| TileCoord { z, x, y };
        assert_eq!(
            tiles_for_buffered_bounds(&corner, 2, 2, 0.5, true),
            vec![tile(2, 0, 0), tile(2, 3, 0)]
        );
        let east = point(179.999, 10.0);
        let west = point(-179.999, -10.0);
        for z in [1u8, 3, 8, 12] {
            let last = (1u32 << z) - 1;
            let at = |b: &Bounds| tiles_for_bounds(b, z, z)[0];
            assert_eq!(at(&east).x, last);
            assert_eq!(
                tiles_for_buffered_bounds(&east, z, z, 5.0 / 256.0, true),
                vec![tile(z, 0, at(&east).y), at(&east)],
                "z{z}"
            );
            assert_eq!(
                tiles_for_buffered_bounds(&west, z, z, 5.0 / 256.0, true),
                vec![at(&west), tile(z, last, at(&west).y)],
                "z{z}"
            );
            assert_eq!(
                tiles_for_buffered_bounds(&east, z, z, 5.0 / 256.0, false),
                vec![at(&east)],
                "z{z}"
            );
        }
        // 180° itself is in the last column, without a buffer; with one it
        // reaches the first.
        let at_180 = point(180.0, 10.0);
        for z in [0u8, 1, 5] {
            let last = (1u32 << z) - 1;
            let y = tiles_for_bounds(&at_180, z, z)[0].y;
            assert_eq!(
                tiles_for_buffered_bounds(&at_180, z, z, 0.0, true),
                vec![tile(z, last, y)],
                "z{z}"
            );
            assert_eq!(
                tiles_for_buffered_bounds(&at_180, z, z, 0.0, false),
                vec![tile(z, last, y)],
                "z{z}"
            );
        }
        assert_eq!(
            tiles_for_buffered_bounds(&at_180, 3, 3, 0.02, true),
            vec![tile(3, 0, 3), tile(3, 7, 3)]
        );
        // At zoom 14, 0.001° is more than a buffer from the edge.
        assert_eq!(
            tiles_for_buffered_bounds(&east, 14, 14, 5.0 / 256.0, true),
            tiles_for_bounds(&east, 14, 14)
        );
        // At zoom 0 the one tile, once; a buffer wider than the map, every
        // column once.
        assert_eq!(
            tiles_for_buffered_bounds(&east, 0, 0, 0.5, true),
            vec![tile(0, 0, 0)]
        );
        assert_eq!(
            tiles_for_buffered_bounds(&east, 1, 1, 3.0, true),
            vec![tile(1, 0, 0), tile(1, 0, 1), tile(1, 1, 0), tile(1, 1, 1)]
        );
    }

    /// The grown bounds cover every tile [`tiles_for_buffered_bounds`] gives,
    /// at the zoom grown by and deeper, and past ±180° only when wrapping.
    #[test]
    fn buffered_bounds_cover_the_buffered_tiles() {
        let point = |lon: f64, lat: f64| Bounds {
            min_lon: lon,
            min_lat: lat,
            max_lon: lon,
            max_lat: lat,
        };
        let meets = |a: &Bounds, b: &Bounds| {
            a.min_lon < b.max_lon
                && b.min_lon < a.max_lon
                && a.min_lat < b.max_lat
                && b.min_lat < a.max_lat
        };
        let buffer = 5.0 / 256.0;
        let mid = tile_at_test(11.25, 0.0, 3).bounds();
        let near_west = mid.min_lon + (mid.max_lon - mid.min_lon) * 0.01;
        let spots = [
            point(near_west, (mid.min_lat + mid.max_lat) / 2.0),
            point(179.999, 10.0),
            point(-179.999, -10.0),
            point(0.0, 85.0),
            point(0.0, 89.0),
            Bounds {
                min_lon: 170.0,
                min_lat: -30.0,
                max_lon: 179.9,
                max_lat: 50.0,
            },
        ];
        for b in &spots {
            for z in 0..=8u8 {
                for wrap in [false, true] {
                    let grown = buffered_bounds(b, z, buffer, wrap);
                    assert!(grown
                        .iter()
                        .all(|g| g.min_lon >= -180.0 && g.max_lon <= 180.0));
                    assert!(grown
                        .iter()
                        .all(|g| g.min_lat <= b.min_lat && g.max_lat >= b.max_lat));
                    for deeper in z..=z + 3 {
                        let unbuffered: HashSet<TileCoord> =
                            tiles_for_bounds(b, deeper, deeper).into_iter().collect();
                        for t in tiles_for_buffered_bounds(b, deeper, deeper, buffer, wrap) {
                            // A tile drawing the feature only in its buffer meets
                            // the grown box, not just at an edge.
                            if unbuffered.contains(&t) {
                                continue;
                            }
                            assert!(
                                grown.iter().any(|g| meets(g, &t.bounds())),
                                "{b:?} z{z} wrap {wrap}: {t:?} {grown:?}"
                            );
                        }
                    }
                }
            }
        }
        // Not wrapping, a point at 179.999° grows to 180° only; wrapping, a
        // second box at the west edge.
        let east = point(179.999, 10.0);
        let grown = buffered_bounds(&east, 3, buffer, false);
        assert_eq!(grown.len(), 1);
        assert_eq!(grown[0].max_lon, 180.0);
        let grown = buffered_bounds(&east, 3, buffer, true);
        assert_eq!(grown.len(), 2);
        assert_eq!(grown[1].min_lon, -180.0);
        assert!(grown[1].max_lon > -180.0 && grown[1].max_lon < -170.0);
        // A box wider than the map once grown: all of it.
        assert_eq!(buffered_bounds(&east, 0, 1.0, true).len(), 1);
        assert_eq!(buffered_bounds(&east, 0, 1.0, true)[0].min_lon, -180.0);
    }

    fn tile_at_test(lon: f64, lat: f64, z: u8) -> TileCoord {
        tiles_for_bounds(
            &Bounds {
                min_lon: lon,
                min_lat: lat,
                max_lon: lon,
                max_lat: lat,
            },
            z,
            z,
        )[0]
    }

    #[test]
    fn test_world_to_tile_coords_center() {
        // At zoom 0, tile (0,0) covers the whole world.
        // The center of the world (lon=0, lat=0) should map to approximately (extent/2, extent/2)
        let tile = TileCoord { z: 0, x: 0, y: 0 };
        let extent = 4096u32;
        let (x, y) = world_to_tile_coords(0.0, 0.0, &tile, extent);
        // lon=0 is the center horizontally -> x ~ extent/2
        assert!((x - (extent as i32 / 2)).abs() < 2);
        // lat=0 is roughly the center vertically (Mercator) -> y ~ extent/2
        assert!((y - (extent as i32 / 2)).abs() < 100); // Mercator distortion means this is approximate
    }

    #[test]
    fn test_world_to_tile_coords_top_left() {
        // The top-left corner of the world tile should map to (0, 0)
        let tile = TileCoord { z: 0, x: 0, y: 0 };
        let bounds = tile.bounds();
        let extent = 4096u32;
        let (x, y) = world_to_tile_coords(bounds.min_lon, bounds.max_lat, &tile, extent);
        assert_eq!(x, 0);
        assert_eq!(y, 0);
    }

    #[test]
    fn test_world_to_tile_coords_bottom_right() {
        // The bottom-right corner should map to approximately (extent, extent)
        let tile = TileCoord { z: 0, x: 0, y: 0 };
        let bounds = tile.bounds();
        let extent = 4096u32;
        let (x, y) = world_to_tile_coords(bounds.max_lon, bounds.min_lat, &tile, extent);
        assert!((x - extent as i32).abs() <= 1);
        assert!((y - extent as i32).abs() <= 1);
    }

    #[test]
    fn test_tile_bounds_zoom_1() {
        // At zoom 1 there are 4 tiles; tile (0,0) covers the top-left quadrant
        let tile = TileCoord { z: 1, x: 0, y: 0 };
        let bounds = tile.bounds();
        assert!((bounds.min_lon - (-180.0)).abs() < 1e-6);
        assert!((bounds.max_lon - 0.0).abs() < 1e-6);
        // max_lat should be ~85.05 (Mercator limit)
        assert!(bounds.max_lat > 80.0);
    }

    #[test]
    fn test_lon_to_tile_x_boundaries() {
        // At zoom 1, lon=-180 -> x=0, lon=0 -> x=1, lon=179.9 -> x=1
        assert_eq!(lon_to_tile_x(-180.0, 1), 0);
        assert_eq!(lon_to_tile_x(0.0, 1), 1);
        assert_eq!(lon_to_tile_x(179.9, 1), 1);
    }

    #[test]
    fn test_lat_to_tile_y_equator() {
        // At zoom 1, equator (lat=0) is the boundary between tile y=0 and y=1
        let y = lat_to_tile_y(0.0, 1);
        assert_eq!(y, 1);
    }

    #[test]
    fn test_tiles_for_bounds_whole_world() {
        let bounds = Bounds {
            min_lon: -180.0,
            min_lat: -85.0,
            max_lon: 180.0,
            max_lat: 85.0,
        };
        // At zoom 1, the whole world should return 4 tiles
        let tiles = tiles_for_bounds(&bounds, 1, 1);
        assert_eq!(tiles.len(), 4);
    }

    #[test]
    fn test_tiles_for_bounds_antimeridian() {
        // Bounds near the antimeridian (but not crossing it, since min_lon < max_lon)
        let bounds = Bounds {
            min_lon: 179.0,
            min_lat: 0.0,
            max_lon: 179.9,
            max_lat: 1.0,
        };
        let tiles = tiles_for_bounds(&bounds, 2, 2);
        assert!(!tiles.is_empty());
        // All tiles should be valid at zoom 2 (x in 0..3, y in 0..3)
        for t in &tiles {
            assert!(t.x < 4);
            assert!(t.y < 4);
        }
    }

    #[test]
    fn test_tiles_for_bounds_near_poles() {
        // Near the north pole
        let bounds = Bounds {
            min_lon: -10.0,
            min_lat: 80.0,
            max_lon: 10.0,
            max_lat: 84.0,
        };
        let tiles = tiles_for_bounds(&bounds, 3, 3);
        assert!(!tiles.is_empty());
        for t in &tiles {
            assert_eq!(t.z, 3);
            // Near the north pole, y should be small (top of the map)
            assert!(t.y < 4); // 2^3 / 2 = 4 is the equator
        }
    }

    // --- additional TileCoord::bounds tests ---

    #[test]
    fn test_tile_bounds_zoom_0_covers_world() {
        let tile = TileCoord { z: 0, x: 0, y: 0 };
        let bounds = tile.bounds();
        assert!((bounds.min_lon - (-180.0)).abs() < 1e-6);
        assert!((bounds.max_lon - 180.0).abs() < 1e-6);
        assert!(bounds.max_lat > 85.0);
        assert!(bounds.min_lat < -85.0);
    }

    #[test]
    fn test_tile_bounds_zoom_1_quadrants() {
        // Bottom-right tile at zoom 1
        let tile = TileCoord { z: 1, x: 1, y: 1 };
        let bounds = tile.bounds();
        assert!((bounds.min_lon - 0.0).abs() < 1e-6);
        assert!((bounds.max_lon - 180.0).abs() < 1e-6);
        assert!(bounds.max_lat < 1.0); // around equator
        assert!(bounds.min_lat < -80.0);
    }

    #[test]
    fn test_tile_bounds_high_zoom() {
        // At zoom 20, tiles are very small
        let tile = TileCoord {
            z: 20,
            x: 524288,
            y: 524288,
        };
        let bounds = tile.bounds();
        let width = bounds.max_lon - bounds.min_lon;
        let height = bounds.max_lat - bounds.min_lat;
        // At zoom 20, lon span per tile = 360/2^20 ≈ 0.000343
        assert!(width < 0.001);
        assert!(height < 0.001);
    }

    // --- lon_to_tile_x / lat_to_tile_y ---

    #[test]
    fn test_lon_to_tile_x_zoom_0() {
        // At zoom 0, everything maps to x=0
        assert_eq!(lon_to_tile_x(-180.0, 0), 0);
        assert_eq!(lon_to_tile_x(0.0, 0), 0);
        assert_eq!(lon_to_tile_x(179.9, 0), 0);
    }

    #[test]
    fn test_lat_to_tile_y_zoom_0() {
        // At zoom 0, everything maps to y=0
        assert_eq!(lat_to_tile_y(80.0, 0), 0);
        assert_eq!(lat_to_tile_y(0.0, 0), 0);
        assert_eq!(lat_to_tile_y(-80.0, 0), 0);
    }

    #[test]
    fn test_lon_to_tile_x_high_zoom() {
        // At zoom 10, there are 1024 tiles horizontally
        let x = lon_to_tile_x(0.0, 10);
        assert_eq!(x, 512); // lon=0 is at the center
    }

    #[test]
    fn test_lat_to_tile_y_north_pole() {
        // Very high latitude should map to y=0
        let y = lat_to_tile_y(85.0, 5);
        assert_eq!(y, 0);
    }

    #[test]
    fn lat_to_tile_y_puts_the_poles_and_past_them_in_the_edge_rows() {
        let z = 3;
        let bottom = (1u32 << z) - 1;
        // At the Mercator limit, at the poles, just past them (the data extent
        // grown by EXTENT_MARGIN_DEG) and well past them: always the edge row.
        for lat in [MAX_MERCATOR_LAT, 85.0511, 90.0, 90.000001, 95.0] {
            assert_eq!(lat_to_tile_y(lat, z), 0, "{lat}");
            assert!(lat_to_tile_y(-lat, z) >= bottom, "{}", -lat);
            let row = |lat: f64| {
                let p = Bounds {
                    min_lon: 0.0,
                    min_lat: lat,
                    max_lon: 0.0,
                    max_lat: lat,
                };
                let (_, _, y0, y1) = tile_range_for_bounds(&p, z);
                assert_eq!(y0, y1);
                y0
            };
            assert_eq!(row(lat), 0, "{lat}");
            assert_eq!(row(-lat), bottom, "{}", -lat);
        }
    }

    #[test]
    fn extent_reaching_the_poles_covers_every_row() {
        // The extent native generation walks for data reaching a pole: the
        // data's own extent, grown by the margin just past ±90°.
        let margin = crate::generator::EXTENT_MARGIN_DEG;
        let cases = [
            (-90.0, 83.6),
            (-60.0, 90.0),
            (-90.0, 90.0),
            (-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT),
        ];
        for (s, n) in cases {
            let data = Bounds {
                min_lon: -180.0,
                min_lat: s,
                max_lon: 180.0,
                max_lat: n,
            };
            let extent = expand_bounds(&data, margin);
            let cut = Bounds {
                min_lat: s.max(-MAX_MERCATOR_LAT),
                max_lat: n.min(MAX_MERCATOR_LAT),
                ..data
            };
            for z in 0..=6 {
                assert_eq!(
                    tile_range_for_bounds(&extent, z),
                    tile_range_for_bounds(&expand_bounds(&cut, margin), z),
                    "[{s}, {n}] z{z}"
                );
            }
            // Walking the quadtree reaches as many tiles as listing them
            let mut level = tiles_for_bounds(&extent, 0, 0);
            for z in 1..=4 {
                level = children_within(&level, &extent);
                assert_eq!(level, tiles_for_bounds(&extent, z, z), "[{s}, {n}] z{z}");
            }
        }
        // Data reaching both poles: the whole square at every zoom
        let world = expand_bounds(
            &Bounds {
                min_lon: -180.0,
                min_lat: -90.0,
                max_lon: 180.0,
                max_lat: 90.0,
            },
            margin,
        );
        assert_eq!(tile_range_for_bounds(&world, 2), (0, 3, 0, 3));
        assert_eq!(
            children_within(&tiles_for_bounds(&world, 0, 0), &world).len(),
            4
        );
    }

    // --- tiles_for_bounds edge cases ---

    #[test]
    fn test_tiles_for_bounds_point() {
        // A very tiny bounds (essentially a point)
        let bounds = Bounds {
            min_lon: 0.0,
            min_lat: 0.0,
            max_lon: 0.0001,
            max_lat: 0.0001,
        };
        let tiles = tiles_for_bounds(&bounds, 5, 5);
        // Should return at least one tile
        assert!(!tiles.is_empty());
    }

    #[test]
    fn test_tiles_for_bounds_single_zoom() {
        let bounds = Bounds {
            min_lon: -1.0,
            min_lat: 51.0,
            max_lon: 0.0,
            max_lat: 52.0,
        };
        let tiles = tiles_for_bounds(&bounds, 8, 8);
        for t in &tiles {
            assert_eq!(t.z, 8);
            assert!(t.x < 256); // 2^8 = 256
            assert!(t.y < 256);
        }
    }

    #[test]
    fn test_tiles_for_bounds_increasing_with_zoom() {
        let bounds = Bounds {
            min_lon: -1.0,
            min_lat: 51.0,
            max_lon: 1.0,
            max_lat: 52.0,
        };
        let tiles_z5 = tiles_for_bounds(&bounds, 5, 5);
        let tiles_z8 = tiles_for_bounds(&bounds, 8, 8);
        // Higher zoom should produce more tiles for the same bounds
        assert!(tiles_z8.len() >= tiles_z5.len());
    }

    // --- world_to_tile_coords edge cases ---

    #[test]
    fn tile_coords_pin_known_mercator_positions() {
        // y = (0.5 - asinh(tan(lat)) / 2π) * 2^z * 4096 - tile.y * 4096
        // 45°N: world y 0.35972..., z0 -> 1473.4 (a straight line through
        // latitude gave 964).
        let z0 = TileCoord { z: 0, x: 0, y: 0 };
        assert_eq!(world_to_tile_coords(0.0, 45.0, &z0, 4096), (2048, 1473));
        // z3: world y * 8 = 2.8778, so tile y 2 at 0.8778 of it (3595.4).
        let z3 = TileCoord { z: 3, x: 4, y: 2 };
        assert_eq!(world_to_tile_coords(0.0, 45.0, &z3, 4096), (0, 3595));
        // The equator is the middle of the world, and of the z1 tiles' edge.
        assert_eq!(world_to_tile_coords(0.0, 0.0, &z0, 4096), (2048, 2048));
        let z1 = TileCoord { z: 1, x: 1, y: 1 };
        assert_eq!(world_to_tile_coords(0.0, 0.0, &z1, 4096), (0, 0));
        // 60°S at z0: world y 0.70960..., 2906.5.
        assert_eq!(world_to_tile_coords(-90.0, -60.0, &z0, 4096), (1024, 2906));
    }

    #[test]
    fn tile_coords_near_a_tile_edge_at_z10() {
        // A point 2 tile units inside the top edge of a z10 tile at 51.5°N
        // lands 2 units in, not wherever the latitude span would put it.
        let tile = TileCoord {
            z: 10,
            x: 511,
            y: 340,
        };
        let b = tile.bounds();
        let n = 1024.0 * 4096.0;
        // The latitude of world y (tile.y + 2/4096) / 2^10.
        let wy = (f64::from(tile.y) * 4096.0 + 2.5) / n;
        let lat = (std::f64::consts::PI * (1.0 - 2.0 * wy))
            .sinh()
            .atan()
            .to_degrees();
        assert!(lat < b.max_lat && lat > b.min_lat);
        let lon = b.min_lon + (b.max_lon - b.min_lon) * 1.5 / 4096.0;
        assert_eq!(world_to_tile_coords(lon, lat, &tile, 4096), (1, 2));
    }

    #[test]
    fn tile_edges_land_on_zero_and_the_extent() {
        for tile in [
            TileCoord { z: 0, x: 0, y: 0 },
            TileCoord { z: 3, x: 4, y: 2 },
            TileCoord {
                z: 10,
                x: 511,
                y: 340,
            },
            TileCoord {
                z: 14,
                x: 8192,
                y: 5461,
            },
        ] {
            let b = tile.bounds();
            let (x0, y0) = world_to_tile_coords(b.min_lon, b.max_lat, &tile, 4096);
            assert_eq!((x0, y0), (0, 0), "{tile:?} top-left");
            let (x1, y1) = world_to_tile_coords(b.max_lon, b.min_lat, &tile, 4096);
            assert!(
                (x1 - 4096).abs() <= 1 && (y1 - 4096).abs() <= 1,
                "{tile:?} bottom-right: {x1},{y1}"
            );
            // The south edge of this tile is the north edge of the next
            let below = TileCoord {
                y: tile.y + 1,
                ..tile
            };
            if tile.z > 0 {
                let (_, y) = world_to_tile_coords(b.min_lon, b.min_lat, &below, 4096);
                assert!(y.abs() <= 1, "{tile:?}: {y}");
            }
        }
    }

    #[test]
    fn tile_coords_are_web_mercator_inside_the_tile() {
        // 45°N sits at Mercator y = 0.5 - asinh(tan 45°) / 2π of the world,
        // 1473 of 4096 at z0, not the 964 a straight line through latitude
        // gives.
        let world = TileCoord { z: 0, x: 0, y: 0 };
        let (_, y) = world_to_tile_coords(0.0, 45.0, &world, 4096);
        assert_eq!(y, 1473);
        // A point lands in the tile tile_range_for_bounds puts it in, at the
        // same place whichever zoom asks.
        for (lon, lat) in [(2.305, 48.855), (-73.98, 40.75), (139.7, 35.65)] {
            let (wx, wy) = lonlat_to_world(lon, lat);
            for z in [0u8, 5, 12, 18] {
                let p = Bounds {
                    min_lon: lon,
                    min_lat: lat,
                    max_lon: lon,
                    max_lat: lat,
                };
                let t = tiles_for_bounds(&p, z, z).remove(0);
                let (x, y) = world_to_tile_coords(lon, lat, &t, 4096);
                assert!((0..4096).contains(&x) && (0..4096).contains(&y), "z{z}");
                let n = (1u64 << z) as f64;
                assert_eq!(t.x, (wx * n).floor() as u32);
                assert_eq!(t.y, (wy * n).floor() as u32);
            }
        }
    }

    #[test]
    fn test_world_to_tile_coords_higher_zoom() {
        let tile = TileCoord {
            z: 10,
            x: 512,
            y: 340,
        };
        let bounds = tile.bounds();
        let extent = 4096u32;

        // Center of this tile
        let center_lon = (bounds.min_lon + bounds.max_lon) / 2.0;
        let center_lat = (bounds.min_lat + bounds.max_lat) / 2.0;
        let (x, y) = world_to_tile_coords(center_lon, center_lat, &tile, extent);
        // Should be approximately in the middle
        assert!((x - 2048).abs() < 50);
        assert!((y - 2048).abs() < 50);
    }

    // --- TileCoord derives ---

    #[test]
    fn test_tile_coord_equality() {
        let a = TileCoord { z: 5, x: 10, y: 20 };
        let b = TileCoord { z: 5, x: 10, y: 20 };
        let c = TileCoord { z: 5, x: 10, y: 21 };
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn test_tile_coord_hash() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(TileCoord { z: 1, x: 0, y: 0 });
        set.insert(TileCoord { z: 1, x: 0, y: 0 }); // duplicate
        set.insert(TileCoord { z: 1, x: 1, y: 0 });
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn test_tile_coord_clone() {
        let a = TileCoord { z: 3, x: 4, y: 5 };
        let b = a;
        assert_eq!(a, b);
    }
}
