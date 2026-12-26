use anyhow::Result;
use flate2::write::GzEncoder;
use flate2::Compression;
use geo::{LineString, Polygon, Simplify};
use prost::Message;
use serde_json::Value as JsonValue;
use std::collections::{HashMap, HashSet};
use std::io::Write;

use crate::config::LayerConfig;
use crate::postgis::FeatureData;
use crate::tiles::TileCoord;

pub mod vector_tile {
    include!(concat!(env!("OUT_DIR"), "/vector_tile.rs"));
}

use vector_tile::tile::{Feature, GeomType, Layer, Value};
use vector_tile::Tile;

pub(crate) const EXTENT: u32 = 4096;

/// Gzip magic number (RFC 1952): 0x1f 0x8b, followed by deflate method 0x08.
///
/// Tiles are gzipped by this encoder and by Tippecanoe's default, but not when
/// `no_tile_compression` is set, so anything reading a stored tile has to ask.
pub fn is_gzipped(data: &[u8]) -> bool {
    data.len() >= 3 && data[0] == 0x1f && data[1] == 0x8b && data[2] == 0x08
}

/// Encode a set of features into a gzipped MVT tile
#[cfg(test)]
pub fn encode_tile(
    tile_coord: &TileCoord,
    features_by_layer: &HashMap<String, Vec<FeatureData>>,
) -> Result<Vec<u8>> {
    encode_tile_with_config(tile_coord, features_by_layer, &HashMap::new())
}

/// Encode a set of features into a gzipped MVT tile with layer-specific config
/// for geometry simplification and property filtering
#[cfg(test)]
pub fn encode_tile_with_config(
    tile_coord: &TileCoord,
    features_by_layer: &HashMap<String, Vec<FeatureData>>,
    layer_configs: &HashMap<String, &LayerConfig>,
) -> Result<Vec<u8>> {
    let tile = encode_tile_layers(
        tile_coord,
        features_by_layer,
        layer_configs,
        &HashSet::new(),
    )?;
    match tile {
        Some(data) => Ok(data),
        None => gzip_tile(Tile { layers: Vec::new() }),
    }
}

/// Encode features into a gzipped MVT tile, or `None` when no feature is
/// left to draw. In the `reduced` tile layers, lines and polygons under one
/// tile unit both wide and tall are dropped, and the rest are simplified to the
/// tile's resolution unless the layer sets `simplify_tolerance` (Tippecanoe's
/// tiny-polygon reduction and default simplification, approximately).
pub fn encode_tile_layers(
    tile_coord: &TileCoord,
    features_by_layer: &HashMap<String, Vec<FeatureData>>,
    layer_configs: &HashMap<String, &LayerConfig>,
    reduced: &HashSet<String>,
) -> Result<Option<Vec<u8>>> {
    let mut layers = Vec::new();

    for (layer_name, features) in features_by_layer {
        let layer_cfg = layer_configs.get(layer_name.as_str()).copied();
        let reduce = reduced.contains(layer_name.as_str());

        // Compute excluded properties for this zoom level
        let excluded_props = compute_excluded_properties(layer_cfg, tile_coord.z);

        let mut keys: Vec<String> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut key_index: HashMap<String, u32> = HashMap::new();
        let mut value_index: HashMap<String, u32> = HashMap::new();
        let mut mvt_features: Vec<Feature> = Vec::new();

        for feature in features {
            let geom_type = detect_geom_type(&feature.geometry);
            let lines_or_polygons = matches!(geom_type, GeomType::Linestring | GeomType::Polygon);
            let configured = simplification_tolerance(layer_cfg, tile_coord.z);
            // Reduced layers drop parts under a tile unit, and simplify the
            // rest to one unless the layer configures its own tolerance.
            let reduced_geometry = if reduce && lines_or_polygons {
                match reduce_geometry(&feature.geometry, tile_coord, configured.is_none()) {
                    Some(g) => Some(g),
                    None => continue,
                }
            } else {
                None
            };
            let source_geometry = reduced_geometry.as_ref().unwrap_or(&feature.geometry);
            let geometry = if let Some(tolerance) = configured {
                let simplified = simplify_geometry(source_geometry, tolerance);
                encode_geometry(&simplified, tile_coord)?
            } else {
                encode_geometry(source_geometry, tile_coord)?
            };

            if geometry.is_empty() {
                continue;
            }

            let mut tags = Vec::new();
            if let Some(props) = feature.properties.as_object() {
                for (k, v) in props {
                    // Skip excluded properties
                    if excluded_props.contains(k.as_str()) {
                        continue;
                    }

                    let key_idx = *key_index.entry(k.clone()).or_insert_with(|| {
                        keys.push(k.clone());
                        (keys.len() - 1) as u32
                    });

                    let value_str = value_to_string(v);
                    let val_idx = *value_index.entry(value_str.clone()).or_insert_with(|| {
                        values.push(json_to_mvt_value(v));
                        (values.len() - 1) as u32
                    });

                    tags.push(key_idx);
                    tags.push(val_idx);
                }
            }

            mvt_features.push(Feature {
                id: Some(feature.id as u64),
                tags,
                r#type: Some(geom_type as i32),
                geometry,
            });
        }

        if !mvt_features.is_empty() {
            layers.push(Layer {
                version: 2,
                name: layer_name.clone(),
                features: mvt_features,
                keys,
                values,
                extent: Some(EXTENT),
            });
        }
    }

    if layers.is_empty() {
        return Ok(None);
    }
    Ok(Some(gzip_tile(Tile { layers })?))
}

/// Protobuf-encode and gzip a tile.
pub(crate) fn gzip_tile(tile: Tile) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    tile.encode(&mut buf)?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&buf)?;
    Ok(encoder.finish()?)
}

/// Whether the geometry's bounding box is under one tile unit (1/4096 of
/// the tile) both wide and tall, so it would draw as at most a unit. The
/// height is measured in Web Mercator, as the tile draws it: a degree of
/// latitude spans more of a tile towards the poles.
fn is_tiny(geometry: &JsonValue, tile_coord: &TileCoord) -> bool {
    fn visit(coords: &JsonValue, bbox: &mut [f64; 4]) {
        let Some(items) = coords.as_array() else {
            return;
        };
        if let (Some(lon), Some(lat)) = (
            items.first().and_then(JsonValue::as_f64),
            items.get(1).and_then(JsonValue::as_f64),
        ) {
            *bbox = [
                bbox[0].min(lon),
                bbox[1].min(lat),
                bbox[2].max(lon),
                bbox[3].max(lat),
            ];
            return;
        }
        items.iter().for_each(|c| visit(c, bbox));
    }
    let mut bbox = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    visit(&geometry["coordinates"], &mut bbox);
    if bbox[0] > bbox[2] {
        return false;
    }
    let units = (1u64 << tile_coord.z) as f64 * f64::from(EXTENT);
    let (west, north) = crate::tiles::lonlat_to_world(bbox[0], bbox[3]);
    let (east, south) = crate::tiles::lonlat_to_world(bbox[2], bbox[1]);
    let wide = (east - west) * units;
    let tall = (south - north) * units;
    wide < 1.0 && tall < 1.0
}

/// Web Mercator y of a latitude, in degrees-equivalent units (so x and y
/// share a scale: one tile unit at zoom z is `360 / 2^z / 4096` in both).
fn mercator_y(lat: f64) -> f64 {
    let lat = lat.clamp(-85.051_128_78, 85.051_128_78).to_radians();
    (std::f64::consts::FRAC_PI_4 + lat / 2.0)
        .tan()
        .ln()
        .to_degrees()
}

fn mercator_lat(y: f64) -> f64 {
    (2.0 * y.to_radians().exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees()
}

/// Apply `f` to every position of a GeoJSON coordinates array.
fn map_positions(coords: &JsonValue, f: &dyn Fn(f64, f64) -> (f64, f64)) -> JsonValue {
    let Some(items) = coords.as_array() else {
        return coords.clone();
    };
    if let (Some(x), Some(y)) = (
        items.first().and_then(JsonValue::as_f64),
        items.get(1).and_then(JsonValue::as_f64),
    ) {
        let (x, y) = f(x, y);
        return serde_json::json!([x, y]);
    }
    JsonValue::Array(items.iter().map(|c| map_positions(c, f)).collect())
}

/// One line or polygon (`kind` "LineString" or "Polygon") reduced for a
/// tile: `None` when it is under a tile unit, else its coordinates,
/// simplified to one tile unit when `simplify`. Simplification runs in Web
/// Mercator with a tolerance that depends only on the zoom, so the same
/// shape comes out in every tile it crosses and shared edges stay shared.
/// A ring or line that simplification would break is kept as it was.
fn reduce_part(
    kind: &str,
    coords: &JsonValue,
    tile_coord: &TileCoord,
    simplify: bool,
) -> Option<JsonValue> {
    let part = serde_json::json!({"type": kind, "coordinates": coords});
    if is_tiny(&part, tile_coord) {
        return None;
    }
    if !simplify {
        return Some(coords.clone());
    }
    let unit = 360.0 / f64::from(1u32 << tile_coord.z.min(30)) / f64::from(EXTENT);
    let projected = serde_json::json!({
        "type": kind,
        "coordinates": map_positions(coords, &|x, y| (x, mercator_y(y))),
    });
    let simplified = simplify_geometry(&projected, unit);
    let back = map_positions(&simplified["coordinates"], &|x, y| (x, mercator_lat(y)));
    let candidate = serde_json::json!({"type": kind, "coordinates": back});
    Some(if rings_intact(&candidate) {
        candidate["coordinates"].clone()
    } else {
        coords.clone()
    })
}

/// A line or polygon geometry reduced for a tile (see [`reduce_part`]), part
/// by part for multi-geometries; `None` when no part is left.
fn reduce_geometry(
    geometry: &JsonValue,
    tile_coord: &TileCoord,
    simplify: bool,
) -> Option<JsonValue> {
    let kind = geometry.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let coords = &geometry["coordinates"];
    let single = match kind {
        "MultiLineString" => "LineString",
        "MultiPolygon" => "Polygon",
        "LineString" | "Polygon" => {
            let reduced = reduce_part(kind, coords, tile_coord, simplify)?;
            return Some(serde_json::json!({"type": kind, "coordinates": reduced}));
        }
        _ => return Some(geometry.clone()),
    };
    let parts: Vec<JsonValue> = coords
        .as_array()?
        .iter()
        .filter_map(|part| reduce_part(single, part, tile_coord, simplify))
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(serde_json::json!({"type": kind, "coordinates": parts}))
}

/// Whether simplification left every polygon ring a ring (4+ positions) and
/// every line a line (2+); otherwise the unsimplified geometry is drawn.
fn rings_intact(geometry: &JsonValue) -> bool {
    let len = |c: &JsonValue| c.as_array().map_or(0, Vec::len);
    let all = |c: &JsonValue, f: &dyn Fn(&JsonValue) -> bool| {
        c.as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(f))
    };
    let polygon = |p: &JsonValue| all(p, &|ring| len(ring) >= 4);
    let coords = &geometry["coordinates"];
    match geometry.get("type").and_then(|t| t.as_str()) {
        Some("LineString") => len(coords) >= 2,
        Some("MultiLineString") => all(coords, &|l| len(l) >= 2),
        Some("Polygon") => polygon(coords),
        Some("MultiPolygon") => all(coords, &polygon),
        _ => true,
    }
}

/// Compute the simplification tolerance for a given zoom level
pub(crate) fn simplification_tolerance(layer_cfg: Option<&LayerConfig>, zoom: u8) -> Option<f64> {
    let cfg = layer_cfg?;
    let base_tolerance = cfg.simplify_tolerance?;
    // Scale tolerance: more simplification at lower zooms
    // At max_zoom, tolerance is the base value; at lower zooms it's larger
    Some(base_tolerance * (1 << (18u8.saturating_sub(zoom))) as f64)
}

/// Compute the set of property names to exclude at the given zoom level
pub(crate) fn compute_excluded_properties(
    layer_cfg: Option<&LayerConfig>,
    zoom: u8,
) -> HashSet<&str> {
    let mut excluded = HashSet::new();
    if let Some(cfg) = layer_cfg {
        if let Some(rules) = &cfg.property_rules {
            for rule in rules {
                if zoom < rule.below_zoom {
                    for prop in &rule.exclude {
                        excluded.insert(prop.as_str());
                    }
                }
            }
        }
    }
    excluded
}

/// Simplify a GeoJSON geometry using Douglas-Peucker algorithm
fn simplify_geometry(geometry: &JsonValue, tolerance: f64) -> JsonValue {
    let geom_type = geometry.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let coords = &geometry["coordinates"];

    match geom_type {
        "LineString" => {
            if let Some(ls) = parse_linestring(coords) {
                let simplified = ls.simplify(&tolerance);
                let new_coords: Vec<JsonValue> = simplified
                    .into_inner()
                    .into_iter()
                    .map(|c| serde_json::json!([c.x, c.y]))
                    .collect();
                serde_json::json!({"type": "LineString", "coordinates": new_coords})
            } else {
                geometry.clone()
            }
        }
        "MultiLineString" => {
            if let Some(lines) = coords.as_array() {
                let new_lines: Vec<JsonValue> = lines
                    .iter()
                    .filter_map(parse_linestring)
                    .map(|ls| {
                        let simplified = ls.simplify(&tolerance);
                        simplified
                            .into_inner()
                            .into_iter()
                            .map(|c| serde_json::json!([c.x, c.y]))
                            .collect::<Vec<_>>()
                    })
                    .map(JsonValue::Array)
                    .collect();
                serde_json::json!({"type": "MultiLineString", "coordinates": new_lines})
            } else {
                geometry.clone()
            }
        }
        "Polygon" => {
            if let Some(poly) = parse_polygon(coords) {
                let simplified = poly.simplify(&tolerance);
                let new_coords = polygon_to_json(&simplified);
                serde_json::json!({"type": "Polygon", "coordinates": new_coords})
            } else {
                geometry.clone()
            }
        }
        "MultiPolygon" => {
            if let Some(polygons) = coords.as_array() {
                let new_polys: Vec<JsonValue> = polygons
                    .iter()
                    .filter_map(parse_polygon)
                    .map(|poly| {
                        let simplified = poly.simplify(&tolerance);
                        JsonValue::Array(polygon_to_json(&simplified))
                    })
                    .collect();
                serde_json::json!({"type": "MultiPolygon", "coordinates": new_polys})
            } else {
                geometry.clone()
            }
        }
        // Points don't need simplification
        _ => geometry.clone(),
    }
}

fn parse_linestring(coords: &JsonValue) -> Option<LineString<f64>> {
    let points = coords.as_array()?;
    let coords: Vec<geo_types::Coord<f64>> = points
        .iter()
        .filter_map(|p| {
            Some(geo_types::Coord {
                x: p[0].as_f64()?,
                y: p[1].as_f64()?,
            })
        })
        .collect();
    if coords.len() >= 2 {
        Some(LineString::new(coords))
    } else {
        None
    }
}

fn parse_polygon(coords: &JsonValue) -> Option<Polygon<f64>> {
    let rings = coords.as_array()?;
    if rings.is_empty() {
        return None;
    }

    let exterior = parse_linestring(&rings[0])?;
    let interiors: Vec<LineString<f64>> = rings[1..].iter().filter_map(parse_linestring).collect();

    Some(Polygon::new(exterior, interiors))
}

fn polygon_to_json(poly: &Polygon<f64>) -> Vec<JsonValue> {
    let mut rings = Vec::new();

    let exterior: Vec<JsonValue> = poly
        .exterior()
        .0
        .iter()
        .map(|c| serde_json::json!([c.x, c.y]))
        .collect();
    rings.push(JsonValue::Array(exterior));

    for interior in poly.interiors() {
        let ring: Vec<JsonValue> = interior
            .0
            .iter()
            .map(|c| serde_json::json!([c.x, c.y]))
            .collect();
        rings.push(JsonValue::Array(ring));
    }

    rings
}

fn detect_geom_type(geometry: &JsonValue) -> GeomType {
    match geometry.get("type").and_then(|t| t.as_str()) {
        Some("Point") | Some("MultiPoint") => GeomType::Point,
        Some("LineString") | Some("MultiLineString") => GeomType::Linestring,
        Some("Polygon") | Some("MultiPolygon") => GeomType::Polygon,
        _ => GeomType::Unknown,
    }
}

fn encode_geometry(geometry: &JsonValue, tile_coord: &TileCoord) -> Result<Vec<u32>> {
    let geom_type = geometry.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let coords = &geometry["coordinates"];

    match geom_type {
        "Point" => encode_point(coords, tile_coord),
        "MultiPoint" => encode_multi_point(coords, tile_coord),
        "LineString" => encode_linestring(coords, tile_coord),
        "MultiLineString" => encode_multi_linestring(coords, tile_coord),
        "Polygon" => encode_polygon(coords, tile_coord),
        "MultiPolygon" => encode_multi_polygon(coords, tile_coord),
        _ => Ok(Vec::new()),
    }
}

fn to_tile_xy(lon: f64, lat: f64, tile_coord: &TileCoord) -> (i32, i32) {
    crate::tiles::world_to_tile_coords(lon, lat, tile_coord, EXTENT)
}

fn encode_point(coords: &JsonValue, tile_coord: &TileCoord) -> Result<Vec<u32>> {
    let lon = coords[0].as_f64().unwrap_or(0.0);
    let lat = coords[1].as_f64().unwrap_or(0.0);
    let (x, y) = to_tile_xy(lon, lat, tile_coord);

    Ok(vec![command(1, 1), zigzag(x), zigzag(y)])
}

fn encode_multi_point(coords: &JsonValue, tile_coord: &TileCoord) -> Result<Vec<u32>> {
    let points = coords.as_array().map(|a| a.as_slice()).unwrap_or(&[]);
    if points.is_empty() {
        return Ok(Vec::new());
    }

    let mut cmds = Vec::new();
    cmds.push(command(1, points.len() as u32)); // MoveTo, count=N

    let mut prev_x = 0i32;
    let mut prev_y = 0i32;

    for pt in points {
        let lon = pt[0].as_f64().unwrap_or(0.0);
        let lat = pt[1].as_f64().unwrap_or(0.0);
        let (x, y) = to_tile_xy(lon, lat, tile_coord);
        cmds.push(zigzag(x - prev_x));
        cmds.push(zigzag(y - prev_y));
        prev_x = x;
        prev_y = y;
    }

    Ok(cmds)
}

fn encode_linestring(coords: &JsonValue, tile_coord: &TileCoord) -> Result<Vec<u32>> {
    encode_ring(coords, tile_coord, false, &mut (0, 0))
}

/// Every part of a feature moves the same cursor: a part's MoveTo is
/// relative to where the previous part ended, as the MVT spec has it.
fn encode_multi_linestring(coords: &JsonValue, tile_coord: &TileCoord) -> Result<Vec<u32>> {
    let lines = coords.as_array().map(|a| a.as_slice()).unwrap_or(&[]);
    let mut cmds = Vec::new();
    let mut cursor = (0, 0);
    for line in lines {
        cmds.extend(encode_ring(line, tile_coord, false, &mut cursor)?);
    }
    Ok(cmds)
}

fn encode_polygon(coords: &JsonValue, tile_coord: &TileCoord) -> Result<Vec<u32>> {
    encode_polygon_rings(coords, tile_coord, &mut (0, 0))
}

fn encode_polygon_rings(
    coords: &JsonValue,
    tile_coord: &TileCoord,
    cursor: &mut (i32, i32),
) -> Result<Vec<u32>> {
    let rings = coords.as_array().map(|a| a.as_slice()).unwrap_or(&[]);
    let mut cmds = Vec::new();
    for ring in rings {
        cmds.extend(encode_ring(ring, tile_coord, true, cursor)?);
    }
    Ok(cmds)
}

fn encode_multi_polygon(coords: &JsonValue, tile_coord: &TileCoord) -> Result<Vec<u32>> {
    let polygons = coords.as_array().map(|a| a.as_slice()).unwrap_or(&[]);
    let mut cmds = Vec::new();
    let mut cursor = (0, 0);
    for polygon in polygons {
        cmds.extend(encode_polygon_rings(polygon, tile_coord, &mut cursor)?);
    }
    Ok(cmds)
}

/// One line or ring, its MoveTo relative to `cursor` (where the feature's
/// previous part ended), which is left at its last point.
fn encode_ring(
    coords: &JsonValue,
    tile_coord: &TileCoord,
    close: bool,
    cursor: &mut (i32, i32),
) -> Result<Vec<u32>> {
    let points = coords.as_array().map(|a| a.as_slice()).unwrap_or(&[]);
    if points.len() < 2 {
        return Ok(Vec::new());
    }

    let mut cmds = Vec::new();

    // MoveTo first point
    let lon = points[0][0].as_f64().unwrap_or(0.0);
    let lat = points[0][1].as_f64().unwrap_or(0.0);
    let (x, y) = to_tile_xy(lon, lat, tile_coord);

    cmds.push(command(1, 1)); // MoveTo
    cmds.push(zigzag(x - cursor.0));
    cmds.push(zigzag(y - cursor.1));

    let mut prev_x = x;
    let mut prev_y = y;

    // LineTo remaining points (skip last if closing, since ClosePath handles it)
    let end = if close {
        points.len() - 1
    } else {
        points.len()
    };
    let line_to_count = end - 1;

    if line_to_count > 0 {
        cmds.push(command(2, line_to_count as u32)); // LineTo

        for pt in &points[1..end] {
            let lon = pt[0].as_f64().unwrap_or(0.0);
            let lat = pt[1].as_f64().unwrap_or(0.0);
            let (x, y) = to_tile_xy(lon, lat, tile_coord);
            cmds.push(zigzag(x - prev_x));
            cmds.push(zigzag(y - prev_y));
            prev_x = x;
            prev_y = y;
        }
    }

    if close {
        cmds.push(command(7, 1)); // ClosePath
    }

    *cursor = (prev_x, prev_y);
    Ok(cmds)
}

/// MVT command encoding: id | count
pub(crate) fn command(id: u32, count: u32) -> u32 {
    (id & 0x7) | (count << 3)
}

/// ZigZag encoding for signed integers
pub(crate) fn zigzag(n: i32) -> u32 {
    ((n << 1) ^ (n >> 31)) as u32
}

fn value_to_string(v: &JsonValue) -> String {
    match v {
        JsonValue::String(s) => format!("s:{}", s),
        JsonValue::Number(n) => format!("n:{}", n),
        JsonValue::Bool(b) => format!("b:{}", b),
        _ => format!("o:{}", v),
    }
}

fn json_to_mvt_value(v: &JsonValue) -> Value {
    match v {
        JsonValue::String(s) => Value {
            string_value: Some(s.clone()),
            ..Default::default()
        },
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value {
                    int_value: Some(i),
                    ..Default::default()
                }
            } else if let Some(f) = n.as_f64() {
                Value {
                    double_value: Some(f),
                    ..Default::default()
                }
            } else {
                Value {
                    string_value: Some(n.to_string()),
                    ..Default::default()
                }
            }
        }
        JsonValue::Bool(b) => Value {
            bool_value: Some(*b),
            ..Default::default()
        },
        _ => Value {
            string_value: Some(v.to_string()),
            ..Default::default()
        },
    }
}

/// Decode an MVT geometry into its parts (a part per MoveTo), absolute tile
/// coordinates, for tests.
#[cfg(test)]
pub(crate) fn decode_geometry(geometry: &[u32]) -> Vec<Vec<(i32, i32)>> {
    let unzig = |v: u32| ((v >> 1) as i32) ^ -((v & 1) as i32);
    let mut parts: Vec<Vec<(i32, i32)>> = Vec::new();
    let (mut x, mut y) = (0i32, 0i32);
    let mut i = 0;
    while i < geometry.len() {
        let (id, count) = (geometry[i] & 7, geometry[i] >> 3);
        i += 1;
        match id {
            1 | 2 => {
                for _ in 0..count {
                    x += unzig(geometry[i]);
                    y += unzig(geometry[i + 1]);
                    i += 2;
                    if id == 1 {
                        parts.push(Vec::new());
                    }
                    parts.last_mut().expect("MoveTo first").push((x, y));
                }
            }
            _ => {}
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Read;

    // --- zigzag tests ---

    #[test]
    fn test_zigzag_zero() {
        assert_eq!(zigzag(0), 0);
    }

    #[test]
    fn test_zigzag_positive() {
        assert_eq!(zigzag(1), 2);
        assert_eq!(zigzag(2), 4);
        assert_eq!(zigzag(100), 200);
    }

    #[test]
    fn test_zigzag_negative() {
        assert_eq!(zigzag(-1), 1);
        assert_eq!(zigzag(-2), 3);
        assert_eq!(zigzag(-100), 199);
    }

    #[test]
    fn test_zigzag_large_values() {
        assert_eq!(zigzag(i32::MAX), u32::MAX - 1);
        assert_eq!(zigzag(i32::MIN), u32::MAX);
    }

    // --- command tests ---

    #[test]
    fn test_command_moveto() {
        // MoveTo (id=1), count=1
        let cmd = command(1, 1);
        assert_eq!(cmd & 0x7, 1); // id
        assert_eq!(cmd >> 3, 1); // count
    }

    #[test]
    fn test_command_lineto() {
        // LineTo (id=2), count=5
        let cmd = command(2, 5);
        assert_eq!(cmd & 0x7, 2);
        assert_eq!(cmd >> 3, 5);
    }

    #[test]
    fn test_command_closepath() {
        // ClosePath (id=7), count=1
        let cmd = command(7, 1);
        assert_eq!(cmd & 0x7, 7);
        assert_eq!(cmd >> 3, 1);
    }

    // --- detect_geom_type tests ---

    #[test]
    fn test_detect_geom_type_point() {
        let geom = json!({"type": "Point", "coordinates": [0.0, 0.0]});
        assert_eq!(detect_geom_type(&geom) as i32, GeomType::Point as i32);
    }

    #[test]
    fn test_detect_geom_type_multipoint() {
        let geom = json!({"type": "MultiPoint", "coordinates": [[0.0, 0.0]]});
        assert_eq!(detect_geom_type(&geom) as i32, GeomType::Point as i32);
    }

    #[test]
    fn test_detect_geom_type_linestring() {
        let geom = json!({"type": "LineString", "coordinates": [[0.0, 0.0], [1.0, 1.0]]});
        assert_eq!(detect_geom_type(&geom) as i32, GeomType::Linestring as i32);
    }

    #[test]
    fn test_detect_geom_type_polygon() {
        let geom = json!({"type": "Polygon", "coordinates": [[[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 0.0]]]});
        assert_eq!(detect_geom_type(&geom) as i32, GeomType::Polygon as i32);
    }

    #[test]
    fn test_detect_geom_type_unknown() {
        let geom = json!({"type": "GeometryCollection"});
        assert_eq!(detect_geom_type(&geom) as i32, GeomType::Unknown as i32);
    }

    #[test]
    fn test_detect_geom_type_missing_type() {
        let geom = json!({"coordinates": [0.0, 0.0]});
        assert_eq!(detect_geom_type(&geom) as i32, GeomType::Unknown as i32);
    }

    // --- json_to_mvt_value tests ---

    #[test]
    fn test_json_to_mvt_value_string() {
        let val = json_to_mvt_value(&json!("hello"));
        assert_eq!(val.string_value, Some("hello".to_string()));
        assert_eq!(val.int_value, None);
        assert_eq!(val.double_value, None);
        assert_eq!(val.bool_value, None);
    }

    #[test]
    fn test_json_to_mvt_value_integer() {
        let val = json_to_mvt_value(&json!(42));
        assert_eq!(val.int_value, Some(42));
        assert_eq!(val.string_value, None);
        assert_eq!(val.double_value, None);
    }

    #[test]
    fn test_json_to_mvt_value_float() {
        // Not 3.14: clippy denies approximations of PI, and the value is arbitrary
        let val = json_to_mvt_value(&json!(12.5));
        assert_eq!(val.double_value, Some(12.5));
        assert_eq!(val.int_value, None);
        assert_eq!(val.string_value, None);
    }

    #[test]
    fn test_json_to_mvt_value_bool_true() {
        let val = json_to_mvt_value(&json!(true));
        assert_eq!(val.bool_value, Some(true));
    }

    #[test]
    fn test_json_to_mvt_value_bool_false() {
        let val = json_to_mvt_value(&json!(false));
        assert_eq!(val.bool_value, Some(false));
    }

    #[test]
    fn test_json_to_mvt_value_null() {
        let val = json_to_mvt_value(&json!(null));
        // Null falls through to the catch-all, stored as string
        assert!(val.string_value.is_some());
    }

    // --- encode_tile tests ---

    #[test]
    fn test_encode_tile_point_feature() {
        let tile_coord = TileCoord { z: 0, x: 0, y: 0 };
        let feature = FeatureData {
            id: 1,
            geometry: json!({
                "type": "Point",
                "coordinates": [0.0, 0.0]
            }),
            properties: json!({"name": "test"}),
        };

        let mut features_by_layer = HashMap::new();
        features_by_layer.insert("test_layer".to_string(), vec![feature]);

        let result = encode_tile(&tile_coord, &features_by_layer).unwrap();
        // Should produce non-empty gzipped output
        assert!(!result.is_empty());
        // Gzip magic number check
        assert_eq!(result[0], 0x1f);
        assert_eq!(result[1], 0x8b);
    }

    #[test]
    fn test_encode_tile_empty_features() {
        let tile_coord = TileCoord { z: 0, x: 0, y: 0 };
        let features_by_layer: HashMap<String, Vec<FeatureData>> = HashMap::new();

        let result = encode_tile(&tile_coord, &features_by_layer).unwrap();
        // Even with no layers, should still produce valid gzipped output (empty tile)
        assert!(!result.is_empty());
    }

    #[test]
    fn test_encode_tile_multiple_properties() {
        let tile_coord = TileCoord {
            z: 10,
            x: 512,
            y: 340,
        };
        let feature = FeatureData {
            id: 42,
            geometry: json!({
                "type": "Point",
                "coordinates": [0.0, 51.5]
            }),
            properties: json!({"name": "London", "population": 9000000, "capital": true}),
        };

        let mut features_by_layer = HashMap::new();
        features_by_layer.insert("cities".to_string(), vec![feature]);

        let result = encode_tile(&tile_coord, &features_by_layer).unwrap();
        assert!(!result.is_empty());
        // Verify gzip header
        assert_eq!(result[0], 0x1f);
        assert_eq!(result[1], 0x8b);
    }

    // --- simplification tests ---

    #[test]
    fn test_simplify_geometry_point_unchanged() {
        let geom = json!({"type": "Point", "coordinates": [1.0, 2.0]});
        let result = simplify_geometry(&geom, 0.1);
        assert_eq!(result, geom);
    }

    #[test]
    fn test_simplify_geometry_linestring() {
        // A line with a slight deviation that should be simplified away
        let geom = json!({
            "type": "LineString",
            "coordinates": [[0.0, 0.0], [0.5, 0.001], [1.0, 0.0]]
        });
        let result = simplify_geometry(&geom, 0.01);
        let coords = result["coordinates"].as_array().unwrap();
        // With tolerance 0.01, the middle point (deviation 0.001) should be removed
        assert_eq!(coords.len(), 2);
    }

    #[test]
    fn test_simplify_geometry_polygon() {
        let geom = json!({
            "type": "Polygon",
            "coordinates": [[[0.0, 0.0], [1.0, 0.0], [1.0, 0.001], [1.0, 1.0], [0.0, 1.0], [0.0, 0.0]]]
        });
        let result = simplify_geometry(&geom, 0.01);
        let exterior = result["coordinates"][0].as_array().unwrap();
        // The near-collinear point should be simplified away
        assert!(exterior.len() < 6);
    }

    // --- property filtering tests ---

    #[test]
    fn test_compute_excluded_properties_none() {
        let excluded = compute_excluded_properties(None, 5);
        assert!(excluded.is_empty());
    }

    #[test]
    fn test_compute_excluded_properties_below_zoom() {
        use crate::config::PropertyRule;

        let cfg = LayerConfig {
            name: "test".to_string(),
            schema: None,
            table: "test".to_string(),
            geometry_column: None,
            id_column: None,
            srid: None,
            properties: None,
            filter: None,
            geometry_columns: None,
            simplify_tolerance: None,
            drop_rate: None,
            reduce_low_zooms: None,
            property_rules: Some(vec![PropertyRule {
                below_zoom: 10,
                exclude: vec!["description".to_string(), "metadata".to_string()],
            }]),
            generate_label_points: false,
            generate_boundary_lines: false,
            min_zoom: None,
            max_zoom: None,
            label_point_method: Default::default(),
            label_point_column: None,
            label_points: Vec::new(),
        };

        // At zoom 5 (below 10), properties should be excluded
        let excluded = compute_excluded_properties(Some(&cfg), 5);
        assert!(excluded.contains("description"));
        assert!(excluded.contains("metadata"));

        // At zoom 12 (above 10), nothing excluded
        let excluded = compute_excluded_properties(Some(&cfg), 12);
        assert!(excluded.is_empty());
    }

    #[test]
    fn test_encode_tile_with_property_filtering() {
        use crate::config::PropertyRule;

        let tile_coord = TileCoord { z: 5, x: 16, y: 16 };
        let feature = FeatureData {
            id: 1,
            geometry: json!({"type": "Point", "coordinates": [0.0, 0.0]}),
            properties: json!({"name": "test", "description": "long text", "metadata": "extra"}),
        };

        let cfg = LayerConfig {
            name: "layer".to_string(),
            schema: None,
            table: "test".to_string(),
            geometry_column: None,
            id_column: None,
            srid: None,
            properties: None,
            filter: None,
            geometry_columns: None,
            simplify_tolerance: None,
            drop_rate: None,
            reduce_low_zooms: None,
            property_rules: Some(vec![PropertyRule {
                below_zoom: 10,
                exclude: vec!["description".to_string(), "metadata".to_string()],
            }]),
            generate_label_points: false,
            generate_boundary_lines: false,
            min_zoom: None,
            max_zoom: None,
            label_point_method: Default::default(),
            label_point_column: None,
            label_points: Vec::new(),
        };

        let mut features_by_layer = HashMap::new();
        features_by_layer.insert("layer".to_string(), vec![feature]);

        let mut layer_configs: HashMap<String, &LayerConfig> = HashMap::new();
        layer_configs.insert("layer".to_string(), &cfg);

        // At zoom 5, description and metadata should be excluded
        let result =
            encode_tile_with_config(&tile_coord, &features_by_layer, &layer_configs).unwrap();
        assert!(!result.is_empty());
        // Verify it's valid gzip
        assert_eq!(result[0], 0x1f);
        assert_eq!(result[1], 0x8b);
    }

    // --- low-zoom reduction ---

    fn square_at(lon: f64, lat: f64, d: f64) -> JsonValue {
        json!({"type": "Polygon", "coordinates": [[
            [lon - d, lat - d], [lon + d, lat - d], [lon + d, lat + d], [lon - d, lat + d], [lon - d, lat - d]
        ]]})
    }

    #[test]
    fn tiny_means_under_one_unit_both_ways() {
        let z5 = TileCoord { z: 5, x: 16, y: 10 };
        let c = z5.bounds();
        let (lon, lat) = ((c.min_lon + c.max_lon) / 2.0, (c.min_lat + c.max_lat) / 2.0);
        // A unit at z5 is 11.25 / 4096 = 0.0027 degrees of longitude, and
        // 1/4096 of the tile's (smaller) span of latitude.
        let (ux, uy) = (
            (c.max_lon - c.min_lon) / 4096.0,
            (c.max_lat - c.min_lat) / 4096.0,
        );
        let rect = |lon: f64, lat: f64, units: f64| {
            let (dx, dy) = (ux * units / 2.0, uy * units / 2.0);
            json!({"type": "Polygon", "coordinates": [[
                [lon - dx, lat - dy], [lon + dx, lat - dy], [lon + dx, lat + dy], [lon - dx, lat + dy], [lon - dx, lat - dy]
            ]]})
        };
        let unit = ux;
        // (At the tile's middle latitude a Mercator unit is 1/4096 of its
        // latitude span to within 0.3%.)
        assert!(is_tiny(&rect(lon, lat, 0.8), &z5));
        // Straddling a unit boundary doesn't make it bigger.
        let edge = c.min_lon + ux * 100.0;
        assert!(is_tiny(&rect(edge, lat, 0.8), &z5));
        assert!(!is_tiny(&rect(lon, lat, 1.2), &z5));
        // One unit long in one direction is enough to keep it.
        let line =
            json!({"type": "LineString", "coordinates": [[lon, lat], [lon + unit * 1.5, lat]]});
        assert!(!is_tiny(&line, &z5));
        let short =
            json!({"type": "LineString", "coordinates": [[lon, lat], [lon + unit * 0.5, lat]]});
        assert!(is_tiny(&short, &z5));
    }

    #[test]
    fn tiny_measures_height_in_web_mercator() {
        // The z1 tile from the equator to 85°N: 1/4096 of its latitude span
        // is 0.0208°, which at 80°N draws over two tile units tall, and at
        // 1°N under half of one.
        let z1 = TileCoord { z: 1, x: 1, y: 0 };
        let b = z1.bounds();
        let linear_unit = (b.max_lat - b.min_lat) / 4096.0;
        let box_at = |lat: f64, height: f64| {
            json!({"type": "Polygon", "coordinates": [[
                [10.0, lat], [10.001, lat], [10.001, lat + height], [10.0, lat + height], [10.0, lat]
            ]]})
        };
        assert!(!is_tiny(&box_at(80.0, linear_unit * 0.8), &z1));
        assert!(is_tiny(&box_at(1.0, linear_unit * 0.8), &z1));
        // 0.8 units tall in Mercator, at 80°N: world y to latitude
        let lat_of = |wy: f64| {
            (std::f64::consts::PI * (1.0 - 2.0 * wy))
                .sinh()
                .atan()
                .to_degrees()
        };
        let (_, wy) = crate::tiles::lonlat_to_world(10.0, 80.0);
        let top = lat_of(wy - 0.8 / (2.0 * 4096.0));
        assert!(is_tiny(&box_at(80.0, top - 80.0), &z1));
        let top = lat_of(wy - 1.2 / (2.0 * 4096.0));
        assert!(!is_tiny(&box_at(80.0, top - 80.0), &z1));
    }

    #[test]
    fn reduced_layers_drop_tiny_polygons_and_report_empty_tiles() {
        let tile = TileCoord { z: 5, x: 16, y: 10 };
        let c = tile.bounds();
        let (lon, lat) = ((c.min_lon + c.max_lon) / 2.0, (c.min_lat + c.max_lat) / 2.0);
        let tiny = make_feature(square_at(lon + 0.0001, lat + 0.0001, 0.00002));
        let big = make_feature(square_at(lon, lat, 0.5));
        let mut features = HashMap::new();
        features.insert("lots".to_string(), vec![tiny.clone()]);
        let reduced: HashSet<String> = ["lots".to_string()].into();
        let none = HashMap::new();
        // Only a tiny polygon: nothing to draw.
        assert!(encode_tile_layers(&tile, &features, &none, &reduced)
            .unwrap()
            .is_none());
        // Not reduced: drawn as before.
        assert!(encode_tile_layers(&tile, &features, &none, &HashSet::new())
            .unwrap()
            .is_some());
        // With a real polygon next to it, only that one is drawn.
        features.insert("lots".to_string(), vec![tiny, big]);
        let data = encode_tile_layers(&tile, &features, &none, &reduced)
            .unwrap()
            .unwrap();
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(data.as_slice())
            .read_to_end(&mut raw)
            .unwrap();
        let decoded = Tile::decode(raw.as_slice()).unwrap();
        assert_eq!(decoded.layers[0].features.len(), 1);
    }

    #[test]
    fn simplified_rings_fall_back_when_they_collapse() {
        assert!(rings_intact(&square_at(0.0, 0.0, 1.0)));
        let degenerate = json!({"type": "Polygon", "coordinates": [[[0.0, 0.0], [0.0, 0.0]]]});
        assert!(!rings_intact(&degenerate));
        let multi = json!({"type": "MultiPolygon", "coordinates": [
            square_at(0.0, 0.0, 1.0)["coordinates"].clone(),
            [[[0.0, 0.0], [1.0, 1.0], [0.0, 0.0]]]
        ]});
        assert!(!rings_intact(&multi));
        let line = json!({"type": "LineString", "coordinates": [[0.0, 0.0], [1.0, 1.0]]});
        assert!(rings_intact(&line));
    }

    #[test]
    fn multi_geometries_lose_only_their_tiny_parts() {
        let tile = TileCoord { z: 5, x: 16, y: 10 };
        let c = tile.bounds();
        let (lon, lat) = ((c.min_lon + c.max_lon) / 2.0, (c.min_lat + c.max_lat) / 2.0);
        let part = |d: f64| square_at(lon, lat, d)["coordinates"].clone();
        let multi = json!({"type": "MultiPolygon", "coordinates": [part(0.5), part(0.00001)]});
        let reduced = reduce_geometry(&multi, &tile, true).unwrap();
        assert_eq!(
            reduced["coordinates"].as_array().unwrap().len(),
            1,
            "{reduced}"
        );
        let all_tiny =
            json!({"type": "MultiPolygon", "coordinates": [part(0.00001), part(0.00002)]});
        assert!(reduce_geometry(&all_tiny, &tile, true).is_none());
    }

    #[test]
    fn simplification_is_the_same_in_every_tile_it_crosses() {
        // A wiggly line from one z4 tile row into the next: both tiles must
        // draw the same simplified line, or their shared edge cracks.
        let coords: Vec<JsonValue> = (0..400)
            .map(|i| json!([10.0 + (i % 2) as f64 * 0.003, 30.0 + i as f64 * 0.1]))
            .collect();
        let line = json!({"type": "LineString", "coordinates": coords});
        let south = tiles_at(30.0);
        let north = tiles_at(60.0);
        assert_ne!(south.y, north.y);
        let a = reduce_geometry(&line, &south, true).unwrap();
        let b = reduce_geometry(&line, &north, true).unwrap();
        assert_eq!(a, b);
        assert!(a["coordinates"].as_array().unwrap().len() < 400);
    }

    fn tiles_at(lat: f64) -> TileCoord {
        let b = crate::postgis::Bounds {
            min_lon: 10.0,
            min_lat: lat,
            max_lon: 10.0,
            max_lat: lat,
        };
        crate::tiles::tiles_for_bounds(&b, 4, 4).remove(0)
    }

    #[test]
    fn mercator_round_trips() {
        for lat in [-80.0, -45.5, 0.0, 12.25, 60.0, 85.0] {
            assert!((mercator_lat(mercator_y(lat)) - lat).abs() < 1e-9, "{lat}");
        }
    }

    #[test]
    fn reduced_layers_simplify_to_a_tile_unit() {
        let tile = TileCoord { z: 3, x: 4, y: 2 };
        let c = tile.bounds();
        let lat = (c.min_lat + c.max_lat) / 2.0;
        // A line of 2,000 nearly collinear points across the tile.
        let coords: Vec<JsonValue> = (0..2000)
            .map(|i| {
                let t = i as f64 / 1999.0;
                json!([
                    c.min_lon + t * (c.max_lon - c.min_lon),
                    lat + (i % 2) as f64 * 1e-6
                ])
            })
            .collect();
        let line = make_feature(json!({"type": "LineString", "coordinates": coords}));
        let features: HashMap<String, Vec<FeatureData>> =
            [("roads".to_string(), vec![line])].into();
        let reduced: HashSet<String> = ["roads".to_string()].into();
        let none = HashMap::new();
        let geometry_len = |data: Vec<u8>| {
            let mut raw = Vec::new();
            flate2::read::GzDecoder::new(data.as_slice())
                .read_to_end(&mut raw)
                .unwrap();
            Tile::decode(raw.as_slice()).unwrap().layers[0].features[0]
                .geometry
                .len()
        };
        let small = geometry_len(
            encode_tile_layers(&tile, &features, &none, &reduced)
                .unwrap()
                .unwrap(),
        );
        let full = geometry_len(
            encode_tile_layers(&tile, &features, &none, &HashSet::new())
                .unwrap()
                .unwrap(),
        );
        // Within a unit of a straight line: just the two ends survive.
        assert!(small < 10, "{small} commands");
        assert!(full > 3000, "{full} commands");
    }

    // --- geometry encoding tests ---

    fn make_feature(geom: JsonValue) -> FeatureData {
        FeatureData {
            id: 1,
            geometry: geom,
            properties: json!({}),
        }
    }

    fn encode_feature_tile(geom: JsonValue) -> Vec<u8> {
        let tile_coord = TileCoord { z: 0, x: 0, y: 0 };
        let mut features_by_layer = HashMap::new();
        features_by_layer.insert("test".to_string(), vec![make_feature(geom)]);
        encode_tile(&tile_coord, &features_by_layer).unwrap()
    }

    #[test]
    fn test_encode_tile_linestring() {
        let geom = json!({
            "type": "LineString",
            "coordinates": [[0.0, 0.0], [10.0, 10.0], [20.0, 0.0]]
        });
        let result = encode_feature_tile(geom);
        assert!(!result.is_empty());
        assert_eq!(result[0], 0x1f);
    }

    #[test]
    fn test_encode_tile_polygon() {
        let geom = json!({
            "type": "Polygon",
            "coordinates": [[[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0], [0.0, 0.0]]]
        });
        let result = encode_feature_tile(geom);
        assert!(!result.is_empty());
        assert_eq!(result[0], 0x1f);
    }

    #[test]
    fn test_encode_tile_multipoint() {
        let geom = json!({
            "type": "MultiPoint",
            "coordinates": [[0.0, 0.0], [10.0, 10.0]]
        });
        let result = encode_feature_tile(geom);
        assert!(!result.is_empty());
    }

    #[test]
    fn test_encode_tile_multilinestring() {
        let geom = json!({
            "type": "MultiLineString",
            "coordinates": [
                [[0.0, 0.0], [10.0, 10.0]],
                [[20.0, 20.0], [30.0, 30.0]]
            ]
        });
        let result = encode_feature_tile(geom);
        assert!(!result.is_empty());
    }

    #[test]
    fn test_encode_tile_multipolygon() {
        let geom = json!({
            "type": "MultiPolygon",
            "coordinates": [
                [[[0.0, 0.0], [5.0, 0.0], [5.0, 5.0], [0.0, 0.0]]],
                [[[10.0, 10.0], [15.0, 10.0], [15.0, 15.0], [10.0, 10.0]]]
            ]
        });
        let result = encode_feature_tile(geom);
        assert!(!result.is_empty());
    }

    #[test]
    fn test_encode_tile_polygon_with_hole() {
        let geom = json!({
            "type": "Polygon",
            "coordinates": [
                [[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0], [0.0, 0.0]],
                [[5.0, 5.0], [15.0, 5.0], [15.0, 15.0], [5.0, 15.0], [5.0, 5.0]]
            ]
        });
        let result = encode_feature_tile(geom);
        assert!(!result.is_empty());
    }

    #[test]
    fn every_part_moves_from_where_the_last_one_ended() {
        // A hole's MoveTo is relative to the end of the shell: decoded, both
        // rings land where they were drawn.
        let tile = TileCoord { z: 0, x: 0, y: 0 };
        let geom = json!({"type": "Polygon", "coordinates": [
            [[-90.0, -45.0], [90.0, -45.0], [90.0, 45.0], [-90.0, 45.0], [-90.0, -45.0]],
            [[-45.0, -20.0], [-45.0, 20.0], [45.0, 20.0], [45.0, -20.0], [-45.0, -20.0]]
        ]});
        let cmds = encode_geometry(&geom, &tile).unwrap();
        let parts = decode_geometry(&cmds);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1][0], to_tile_xy(-45.0, -20.0, &tile));
        assert_eq!(parts[1][2], to_tile_xy(45.0, 20.0, &tile));
        let multi = json!({"type": "MultiLineString", "coordinates": [
            [[0.0, 0.0], [10.0, 10.0]], [[20.0, 20.0], [30.0, 30.0]]
        ]});
        let parts = decode_geometry(&encode_geometry(&multi, &tile).unwrap());
        assert_eq!(parts[1][0], to_tile_xy(20.0, 20.0, &tile));
        // Every polygon of a multipolygon, and every ring of each
        let square = |x: f64, y: f64, d: f64| {
            json!([[x, y], [x + d, y], [x + d, y + d], [x, y + d], [x, y]])
        };
        let multi = json!({"type": "MultiPolygon", "coordinates": [
            [square(-100.0, -40.0, 60.0), square(-90.0, -30.0, 10.0)],
            [square(20.0, 10.0, 50.0)]
        ]});
        let parts = decode_geometry(&encode_geometry(&multi, &tile).unwrap());
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[1][0], to_tile_xy(-90.0, -30.0, &tile));
        assert_eq!(parts[2][0], to_tile_xy(20.0, 10.0, &tile));
        assert_eq!(parts[2][2], to_tile_xy(70.0, 60.0, &tile));
    }

    #[test]
    fn test_encode_tile_unknown_geom_type() {
        let geom = json!({
            "type": "GeometryCollection",
            "geometries": []
        });
        // Should produce a tile but with no features (unknown geometry type gives empty commands)
        let tile_coord = TileCoord { z: 0, x: 0, y: 0 };
        let mut features_by_layer = HashMap::new();
        features_by_layer.insert("test".to_string(), vec![make_feature(geom)]);
        let result = encode_tile(&tile_coord, &features_by_layer).unwrap();
        // Should still be valid gzip even if empty
        assert!(!result.is_empty());
    }

    #[test]
    fn test_encode_tile_empty_coordinates() {
        // Linestring with too few points should produce empty geometry
        let geom = json!({
            "type": "LineString",
            "coordinates": [[0.0, 0.0]]
        });
        let tile_coord = TileCoord { z: 0, x: 0, y: 0 };
        let mut features_by_layer = HashMap::new();
        features_by_layer.insert("test".to_string(), vec![make_feature(geom)]);
        let result = encode_tile(&tile_coord, &features_by_layer).unwrap();
        assert!(!result.is_empty());
    }

    #[test]
    fn test_encode_tile_multiple_layers() {
        let tile_coord = TileCoord { z: 5, x: 16, y: 16 };
        let feature_a = FeatureData {
            id: 1,
            geometry: json!({"type": "Point", "coordinates": [0.0, 0.0]}),
            properties: json!({"name": "a"}),
        };
        let feature_b = FeatureData {
            id: 2,
            geometry: json!({"type": "Point", "coordinates": [1.0, 1.0]}),
            properties: json!({"type": "b"}),
        };

        let mut features_by_layer = HashMap::new();
        features_by_layer.insert("layer_a".to_string(), vec![feature_a]);
        features_by_layer.insert("layer_b".to_string(), vec![feature_b]);

        let result = encode_tile(&tile_coord, &features_by_layer).unwrap();
        assert!(!result.is_empty());
    }

    // --- value_to_string tests ---

    #[test]
    fn test_value_to_string_variants() {
        assert_eq!(value_to_string(&json!("hello")), "s:hello");
        assert_eq!(value_to_string(&json!(42)), "n:42");
        assert_eq!(value_to_string(&json!(true)), "b:true");
        assert_eq!(value_to_string(&json!(null)), "o:null");
    }

    // --- parse_linestring tests ---

    #[test]
    fn test_parse_linestring_valid() {
        let coords = json!([[0.0, 0.0], [1.0, 1.0], [2.0, 0.0]]);
        let ls = parse_linestring(&coords);
        assert!(ls.is_some());
        assert_eq!(ls.unwrap().0.len(), 3);
    }

    #[test]
    fn test_parse_linestring_too_few_points() {
        let coords = json!([[0.0, 0.0]]);
        assert!(parse_linestring(&coords).is_none());
    }

    #[test]
    fn test_parse_linestring_not_array() {
        let coords = json!("not an array");
        assert!(parse_linestring(&coords).is_none());
    }

    #[test]
    fn test_parse_linestring_empty() {
        let coords = json!([]);
        assert!(parse_linestring(&coords).is_none());
    }

    // --- parse_polygon tests ---

    #[test]
    fn test_parse_polygon_valid() {
        let coords = json!([[[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 0.0]]]);
        let poly = parse_polygon(&coords);
        assert!(poly.is_some());
    }

    #[test]
    fn test_parse_polygon_with_hole() {
        let coords = json!([
            [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 0.0]],
            [[2.0, 2.0], [8.0, 2.0], [8.0, 8.0], [2.0, 2.0]]
        ]);
        let poly = parse_polygon(&coords);
        assert!(poly.is_some());
        assert_eq!(poly.unwrap().interiors().len(), 1);
    }

    #[test]
    fn test_parse_polygon_empty_rings() {
        let coords = json!([]);
        assert!(parse_polygon(&coords).is_none());
    }

    #[test]
    fn test_parse_polygon_not_array() {
        let coords = json!(42);
        assert!(parse_polygon(&coords).is_none());
    }

    // --- simplification tolerance ---

    #[test]
    fn test_simplification_tolerance_none_config() {
        assert_eq!(simplification_tolerance(None, 10), None);
    }

    #[test]
    fn test_simplification_tolerance_no_tolerance_set() {
        let cfg = LayerConfig {
            name: "test".to_string(),
            schema: None,
            table: "test".to_string(),
            geometry_column: None,
            id_column: None,
            srid: None,
            properties: None,
            filter: None,
            geometry_columns: None,
            simplify_tolerance: None,
            drop_rate: None,
            reduce_low_zooms: None,
            property_rules: None,
            generate_label_points: false,
            generate_boundary_lines: false,
            min_zoom: None,
            max_zoom: None,
            label_point_method: Default::default(),
            label_point_column: None,
            label_points: Vec::new(),
        };
        assert_eq!(simplification_tolerance(Some(&cfg), 10), None);
    }

    #[test]
    fn test_simplification_tolerance_scales_by_zoom() {
        let cfg = LayerConfig {
            name: "test".to_string(),
            schema: None,
            table: "test".to_string(),
            geometry_column: None,
            id_column: None,
            srid: None,
            properties: None,
            filter: None,
            geometry_columns: None,
            simplify_tolerance: Some(0.001),
            drop_rate: None,
            reduce_low_zooms: None,
            property_rules: None,
            generate_label_points: false,
            generate_boundary_lines: false,
            min_zoom: None,
            max_zoom: None,
            label_point_method: Default::default(),
            label_point_column: None,
            label_points: Vec::new(),
        };

        let low_zoom = simplification_tolerance(Some(&cfg), 5).unwrap();
        let high_zoom = simplification_tolerance(Some(&cfg), 15).unwrap();
        // Lower zoom should have higher tolerance (more simplification)
        assert!(low_zoom > high_zoom);
    }

    // --- simplify_geometry edge cases ---

    #[test]
    fn test_simplify_multilinestring() {
        let geom = json!({
            "type": "MultiLineString",
            "coordinates": [
                [[0.0, 0.0], [0.5, 0.001], [1.0, 0.0]],
                [[2.0, 2.0], [2.5, 2.001], [3.0, 2.0]]
            ]
        });
        let result = simplify_geometry(&geom, 0.01);
        assert_eq!(result["type"], "MultiLineString");
        let lines = result["coordinates"].as_array().unwrap();
        // Each line should be simplified
        for line in lines {
            assert_eq!(line.as_array().unwrap().len(), 2);
        }
    }

    #[test]
    fn test_simplify_multipolygon() {
        let geom = json!({
            "type": "MultiPolygon",
            "coordinates": [
                [[[0.0, 0.0], [1.0, 0.0], [1.0, 0.001], [1.0, 1.0], [0.0, 1.0], [0.0, 0.0]]]
            ]
        });
        let result = simplify_geometry(&geom, 0.01);
        assert_eq!(result["type"], "MultiPolygon");
    }

    // --- compute_excluded_properties with multiple rules ---

    #[test]
    fn test_compute_excluded_properties_multiple_rules() {
        use crate::config::PropertyRule;

        let cfg = LayerConfig {
            name: "test".to_string(),
            schema: None,
            table: "test".to_string(),
            geometry_column: None,
            id_column: None,
            srid: None,
            properties: None,
            filter: None,
            geometry_columns: None,
            simplify_tolerance: None,
            drop_rate: None,
            reduce_low_zooms: None,
            property_rules: Some(vec![
                PropertyRule {
                    below_zoom: 5,
                    exclude: vec!["metadata".to_string()],
                },
                PropertyRule {
                    below_zoom: 10,
                    exclude: vec!["description".to_string()],
                },
            ]),
            generate_label_points: false,
            generate_boundary_lines: false,
            min_zoom: None,
            max_zoom: None,
            label_point_method: Default::default(),
            label_point_column: None,
            label_points: Vec::new(),
        };

        // At zoom 3 (below both thresholds): both excluded
        let excluded = compute_excluded_properties(Some(&cfg), 3);
        assert!(excluded.contains("metadata"));
        assert!(excluded.contains("description"));

        // At zoom 7 (above 5, below 10): only description excluded
        let excluded = compute_excluded_properties(Some(&cfg), 7);
        assert!(!excluded.contains("metadata"));
        assert!(excluded.contains("description"));

        // At zoom 12 (above both): none excluded
        let excluded = compute_excluded_properties(Some(&cfg), 12);
        assert!(excluded.is_empty());
    }

    #[test]
    fn test_compute_excluded_properties_no_rules() {
        let cfg = LayerConfig {
            name: "test".to_string(),
            schema: None,
            table: "test".to_string(),
            geometry_column: None,
            id_column: None,
            srid: None,
            properties: None,
            filter: None,
            geometry_columns: None,
            simplify_tolerance: None,
            drop_rate: None,
            reduce_low_zooms: None,
            property_rules: None,
            generate_label_points: false,
            generate_boundary_lines: false,
            min_zoom: None,
            max_zoom: None,
            label_point_method: Default::default(),
            label_point_column: None,
            label_points: Vec::new(),
        };

        let excluded = compute_excluded_properties(Some(&cfg), 0);
        assert!(excluded.is_empty());
    }

    // --- json_to_mvt_value edge cases ---

    #[test]
    fn test_json_to_mvt_value_array() {
        let val = json_to_mvt_value(&json!([1, 2, 3]));
        // Arrays fall through to string representation
        assert!(val.string_value.is_some());
    }

    #[test]
    fn test_json_to_mvt_value_object() {
        let val = json_to_mvt_value(&json!({"key": "value"}));
        assert!(val.string_value.is_some());
    }

    #[test]
    fn test_json_to_mvt_value_negative_integer() {
        let val = json_to_mvt_value(&json!(-42));
        assert_eq!(val.int_value, Some(-42));
    }

    #[test]
    fn test_json_to_mvt_value_zero() {
        let val = json_to_mvt_value(&json!(0));
        assert_eq!(val.int_value, Some(0));
    }

    // --- detect_geom_type additional ---

    #[test]
    fn test_detect_geom_type_multilinestring() {
        let geom = json!({"type": "MultiLineString"});
        assert_eq!(detect_geom_type(&geom) as i32, GeomType::Linestring as i32);
    }

    #[test]
    fn test_detect_geom_type_multipolygon() {
        let geom = json!({"type": "MultiPolygon"});
        assert_eq!(detect_geom_type(&geom) as i32, GeomType::Polygon as i32);
    }
}
