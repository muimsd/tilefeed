//! The compact store a memory build cuts its tiles from.
//!
//! Geometries are projected once to Web Mercator world coordinates
//! ([`crate::tiles::lonlat_to_world`]) and kept in flat coordinate buffers;
//! property keys and values are interned, so a row holds only pairs of
//! numbers. Everything lives in fixed-size chunks rather than growing
//! vectors, so the store never needs a reallocation that briefly holds a
//! buffer twice, and its size is known exactly while it loads.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use rstar::{RTree, RTreeObject, AABB};
use serde_json::Value as JsonValue;

use crate::postgis::Bounds;

/// Elements per chunk of a [`Chunked`] (a power of two).
const CHUNK_BITS: u32 = 12;
const CHUNK: usize = 1 << CHUNK_BITS;

/// Marks "no geometry" where a geometry index is expected.
pub(crate) const NONE: u32 = u32::MAX;

/// A vector of fixed-size chunks: indexing is a shift and a mask, growth
/// never moves what is already stored.
pub(crate) struct Chunked<T> {
    chunks: Vec<Vec<T>>,
    len: usize,
}

impl<T: Copy> Chunked<T> {
    pub fn new() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Append `v`, returning its index.
    pub fn push(&mut self, v: T) -> u32 {
        if self.len % CHUNK == 0 {
            self.chunks.push(Vec::with_capacity(CHUNK));
        }
        self.chunks.last_mut().expect("a chunk").push(v);
        self.len += 1;
        (self.len - 1) as u32
    }

    pub fn get(&self, i: u32) -> T {
        let i = i as usize;
        self.chunks[i >> CHUNK_BITS][i & (CHUNK - 1)]
    }

    /// Bytes allocated, whether used or not.
    pub fn bytes(&self) -> usize {
        self.chunks.len() * CHUNK * std::mem::size_of::<T>()
            + self.chunks.capacity() * std::mem::size_of::<Vec<T>>()
    }

    pub fn iter(&self) -> impl Iterator<Item = T> + '_ {
        self.chunks.iter().flat_map(|c| c.iter().copied())
    }

    /// Bytes its elements take, not counting the unused end of the last chunk.
    pub fn used_bytes(&self) -> usize {
        self.len * std::mem::size_of::<T>()
    }

    /// Bytes of one chunk: what a nearly empty one allocates.
    pub fn chunk_bytes() -> usize {
        CHUNK * std::mem::size_of::<T>()
    }
}

/// Coordinates, in chunks that each hold whole rings: a ring is always one
/// contiguous slice.
pub(crate) struct CoordArena {
    chunks: Vec<Vec<[f64; 2]>>,
    allocated: usize,
}

/// Points per coordinate chunk (a ring larger than this gets a chunk of its own).
const COORD_CHUNK: usize = 1 << 14;

impl CoordArena {
    fn new() -> Self {
        Self {
            chunks: Vec::new(),
            allocated: 0,
        }
    }

    /// Room for `n` more points in one slice: `(chunk, start)`.
    fn reserve(&mut self, n: usize) -> (u32, u32) {
        let fits = self
            .chunks
            .last()
            .is_some_and(|c| c.capacity() - c.len() >= n);
        if !fits {
            let size = n.max(COORD_CHUNK);
            self.chunks.push(Vec::with_capacity(size));
            self.allocated += size * std::mem::size_of::<[f64; 2]>();
        }
        let chunk = self.chunks.len() - 1;
        (chunk as u32, self.chunks[chunk].len() as u32)
    }

    fn push(&mut self, chunk: u32, p: [f64; 2]) {
        self.chunks[chunk as usize].push(p);
    }

    pub fn slice(&self, ring: RingRec) -> &[[f64; 2]] {
        let start = ring.start as usize;
        &self.chunks[ring.chunk as usize][start..start + ring.len as usize]
    }

    fn bytes(&self) -> usize {
        self.allocated + self.chunks.capacity() * std::mem::size_of::<Vec<[f64; 2]>>()
    }

    fn used_bytes(&self) -> usize {
        self.chunks.iter().map(Vec::len).sum::<usize>() * std::mem::size_of::<[f64; 2]>()
    }
}

/// Where a ring's points are.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RingRec {
    pub chunk: u32,
    pub start: u32,
    pub len: u32,
}

/// In a collection's groups of rings ([`Store::members`]): a point or line
/// member, where the others are polygons.
const NOT_POLYGON: u32 = 1 << 31;

/// What a geometry draws as in a tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Point or MultiPoint: one ring holding every point.
    Point,
    /// LineString or MultiLineString: a ring per line.
    Line,
    /// Polygon or MultiPolygon: rings grouped into polygons, shell first.
    Polygon,
    /// GeometryCollection: never drawn, as with the native encoder, but
    /// selected (for its label points) where a member touches the tile.
    /// Its rings are grouped by member (see [`Store::members`]).
    Unknown,
}

/// One geometry: its rings (and, for polygons, how they group), and its
/// bounding box in world coordinates.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GeomRec {
    pub kind: Kind,
    /// Rings `r0..r1` of [`Store::rings`].
    pub r0: u32,
    pub r1: u32,
    /// Polygons `p0..p1` of [`Store::polys`], each holding the ring index
    /// its rings end at.
    pub p0: u32,
    pub p1: u32,
    /// `[min x, min y, max x, max y]` in world coordinates.
    pub bbox: [f64; 4],
}

/// One table row: the feature of the layer and of each layer derived from it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Row {
    pub id: i64,
    /// Where the id falls in [0, 1) for point thinning
    /// (`point_keep_position_sql`); NaN when the id is NULL (always kept).
    pub keep: f64,
    /// Properties: pairs `props..props + nprops` of [`Store::pairs`].
    pub props: u32,
    pub nprops: u32,
    /// The layer's geometry, or [`NONE`] when the row has none (it may still
    /// have a label point from a `label_point_column`).
    pub geom: u32,
    /// Label point of each label layer: `labels..labels + n` of
    /// [`Store::labels`], [`NONE`] where there is none.
    pub labels: u32,
    /// The boundary PostGIS computed for a geometry that isn't a polygon
    /// (whose boundary is its rings, drawn from `geom`), or [`NONE`].
    pub boundary: u32,
    /// Per-tile loads: which of the row's geometries intersect the tile, as
    /// PostGIS decided (`HIT_GEOM`, `HIT_LABEL`).
    pub hits: u8,
}

pub(crate) const HIT_GEOM: u8 = 1;
pub(crate) const HIT_LABEL: u8 = 2;

/// A loaded layer (one per `[[sources.layers]]` entry, with its derived layers).
pub(crate) struct LayerData {
    /// Index of the layer in the source's `layers`.
    pub cfg: usize,
    /// Label points come from a `label_point_column`, selected by their own
    /// position rather than by the layer's geometry.
    pub label_col: bool,
    pub rows: Chunked<Row>,
}

/// A geometry in the index, by its bounding box.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Entry {
    pub env: AABB<[f64; 2]>,
    pub layer: u16,
    /// 0: the row's geometry, 1: its label point (a `label_point_column`).
    pub sel: u8,
    pub row: u32,
}

impl RTreeObject for Entry {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.env
    }
}

/// An interned property value, as the MVT encoder writes it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PropValue {
    Str(Box<str>),
    Int(i64),
    Double(f64),
    Bool(bool),
}

impl PropValue {
    /// What `json_to_mvt_value` makes of a JSON value: strings, integers,
    /// floats and booleans as themselves, anything else (null, arrays,
    /// objects) as its JSON text.
    fn from_json(v: &JsonValue) -> Self {
        match v {
            JsonValue::String(s) => PropValue::Str(s.as_str().into()),
            JsonValue::Number(n) => {
                if let Some(i) = n.as_i64() {
                    PropValue::Int(i)
                } else if let Some(f) = n.as_f64() {
                    PropValue::Double(f)
                } else {
                    PropValue::Str(n.to_string().into())
                }
            }
            JsonValue::Bool(b) => PropValue::Bool(*b),
            other => PropValue::Str(other.to_string().into()),
        }
    }

    fn hash64(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        match self {
            PropValue::Str(s) => (0u8, s).hash(&mut h),
            PropValue::Int(i) => (1u8, i).hash(&mut h),
            PropValue::Double(d) => (2u8, d.to_bits()).hash(&mut h),
            PropValue::Bool(b) => (3u8, b).hash(&mut h),
        }
        h.finish()
    }

    fn same(&self, other: &PropValue) -> bool {
        match (self, other) {
            (PropValue::Double(a), PropValue::Double(b)) => a.to_bits() == b.to_bits(),
            (a, b) => a == b,
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            PropValue::Str(s) => s.len(),
            _ => 0,
        }
    }
}

/// Property keys and values, each stored once.
pub(crate) struct Interner {
    keys: Vec<Box<str>>,
    key_ids: HashMap<Box<str>, u32>,
    values: Vec<PropValue>,
    /// First value of each hash; `next` chains values sharing a hash.
    by_hash: HashMap<u64, u32>,
    next: Vec<u32>,
    bytes: usize,
}

impl Interner {
    fn new() -> Self {
        Self {
            keys: Vec::new(),
            key_ids: HashMap::new(),
            values: Vec::new(),
            by_hash: HashMap::new(),
            next: Vec::new(),
            bytes: 0,
        }
    }

    pub fn key(&self, id: u32) -> &str {
        &self.keys[id as usize]
    }

    pub fn key_id(&self, name: &str) -> Option<u32> {
        self.key_ids.get(name).copied()
    }

    pub fn value(&self, id: u32) -> &PropValue {
        &self.values[id as usize]
    }

    fn intern_key(&mut self, name: &str) -> u32 {
        if let Some(id) = self.key_ids.get(name) {
            return *id;
        }
        let id = self.keys.len() as u32;
        self.keys.push(name.into());
        self.key_ids.insert(name.into(), id);
        self.bytes += 2 * name.len() + 64;
        id
    }

    fn intern_value(&mut self, v: PropValue) -> u32 {
        let hash = v.hash64();
        let mut at = self.by_hash.get(&hash).copied().unwrap_or(NONE);
        while at != NONE {
            if self.values[at as usize].same(&v) {
                return at;
            }
            at = self.next[at as usize];
        }
        let id = self.values.len() as u32;
        let first = self.by_hash.insert(hash, id).unwrap_or(NONE);
        self.next.push(first);
        // The value, its chain link, its hash entry, and room the vectors
        // and map keep ahead of their length.
        self.bytes += v.heap_bytes() + 2 * (std::mem::size_of::<PropValue>() + 4 + 24);
        self.values.push(v);
        id
    }

    fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Bounding box of the data in longitude and latitude, as PostGIS's
/// `ST_Extent` of the transformed geometries gives it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LonLatBox {
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
}

impl LonLatBox {
    pub fn empty() -> Self {
        Self {
            min_lon: f64::INFINITY,
            min_lat: f64::INFINITY,
            max_lon: f64::NEG_INFINITY,
            max_lat: f64::NEG_INFINITY,
        }
    }

    pub fn add(&mut self, lon: f64, lat: f64) {
        self.min_lon = self.min_lon.min(lon);
        self.min_lat = self.min_lat.min(lat);
        self.max_lon = self.max_lon.max(lon);
        self.max_lat = self.max_lat.max(lat);
    }

    pub fn bounds(&self) -> Option<Bounds> {
        (self.min_lon <= self.max_lon && self.min_lat <= self.max_lat).then_some(Bounds {
            min_lon: self.min_lon,
            min_lat: self.min_lat,
            max_lon: self.max_lon,
            max_lat: self.max_lat,
        })
    }
}

/// Everything a build loaded.
pub(crate) struct Store {
    pub coords: CoordArena,
    pub rings: Chunked<RingRec>,
    pub polys: Chunked<u32>,
    pub geoms: Chunked<GeomRec>,
    pub labels: Chunked<u32>,
    pub pairs: Chunked<(u32, u32)>,
    pub interner: Interner,
    pub layers: Vec<LayerData>,
    /// The index over every row's selecting geometry, once loading is done.
    pub index: Option<RTree<Entry>>,
    entries: Chunked<Entry>,
    /// Where the data is, in longitude and latitude.
    pub extent: LonLatBox,
    pub rows: u64,
}

/// Bytes of an index entry once in the tree, counting the tree's nodes.
const INDEX_ENTRY_BYTES: usize = std::mem::size_of::<Entry>() * 3 / 2;

impl Store {
    pub fn new() -> Self {
        Self {
            coords: CoordArena::new(),
            rings: Chunked::new(),
            polys: Chunked::new(),
            geoms: Chunked::new(),
            labels: Chunked::new(),
            pairs: Chunked::new(),
            interner: Interner::new(),
            layers: Vec::new(),
            index: None,
            entries: Chunked::new(),
            extent: LonLatBox::empty(),
            rows: 0,
        }
    }

    /// Bytes the store holds now, and (until the index is built) the bytes
    /// building the index will add.
    pub fn bytes(&self) -> usize {
        let layers: usize = self.layers.iter().map(|l| l.rows.bytes()).sum();
        let index = match &self.index {
            Some(tree) => tree.size() * INDEX_ENTRY_BYTES,
            // Bulk loading moves the entries into a vector and then into the
            // tree, so both are held for a moment.
            None => self.entries.bytes() + self.entries.len() * (INDEX_ENTRY_BYTES + 40),
        };
        self.coords.bytes()
            + self.rings.bytes()
            + self.polys.bytes()
            + self.geoms.bytes()
            + self.labels.bytes()
            + self.pairs.bytes()
            + self.interner.bytes()
            + layers
            + index
    }

    /// What the rows loaded so far take, without the unused ends of chunks,
    /// counting the index as at its build: the size per row a larger load
    /// of the same rows grows by.
    pub fn used_bytes(&self) -> usize {
        let layers: usize = self.layers.iter().map(|l| l.rows.used_bytes()).sum();
        let index = match &self.index {
            Some(tree) => tree.size() * INDEX_ENTRY_BYTES,
            None => self.entries.used_bytes() + self.entries.len() * (INDEX_ENTRY_BYTES + 40),
        };
        self.coords.used_bytes()
            + self.rings.used_bytes()
            + self.polys.used_bytes()
            + self.geoms.used_bytes()
            + self.labels.used_bytes()
            + self.pairs.used_bytes()
            + self.interner.bytes()
            + layers
            + index
    }

    /// What a store of `layers` layers allocates beyond [`Self::used_bytes`]
    /// at most: a partly used last chunk of everything.
    pub fn chunk_overhead(layers: usize) -> usize {
        Chunked::<RingRec>::chunk_bytes()
            + Chunked::<u32>::chunk_bytes() * 2
            + Chunked::<GeomRec>::chunk_bytes()
            + Chunked::<(u32, u32)>::chunk_bytes()
            + Chunked::<Entry>::chunk_bytes()
            + layers * Chunked::<Row>::chunk_bytes()
            + COORD_CHUNK * std::mem::size_of::<[f64; 2]>()
    }

    pub fn add_layer(&mut self, cfg: usize, label_col: bool) -> usize {
        self.layers.push(LayerData {
            cfg,
            label_col,
            rows: Chunked::new(),
        });
        self.layers.len() - 1
    }

    /// Intern a row's properties (a JSON object; anything else has none).
    /// Keys come in the object's order, sorted, as the native encoder writes them.
    pub fn add_props(&mut self, props: &JsonValue) -> (u32, u32) {
        let start = self.pairs.len() as u32;
        let mut n = 0;
        if let Some(object) = props.as_object() {
            for (k, v) in object {
                let key = self.interner.intern_key(k);
                let value = self.interner.intern_value(PropValue::from_json(v));
                self.pairs.push((key, value));
                n += 1;
            }
        }
        (start, n)
    }

    /// Add a row to `layer`, indexing its geometry (and label point, for a
    /// label column) when `index` is set.
    pub fn add_row(&mut self, layer: usize, row: Row, index: bool) -> u32 {
        let at = self.layers[layer].rows.push(row);
        if index {
            if row.geom != NONE {
                self.index_geom(layer, 0, at, row.geom);
            }
            if self.layers[layer].label_col && row.labels != NONE {
                let label = self.labels.get(row.labels);
                if label != NONE {
                    self.index_geom(layer, 1, at, label);
                }
            }
        }
        self.rows += 1;
        at
    }

    fn index_geom(&mut self, layer: usize, sel: u8, row: u32, geom: u32) {
        let b = self.geoms.get(geom).bbox;
        if b[0] > b[2] {
            return;
        }
        self.entries.push(Entry {
            env: AABB::from_corners([b[0], b[1]], [b[2], b[3]]),
            layer: layer as u16,
            sel,
            row,
        });
    }

    /// Build the spatial index over everything added with `index`.
    pub fn build_index(&mut self) {
        let mut entries = Vec::with_capacity(self.entries.len());
        entries.extend(self.entries.iter());
        self.entries = Chunked::new();
        self.index = Some(RTree::bulk_load(entries));
    }

    pub fn geom(&self, id: u32) -> GeomRec {
        self.geoms.get(id)
    }

    pub fn ring(&self, i: u32) -> &[[f64; 2]] {
        self.coords.slice(self.rings.get(i))
    }

    /// The rings of each polygon of a polygon geometry.
    pub fn polygons(&self, g: &GeomRec) -> impl Iterator<Item = std::ops::Range<u32>> + '_ {
        self.members(g).map(|(rings, _)| rings)
    }

    /// The rings of each member of a collection, and whether it is a
    /// polygon (else points or a line).
    pub fn members(&self, g: &GeomRec) -> impl Iterator<Item = (std::ops::Range<u32>, bool)> + '_ {
        let (p0, p1, r0) = (g.p0, g.p1, g.r0);
        (p0..p1).map(move |p| {
            let start = if p == p0 {
                r0
            } else {
                self.polys.get(p - 1) & !NOT_POLYGON
            };
            let end = self.polys.get(p);
            (start..end & !NOT_POLYGON, end & NOT_POLYGON == 0)
        })
    }

    /// Start a geometry; push its rings with [`GeomBuilder`], then `finish`.
    pub fn builder(&mut self) -> GeomBuilder<'_> {
        let r0 = self.rings.len() as u32;
        let p0 = self.polys.len() as u32;
        GeomBuilder {
            store: self,
            r0,
            p0,
            bbox: [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ],
            ring: None,
        }
    }
}

/// Writes one geometry into a [`Store`], projecting each position once.
pub(crate) struct GeomBuilder<'a> {
    store: &'a mut Store,
    r0: u32,
    p0: u32,
    bbox: [f64; 4],
    ring: Option<RingRec>,
}

impl GeomBuilder<'_> {
    /// Start a ring (or line, or set of points) of at most `n` positions.
    pub fn begin_ring(&mut self, n: usize) {
        let (chunk, start) = self.store.coords.reserve(n.max(1));
        self.ring = Some(RingRec {
            chunk,
            start,
            len: 0,
        });
    }

    /// Add a position, in longitude and latitude, to the current ring.
    pub fn push(&mut self, lon: f64, lat: f64) {
        let ring = self.ring.as_mut().expect("begin_ring first");
        let (x, y) = crate::tiles::lonlat_to_world(lon, lat);
        self.store.coords.push(ring.chunk, [x, y]);
        ring.len += 1;
        self.bbox = [
            self.bbox[0].min(x),
            self.bbox[1].min(y),
            self.bbox[2].max(x),
            self.bbox[3].max(y),
        ];
        self.store.extent.add(lon, lat);
    }

    /// End the current ring; an empty one is left out.
    pub fn end_ring(&mut self) {
        if let Some(ring) = self.ring.take() {
            if ring.len > 0 {
                self.store.rings.push(ring);
            }
        }
    }

    /// End a polygon: the rings since the last one are its rings.
    pub fn end_polygon(&mut self) {
        self.end_group(0);
    }

    /// End a point or line member of a collection: the rings since the last
    /// polygon or member are its own.
    pub fn end_member(&mut self) {
        self.end_group(NOT_POLYGON);
    }

    fn end_group(&mut self, flag: u32) {
        let end = self.store.rings.len() as u32;
        assert!(end < NOT_POLYGON, "too many rings in one store");
        let start = if self.store.polys.len() as u32 == self.p0 {
            self.r0
        } else {
            self.store.polys.get(self.store.polys.len() as u32 - 1) & !NOT_POLYGON
        };
        if end > start {
            self.store.polys.push(end | flag);
        }
    }

    /// The geometry, or `None` when it has no position (an empty geometry).
    pub fn finish(self, kind: Kind) -> Option<u32> {
        let r1 = self.store.rings.len() as u32;
        let p1 = self.store.polys.len() as u32;
        if r1 == self.r0 {
            return None;
        }
        Some(self.store.geoms.push(GeomRec {
            kind,
            r0: self.r0,
            r1,
            p0: self.p0,
            p1,
            bbox: self.bbox,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_keeps_values_across_chunks() {
        let mut c = Chunked::new();
        for i in 0..(CHUNK as u32 * 2 + 5) {
            assert_eq!(c.push(i), i);
        }
        assert_eq!(c.get(0), 0);
        assert_eq!(c.get(CHUNK as u32), CHUNK as u32);
        assert_eq!(c.get(CHUNK as u32 * 2 + 4), CHUNK as u32 * 2 + 4);
        assert_eq!(c.len(), CHUNK * 2 + 5);
        // Three chunks allocated in full, whatever is used of the last.
        assert!(c.bytes() >= 3 * CHUNK * 4);
        assert_eq!(c.iter().count(), c.len());
    }

    #[test]
    fn rings_are_contiguous_even_past_a_chunk() {
        let mut store = Store::new();
        let mut b = store.builder();
        b.begin_ring(COORD_CHUNK + 10);
        for i in 0..COORD_CHUNK + 10 {
            b.push(i as f64 * 1e-4, 0.0);
        }
        b.end_ring();
        let g = b.finish(Kind::Line).unwrap();
        let rec = store.geom(g);
        assert_eq!(store.ring(rec.r0).len(), COORD_CHUNK + 10);
    }

    #[test]
    fn properties_are_interned_once() {
        let mut store = Store::new();
        let a = store.add_props(&serde_json::json!({"name": "x", "n": 1, "f": 1.5, "ok": true}));
        let b = store.add_props(&serde_json::json!({"name": "x", "n": 1, "extra": null}));
        assert_eq!(a.1, 4);
        assert_eq!(b.1, 3);
        // Keys sorted, as serde_json's map iterates them
        let keys: Vec<&str> = (a.0..a.0 + a.1)
            .map(|i| store.interner.key(store.pairs.get(i).0))
            .collect();
        assert_eq!(keys, ["f", "n", "name", "ok"]);
        let value = |i: u32| store.interner.value(store.pairs.get(i).1).clone();
        // The same "x" and 1 in both rows
        assert_eq!(store.pairs.get(a.0 + 2).1, store.pairs.get(b.0 + 2).1);
        assert_eq!(value(a.0), PropValue::Double(1.5));
        assert_eq!(value(a.0 + 3), PropValue::Bool(true));
        assert_eq!(value(b.0), PropValue::Str("null".into()));
        assert_eq!(store.interner.values.len(), 5);
    }

    #[test]
    fn polygons_group_their_rings() {
        let mut store = Store::new();
        let mut b = store.builder();
        for (shell, holes) in [(4, 1), (4, 0)] {
            for _ in 0..1 + holes {
                b.begin_ring(shell);
                for (x, y) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 0.0)] {
                    b.push(x, y);
                }
                b.end_ring();
            }
            b.end_polygon();
        }
        let id = b.finish(Kind::Polygon).unwrap();
        let g = store.geom(id);
        let groups: Vec<_> = store.polygons(&g).collect();
        assert_eq!(groups, vec![0..2, 2..3]);
    }
}
