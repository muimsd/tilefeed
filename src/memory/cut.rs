//! Cutting one tile out of a [`Store`]: choosing its features, clipping them
//! to the tile and its buffer, simplifying and encoding them, and taking
//! features out of a tile that comes out too big.
//!
//! The rules are the native encoder's (`mvt::encode_tile_layers`), so a tile
//! holds the same features and properties whichever backend drew it: the
//! same layers per zoom, point thinning by id below the base zoom, tiny
//! lines and polygons dropped at reduced zooms, properties excluded by
//! `property_rules`, `simplify_tolerance` scaled per zoom. What differs is
//! listed in `docs/memory-backend.md`: geometries are clipped to the tile
//! plus `buffer`, and polygon rings are wound as the MVT spec says.

use std::collections::HashMap;

use anyhow::Result;
use geo::{LineString, Simplify};

use super::clip::{self, Rect};
use super::store::{Kind, PropValue, Row, Store, HIT_GEOM, HIT_LABEL, NONE};
use crate::config::{SourceConfig, TinyPolygons};
use crate::mvt::vector_tile::tile::{Feature, GeomType, Layer, Value};
use crate::mvt::vector_tile::Tile;
use crate::mvt::{command, zigzag, EXTENT};
use crate::tiles::TileCoord;

/// How far past a tile's edge (in world coordinates, about 4 cm on the
/// ground) a geometry still counts as touching it. `ST_Intersects` counts a
/// geometry on the edge, and projecting both to Web Mercator can move either
/// by a rounding error.
pub(crate) const EDGE_EPS: f64 = 1e-15;

/// The most rounds of dropping and simplifying a too-big tile goes through.
const MAX_ROUNDS: u32 = 10;

/// One tile layer at one zoom: what it is called and how its features drop
/// properties and simplify.
pub(crate) struct TileLayerPlan {
    pub name: String,
    /// Interned keys `property_rules` leave out at this zoom.
    excluded: Vec<u32>,
    /// `simplify_tolerance`, scaled for the zoom, in degrees.
    tolerance_deg: Option<f64>,
}

/// A loaded layer at one zoom.
pub(crate) struct LayerPlan {
    /// Drawn at this zoom.
    active: bool,
    /// Drawn at a deeper zoom: the walk goes on below a tile it touches.
    descend: bool,
    base: TileLayerPlan,
    labels: Vec<TileLayerPlan>,
    boundary: Option<TileLayerPlan>,
    point_keep: Option<f64>,
    reduce: bool,
}

/// Size limits a tile is held to.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub max_bytes: usize,
    pub max_features: usize,
}

/// Everything that is the same for every tile of a zoom.
pub(crate) struct ZoomPlan {
    layers: Vec<LayerPlan>,
    buffer: f64,
    limits: Limits,
    /// Below the source's max zoom: at max zoom nothing is ever dropped.
    can_drop: bool,
    tiny: TinyPolygons,
}

impl ZoomPlan {
    pub fn new(source: &SourceConfig, store: &Store, z: u8) -> Self {
        let layers = store
            .layers
            .iter()
            .map(|data| {
                let layer = &source.layers[data.cfg];
                let (min, max) = source.layer_zoom_range(layer);
                let active = (min..=max).contains(&z);
                let excluded = crate::mvt::compute_excluded_properties(Some(layer), z)
                    .into_iter()
                    .filter_map(|k| store.interner.key_id(k))
                    .collect();
                let plain = |name: String| TileLayerPlan {
                    name,
                    excluded: Vec::new(),
                    tolerance_deg: None,
                };
                // Derived layers have no layer config of their own in the
                // native encoder: no property rules, no configured tolerance.
                let mut labels = Vec::new();
                let mut boundary = None;
                for (name, derived) in layer.derived_layers() {
                    match derived {
                        crate::config::DerivedGeomType::LabelPoint(_) => labels.push(plain(name)),
                        crate::config::DerivedGeomType::BoundaryLine => {
                            boundary = Some(plain(name))
                        }
                    }
                }
                LayerPlan {
                    active,
                    descend: max > z,
                    base: TileLayerPlan {
                        name: layer.name.clone(),
                        excluded,
                        tolerance_deg: crate::mvt::simplification_tolerance(Some(layer), z),
                    },
                    labels,
                    boundary,
                    point_keep: source.point_keep_fraction(layer, z),
                    reduce: source.reduces_at_zoom(layer, z),
                }
            })
            .collect();
        let limits = Limits {
            max_bytes: source
                .memory
                .max_tile_bytes
                .unwrap_or(crate::config::DEFAULT_MAX_TILE_BYTES) as usize,
            max_features: source
                .memory
                .max_tile_features
                .unwrap_or(crate::config::DEFAULT_MAX_TILE_FEATURES)
                as usize,
        };
        Self {
            layers,
            buffer: source.memory_buffer_units(),
            limits,
            can_drop: z < source.max_zoom,
            tiny: source.memory.tiny_polygons.unwrap_or_default(),
        }
    }
}

/// How a tile's rows are chosen.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Select {
    /// Through the store's index, testing each candidate exactly.
    Index,
    /// Every row of the store, as PostGIS marked it (a per-tile load).
    Hits,
}

/// One tile, cut.
#[derive(Debug, Default)]
pub(crate) struct Cut {
    /// The gzipped tile, `None` when nothing is drawn.
    pub data: Option<Vec<u8>>,
    /// Some layer drawn deeper has a feature here.
    pub descend: bool,
    pub features: usize,
    /// Features taken out to bring the tile within its limits.
    pub dropped: usize,
    /// The tile went over a limit and was reduced.
    pub reduced: bool,
    /// Still over a limit after every round (or at max zoom, where nothing
    /// is dropped): written as it is.
    pub oversize: bool,
    /// The most memory cutting it held at once: the selected rows, the
    /// encoded features, the protobuf and the gzipped tile (and the previous
    /// round's tile, while reducing).
    pub work: usize,
}

/// Bytes the encoded layers hold, as allocated.
fn layers_bytes(layers: &[Layer]) -> usize {
    let mut bytes = std::mem::size_of_val(layers);
    for l in layers {
        bytes += l.name.capacity()
            + l.features.capacity() * std::mem::size_of::<Feature>()
            + l.keys.capacity() * std::mem::size_of::<String>()
            + l.values.capacity() * std::mem::size_of::<Value>();
        for f in &l.features {
            bytes += (f.tags.capacity() + f.geometry.capacity()) * 4;
        }
        bytes += l.keys.iter().map(String::capacity).sum::<usize>();
        bytes += l
            .values
            .iter()
            .filter_map(|v| v.string_value.as_ref().map(String::capacity))
            .sum::<usize>();
    }
    bytes
}

/// The rows of one layer in a tile, with which of their geometries hit it.
struct Hit {
    row: u32,
    geom: bool,
    label: bool,
}

/// Cut `tile`.
pub(crate) fn cut(store: &Store, plan: &ZoomPlan, tile: TileCoord, select: Select) -> Result<Cut> {
    let hits = select_rows(store, plan, tile, select);
    let hits_bytes = hits
        .iter()
        .map(|h| h.capacity() * std::mem::size_of::<Hit>())
        .sum::<usize>()
        + hits.capacity() * std::mem::size_of::<Vec<Hit>>();
    let descend = hits
        .iter()
        .zip(&plan.layers)
        .any(|(h, l)| l.descend && !h.is_empty());
    let mut cut = Cut {
        descend,
        work: hits_bytes,
        ..Default::default()
    };
    if !plan.layers.iter().any(|l| l.active) {
        return Ok(cut);
    }
    let ctx = TileCtx::new(tile, plan.buffer);
    let firsts = first_points(store, plan, &hits, tile);

    let mut round = 0;
    let mut first_count = None;
    // The last attempt that drew something: a round that would leave the
    // tile empty is not taken.
    let mut last: Option<(Vec<u8>, usize)> = None;
    loop {
        let gen = Generalize::round(round);
        let (layers, count) = encode_layers(store, plan, &hits, &firsts, &ctx, &gen);
        let first = *first_count.get_or_insert(count);
        if layers.is_empty() {
            if let Some((data, count)) = last.take() {
                cut.oversize = true;
                return Ok(cut.finish(data, count, first, round > 1));
            }
            return Ok(cut);
        }
        let held = hits_bytes + layers_bytes(&layers);
        let tile_pb = Tile { layers };
        let encoded = prost::Message::encoded_len(&tile_pb);
        let data = crate::mvt::gzip_tile(tile_pb)?;
        let previous = last.as_ref().map_or(0, |(d, _)| d.capacity());
        cut.work = cut.work.max(held + encoded + data.capacity() + previous);
        let over = data.len() > plan.limits.max_bytes || count > plan.limits.max_features;
        if over && plan.can_drop && round < MAX_ROUNDS {
            last = Some((data, count));
            round += 1;
            continue;
        }
        // Nothing is dropped at max zoom; whether it is over is still
        // worth knowing.
        cut.oversize = over;
        return Ok(cut.finish(data, count, first, round > 0));
    }
}

/// Whether a walk goes below `tile`, as [`cut`] decides it, without
/// drawing the tile: for a zoom a resumed build already has.
pub(crate) fn descends(store: &Store, plan: &ZoomPlan, tile: TileCoord) -> bool {
    select_rows(store, plan, tile, Select::Index)
        .iter()
        .zip(&plan.layers)
        .any(|(h, l)| l.descend && !h.is_empty())
}

impl Cut {
    fn finish(mut self, data: Vec<u8>, count: usize, first: usize, reduced: bool) -> Self {
        self.features = count;
        self.dropped = first - count;
        self.reduced = reduced;
        self.data = Some(data);
        self
    }
}

/// The square a row must touch to be in `tile`, in world coordinates.
pub(crate) fn tile_rect(tile: TileCoord) -> Rect {
    let n = (1u64 << tile.z) as f64;
    [
        f64::from(tile.x) / n - EDGE_EPS,
        f64::from(tile.y) / n - EDGE_EPS,
        f64::from(tile.x + 1) / n + EDGE_EPS,
        f64::from(tile.y + 1) / n + EDGE_EPS,
    ]
}

/// The rows of each loaded layer that touch the tile, in load order.
fn select_rows(store: &Store, plan: &ZoomPlan, tile: TileCoord, select: Select) -> Vec<Vec<Hit>> {
    let mut hits: Vec<Vec<Hit>> = store.layers.iter().map(|_| Vec::new()).collect();
    match select {
        Select::Hits => {
            for (l, data) in store.layers.iter().enumerate() {
                for (i, row) in data.rows.iter().enumerate() {
                    if row.hits != 0 {
                        hits[l].push(Hit {
                            row: i as u32,
                            geom: row.hits & HIT_GEOM != 0,
                            label: row.hits & HIT_LABEL != 0,
                        });
                    }
                }
            }
        }
        Select::Index => {
            let Some(index) = &store.index else {
                return hits;
            };
            let rect = tile_rect(tile);
            let envelope = rstar::AABB::from_corners([rect[0], rect[1]], [rect[2], rect[3]]);
            let mut found: Vec<(u16, u32, u8)> = Vec::new();
            for e in index.locate_in_envelope_intersecting(&envelope) {
                let lp = &plan.layers[e.layer as usize];
                if !lp.active && !lp.descend {
                    continue;
                }
                let row = store.layers[e.layer as usize].rows.get(e.row);
                let geom = if e.sel == 0 {
                    row.geom
                } else {
                    store.labels.get(row.labels)
                };
                if clip::intersects(store, &store.geom(geom), &rect) {
                    found.push((e.layer, e.row, e.sel));
                }
            }
            found.sort_unstable();
            for (layer, row, sel) in found {
                let list = &mut hits[layer as usize];
                match list.last_mut() {
                    Some(h) if h.row == row => {
                        if sel == 0 {
                            h.geom = true
                        } else {
                            h.label = true
                        }
                    }
                    _ => list.push(Hit {
                        row,
                        geom: sel == 0,
                        label: sel == 1,
                    }),
                }
            }
        }
    }
    hits
}

/// How hard a round of size reduction cuts.
struct Generalize {
    /// Lines and polygons whose box is smaller than this (tile units) both
    /// ways are left out.
    min_size: f64,
    /// Simplification at least this coarse (tile units).
    min_tolerance: f64,
    /// Points kept: those whose thinning position is below this.
    point_keep: f64,
}

impl Generalize {
    /// Round 0 changes nothing. Then each round drops lines and polygons
    /// twice the size and simplifies twice as hard; from the second, points
    /// are thinned too, half of those left each round, by id, so what is
    /// left is evenly spread and the same points stay in every tile.
    fn round(r: u32) -> Self {
        if r == 0 {
            return Self {
                min_size: 0.0,
                min_tolerance: 0.0,
                point_keep: 1.0,
            };
        }
        let scale = f64::from(1u32 << r.min(20));
        Self {
            min_size: scale,
            min_tolerance: scale / 2.0,
            point_keep: if r >= 2 {
                0.5f64.powi(r as i32 - 1)
            } else {
                1.0
            },
        }
    }
}

/// Tile units of one tile, with the rectangle features are clipped to.
struct TileCtx {
    n: f64,
    tx: f64,
    ty: f64,
    clip: Rect,
    /// Degrees of longitude per tile unit.
    unit_deg: f64,
}

impl TileCtx {
    fn new(tile: TileCoord, buffer: f64) -> Self {
        let n = (1u64 << tile.z) as f64;
        let e = f64::from(EXTENT);
        Self {
            n,
            tx: f64::from(tile.x),
            ty: f64::from(tile.y),
            clip: [-buffer, -buffer, e + buffer, e + buffer],
            unit_deg: 360.0 / n / e,
        }
    }

    /// Whether a part (its points in world coordinates) is under one tile
    /// unit both wide and tall, measured as the native encoder's `is_tiny`
    /// measures it: the part's whole box (not what is left after clipping)
    /// in Web Mercator.
    fn tiny(&self, points: &[[f64; 2]]) -> bool {
        let b = clip::bbox(points);
        if b[0] > b[2] {
            return false;
        }
        let e = f64::from(EXTENT);
        let wide = (b[2] - b[0]) * self.n * e;
        let tall = (b[3] - b[1]) * self.n * e;
        wide < 1.0 && tall < 1.0
    }

    /// The same arithmetic as `tiles::world_to_tile_units`, so a position
    /// lands on the same unit as the native encoder puts it.
    fn units(&self, p: [f64; 2]) -> [f64; 2] {
        let e = f64::from(EXTENT);
        [(p[0] * self.n - self.tx) * e, (p[1] * self.n - self.ty) * e]
    }

    fn ring_units(&self, ring: &[[f64; 2]]) -> Vec<[f64; 2]> {
        ring.iter().map(|p| self.units(*p)).collect()
    }
}

/// A fallback thinning position for a point without an id (its SQL
/// position is NULL), used only when a tile must lose points to fit.
fn spread(row: u32) -> f64 {
    let mut x = u64::from(row).wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x >> 11) as f64 / (1u64 << 53) as f64
}

/// Where a point falls for thinning: its id's position, or a stand-in.
fn position(row: &Row, index: u32) -> f64 {
    if row.keep.is_nan() {
        spread(index)
    } else {
        row.keep
    }
}

/// The thinning position of each tile layer's first point in the tile
/// (`postgis::first_point_sql`), which thinning keeps: of a layer's points,
/// and of each label layer's label points inside the tile. NaN when there is
/// none, or it has no id (it is kept anyway).
struct Firsts {
    base: f64,
    labels: Vec<f64>,
}

fn first_points(store: &Store, plan: &ZoomPlan, hits: &[Vec<Hit>], tile: TileCoord) -> Vec<Firsts> {
    let rect = tile_rect(tile);
    // The order of `first_point_sql`: the quadkey, then the position, a
    // point without an id (NaN) last.
    let first = |candidates: &mut dyn Iterator<Item = (Row, u32)>| {
        candidates
            .map(|(row, geom)| {
                let b = store.geom(geom).bbox;
                (crate::tiles::tile_order(b[0], b[1]), row.keep)
            })
            .min_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)))
            .map_or(f64::NAN, |(_, keep)| keep)
    };
    plan.layers
        .iter()
        .zip(&store.layers)
        .zip(hits)
        .map(|((lp, data), hits)| {
            let base = first(&mut hits.iter().filter(|h| h.geom).filter_map(|h| {
                let row = data.rows.get(h.row);
                (row.geom != NONE && store.geom(row.geom).kind == Kind::Point)
                    .then_some((row, row.geom))
            }));
            let labels = (0..lp.labels.len() as u32)
                .map(|i| {
                    first(&mut hits.iter().filter_map(|h| {
                        let selected = if data.label_col { h.label } else { h.geom };
                        let row = data.rows.get(h.row);
                        if !selected || row.labels == NONE {
                            return None;
                        }
                        let label = store.labels.get(row.labels + i);
                        (label != NONE && clip::intersects(store, &store.geom(label), &rect))
                            .then_some((row, label))
                    }))
                })
                .collect();
            Firsts { base, labels }
        })
        .collect()
}

/// Every active tile layer of the tile, encoded, and how many features it holds.
fn encode_layers(
    store: &Store,
    plan: &ZoomPlan,
    hits: &[Vec<Hit>],
    firsts: &[Firsts],
    ctx: &TileCtx,
    gen: &Generalize,
) -> (Vec<Layer>, usize) {
    let mut layers = Vec::new();
    let mut count = 0;
    for (l, lp) in plan.layers.iter().enumerate() {
        if !lp.active || hits[l].is_empty() {
            continue;
        }
        let data = &store.layers[l];
        let opts = DrawOpts {
            reduce: lp.reduce,
            min_size: gen.min_size,
            tiny: plan.tiny,
        };
        // The thinning SQL would apply: points (a NULL id and the tile's
        // first point always kept), and with a size round, more of them by
        // the same position.
        let thinned = |row: &Row, index: u32, is_point: bool, first: f64| {
            if !is_point || row.keep == first {
                return false;
            }
            if lp
                .point_keep
                .is_some_and(|keep| !row.keep.is_nan() && row.keep >= keep)
            {
                return true;
            }
            gen.point_keep < 1.0 && position(row, index) >= gen.point_keep
        };

        // The layer itself
        let mut enc = LayerEncoder::new(&lp.base, ctx, gen);
        for h in hits[l].iter().filter(|h| h.geom) {
            let row = data.rows.get(h.row);
            if row.geom == NONE {
                continue;
            }
            let g = store.geom(row.geom);
            if thinned(&row, h.row, g.kind == Kind::Point, firsts[l].base) {
                continue;
            }
            enc.add(store, &row, g.kind, row.geom, false, &opts);
        }
        count += enc.finish(&mut layers);

        // Label points: selected by the layer's geometry, or by themselves
        // when they come from a label column.
        for (i, label_plan) in lp.labels.iter().enumerate() {
            let mut enc = LayerEncoder::new(label_plan, ctx, gen);
            enc.clip_points = false;
            for h in hits[l].iter() {
                let selected = if data.label_col { h.label } else { h.geom };
                if !selected {
                    continue;
                }
                let row = data.rows.get(h.row);
                if row.labels == NONE {
                    continue;
                }
                let label = store.labels.get(row.labels + i as u32);
                if label == NONE || thinned(&row, h.row, true, firsts[l].labels[i]) {
                    continue;
                }
                let kind = store.geom(label).kind;
                enc.add(store, &row, kind, label, false, &opts);
            }
            count += enc.finish(&mut layers);
        }

        // Boundaries: a polygon's rings drawn as lines, or what PostGIS made
        // of another geometry.
        if let Some(boundary_plan) = &lp.boundary {
            let mut enc = LayerEncoder::new(boundary_plan, ctx, gen);
            for h in hits[l].iter().filter(|h| h.geom) {
                let row = data.rows.get(h.row);
                if row.boundary != NONE {
                    let kind = store.geom(row.boundary).kind;
                    enc.add(store, &row, kind, row.boundary, false, &opts);
                } else if row.geom != NONE && store.geom(row.geom).kind == Kind::Polygon {
                    enc.add(store, &row, Kind::Line, row.geom, true, &opts);
                }
            }
            count += enc.finish(&mut layers);
        }
    }
    (layers, count)
}

struct DrawOpts {
    reduce: bool,
    min_size: f64,
    tiny: TinyPolygons,
}

/// Builds one MVT layer: its features, keys and values.
struct LayerEncoder<'a> {
    plan: &'a TileLayerPlan,
    ctx: &'a TileCtx,
    /// Simplification, in tile units (0: none).
    tolerance: f64,
    features: Vec<Feature>,
    keys: Vec<String>,
    values: Vec<Value>,
    key_index: HashMap<u32, u32>,
    value_index: HashMap<u32, u32>,
    /// Area of tiny polygons not drawn yet (`tiny_polygons = "accumulate"`).
    tiny_area: f64,
    /// Points outside the tile and its buffer are left out. Not for label
    /// points: a label is drawn in every tile its polygon touches, where it
    /// is, as the native encoder draws it.
    clip_points: bool,
}

impl<'a> LayerEncoder<'a> {
    fn new(plan: &'a TileLayerPlan, ctx: &'a TileCtx, gen: &Generalize) -> Self {
        let configured = plan.tolerance_deg.map(|deg| deg / ctx.unit_deg);
        Self {
            plan,
            ctx,
            tolerance: configured.unwrap_or(0.0).max(gen.min_tolerance),
            features: Vec::new(),
            keys: Vec::new(),
            values: Vec::new(),
            key_index: HashMap::new(),
            value_index: HashMap::new(),
            tiny_area: 0.0,
            clip_points: true,
        }
    }

    /// Add a row's feature drawn from geometry `geom` as `kind` (a polygon's
    /// rings as lines when `rings_as_lines`), if anything of it is left.
    fn add(
        &mut self,
        store: &Store,
        row: &Row,
        kind: Kind,
        geom: u32,
        rings_as_lines: bool,
        opts: &DrawOpts,
    ) {
        // Reduced zooms simplify to a unit unless the layer configures its
        // own tolerance, as the native encoder does.
        let tolerance = if opts.reduce && self.plan.tolerance_deg.is_none() {
            self.tolerance.max(1.0)
        } else {
            self.tolerance
        };
        let drawn = match kind {
            Kind::Point => self.points(store, geom),
            Kind::Line => self.lines(store, geom, rings_as_lines, tolerance, opts),
            Kind::Polygon => self.polygons(store, geom, tolerance, opts),
            Kind::Unknown => None,
        };
        let Some((geom_type, geometry)) = drawn else {
            return;
        };
        let mut tags = Vec::with_capacity(row.nprops as usize * 2);
        for i in row.props..row.props + row.nprops {
            let (k, v) = store.pairs.get(i);
            if self.plan.excluded.contains(&k) {
                continue;
            }
            let key = *self.key_index.entry(k).or_insert_with(|| {
                self.keys.push(store.interner.key(k).to_string());
                (self.keys.len() - 1) as u32
            });
            let value = *self.value_index.entry(v).or_insert_with(|| {
                self.values.push(mvt_value(store.interner.value(v)));
                (self.values.len() - 1) as u32
            });
            tags.push(key);
            tags.push(value);
        }
        self.features.push(Feature {
            id: Some(row.id as u64),
            tags,
            r#type: Some(geom_type as i32),
            geometry,
        });
    }

    /// Append the layer to `out` if it has features; returns how many.
    fn finish(self, out: &mut Vec<Layer>) -> usize {
        let n = self.features.len();
        if n > 0 {
            out.push(Layer {
                version: 2,
                name: self.plan.name.clone(),
                features: self.features,
                keys: self.keys,
                values: self.values,
                extent: Some(EXTENT),
            });
        }
        n
    }

    fn points(&self, store: &Store, geom: u32) -> Option<(GeomType, Vec<u32>)> {
        let g = store.geom(geom);
        let mut pts = Vec::new();
        for r in g.r0..g.r1 {
            for p in store.ring(r) {
                let u = self.ctx.units(*p);
                if !self.clip_points
                    || u[0] >= self.ctx.clip[0]
                        && u[0] <= self.ctx.clip[2]
                        && u[1] >= self.ctx.clip[1]
                        && u[1] <= self.ctx.clip[3]
                {
                    pts.push(quantize(u));
                }
            }
        }
        if pts.is_empty() {
            return None;
        }
        let mut cmds = Vec::with_capacity(1 + pts.len() * 2);
        cmds.push(command(1, pts.len() as u32));
        let mut cursor = (0, 0);
        for p in pts {
            push_delta(&mut cmds, &mut cursor, p);
        }
        Some((GeomType::Point, cmds))
    }

    fn lines(
        &self,
        store: &Store,
        geom: u32,
        rings_as_lines: bool,
        tolerance: f64,
        opts: &DrawOpts,
    ) -> Option<(GeomType, Vec<u32>)> {
        let g = store.geom(geom);
        debug_assert!(rings_as_lines == (g.kind == Kind::Polygon));
        let mut parts: Vec<Vec<(i32, i32)>> = Vec::new();
        let mut collapsed: Option<(i32, i32)> = None;
        let mut pieces = Vec::new();
        for r in g.r0..g.r1 {
            let world = store.ring(r);
            if opts.reduce && self.ctx.tiny(world) {
                continue;
            }
            let line = self.ctx.ring_units(world);
            let b = clip::bbox(&line);
            let (w, h) = (b[2] - b[0], b[3] - b[1]);
            if w < opts.min_size && h < opts.min_size {
                continue;
            }
            pieces.clear();
            clip::clip_line(&line, &self.ctx.clip, &mut pieces);
            for piece in &pieces {
                let simplified = simplify_path(piece, tolerance, false);
                let q = dedupe(simplified.iter().map(|p| quantize(*p)));
                if q.len() >= 2 {
                    parts.push(q);
                } else if let Some(p) = q.first() {
                    collapsed.get_or_insert(*p);
                }
            }
        }
        if parts.is_empty() {
            // Shorter than a unit but drawn: a unit long, not gone.
            let (x, y) = collapsed?;
            parts.push(vec![(x, y), (x + 1, y)]);
        }
        let mut cmds = Vec::new();
        let mut cursor = (0, 0);
        for part in parts {
            cmds.push(command(1, 1));
            push_delta(&mut cmds, &mut cursor, part[0]);
            cmds.push(command(2, (part.len() - 1) as u32));
            for p in &part[1..] {
                push_delta(&mut cmds, &mut cursor, *p);
            }
        }
        Some((GeomType::Linestring, cmds))
    }

    fn polygons(
        &mut self,
        store: &Store,
        geom: u32,
        tolerance: f64,
        opts: &DrawOpts,
    ) -> Option<(GeomType, Vec<u32>)> {
        let g = store.geom(geom);
        let mut polygons: Vec<Vec<Vec<(i32, i32)>>> = Vec::new();
        let mut collapsed: Option<(i32, i32)> = None;
        for rings in store.polygons(&g) {
            let mut rings = rings.map(|r| open_ring(store.ring(r)));
            let Some(shell) = rings.next() else {
                continue;
            };
            let tiny = opts.reduce && self.ctx.tiny(shell);
            let shell = self.ctx.ring_units(shell);
            let b = clip::bbox(&shell);
            let (w, h) = (b[2] - b[0], b[3] - b[1]);
            if tiny {
                if opts.tiny == TinyPolygons::Accumulate {
                    self.tiny_area += signed_area(&shell).abs();
                    if self.tiny_area >= 1.0 {
                        self.tiny_area -= 1.0;
                        let (x, y) = quantize(shell[0]);
                        polygons.push(vec![unit_square(x, y)]);
                    }
                }
                continue;
            }
            if w < opts.min_size && h < opts.min_size {
                continue;
            }
            let Some(shell) = self.ring(&shell, tolerance, true, &mut collapsed) else {
                continue;
            };
            let mut out = vec![shell];
            for hole in rings {
                let hole = self.ctx.ring_units(hole);
                if let Some(hole) = self.ring(&hole, tolerance, false, &mut None) {
                    out.push(hole);
                }
            }
            polygons.push(out);
        }
        if polygons.is_empty() {
            // Smaller than a unit but drawn: a unit square, not gone.
            let (x, y) = collapsed?;
            polygons.push(vec![unit_square(x, y)]);
        }
        let mut cmds = Vec::new();
        let mut cursor = (0, 0);
        for polygon in polygons {
            for ring in polygon {
                cmds.push(command(1, 1));
                push_delta(&mut cmds, &mut cursor, ring[0]);
                cmds.push(command(2, (ring.len() - 1) as u32));
                for p in &ring[1..] {
                    push_delta(&mut cmds, &mut cursor, *p);
                }
                cmds.push(command(7, 1));
            }
        }
        Some((GeomType::Polygon, cmds))
    }

    /// One ring clipped, simplified and quantized, wound clockwise (a shell)
    /// or anticlockwise (a hole) on screen. `None` when nothing of it is
    /// left; a shell that collapsed to a point notes where in `collapsed`.
    fn ring(
        &self,
        ring: &[[f64; 2]],
        tolerance: f64,
        shell: bool,
        collapsed: &mut Option<(i32, i32)>,
    ) -> Option<Vec<(i32, i32)>> {
        let clipped = clip::clip_ring(ring, &self.ctx.clip);
        if clipped.len() < 3 {
            return None;
        }
        let simplified = simplify_path(&clipped, tolerance, true);
        let mut q = quantized_ring(&simplified);
        if q.len() < 3 && simplified.len() != clipped.len() {
            // Simplification broke it: draw it unsimplified.
            q = quantized_ring(&clipped);
        }
        let area = signed_area_i(&q);
        if q.len() < 3 || area == 0 {
            if shell {
                if let Some(p) = q.first() {
                    collapsed.get_or_insert(*p);
                }
            }
            return None;
        }
        // Positive area with y down is clockwise on screen: the MVT shell.
        if (area > 0) != shell {
            q.reverse();
        }
        Some(q)
    }
}

/// A WKB ring without its closing point.
fn open_ring(ring: &[[f64; 2]]) -> &[[f64; 2]] {
    match ring {
        [first, .., last] if first == last => &ring[..ring.len() - 1],
        _ => ring,
    }
}

fn unit_square(x: i32, y: i32) -> Vec<(i32, i32)> {
    vec![(x, y), (x + 1, y), (x + 1, y + 1), (x, y + 1)]
}

/// Tile units as integers. Clamped far outside any tile (an unclipped label
/// point can be anywhere), so differences between them never overflow.
fn quantize(p: [f64; 2]) -> (i32, i32) {
    const LIMIT: f64 = (1 << 29) as f64;
    (
        p[0].floor().clamp(-LIMIT, LIMIT) as i32,
        p[1].floor().clamp(-LIMIT, LIMIT) as i32,
    )
}

fn dedupe(points: impl Iterator<Item = (i32, i32)>) -> Vec<(i32, i32)> {
    let mut out: Vec<(i32, i32)> = Vec::new();
    for p in points {
        if out.last() != Some(&p) {
            out.push(p);
        }
    }
    out
}

fn quantized_ring(ring: &[[f64; 2]]) -> Vec<(i32, i32)> {
    let mut q = dedupe(ring.iter().map(|p| quantize(*p)));
    while q.len() > 1 && q.first() == q.last() {
        q.pop();
    }
    q
}

/// Douglas–Peucker (the `geo` crate's, as the native encoder uses) with
/// `tolerance` in tile units; a ring is simplified closed.
fn simplify_path(points: &[[f64; 2]], tolerance: f64, ring: bool) -> Vec<[f64; 2]> {
    if tolerance <= 0.0 || points.len() < 3 {
        return points.to_vec();
    }
    let mut coords: Vec<geo_types::Coord<f64>> = points
        .iter()
        .map(|p| geo_types::Coord { x: p[0], y: p[1] })
        .collect();
    if ring {
        coords.push(coords[0]);
    }
    let simplified = LineString::new(coords).simplify(&tolerance);
    let mut out: Vec<[f64; 2]> = simplified.0.iter().map(|c| [c.x, c.y]).collect();
    if ring && out.len() > 1 {
        out.pop();
    }
    out
}

fn signed_area(ring: &[[f64; 2]]) -> f64 {
    let n = ring.len();
    (0..n)
        .map(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % n]);
            a[0] * b[1] - b[0] * a[1]
        })
        .sum::<f64>()
        / 2.0
}

fn signed_area_i(ring: &[(i32, i32)]) -> i64 {
    let n = ring.len();
    (0..n)
        .map(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % n]);
            i64::from(a.0) * i64::from(b.1) - i64::from(b.0) * i64::from(a.1)
        })
        .sum()
}

fn push_delta(cmds: &mut Vec<u32>, cursor: &mut (i32, i32), p: (i32, i32)) {
    cmds.push(zigzag(p.0 - cursor.0));
    cmds.push(zigzag(p.1 - cursor.1));
    *cursor = p;
}

fn mvt_value(v: &PropValue) -> Value {
    match v {
        PropValue::Str(s) => Value {
            string_value: Some(s.to_string()),
            ..Default::default()
        },
        PropValue::Int(i) => Value {
            int_value: Some(*i),
            ..Default::default()
        },
        PropValue::Double(d) => Value {
            double_value: Some(*d),
            ..Default::default()
        },
        PropValue::Bool(b) => Value {
            bool_value: Some(*b),
            ..Default::default()
        },
    }
}

/// A gzipped tile decoded, for tests.
#[cfg(test)]
pub(crate) fn decode(data: &[u8]) -> Tile {
    use prost::Message;
    use std::io::Read;
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(data)
        .read_to_end(&mut raw)
        .unwrap();
    Tile::decode(raw.as_slice()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::store::Row;
    use crate::memory::wkb::{self, tests as w};

    fn source(extra: &str) -> SourceConfig {
        let toml = format!(
            "name = \"t\"\nmbtiles_path = \"\"\nmin_zoom = 0\nmax_zoom = 14\n{extra}\n[[layers]]\nname = \"things\"\ntable = \"things\"\n"
        );
        config::Config::builder()
            .add_source(config::File::from_str(&toml, config::FileFormat::Toml))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap()
    }

    /// A store of one layer holding `geoms` (WKB), ids 1.., a `name` each.
    fn store_of(geoms: &[Vec<u8>]) -> Store {
        let mut store = Store::new();
        let layer = store.add_layer(0, false);
        for (i, g) in geoms.iter().enumerate() {
            let geom = wkb::read(&mut store, g).unwrap().unwrap_or(NONE);
            let (props, nprops) =
                store.add_props(&serde_json::json!({"name": format!("f{}", i + 1)}));
            store.add_row(
                layer,
                Row {
                    id: i as i64 + 1,
                    keep: (i as f64 + 0.5) / geoms.len() as f64,
                    props,
                    nprops,
                    geom,
                    labels: NONE,
                    boundary: NONE,
                    hits: 0,
                },
                true,
            );
        }
        store.build_index();
        store
    }

    fn tile_at(lon: f64, lat: f64, z: u8) -> TileCoord {
        let b = crate::postgis::Bounds {
            min_lon: lon,
            min_lat: lat,
            max_lon: lon,
            max_lat: lat,
        };
        crate::tiles::tiles_for_bounds(&b, z, z).remove(0)
    }

    #[test]
    fn points_land_where_the_native_encoder_puts_them() {
        let pts = [(2.305, 48.855), (2.31, 48.86)];
        let store = store_of(
            &pts.iter()
                .map(|(x, y)| w::point(*x, *y))
                .collect::<Vec<_>>(),
        );
        // No thinning: every point drawn at every zoom
        let src = source("[tippecanoe]\ndrop_rate = 1.0\n");
        for z in [3u8, 10, 14] {
            let tile = tile_at(pts[0].0, pts[0].1, z);
            let plan = ZoomPlan::new(&src, &store, z);
            let cut = cut(&store, &plan, tile, Select::Index).unwrap();
            let decoded = decode(&cut.data.unwrap());
            let layer = &decoded.layers[0];
            for f in &layer.features {
                let p = crate::mvt::decode_geometry(&f.geometry)[0][0];
                let (lon, lat) = pts[f.id.unwrap() as usize - 1];
                let native = crate::tiles::world_to_tile_coords(lon, lat, &tile, EXTENT);
                assert_eq!(p, native, "z{z}");
            }
            assert_eq!(cut.descend, z < 14);
        }
    }

    #[test]
    fn big_polygons_are_clipped_to_the_buffer() {
        let ring: Vec<(f64, f64)> = vec![
            (-10.0, -10.0),
            (10.0, -10.0),
            (10.0, 10.0),
            (-10.0, 10.0),
            (-10.0, -10.0),
        ];
        let store = store_of(&[w::polygon(&[&ring])]);
        let src = source("");
        let tile = tile_at(1.0, 1.0, 8);
        let plan = ZoomPlan::new(&src, &store, 8);
        let cut = cut(&store, &plan, tile, Select::Index).unwrap();
        let decoded = decode(&cut.data.unwrap());
        let parts = crate::mvt::decode_geometry(&decoded.layers[0].features[0].geometry);
        // The tile is inside the polygon: drawn as the buffered tile, 80 units out.
        let xs: Vec<i32> = parts[0].iter().map(|p| p.0).collect();
        assert_eq!(*xs.iter().min().unwrap(), -80);
        assert_eq!(*xs.iter().max().unwrap(), 4096 + 80);
        // A shell is clockwise on screen (positive area, y down).
        assert!(signed_area_i(&parts[0]) > 0);
    }

    #[test]
    fn holes_wind_against_their_shell() {
        let shell: Vec<(f64, f64)> =
            vec![(0.0, 0.0), (0.0, 1.0), (1.0, 1.0), (1.0, 0.0), (0.0, 0.0)];
        let hole: Vec<(f64, f64)> =
            vec![(0.2, 0.2), (0.8, 0.2), (0.8, 0.8), (0.2, 0.8), (0.2, 0.2)];
        let store = store_of(&[w::polygon(&[&shell, &hole])]);
        let src = source("");
        let tile = tile_at(0.5, 0.5, 6);
        let plan = ZoomPlan::new(&src, &store, 6);
        let decoded = decode(
            &cut(&store, &plan, tile, Select::Index)
                .unwrap()
                .data
                .unwrap(),
        );
        let parts = crate::mvt::decode_geometry(&decoded.layers[0].features[0].geometry);
        assert_eq!(parts.len(), 2);
        assert!(signed_area_i(&parts[0]) > 0);
        assert!(signed_area_i(&parts[1]) < 0);
    }

    #[test]
    fn a_tile_inside_a_hole_has_nothing() {
        let shell: Vec<(f64, f64)> = vec![
            (-20.0, -20.0),
            (20.0, -20.0),
            (20.0, 20.0),
            (-20.0, 20.0),
            (-20.0, -20.0),
        ];
        let hole: Vec<(f64, f64)> = vec![
            (-10.0, -10.0),
            (10.0, -10.0),
            (10.0, 10.0),
            (-10.0, 10.0),
            (-10.0, -10.0),
        ];
        let store = store_of(&[w::polygon(&[&shell, &hole])]);
        let src = source("");
        let tile = tile_at(1.0, 1.0, 8);
        let plan = ZoomPlan::new(&src, &store, 8);
        let cut = cut(&store, &plan, tile, Select::Index).unwrap();
        assert!(cut.data.is_none() && !cut.descend);
    }

    #[test]
    fn thinning_follows_the_drop_rate_below_the_base_zoom() {
        let pts: Vec<Vec<u8>> = (0..1000)
            .map(|i| {
                w::point(
                    2.0 + (i % 40) as f64 * 0.001,
                    48.0 + (i / 40) as f64 * 0.001,
                )
            })
            .collect();
        let store = store_of(&pts);
        let src = source("[tippecanoe]\nbase_zoom = 10\ndrop_rate = 2.0\n");
        let count = |z: u8| {
            let plan = ZoomPlan::new(&src, &store, z);
            let tile = tile_at(2.02, 48.01, z);
            let data = cut(&store, &plan, tile, Select::Index)
                .unwrap()
                .data
                .unwrap();
            decode(&data).layers[0].features.len()
        };
        assert_eq!(count(10), 1000);
        // keep = 2^-(10 - 8) = 1/4 of positions (i + 0.5) / 1000, and the
        // tile's first point (its north-west corner, i = 960, at 0.9605)
        assert_eq!(count(8), 251);
        // Thinned tiles still lead to the points below
        let plan = ZoomPlan::new(&src, &store, 2);
        assert!(
            cut(&store, &plan, tile_at(2.02, 48.01, 2), Select::Index)
                .unwrap()
                .descend
        );
    }

    #[test]
    fn a_tile_keeps_its_first_point() {
        // Positions 1/8, 3/8, 5/8, 7/8: at z0 (keep 2.5^-14) none passes.
        let pts = [(10.0, 10.0), (-20.0, 40.0), (-20.0, -40.0), (30.0, 50.0)];
        let store = store_of(
            &pts.iter()
                .map(|(x, y)| w::point(*x, *y))
                .collect::<Vec<_>>(),
        );
        let src = source("");
        let names = |z: u8, at: (f64, f64)| -> Vec<String> {
            let plan = ZoomPlan::new(&src, &store, z);
            let cut = cut(&store, &plan, tile_at(at.0, at.1, z), Select::Index).unwrap();
            let tile = decode(&cut.data.unwrap());
            let layer = &tile.layers[0];
            layer
                .features
                .iter()
                .map(|f| {
                    layer.values[f.tags[1] as usize]
                        .string_value
                        .clone()
                        .unwrap()
                })
                .collect()
        };
        // West first, then north: f2 at (-20, 40).
        assert_eq!(names(0, (0.0, 0.0)), ["f2"]);
        // Each quadrant's first at z1. The north-east holds f1 and f4, in
        // one column of quadkey cells down to z3, where f4 is the north one.
        assert_eq!(names(1, (-20.0, 40.0)), ["f2"]);
        assert_eq!(names(1, (-20.0, -40.0)), ["f3"]);
        assert_eq!(names(1, (10.0, 10.0)), ["f4"]);
        // f1 alone in its tile from z3.
        assert_eq!(names(3, (10.0, 10.0)), ["f1"]);
        // Still kept when a tile is over its limits and reduced.
        let tight = source("[memory]\nmax_tile_features = 0\n");
        let plan = ZoomPlan::new(&tight, &store, 0);
        let reduced = cut(&store, &plan, tile_at(0.0, 0.0, 0), Select::Index).unwrap();
        assert_eq!(decode(&reduced.data.unwrap()).layers[0].features.len(), 1);
        // Points at one spot: the first by position (f1 at 1/4, not f2).
        let store = store_of(&[w::point(5.0, 5.0), w::point(5.0, 5.0)]);
        let plan = ZoomPlan::new(&src, &store, 0);
        let same = cut(&store, &plan, tile_at(0.0, 0.0, 0), Select::Index).unwrap();
        let tile = decode(&same.data.unwrap());
        let layer = &tile.layers[0];
        assert_eq!(layer.features.len(), 1);
        assert_eq!(
            layer.values[layer.features[0].tags[1] as usize].string_value,
            Some("f1".to_string())
        );
    }

    #[test]
    fn tiny_polygons_drop_or_accumulate_at_reduced_zooms() {
        // 400 polygons, each far under a unit at z4
        let geoms: Vec<Vec<u8>> = (0..400)
            .map(|i| {
                let (x, y) = (2.0 + (i % 20) as f64 * 0.05, 48.0 + (i / 20) as f64 * 0.05);
                let d = 0.001;
                w::polygon(&[&[(x, y), (x + d, y), (x + d, y + d), (x, y + d), (x, y)][..]])
            })
            .collect();
        let store = store_of(&geoms);
        let tile = tile_at(2.5, 48.5, 4);
        let drop = source("");
        let plan = ZoomPlan::new(&drop, &store, 4);
        assert!(cut(&store, &plan, tile, Select::Index)
            .unwrap()
            .data
            .is_none());
        let acc = source("[memory]\ntiny_polygons = \"accumulate\"\n");
        let plan = ZoomPlan::new(&acc, &store, 4);
        let data = cut(&store, &plan, tile, Select::Index)
            .unwrap()
            .data
            .unwrap();
        let n = decode(&data).layers[0].features.len();
        // Their area adds up to a few units: a few squares, not 400, not 0.
        assert!(n > 0 && n < 400, "{n}");
        // At max zoom they are all there
        let plan = ZoomPlan::new(&drop, &store, 14);
        let mut drawn = 0;
        for t in crate::tiles::tiles_for_bounds(
            &crate::postgis::Bounds {
                min_lon: 2.0,
                min_lat: 48.0,
                max_lon: 3.0,
                max_lat: 49.0,
            },
            14,
            14,
        ) {
            if let Some(d) = cut(&store, &plan, t, Select::Index).unwrap().data {
                drawn += decode(&d).layers[0].features.len();
            }
        }
        assert!(drawn >= 400, "{drawn}");
    }

    #[test]
    fn oversize_tiles_lose_features_but_never_at_max_zoom() {
        let pts: Vec<Vec<u8>> = (0..5000)
            .map(|i| {
                w::point(
                    2.0 + (i % 100) as f64 * 0.001,
                    48.0 + (i / 100) as f64 * 0.001,
                )
            })
            .collect();
        let store = store_of(&pts);
        let src = source("[tippecanoe]\ndrop_rate = 1.0\n[memory]\nmax_tile_features = 1000\n");
        let tile = tile_at(2.05, 48.02, 10);
        let plan = ZoomPlan::new(&src, &store, 10);
        let c = cut(&store, &plan, tile, Select::Index).unwrap();
        assert!(c.reduced && c.features <= 1000, "{c:?}");
        assert_eq!(c.features + c.dropped, 5000);
        assert!(!c.oversize);
        // The same tile at max zoom keeps everything
        let max = SourceConfig {
            max_zoom: 10,
            ..src.clone()
        };
        let plan = ZoomPlan::new(&max, &store, 10);
        let c = cut(&store, &plan, tile, Select::Index).unwrap();
        assert_eq!((c.features, c.dropped, c.reduced), (5000, 0, false));
        assert!(c.oversize, "over max_tile_features, kept anyway");
    }

    #[test]
    fn generalize_rounds_get_harder() {
        let a = Generalize::round(1);
        let b = Generalize::round(3);
        assert!(b.min_size > a.min_size && b.min_tolerance > a.min_tolerance);
        assert_eq!(a.point_keep, 1.0);
        assert!(b.point_keep < 1.0);
    }
}
