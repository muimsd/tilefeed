use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use deadpool_postgres::{
    Hook, HookError, Manager, ManagerConfig, Pool, PoolBuilder, RecyclingMethod, Runtime,
};
use serde_json::Value as JsonValue;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use tokio_postgres::Row;
use tracing::{debug, info, warn};

use crate::config::{DatabaseConfig, DerivedGeomType, LayerConfig};

/// Build one GeoJSON feature for export. With `tippecanoe_zoom`, the feature
/// carries Tippecanoe's per-feature zoom object (`"tippecanoe": {"minzoom",
/// "maxzoom"}`), which Tippecanoe honours and other GeoJSON readers ignore.
fn geojson_feature(
    id: i64,
    geometry: JsonValue,
    properties: JsonValue,
    tippecanoe_zoom: Option<TippecanoeZoom>,
) -> JsonValue {
    let mut feature = serde_json::json!({
        "type": "Feature",
        "id": id,
        "geometry": geometry,
        "properties": properties,
    });
    if let Some((minzoom, maxzoom)) = tippecanoe_zoom {
        let mut zoom = serde_json::Map::new();
        if let Some(z) = minzoom {
            zoom.insert("minzoom".into(), z.into());
        }
        if let Some(z) = maxzoom {
            zoom.insert("maxzoom".into(), z.into());
        }
        if !zoom.is_empty() {
            feature["tippecanoe"] = JsonValue::Object(zoom);
        }
    }
    feature
}

/// SQL for a feature's `properties` object, evaluated in a query whose FROM
/// is the layer's table (unaliased).
///
/// With `properties` listed, only those columns. Without, every column except
/// geometry and geography ones (the geometry is sent as the geometry, and
/// other spatial columns would land as hex WKB strings). The whole row is
/// referenced as `"schema"."table".*`: a bare `"table"` would resolve to a
/// column of the same name, if the table has one.
pub(crate) fn properties_sql(layer: &LayerConfig, schema: &str) -> String {
    match &layer.properties {
        Some(props) => {
            let cols = props
                .iter()
                .map(|p| format!("\"{}\"", p))
                .collect::<Vec<_>>()
                .join(", ");
            format!("row_to_json((SELECT r FROM (SELECT {cols}) r))")
        }
        // `SELECT *` has no table inside the scalar subquery, so the row
        // comes from the outer table instead. The column list is an
        // uncorrelated subquery, planned once per statement.
        None => format!(
            r#"(to_jsonb("{schema}"."{table}".*) - ARRAY(
                SELECT a.attname::text FROM pg_attribute a
                JOIN pg_type t ON t.oid = a.atttypid
                WHERE a.attrelid = '"{schema}"."{table}"'::regclass
                  AND a.attnum > 0 AND NOT a.attisdropped
                  AND t.typname IN ('geometry', 'geography')))"#,
            table = layer.table,
        ),
    }
}

/// The `(minzoom, maxzoom)` a layer sets explicitly; an unset bound is left
/// out of Tippecanoe's per-feature object.
pub type TippecanoeZoom = (Option<u8>, Option<u8>);

/// The declared SRID of each geometry column, by `(schema, table, column)`,
/// and when it was looked up. `None` when the column has none (an
/// unconstrained `geometry`).
type SridCache = Arc<Mutex<HashMap<(String, String, String), (Option<i32>, Instant)>>>;

/// The kind of each id column, by `(schema, table, column)`, and when it was
/// looked up ([`PostgisReader::id_kind`]).
type IdKindCache = Arc<Mutex<HashMap<(String, String, String), (IdKind, Instant)>>>;

/// How a layer's id column becomes MVT feature ids, from the column's type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IdKind {
    /// `smallint`, `integer` or `bigint`: the value itself is the MVT id
    /// (read as it always was), and updates look rows up as `bigint`. Also
    /// a column that isn't there: its queries fail naming it.
    Integer,
    /// A domain over one of those (or over a domain over one, at any
    /// depth): the value cast to `bigint`.
    IntegerDomain,
    /// Any other type (uuid, text, numeric, …): the MVT id is
    /// [`hashed_id_sql`] of the id's [key](IdKind::key_sql), and updates
    /// compare in the column's own type, `type_name` (`format_type` with the
    /// column's modifier: `character` alone is `character(1)`, and a cast to
    /// it would cut ids to one letter), so its index is used. `base` is the
    /// type under any domains (`pg_type.typname`: `timestamptz`, `uuid`, …,
    /// for a type of `pg_catalog`, which decides the key's form as
    /// `sql/setup_notify.sql` decides it by type; `schema.typname` for any
    /// other, so a `myschema.date` is never taken for a date). `stable`:
    /// whether its key is the same in every session ([`IdKind::has_stable_key`]).
    Hashed {
        type_name: String,
        base: String,
        stable: bool,
    },
}

/// A time of day followed by a UTC offset, at the end of a text (a POSIX
/// regular expression, without backslashes for any
/// `standard_conforming_strings`).
const TIME_WITH_OFFSET: &str =
    "[0-9]:[0-9]{2}(:[0-9]{2}([.][0-9]*)?)?[[:space:]]*(Z|z|[+-][0-9]{2}(:?[0-9]{2}){0,2})$";

/// Base types (`typname`) whose text depends on the session's settings,
/// and have no form of their own ([`IdKind::key_sql`]): a notification
/// written under other settings misses its row, and the hash changes with
/// them. `tilefeed validate` reports such id columns.
pub(crate) const SESSION_DEPENDENT_ID_TYPES: &[(&str, &str)] = &[
    ("float4", "extra_float_digits"),
    ("float8", "extra_float_digits"),
    ("interval", "IntervalStyle"),
    ("money", "lc_monetary"),
    ("bytea", "bytea_output"),
];

/// Base types of `pg_catalog` (`typname`) whose ids have a key
/// ([`IdKind::key_sql`]) the same in every session: their text, or for
/// dates and timestamps the form tilefeed writes. Enums (their labels) and
/// the `citext` extension's type (in the extension's own schema) are too.
/// Any other id type works, hashed from its text, but `tilefeed validate`
/// reports it: as an issue when its text depends on the session (an array
/// or range of dates or floats, a `reg*` type's on `search_path`), as a
/// warning when tilefeed doesn't know that it doesn't.
pub(crate) const STABLE_KEY_ID_TYPES: &[&str] = &[
    "int2",
    "int4",
    "int8",
    "uuid",
    "text",
    "varchar",
    "bpchar",
    "numeric",
    "date",
    "timestamp",
    "timestamptz",
    "time",
    "timetz",
    "bool",
    "oid",
    "name",
    "inet",
    "cidr",
    "macaddr",
    "macaddr8",
];

impl IdKind {
    /// Whether the id's key is the same in every session (integers, and
    /// [`STABLE_KEY_ID_TYPES`], enums and `citext` under any domains): a
    /// notification written under other settings finds its row, and the
    /// MVT ids never change with them.
    pub(crate) fn has_stable_key(&self) -> bool {
        match self {
            IdKind::Integer | IdKind::IntegerDomain => true,
            IdKind::Hashed { stable, .. } => *stable,
        }
    }

    /// What a work file of a build records, so a resumed build never mixes
    /// ids drawn under another scheme: every integer column draws the same
    /// ids, a hashed one depends on its type's text form.
    pub(crate) fn scheme(&self) -> String {
        match self {
            IdKind::Integer | IdKind::IntegerDomain => "int".to_string(),
            IdKind::Hashed { type_name, .. } => format!("hash:{type_name}"),
        }
    }

    /// The id's key, as SQL text for the quoted column `id`: what the
    /// notification trigger sends for a non-integer id (sql/setup_notify.sql)
    /// and what is hashed, the same in every session. Most types' text
    /// already is: integers, uuid, text, numeric, time. Dates and timestamps
    /// are written in their text form of JSON (ISO 8601, whatever the
    /// `DateStyle`), and a `timestamptz` at UTC first (no offset, whatever
    /// the `TimeZone`): `2024-02-03`, `2024-02-03T04:05:06.5`.
    pub(crate) fn key_sql(&self, id: &str) -> String {
        let base = match self {
            IdKind::Hashed { base, .. } => base.as_str(),
            _ => "",
        };
        match base {
            "date" | "timestamp" => format!("(to_jsonb({id}) #>> '{{}}')"),
            "timestamptz" => format!("(to_jsonb(({id}) AT TIME ZONE 'UTC') #>> '{{}}')"),
            _ => id.to_string(),
        }
    }

    /// SQL turning a key (text, [`IdKind::key_sql`]) back into a value of the
    /// column's type, `type_name`. A `timestamptz` key is read at UTC,
    /// unless it ends in an offset (`+05:30`, `Z`), as `to_jsonb` writes one
    /// in the session's time zone: either way, whatever tilefeed's own.
    fn value_from_key_sql(&self, key: &str, type_name: &str) -> String {
        match self {
            IdKind::Hashed { base, .. } if base == "timestamptz" => format!(
                "(CASE WHEN ({key}) ~ '{TIME_WITH_OFFSET}' THEN ({key})::timestamptz \
                 ELSE ({key})::timestamp AT TIME ZONE 'UTC' END)::{type_name}"
            ),
            _ => format!("({key})::{type_name}"),
        }
    }

    /// The SELECT expression whose value (a 64-bit integer, or NULL) is the
    /// feature's MVT id, for the quoted column `id`.
    pub(crate) fn select_sql(&self, id: &str) -> String {
        match self {
            IdKind::Integer => id.to_string(),
            IdKind::IntegerDomain => format!("({id})::bigint"),
            IdKind::Hashed { .. } => hashed_id_sql(&self.key_sql(id)),
        }
    }
}

/// What `validate` checked of a layer: `issues` fail it (the exit code is
/// 1), `warnings` are printed and don't.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LayerChecks {
    pub issues: Vec<String>,
    pub warnings: Vec<String>,
}

/// Why an id type has no stable key ([`PostgisReader::unstable_id_reason`]).
enum UnstableId {
    /// Its text depends on the session: a `validate` issue.
    Known(String),
    /// Tilefeed doesn't know that it doesn't: a warning, which doesn't
    /// fail `validate` (an extension's type, a lookup that failed).
    Unknown(String),
}

/// The MVT id of a feature whose id isn't an integer, as SQL: the low 53
/// bits of `hashtextextended` of the id's text, so a client keeping ids in a
/// double (JavaScript, MapLibre's feature state) sees them exactly. Two ids
/// can share a hash: among n ids, the chance that any two do is about
/// n²/2⁵⁴ (one in 18,000 for a million rows). MVT ids are only hints for
/// clients, so the tiles stay correct; two such features would share their
/// feature state. NULL for a NULL id, drawn as id 0 as integer ids always
/// were. The same hash as [`point_keep_position_sql`].
pub(crate) fn hashed_id_sql(id_expr: &str) -> String {
    format!("(hashtextextended(({id_expr})::text, 0) & 9007199254740991)")
}

/// How long a looked-up SRID is trusted. `&&` between geometries of different
/// SRIDs compares their coordinates without an error, so a column changed to
/// another SRID (`ALTER … TYPE geometry(…, 3857) USING ST_Transform(…)`)
/// would get a prefilter in the wrong units and lose rows; this bounds that
/// to a minute. A full generation also clears the cache
/// ([`PostgisReader::forget_columns`]).
const SRID_TTL: Duration = Duration::from_secs(60);

/// Web Mercator's x at ±180°. 3857 geometries beyond it come back from
/// `ST_Transform` with their longitude wrapped into [-180, 180].
const MERCATOR_MAX_X: &str = "20037508.342789244";

/// Limits of a source connection pool (`[source_pools]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolLimits {
    pub max_size: usize,
    pub connect_timeout: Duration,
    pub query_timeout: Duration,
}

#[derive(Clone)]
pub struct PostgisReader {
    pool: Pool,
    srids: SridCache,
    ids: IdKindCache,
    /// Whether each geometry column has a spatial index of its own, by
    /// `(schema, table, column)` ([`PostgisReader::point_walk`]).
    indexed: IndexCache,
    /// [`WALK_ABOVE`], but for tests, which force either way.
    pub(crate) walk_above: u32,
    /// Tests lose the first point of every tile wider than this many
    /// degrees ([`PostgisReader::first_point`]).
    #[cfg(test)]
    pub(crate) lose_first_wider_than: Option<f64>,
}

/// Whether each geometry column has a usable spatial index, and when it was
/// looked up.
type IndexCache = Arc<Mutex<HashMap<(String, String, String), (bool, Instant)>>>;

/// A tile with at least this many rows (counted by the column's index
/// alone: not the layer's filter, which may be costly, nor the exact test)
/// finds its first point by [walking](first_point_sql) the quadtree instead
/// of scanning. The scan costs about 1.1 µs a row (each row's quadkey, then
/// a sort), the walk about 5 ms whatever the tile (31 steps of up to 4
/// index probes), and counting about 0.5 µs a row up to this. So a tile
/// just under it scans in about 4 ms and one just over walks in about 6:
/// neither side of the line costs much, and twice the line would cost both
/// twice as much to count. Measured on PostgreSQL 16 (JIT off), a million
/// points, the whole tile query: z0 1.27 s scanning, 0.17 s walking (0.13 s
/// without a first point); z3 (16,000 rows) 75 ms and 23 ms.
pub(crate) const WALK_ABOVE: u32 = 2048;

/// What a [walk](first_point_sql) needs of a point column with a spatial
/// index ([`PostgisReader::point_walk`]): the table, the column and its
/// SRID, so each probe is an `&&` the index answers.
#[derive(Debug, Clone)]
pub(crate) struct PointWalk {
    table: String,
    column: String,
    srid: i32,
    above: u32,
}

impl PointWalk {
    /// Walk tiles of more than `above` rows (tests force either way).
    #[cfg(test)]
    pub(crate) fn set_above(&mut self, above: u32) {
        self.above = above;
    }

    /// SQL: whether the column's box meets `env`, an EPSG:4326 envelope, as
    /// an `&&` the index answers. In 3857, `env` is cut to the Mercator
    /// square first, and the rows past its edges are let through too (the
    /// exact cell test follows): those the edge cells hold.
    fn index_sql(&self, env: &str) -> String {
        let col = quote_ident(&self.column);
        match self.srid {
            3857 => {
                let m = MERCATOR_MAX_X;
                format!(
                    "({col} && ST_Transform(ST_MakeEnvelope(greatest(ST_XMin({env}), -180), greatest(ST_YMin({env}), -85.06), \
                     least(ST_XMax({env}), 180), least(ST_YMax({env}), 85.06), 4326), 3857) \
                     OR {col} && ST_MakeEnvelope({m}, -1e30, 1e30, 1e30, 3857) OR {col} && ST_MakeEnvelope(-1e30, -1e30, -{m}, 1e30, 3857) \
                     OR {col} && ST_MakeEnvelope(-1e30, {m}, 1e30, 1e30, 3857) OR {col} && ST_MakeEnvelope(-1e30, -1e30, 1e30, -{m}, 3857))"
                )
            }
            _ => format!("{col} && {env}"),
        }
    }

    /// SQL: whether the tile `$1..$4` has [`PointWalk::above`] rows or more,
    /// by the index alone.
    fn big_tile_sql(&self) -> String {
        format!(
            "(SELECT count(*) FROM (SELECT 1 FROM {} WHERE {} LIMIT {}) s) >= {}",
            self.table,
            self.index_sql("ST_MakeEnvelope($1, $2, $3, $4, 4326)"),
            self.above,
            self.above,
        )
    }
}

/// An index-usable prefilter for a column whose exact test is
/// `ST_Intersects(<column in 4326>, ST_MakeEnvelope($1, $2, $3, $4, 4326))`.
/// That test wraps the column in `ST_Transform`, so on its own PostgreSQL
/// can't use the column's spatial index and scans the table for every tile.
///
/// The prefilter compares the bare column with the envelope in the column's
/// own SRID. It must keep every row the exact test keeps, so it is only
/// emitted where the envelope's bounding box in that SRID is exact: 4326
/// itself, and 3857, where both axes are monotonic functions of longitude
/// and latitude alone. Other SRIDs (and unconstrained columns, whose rows
/// may mix SRIDs) get no prefilter and keep the scan.
///
/// In 3857, rows reaching past ±180° (x beyond [`MERCATOR_MAX_X`]) are let
/// through as well, since the exact test sees them wrapped to the other side
/// of the world; each part is an `&&` the index answers.
fn bbox_prefilter(col: &str, srid: Option<i32>) -> String {
    bbox_prefilter_at(col, srid, 1)
}

/// [`bbox_prefilter`] of the envelope bound at `$p..$p+3` instead of `$1..$4`.
fn bbox_prefilter_at(col: &str, srid: Option<i32>, p: usize) -> String {
    let (a, b, c, d) = (p, p + 1, p + 2, p + 3);
    match srid {
        Some(4326) => format!(r#""{col}" && ST_MakeEnvelope(${a}, ${b}, ${c}, ${d}, 4326) AND "#),
        // Clamped short of the poles, where Mercator is infinite; tiles stop
        // at ±85.0511, and a row beyond reaches them only if its box does.
        Some(3857) => {
            let m = MERCATOR_MAX_X;
            format!(
                r#"("{col}" && ST_Transform(ST_MakeEnvelope(${a}, GREATEST(${b}::float8, -85.06), ${c}, LEAST(${d}::float8, 85.06), 4326), 3857) OR "{col}" && ST_MakeEnvelope({m}, -1e30, 1e30, 1e30, 3857) OR "{col}" && ST_MakeEnvelope(-1e30, -1e30, -{m}, 1e30, 3857)) AND "#
            )
        }
        _ => String::new(),
    }
}

/// Run a per-tile query through the connection's statement cache, so it is
/// parsed and planned once per connection instead of once per tile (planning
/// a PostGIS query takes milliseconds; an indexed tile lookup well under one).
/// A table altered under a cached statement can fail it with "cached plan
/// must not change result type", and a statement can go missing on the
/// server (a pooler that moved the session, `DISCARD ALL`): either way that
/// statement is dropped and prepared again, once.
pub(crate) async fn query_cached(
    client: &deadpool_postgres::Object,
    query: &str,
    params: &[&(dyn ToSql + Sync)],
) -> std::result::Result<Vec<Row>, tokio_postgres::Error> {
    let statement = client.prepare_cached(query).await?;
    match client.query(&statement, params).await {
        Err(e)
            if e.code() == Some(&SqlState::FEATURE_NOT_SUPPORTED)
                || e.code() == Some(&SqlState::INVALID_SQL_STATEMENT_NAME) =>
        {
            client.statement_cache.remove(query, &[]);
            let statement = client.prepare_cached(query).await?;
            client.query(&statement, params).await
        }
        result => result,
    }
}

/// [`query_cached`] for a per-tile query: `$1..$4` are the tile's bounds,
/// `$5` the point keep fraction when there is one, then four for each of
/// `buffer`'s boxes ([`buffer_sql`]).
async fn query_tile(
    client: &deadpool_postgres::Object,
    query: &str,
    bounds: &Bounds,
    point_keep: Option<f64>,
    buffer: &[Bounds],
) -> std::result::Result<Vec<Row>, tokio_postgres::Error> {
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![
        &bounds.min_lon,
        &bounds.min_lat,
        &bounds.max_lon,
        &bounds.max_lat,
    ];
    if let Some(keep) = &point_keep {
        params.push(keep);
    }
    for b in buffer {
        params.extend([
            &b.min_lon as &(dyn ToSql + Sync),
            &b.min_lat,
            &b.max_lon,
            &b.max_lat,
        ]);
    }
    query_cached(client, query, &params).await
}

/// The test of a tile query's rows drawn in its buffer, `boxes` of them
/// bound after `$1..$4` and the keep fraction (when `keeps`): `point` (SQL,
/// in 4326) in one of them, through the `col` prefilter of its `srid`.
/// Bound, not written out, so the statement cache holds one statement per
/// shape, not one per tile.
fn buffer_sql(col: &str, srid: Option<i32>, point: &str, boxes: usize, keeps: bool) -> String {
    let start = if keeps { 6 } else { 5 };
    let tests: Vec<String> = (0..boxes)
        .map(|i| {
            let p = start + 4 * i;
            format!(
                "({}ST_Intersects({point}, ST_MakeEnvelope(${}, ${}, ${}, ${}, 4326)))",
                bbox_prefilter_at(col, srid, p),
                p,
                p + 1,
                p + 2,
                p + 3
            )
        })
        .collect();
    format!("({})", tests.join(" OR "))
}

/// Where a feature's id falls in [0, 1) for point thinning, as SQL: a point
/// is kept at a zoom when this is below that zoom's keep fraction. A hash of
/// the id's text, so ids of any type work (integers, uuids, text), and a
/// function of the id alone: full generation, on-demand renders and updates
/// keep the same points, a point kept at one zoom is kept at every deeper
/// one, and an edit never changes which other points pass (beside them, a
/// tile keeps its [`first_point_sql`]). NULL for a
/// NULL id. `hashtextextended` is stable across PostgreSQL versions (hash
/// partitioning depends on it); 53 bits of it fill a float8 exactly.
///
/// `id_expr` is the id's key ([`IdKind::key_sql`]).
pub(crate) fn point_keep_position_sql(id_expr: &str) -> String {
    format!("{}::float8 / 9007199254740992", hashed_id_sql(id_expr))
}

/// The envelope of a tile query's bounds, `$1..$4`.
pub(crate) const TILE_ENVELOPE: &str = "ST_MakeEnvelope($1, $2, $3, $4, 4326)";

/// A tile's first point, in the order Tippecanoe reads features: the
/// quadkey of the point's position (the north-west corner of its box, for a
/// multipoint), longitude bit before latitude bit, then its
/// [`point_keep_position_sql`]. Thinning always keeps it, as Tippecanoe keeps
/// the first feature of every tile, so a tile with points never loses them
/// all, however few the layer has. The quadkey takes 31 bits of each axis of
/// the Web Mercator square; [`crate::tiles::tile_order`] is the same in Rust.
///
/// SQL for the first point's position (NULL when it has no id, or there is
/// no point), from the rows of `from_where` (`FROM … WHERE …`, the points a
/// tile draws before thinning): `point` is each row's point geometry in
/// EPSG:4326, `id_expr` its id's key
/// ([`IdKind::key_sql`]). With `within` (an envelope's SQL, such as
/// [`TILE_ENVELOPE`]), only points inside it count (label points, whose
/// rows are chosen by their polygon).
///
/// With `walk` (a point column with a spatial index, and not `within`), a
/// tile of [`WALK_ABOVE`] rows or more walks the quadtree instead of
/// scanning: from the world down 31 levels, into the first child (in quadkey
/// order) holding a row, each child asked by an `EXISTS` the index answers,
/// then the lowest position in the cell reached. The same point as the scan,
/// in milliseconds for any tile. Its worst case is a layer filter (or the
/// point test, in a layer mixing points with other geometries) that rejects
/// the rows early in quadkey order: a probe reads every rejected row of its
/// cell before it finds one that passes, or finds none. A row is read at
/// most once per level, and in practice about once: on a million points
/// with a filter keeping only those east of 170°, the z0 tile took 440 ms
/// walking and 330 ms scanning. A filter keeping one row in a thousand,
/// spread out, walks in 94 ms (322 ms scanning).
pub(crate) fn first_point_sql(
    id_expr: &str,
    point: &str,
    from_where: &str,
    within: Option<&str>,
    walk: Option<&PointWalk>,
) -> String {
    let pos = point_keep_position_sql(id_expr);
    let scan_within = within.map_or(String::new(), |envelope| {
        format!("WHERE ST_Intersects(g, {envelope}) ")
    });
    let (x, y) = (cell_x_sql("g"), cell_y_sql("g"));
    // Each value once per row: the point, then its cell, then the key.
    let scan = format!(
        "(SELECT p FROM (SELECT p, {x} AS x, {y} AS y \
         FROM (SELECT {pos} AS p, {point} AS g {from_where} OFFSET 0) f {scan_within}OFFSET 0) f \
         ORDER BY ({spread_x} << 1) | {spread_y}, p LIMIT 1)",
        spread_x = spread_sql("f.x"),
        spread_y = spread_sql("f.y"),
    );
    let Some(walk) = walk.filter(|_| within.is_none()) else {
        return scan;
    };
    // Whether the cell (`level`, `cx`, `cy`) holds a row's point.
    let probe = |level: &str, cx: &str, cy: &str| {
        format!(
            "EXISTS (SELECT 1 FROM (SELECT {x} AS x, {y} AS y \
             FROM (SELECT {point} AS g {from_where} AND {index} OFFSET 0) f OFFSET 0) s \
             WHERE s.x >> (31 - {level}) = {cx} AND s.y >> (31 - {level}) = {cy})",
            index = walk.index_sql(&cell_envelope_sql(level, cx, cy)),
        )
    };
    // Children in quadkey order: x bit, then y bit.
    let children: Vec<String> = (0..4)
        .map(|o| {
            let (dx, dy) = (o >> 1, o & 1);
            format!(
                "WHEN {} THEN {o}",
                probe(
                    "(tilefeed_walk.lvl + 1)",
                    &format!("(tilefeed_walk.cx * 2 + {dx})"),
                    &format!("(tilefeed_walk.cy * 2 + {dy})")
                )
            )
        })
        .collect();
    let lowest = format!(
        "(SELECT min(p) FROM (SELECT p, {x} AS x, {y} AS y \
         FROM (SELECT {pos} AS p, {point} AS g {from_where} AND {index} OFFSET 0) f OFFSET 0) s \
         WHERE s.x = tilefeed_walk.cx AND s.y = tilefeed_walk.cy)",
        index = walk.index_sql(&cell_envelope_sql(
            "31",
            "tilefeed_walk.cx",
            "tilefeed_walk.cy"
        )),
    );
    let walked = format!(
        "(WITH RECURSIVE tilefeed_walk(lvl, cx, cy) AS (\
         SELECT 0, 0::int8, 0::int8 \
         UNION ALL \
         SELECT tilefeed_walk.lvl + 1, tilefeed_walk.cx * 2 + (tilefeed_child.o >> 1), tilefeed_walk.cy * 2 + (tilefeed_child.o & 1) \
         FROM tilefeed_walk, LATERAL (SELECT CASE {} END AS o OFFSET 0) tilefeed_child \
         WHERE tilefeed_walk.lvl < 31 AND tilefeed_child.o IS NOT NULL) \
         SELECT {lowest} FROM tilefeed_walk WHERE tilefeed_walk.lvl = 31)",
        children.join(" "),
    );
    // One scalar subquery: a parallel plan computes every subquery of the
    // query's own before it starts, both branches of a bare CASE included;
    // inside one, only the branch taken runs.
    format!(
        "(SELECT CASE WHEN {} THEN {walked} ELSE {scan} END)",
        walk.big_tile_sql()
    )
}

/// The quadkey cell of a point geometry `g` (EPSG:4326, the north-west
/// corner of its box) along x, as SQL: 31 bits of the Web Mercator square.
fn cell_x_sql(g: &str) -> String {
    let world = 2147483648u64;
    format!(
        "least(greatest(floor((ST_XMin({g}) + 180) / 360 * {world}), 0), {})::int8",
        world - 1
    )
}

/// [`cell_x_sql`] along y, from the north. A latitude past Web Mercator's
/// edge lands on the edge row, as in Rust.
fn cell_y_sql(g: &str) -> String {
    let world = 2147483648u64;
    format!(
        "least(greatest(floor((1 - asinh(tan(radians(ST_YMax({g})))) / pi()) / 2 * {world}), 0), {})::int8",
        world - 1
    )
}

/// The EPSG:4326 envelope of quadkey cell (`level`, `cx`, `cy`), as SQL,
/// grown by 1e-9° so a point that rounding puts in the cell meets it (the
/// exact cell test follows): a point at 3e-15° north lands in the row south
/// of the equator, whose envelope ends at 0. A cell on the square's edge reaches past it,
/// as far as the clamped cells of [`cell_x_sql`] and [`cell_y_sql`] do: the
/// north row to the pole and beyond, and so on.
fn cell_envelope_sql(level: &str, cx: &str, cy: &str) -> String {
    let n = format!("(1::int8 << {level})");
    let edge = |i: &str, at_start: &str, at_end: &str, inside: &str| {
        format!(
            "(CASE WHEN {i} <= 0 THEN {at_start} WHEN {i} >= {n} THEN {at_end} ELSE {inside} END)"
        )
    };
    let lon = |col: &str| {
        edge(
            col,
            "-1e30",
            "1e30",
            &format!("({col})::float8 * 360 / {n}::float8 - 180"),
        )
    };
    let lat = |row: &str| {
        edge(
            row,
            "1e30",
            "-1e30",
            &format!("degrees(atan(sinh(pi() * (1 - 2 * ({row})::float8 / {n}::float8))))"),
        )
    };
    format!(
        "ST_Expand(ST_MakeEnvelope({}, {}, {}, {}, 4326), 1e-9)",
        lon(cx),
        lat(&format!("({cy}) + 1")),
        lon(&format!("({cx}) + 1")),
        lat(cy),
    )
}

/// `v` (31 bits) with a zero between each of its bits, as SQL: by byte,
/// through a table of the 256 spread bytes. (PostgreSQL gives `|`, `&`, `<<`
/// and `>>` one precedence, left to right: every term is parenthesized.)
fn spread_sql(v: &str) -> String {
    let table: Vec<String> = (0..256u64)
        .map(|b| crate::tiles::spread_bits(b).to_string())
        .collect();
    let table = format!("('{{{}}}'::int8[])", table.join(","));
    let terms: Vec<String> = (0..4)
        .map(|i| format!("({table}[(({v} >> {}) & 255) + 1] << {})", 8 * i, 16 * i))
        .collect();
    format!("({})", terms.join(" | "))
}

/// `AND …` thinning points: keeping those whose [`point_keep_position_sql`]
/// of the id's key `id_key` ([`IdKind::key_sql`]) is below `$5`, those
/// without an id, and the tile's first point (`first`, a
/// [`first_point_sql`]). With `geom_col`, rows that aren't points pass
/// untouched; without it (label points) every row is a point.
fn point_keep_sql(id_key: &str, geom_col: Option<&str>, first: &str) -> String {
    let pos = point_keep_position_sql(id_key);
    let kept = format!("(COALESCE({pos} < $5::float8, true) OR {pos} = {first})");
    match geom_col {
        Some(g) => {
            format!(r#" AND (GeometryType("{g}") NOT IN ('POINT', 'MULTIPOINT') OR {kept})"#)
        }
        None => format!(" AND {kept}"),
    }
}

/// `name` as a quoted SQL identifier, any `"` in it doubled.
pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The `ST_Envelope` of what an update must redraw for a row: its geometry
/// in 4326, and its label point, which a label_point_column may place
/// outside the geometry.
fn update_bounds_geom(layer: &LayerConfig, geom_col: &str) -> String {
    let geom_4326 = layer.col_4326(geom_col);
    match layer.active_label_column() {
        Some(label_col) => format!(
            "ST_Envelope(ST_Collect({geom_4326}, {}))",
            layer.to_4326(&format!(r#"COALESCE("{label_col}", "{geom_col}")"#))
        ),
        None => format!("ST_Envelope({geom_4326})"),
    }
}

/// The query of [`PostgisReader::get_feature_bounds`], `$1` the ids: a
/// `bigint[]` for integer columns (`feature_id`, the id), else a `text[]`
/// (`feature_key`, the id text asked for) cast to the column's type one id
/// at a time, which the column's index answers.
pub(crate) fn feature_bounds_sql(layer: &LayerConfig, kind: &IdKind) -> String {
    let schema = layer.schema.as_deref().unwrap_or("public");
    let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");
    // Quoted, `"` doubled: an id column like `my"id` (geometry and table
    // names are written as they always were).
    let id = quote_ident(layer.id_column.as_deref().unwrap_or("id"));
    let bounds_geom = update_bounds_geom(layer, geom_col);
    let mut query = match kind {
        IdKind::Integer | IdKind::IntegerDomain => format!(
            r#"SELECT
                {id}::bigint as feature_id,
                ST_XMin({bounds_geom}) as xmin,
                ST_YMin({bounds_geom}) as ymin,
                ST_XMax({bounds_geom}) as xmax,
                ST_YMax({bounds_geom}) as ymax
            FROM "{schema}"."{table}"
            WHERE {id} = ANY($1::bigint[]) AND "{geom_col}" IS NOT NULL"#,
            table = layer.table,
        ),
        IdKind::Hashed { type_name, .. } => format!(
            r#"SELECT
                tilefeed_ids.tilefeed_key as feature_key,
                ST_XMin({bounds_geom}) as xmin,
                ST_YMin({bounds_geom}) as ymin,
                ST_XMax({bounds_geom}) as xmax,
                ST_YMax({bounds_geom}) as ymax
            FROM unnest($1::text[]) AS tilefeed_ids(tilefeed_key)
            JOIN "{schema}"."{table}"
              ON {id} = {value}
            WHERE "{geom_col}" IS NOT NULL"#,
            table = layer.table,
            value = kind.value_from_key_sql("tilefeed_ids.tilefeed_key", type_name),
        ),
    };
    if let Some(ref filter) = layer.filter {
        query.push_str(&format!(" AND ({})", filter));
    }
    query
}

/// [`feature_bounds_sql`] for a type without `=`: the ids compared as keys
/// (`feature_key`, [`IdKind::key_sql`]), which no index answers.
fn feature_bounds_by_text_sql(layer: &LayerConfig, kind: &IdKind) -> String {
    let schema = layer.schema.as_deref().unwrap_or("public");
    let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");
    // Quoted, `"` doubled: an id column like `my"id` (geometry and table
    // names are written as they always were).
    let id = quote_ident(layer.id_column.as_deref().unwrap_or("id"));
    let bounds_geom = update_bounds_geom(layer, geom_col);
    let key = kind.key_sql(&id);
    let mut query = format!(
        r#"SELECT
            ({key})::text as feature_key,
            ST_XMin({bounds_geom}) as xmin,
            ST_YMin({bounds_geom}) as ymin,
            ST_XMax({bounds_geom}) as xmax,
            ST_YMax({bounds_geom}) as ymax
        FROM "{schema}"."{table}"
        WHERE ({key})::text = ANY($1::text[]) AND "{geom_col}" IS NOT NULL"#,
        table = layer.table,
    );
    if let Some(ref filter) = layer.filter {
        query.push_str(&format!(" AND ({})", filter));
    }
    query
}

/// A row's `xmin`, `ymin`, `xmax`, `ymax`.
fn bounds_of(row: &Row) -> Bounds {
    Bounds {
        min_lon: row.get("xmin"),
        min_lat: row.get("ymin"),
        max_lon: row.get("xmax"),
        max_lat: row.get("ymax"),
    }
}

/// A value the statement couldn't take: an id that isn't valid for the
/// column's type (SQLSTATE class 22), or fails its domain's `CHECK` (23514).
fn is_data_exception(e: &tokio_postgres::Error) -> bool {
    e.code()
        .is_some_and(|c| c.code().starts_with("22") || *c == SqlState::CHECK_VIOLATION)
}

/// Run `setup` ([`DatabaseConfig::session_setup`]) on a new connection,
/// before its first query. A setting the server doesn't have (`jit` before
/// PostgreSQL 11: undefined_object, 42704) is skipped: tilefeed works
/// without it. Any other error fails the connection.
pub(crate) async fn set_up_session(
    client: &tokio_postgres::Client,
    setup: &str,
) -> std::result::Result<(), tokio_postgres::Error> {
    match client.batch_execute(setup).await {
        Err(e) if e.code() == Some(&SqlState::UNDEFINED_OBJECT) => {
            debug!("Skipped `{setup}` on a new connection: {e}");
            Ok(())
        }
        result => result,
    }
}

/// `builder`, running `setup` on every connection it makes.
pub(crate) fn with_session_setup(builder: PoolBuilder, setup: Option<&'static str>) -> PoolBuilder {
    match setup {
        Some(setup) => builder.post_create(Hook::async_fn(move |client, _| {
            Box::pin(async move {
                set_up_session(client, setup)
                    .await
                    .map_err(HookError::Backend)
            })
        })),
        None => builder,
    }
}

impl PostgisReader {
    pub async fn connect(config: &DatabaseConfig) -> Result<Self> {
        let reader = Self::lazy(config)?;
        let pool_size = reader.max_connections();

        // Verify connectivity
        let _client = reader.pool.get().await.with_context(|| {
            format!(
                "Failed to connect to PostGIS (sslmode={})",
                config.sslmode.as_str()
            )
        })?;
        info!(
            "Connected to PostGIS (pool_size={}, sslmode={})",
            pool_size,
            config.sslmode.as_str()
        );

        Ok(reader)
    }

    /// A reader whose connections are made when first needed, so building it
    /// never waits for (or fails on) an unreachable database.
    pub fn lazy(config: &DatabaseConfig) -> Result<Self> {
        let tls = crate::pgtls::make_tls_connector(config)?;
        let manager = Manager::from_config(
            config.pg_config(),
            tls,
            ManagerConfig {
                recycling_method: RecyclingMethod::Fast,
            },
        );

        let pool = with_session_setup(Pool::builder(manager), config.session_setup())
            .max_size(config.pool_size.unwrap_or(4))
            .runtime(Runtime::Tokio1)
            .build()
            .context("Failed to build connection pool")?;
        Ok(Self {
            pool,
            srids: SridCache::default(),
            ids: IdKindCache::default(),
            indexed: IndexCache::default(),
            walk_above: WALK_ABOVE,
            #[cfg(test)]
            lose_first_wider_than: None,
        })
    }

    /// [`lazy`](Self::lazy), for a source pool: `limits.max_size`
    /// connections, connecting and waiting for a free connection give up
    /// after their timeouts, and the server cancels any statement running
    /// longer than `limits.query_timeout` (`statement_timeout`), so a slow
    /// database fails its own queries instead of holding connections. A
    /// `statement_timeout_ms` of the database's own replaces that one.
    pub fn lazy_with_limits(config: &DatabaseConfig, limits: PoolLimits) -> Result<Self> {
        let tls = crate::pgtls::make_tls_connector(config)?;
        let mut pg = config.pg_config();
        pg.connect_timeout(limits.connect_timeout);
        if config.statement_timeout_ms.is_none() {
            let ms = limits.query_timeout.as_millis() as u64;
            pg.options(crate::config::statement_timeout_option(ms));
        }
        let manager = Manager::from_config(
            pg,
            tls,
            ManagerConfig {
                recycling_method: RecyclingMethod::Fast,
            },
        );
        let pool = with_session_setup(Pool::builder(manager), config.session_setup())
            .max_size(limits.max_size.max(1))
            .runtime(Runtime::Tokio1)
            .create_timeout(Some(limits.connect_timeout))
            .recycle_timeout(Some(limits.connect_timeout))
            .wait_timeout(Some(limits.query_timeout))
            .build()
            .context("Failed to build connection pool")?;
        Ok(Self {
            pool,
            srids: SridCache::default(),
            ids: IdKindCache::default(),
            indexed: IndexCache::default(),
            walk_above: WALK_ABOVE,
            #[cfg(test)]
            lose_first_wider_than: None,
        })
    }

    /// Close the idle connections unused for `idle` or longer. Returns how
    /// many were closed.
    pub fn close_idle(&self, idle: Duration) -> usize {
        self.pool
            .retain(|_, metrics| metrics.last_used() < idle)
            .removed
            .len()
    }

    /// Open connections and how many of them are idle.
    pub fn connections(&self) -> (usize, usize) {
        let status = self.pool.status();
        (status.size, status.available)
    }

    /// Look every column's SRID and id type up again on next use. Called
    /// before a full generation, which is what picks up a changed table.
    pub fn forget_columns(&self) {
        self.srids.lock().unwrap().clear();
        self.ids.lock().unwrap().clear();
        self.indexed.lock().unwrap().clear();
    }

    /// The [`IdKind`] of the layer's id column, cached for [`SRID_TTL`]. A
    /// column that isn't there is [`IdKind::Integer`], so queries name it in
    /// their error as before; a failed lookup fails, since drawing with the
    /// wrong scheme would store wrong ids.
    pub(crate) async fn id_kind(
        &self,
        client: &deadpool_postgres::Object,
        layer: &LayerConfig,
    ) -> Result<IdKind> {
        let schema = layer.schema.as_deref().unwrap_or("public");
        let column = layer.id_column.as_deref().unwrap_or("id");
        let key = (schema.to_string(), layer.table.clone(), column.to_string());
        if let Some((kind, at)) = self.ids.lock().unwrap().get(&key) {
            if at.elapsed() < SRID_TTL {
                return Ok(kind.clone());
            }
        }
        // The column's type and the type under its domains, through
        // domains over domains. 20, 21, 23: int8, int2, int4.
        let row = client
            .query_opt(
                "WITH RECURSIVE col AS (
                     SELECT a.atttypid, format_type(a.atttypid, a.atttypmod) AS type_name
                     FROM pg_attribute a
                     JOIN pg_class c ON c.oid = a.attrelid
                     JOIN pg_namespace n ON n.oid = c.relnamespace
                     WHERE n.nspname = $1 AND c.relname = $2 AND a.attname = $3
                       AND a.attnum > 0 AND NOT a.attisdropped
                 ), base(oid, typtype, typbasetype, typname, typnamespace) AS (
                     SELECT t.oid, t.typtype, t.typbasetype, t.typname::text, t.typnamespace
                     FROM pg_type t JOIN col ON t.oid = col.atttypid
                     UNION ALL
                     SELECT t.oid, t.typtype, t.typbasetype, t.typname::text, t.typnamespace
                     FROM pg_type t JOIN base b ON t.oid = b.typbasetype
                     WHERE b.typtype = 'd'
                 )
                 SELECT col.atttypid::oid IN (20, 21, 23),
                        b.oid::oid IN (20, 21, 23),
                        col.type_name,
                        b.typname,
                        tn.nspname::text,
                        b.typtype::text,
                        -- citext, the extension's own type, in its schema.
                        b.typname = 'citext' AND EXISTS (
                            SELECT 1 FROM pg_depend d
                            JOIN pg_extension e ON e.oid = d.refobjid
                            WHERE d.classid = 'pg_type'::regclass AND d.objid = b.oid
                              AND d.refclassid = 'pg_extension'::regclass AND d.deptype = 'e'
                              AND e.extname = 'citext' AND e.extnamespace = b.typnamespace)
                 FROM col, base b JOIN pg_namespace tn ON tn.oid = b.typnamespace
                 WHERE b.typtype <> 'd'",
                &[&key.0, &key.1, &key.2],
            )
            .await
            .with_context(|| {
                format!(
                    "Failed to look up the type of id column \"{column}\" of layer '{}'",
                    layer.name
                )
            })?;
        let kind = match row {
            Some(row) if row.get::<_, bool>(0) => IdKind::Integer,
            Some(row) if row.get::<_, bool>(1) => IdKind::IntegerDomain,
            Some(row) => {
                let (typname, namespace, typtype): (String, String, String) =
                    (row.get(3), row.get(4), row.get(5));
                let catalog = namespace == "pg_catalog";
                let stable = (catalog && STABLE_KEY_ID_TYPES.contains(&typname.as_str()))
                    || typtype == "e"
                    || row.get::<_, bool>(6);
                IdKind::Hashed {
                    type_name: row.get(2),
                    base: if catalog {
                        typname
                    } else {
                        format!("{namespace}.{typname}")
                    },
                    stable,
                }
            }
            None => IdKind::Integer,
        };
        self.ids
            .lock()
            .unwrap()
            .insert(key, (kind.clone(), Instant::now()));
        Ok(kind)
    }

    /// Why an id type without a stable key ([`IdKind::has_stable_key`]) may
    /// not keep its text from one session to another, for `validate`, from
    /// the catalog: the type under the column's domains, `base`. Never an
    /// error: a lookup that fails (no catalog row, no permission, an
    /// ambiguous `=`) gives the generic reason, [`UnstableId::Unknown`], and
    /// `validate` goes on to the layer's other checks.
    async fn unstable_id_reason(
        &self,
        client: &deadpool_postgres::Object,
        column: &(String, String, String),
        type_name: &str,
        base: &str,
    ) -> UnstableId {
        let unknown = || {
            UnstableId::Unknown(format!(
                "whose text tilefeed doesn't know to be the same in every session (only {}, under any domains, are)",
                "integer, uuid, text, varchar, char, numeric, date, time, timestamp, boolean, oid, name, inet, cidr, macaddr, enum and citext ids"
            ))
        };
        let known = |why: &str| UnstableId::Known(why.to_string());
        if let Some((_, setting)) = SESSION_DEPENDENT_ID_TYPES.iter().find(|(t, _)| *t == base) {
            return known(&format!("whose text depends on the session's {setting}"));
        }
        // The base type's kind and category, through the column's domains.
        let row = client
            .query_opt(
                "WITH RECURSIVE base(oid, typtype, typbasetype, typcategory, nspname) AS (
                     SELECT t.oid, t.typtype, t.typbasetype, t.typcategory, tn.nspname
                     FROM pg_attribute a
                     JOIN pg_class c ON c.oid = a.attrelid
                     JOIN pg_namespace n ON n.oid = c.relnamespace
                     JOIN pg_type t ON t.oid = a.atttypid
                     JOIN pg_namespace tn ON tn.oid = t.typnamespace
                     WHERE n.nspname = $1 AND c.relname = $2 AND a.attname = $3
                       AND a.attnum > 0 AND NOT a.attisdropped
                     UNION ALL
                     SELECT t.oid, t.typtype, t.typbasetype, t.typcategory, tn.nspname
                     FROM pg_type t JOIN base b ON t.oid = b.typbasetype
                     JOIN pg_namespace tn ON tn.oid = t.typnamespace
                     WHERE b.typtype = 'd'
                 )
                 SELECT typtype::text, typcategory::text, nspname::text FROM base WHERE typtype <> 'd'",
                &[&column.0, &column.1, &column.2],
            )
            .await;
        let row = match row {
            Ok(Some(row)) => row,
            Ok(None) => {
                debug!("No catalog row for the id column {column:?}");
                return unknown();
            }
            Err(e) => {
                debug!("Looking up the id column {column:?}'s type failed: {e}");
                return unknown();
            }
        };
        let (typtype, category, namespace): (String, String, String) =
            (row.get(0), row.get(1), row.get(2));
        let compound = match (typtype.as_str(), category.as_str()) {
            (_, "A") => Some("an array"),
            ("r", _) => Some("a range"),
            ("m", _) => Some("a multirange"),
            ("c", _) => Some("a composite type"),
            _ => None,
        };
        if let Some(what) = compound {
            return known(&format!(
                "{what}, whose text depends on the session's settings when its elements' does (DateStyle for dates, TimeZone for timestamptz, extra_float_digits for floats)"
            ));
        }
        if namespace == "pg_catalog" && base.starts_with("reg") {
            return known("whose text depends on the session's search_path");
        }
        // A type without `=`: the lookup compares every row's text.
        if let Err(e) = client
            .prepare(&format!("SELECT NULL::{type_name} = NULL::{type_name}"))
            .await
        {
            if e.code() == Some(&SqlState::UNDEFINED_FUNCTION) {
                return known("which has no = operator, so an update finds its rows by comparing every row's text (no index helps), and that text may depend on the session");
            }
            // An ambiguous `=` (42725), no permission: tilefeed can't tell.
            debug!("Comparing two {type_name} ids failed: {e}");
        }
        unknown()
    }

    /// The SELECT expression of the layer's MVT ids ([`IdKind::select_sql`]).
    pub(crate) async fn feature_id_sql(
        &self,
        client: &deadpool_postgres::Object,
        layer: &LayerConfig,
    ) -> Result<String> {
        let id_col = layer.id_column.as_deref().unwrap_or("id");
        let kind = self.id_kind(client, layer).await?;
        Ok(kind.select_sql(&quote_ident(id_col)))
    }

    /// The layer's id key, the input of point thinning's hash
    /// ([`IdKind::key_sql`]).
    pub(crate) async fn id_key_sql(
        &self,
        client: &deadpool_postgres::Object,
        layer: &LayerConfig,
    ) -> Result<String> {
        let id_col = layer.id_column.as_deref().unwrap_or("id");
        let kind = self.id_kind(client, layer).await?;
        Ok(kind.key_sql(&quote_ident(id_col)))
    }

    /// How a build of `source` draws ids: [`IdKind::scheme`] of each layer.
    pub(crate) async fn id_schemes(&self, layers: &[LayerConfig]) -> Result<String> {
        let client = self.pool.get().await?;
        let mut schemes = Vec::with_capacity(layers.len());
        for layer in layers {
            let kind = self.id_kind(&client, layer).await?;
            schemes.push(format!("{}={}", layer.name, kind.scheme()));
        }
        Ok(schemes.join(";"))
    }

    /// The column's declared SRID, cached for [`SRID_TTL`]. A failed lookup
    /// isn't cached: it only costs the prefilter for this query.
    async fn declared_srid(
        &self,
        client: &deadpool_postgres::Object,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Option<i32> {
        let key = (schema.to_string(), table.to_string(), column.to_string());
        if let Some((srid, at)) = self.srids.lock().unwrap().get(&key) {
            if at.elapsed() < SRID_TTL {
                return *srid;
            }
        }
        let row = client
            .query_opt(
                "SELECT srid FROM geometry_columns
                 WHERE f_table_schema = $1 AND f_table_name = $2 AND f_geometry_column = $3",
                &[&schema, &table, &column],
            )
            .await;
        match row {
            Ok(row) => {
                let srid = row.map(|r| r.get::<_, i32>(0)).filter(|s| *s > 0);
                self.srids
                    .lock()
                    .unwrap()
                    .insert(key, (srid, Instant::now()));
                srid
            }
            Err(e) => {
                debug!("SRID lookup for {schema}.{table}.{column} failed: {e}");
                None
            }
        }
    }

    /// A connection from the pool.
    pub(crate) async fn client(&self) -> Result<deadpool_postgres::Object> {
        Ok(self.pool.get().await?)
    }

    /// The first point thinning keeps in a tile ([`first_point_sql`]):
    /// `first`, but none in the tiles a test says to lose it in, as if the
    /// rows it was chosen from were not the tile's.
    pub(crate) fn first_point(&self, first: String) -> String {
        #[cfg(test)]
        if let Some(width) = self.lose_first_wider_than {
            return format!(
                "(SELECT CASE WHEN $3::float8 - $1::float8 > {width:?} THEN NULL ELSE {first} END)"
            );
        }
        first
    }

    /// What a [walk](first_point_sql) needs of the layer's point column
    /// `column`, when it can walk: a table (not a view) whose column, in 4326
    /// or 3857, has a GiST or SP-GiST index on it alone, without a
    /// predicate, whose operator class answers `&&` (the 2-D ones, not
    /// PostGIS's `gist_geometry_ops_nd` or `spgist_geometry_ops_3d`/`_nd`). Else the first point is always found by a scan, as probes
    /// without an index would each read the table.
    pub(crate) async fn point_walk(
        &self,
        client: &deadpool_postgres::Object,
        layer: &LayerConfig,
        column: &str,
    ) -> Option<PointWalk> {
        let schema = layer.schema.as_deref().unwrap_or("public");
        let srid = self
            .declared_srid(client, schema, &layer.table, column)
            .await
            .filter(|s| *s == 4326 || *s == 3857)?;
        let key = (schema.to_string(), layer.table.clone(), column.to_string());
        let cached = self
            .indexed
            .lock()
            .unwrap()
            .get(&key)
            .filter(|(_, at)| at.elapsed() < SRID_TTL)
            .map(|(indexed, _)| *indexed);
        let indexed = match cached {
            Some(indexed) => indexed,
            None => {
                let row = client
                    .query_one(
                        // The index's operator class must answer the probes'
                        // `&&`: PostGIS's n-D and 3-D classes don't (each
                        // probe would read the table).
                        "SELECT EXISTS (SELECT 1 FROM pg_index i
                             JOIN pg_class c ON c.oid = i.indrelid
                             JOIN pg_namespace n ON n.oid = c.relnamespace
                             JOIN pg_class ic ON ic.oid = i.indexrelid
                             JOIN pg_am am ON am.oid = ic.relam
                             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = $3
                             JOIN pg_opclass opc ON opc.oid = i.indclass[0]
                             WHERE n.nspname = $1 AND c.relname = $2
                               AND am.amname IN ('gist', 'spgist')
                               AND i.indnatts = 1 AND i.indkey[0] = a.attnum
                               AND i.indpred IS NULL AND i.indisvalid
                               AND EXISTS (SELECT 1 FROM pg_amop ao
                                   JOIN pg_operator o ON o.oid = ao.amopopr
                                   WHERE ao.amopfamily = opc.opcfamily AND ao.amopmethod = am.oid
                                     AND o.oprname = '&&'
                                     AND o.oprleft = a.atttypid AND o.oprright = a.atttypid))",
                        &[&key.0, &key.1, &key.2],
                    )
                    .await;
                match row {
                    Ok(row) => {
                        let indexed: bool = row.get(0);
                        self.indexed
                            .lock()
                            .unwrap()
                            .insert(key, (indexed, Instant::now()));
                        indexed
                    }
                    Err(e) => {
                        debug!(
                            "Index lookup for {schema}.{}.{column} failed: {e}",
                            layer.table
                        );
                        false
                    }
                }
            }
        };
        indexed.then(|| PointWalk {
            table: format!("{}.{}", quote_ident(schema), quote_ident(&layer.table)),
            column: column.to_string(),
            srid,
            above: self.walk_above,
        })
    }

    /// [`bbox_prefilter`] for a layer's column.
    pub(crate) async fn layer_prefilter(
        &self,
        client: &deadpool_postgres::Object,
        layer: &LayerConfig,
        column: &str,
    ) -> String {
        let schema = layer.schema.as_deref().unwrap_or("public");
        let srid = self
            .declared_srid(client, schema, &layer.table, column)
            .await;
        bbox_prefilter(column, srid)
    }

    /// Export an entire layer as GeoJSON FeatureCollection to a file.
    ///
    /// `tippecanoe_zoom` stamps every feature with a Tippecanoe
    /// `{"minzoom", "maxzoom"}` object, restricting the layer to that range.
    pub async fn export_layer_geojson(
        &self,
        layer: &LayerConfig,
        output_path: &str,
        tippecanoe_zoom: Option<TippecanoeZoom>,
    ) -> Result<()> {
        let client = self.pool.get().await?;
        let schema = layer.schema.as_deref().unwrap_or("public");
        let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");

        let props_sql = properties_sql(layer, schema);
        let geom_4326 = layer.col_4326(geom_col);
        let id_sql = self.feature_id_sql(&client, layer).await?;

        let mut query = format!(
            r#"SELECT
                {id_sql} as feature_id,
                ST_AsGeoJSON({geom_4326})::json as geometry,
                {props_sql} as properties
            FROM "{schema}"."{table}"
            WHERE "{geom_col}" IS NOT NULL"#,
            table = layer.table,
        );

        if let Some(ref filter) = layer.filter {
            query.push_str(&format!(" AND ({})", filter));
        }

        let rows = client
            .query(&query, &[])
            .await
            .with_context(|| format!("Failed to query layer {}.{}", schema, layer.table))?;

        let mut features = Vec::with_capacity(rows.len());
        for row in &rows {
            let feature_id: i64 = row
                .try_get::<_, i64>("feature_id")
                .or_else(|_| row.try_get::<_, i32>("feature_id").map(|v| v as i64))
                .or_else(|_| row.try_get::<_, i16>("feature_id").map(|v| v as i64))
                .unwrap_or(0);
            let geometry: JsonValue = row.get("geometry");
            let properties: JsonValue = row.get("properties");

            features.push(geojson_feature(
                feature_id,
                geometry,
                properties,
                tippecanoe_zoom,
            ));
        }

        let feature_collection = serde_json::json!({
            "type": "FeatureCollection",
            "features": features,
        });

        tokio::fs::write(output_path, serde_json::to_string(&feature_collection)?)
            .await
            .with_context(|| format!("Failed to write GeoJSON to {}", output_path))?;

        info!(
            "Exported {} features from {}.{} to {}",
            features.len(),
            schema,
            layer.table,
            output_path
        );

        Ok(())
    }

    /// The current bounds of the given features, by the ids notifications
    /// gave them, in one query: what an update needs to find the tiles a
    /// change touches. Features that are gone, have no geometry or fail the
    /// layer's filter are left out; rows sharing an id give a box each (one
    /// around all of them could span the world).
    ///
    /// Integer id columns are looked up as `bigint` (an id that isn't an
    /// integer is left out, with a warning). Others are compared in the
    /// column's own type, so its index is used, and each row comes back
    /// under the id text it was asked for (a uuid in capitals finds its
    /// row). An id the type rejects (a malformed uuid) is left out with a
    /// warning, the others still looked up; a type without `=` (`json`)
    /// is compared as text.
    pub async fn get_feature_bounds(
        &self,
        layer: &LayerConfig,
        feature_ids: &[String],
    ) -> Result<HashMap<String, Vec<Bounds>>> {
        let mut found = HashMap::new();
        if feature_ids.is_empty() {
            return Ok(found);
        }
        let client = self.pool.get().await?;
        let kind = self.id_kind(&client, layer).await?;
        let add = |found: &mut HashMap<String, Vec<Bounds>>, key: &str, b: Bounds| {
            found.entry(key.to_string()).or_default().push(b);
        };
        match kind {
            IdKind::Integer | IdKind::IntegerDomain => {
                let mut keys: HashMap<i64, Vec<&str>> = HashMap::new();
                for key in feature_ids {
                    match key.parse::<i64>() {
                        Ok(v) => keys.entry(v).or_default().push(key),
                        Err(_) => warn!(
                            "Layer '{}': notification id {key:?} is not an integer, as its id column is; ignored",
                            layer.name
                        ),
                    }
                }
                let mut values: Vec<i64> = keys.keys().copied().collect();
                if values.is_empty() {
                    return Ok(found);
                }
                values.sort_unstable();
                let query = feature_bounds_sql(layer, &kind);
                let rows = client.query(&query, &[&values]).await?;
                for row in &rows {
                    let id: i64 = row.get("feature_id");
                    for key in keys.get(&id).into_iter().flatten() {
                        add(&mut found, key, bounds_of(row));
                    }
                }
            }
            IdKind::Hashed { ref type_name, .. } => {
                let query = feature_bounds_sql(layer, &kind);
                let rows = match client.query(&query, &[&feature_ids]).await {
                    Ok(rows) => rows,
                    // No `=` for the type: compare the text.
                    Err(e) if e.code() == Some(&SqlState::UNDEFINED_FUNCTION) => {
                        debug!("Layer '{}': ids compared as text ({e})", layer.name);
                        let query = feature_bounds_by_text_sql(layer, &kind);
                        client.query(&query, &[&feature_ids]).await?
                    }
                    // Perhaps an id the type rejects: cast each alone, and
                    // look up again without the ones rejected. Only a cast
                    // decides that: a data error the rows raise (a
                    // division by zero in the filter) fails the batch, as
                    // with any other column, so it is retried.
                    Err(e) if is_data_exception(&e) => {
                        let cast =
                            format!("SELECT {}", kind.value_from_key_sql("$1::text", type_name));
                        let mut fit = Vec::with_capacity(feature_ids.len());
                        for key in feature_ids {
                            match client.query(&cast, &[key]).await {
                                Ok(_) => fit.push(key.as_str()),
                                Err(c) if is_data_exception(&c) => warn!(
                                    "Layer '{}': notification id {key:?} doesn't fit its id column: {c}; ignored",
                                    layer.name
                                ),
                                Err(c) => return Err(c.into()),
                            }
                        }
                        if fit.len() == feature_ids.len() {
                            return Err(e.into());
                        }
                        if fit.is_empty() {
                            Vec::new()
                        } else {
                            client.query(&query, &[&fit]).await?
                        }
                    }
                    Err(e) => return Err(e.into()),
                };
                for row in &rows {
                    let key: String = row.get("feature_key");
                    add(&mut found, &key, bounds_of(row));
                }
            }
        }
        Ok(found)
    }

    /// Maximum number of pooled connections (upper bound for useful query concurrency).
    pub fn max_connections(&self) -> usize {
        self.pool.status().max_size
    }

    /// Extent of a layer's (filtered) geometries in EPSG:4326, or `None` if the
    /// layer has no rows. Geometries are transformed before aggregating so the
    /// box is exact rather than a reprojected source-SRID box.
    pub async fn get_layer_extent(&self, layer: &LayerConfig) -> Result<Option<Bounds>> {
        let client = self.pool.get().await?;
        let schema = layer.schema.as_deref().unwrap_or("public");
        let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");

        // A label_point_column may place points outside the polygons'
        // extent, so it widens the extent too, also for a row whose geometry
        // is NULL: its label point is drawn (and a build in memory counts it
        // in the extent too).
        let (extent_geom, has) = match layer.active_label_column() {
            Some(label_col) => (
                format!(
                    "ST_Collect({}, {})",
                    layer.col_4326(geom_col),
                    layer.to_4326(&format!(r#"COALESCE("{label_col}", "{geom_col}")"#))
                ),
                format!(r#"("{geom_col}" IS NOT NULL OR "{label_col}" IS NOT NULL)"#),
            ),
            None => (
                layer.col_4326(geom_col),
                format!(r#""{geom_col}" IS NOT NULL"#),
            ),
        };
        let mut inner = format!(
            r#"SELECT ST_Extent({extent_geom}) AS e
            FROM "{schema}"."{table}"
            WHERE {has}"#,
            table = layer.table,
        );
        if let Some(ref filter) = layer.filter {
            inner.push_str(&format!(" AND ({})", filter));
        }
        let query = format!(
            "SELECT ST_XMin(e), ST_YMin(e), ST_XMax(e), ST_YMax(e) FROM ({}) s",
            inner
        );

        let row = client
            .query_one(&query, &[])
            .await
            .with_context(|| format!("Failed to compute extent of layer '{}'", layer.name))?;
        let min_lon: Option<f64> = row.get(0);
        let min_lat: Option<f64> = row.get(1);
        let max_lon: Option<f64> = row.get(2);
        let max_lat: Option<f64> = row.get(3);
        Ok(match (min_lon, min_lat, max_lon, max_lat) {
            (Some(min_lon), Some(min_lat), Some(max_lon), Some(max_lat)) => Some(Bounds {
                min_lon,
                min_lat,
                max_lon,
                max_lat,
            }),
            _ => None,
        })
    }

    /// Whether the layer has any feature (or, with a label_point_column, any
    /// label point) intersecting the bounds. A cheap `EXISTS`, no geometry
    /// returned.
    pub async fn layer_has_features_in_bounds(
        &self,
        layer: &LayerConfig,
        bounds: &Bounds,
    ) -> Result<bool> {
        let client = self.pool.get().await?;
        let schema = layer.schema.as_deref().unwrap_or("public");
        let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");
        let hits = |col: &str, prefilter: &str| {
            format!(
                r#"("{col}" IS NOT NULL AND {prefilter}ST_Intersects({}, ST_MakeEnvelope($1, $2, $3, $4, 4326)))"#,
                layer.col_4326(col)
            )
        };
        let geom_prefilter = self.layer_prefilter(&client, layer, geom_col).await;
        let mut predicate = hits(geom_col, &geom_prefilter);
        if let Some(label_col) = layer.active_label_column() {
            let label_prefilter = self.layer_prefilter(&client, layer, label_col).await;
            predicate = format!("({} OR {})", predicate, hits(label_col, &label_prefilter));
        }
        if let Some(ref filter) = layer.filter {
            predicate = format!("{} AND ({})", predicate, filter);
        }
        let query = format!(
            r#"SELECT EXISTS (SELECT 1 FROM "{schema}"."{table}" WHERE {predicate})"#,
            table = layer.table,
        );
        let rows = query_cached(
            &client,
            &query,
            &[
                &bounds.min_lon,
                &bounds.min_lat,
                &bounds.max_lon,
                &bounds.max_lat,
            ],
        )
        .await
        .with_context(|| format!("Failed to probe layer '{}'", layer.name))?;
        Ok(rows[0].get(0))
    }

    /// Get all features intersecting a given tile bounding box
    ///
    /// `point_keep` thins the layer's points to that fraction (see
    /// [`point_keep_position_sql`]); lines and polygons are all returned.
    #[cfg(test)]
    pub(crate) async fn get_features_in_bounds(
        &self,
        layer: &LayerConfig,
        bounds: &Bounds,
        point_keep: Option<f64>,
    ) -> Result<Vec<FeatureData>> {
        self.get_features_in_buffered_bounds(layer, bounds, point_keep, &[])
            .await
    }

    /// [`get_features_in_bounds`](Self::get_features_in_bounds), with the
    /// points in `buffer` (boxes around the tile, [`crate::tiles::buffered_bounds`])
    /// too, as Tippecanoe and GDAL draw them in a tile's buffer. Thinned as
    /// the tile's points are: kept below the fraction, or the tile's own
    /// first point.
    pub async fn get_features_in_buffered_bounds(
        &self,
        layer: &LayerConfig,
        bounds: &Bounds,
        point_keep: Option<f64>,
        buffer: &[Bounds],
    ) -> Result<Vec<FeatureData>> {
        let client = self.pool.get().await?;
        let schema = layer.schema.as_deref().unwrap_or("public");
        let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");

        let props_sql = properties_sql(layer, schema);
        let geom_4326 = layer.col_4326(geom_col);
        let prefilter = self.layer_prefilter(&client, layer, geom_col).await;
        let id_sql = self.feature_id_sql(&client, layer).await?;

        let in_tile =
            format!("{prefilter}ST_Intersects({geom_4326}, ST_MakeEnvelope($1, $2, $3, $4, 4326))");
        let filter = layer
            .filter
            .as_ref()
            .map_or(String::new(), |f| format!(" AND ({f})"));
        let table = format!(r#""{schema}"."{}""#, layer.table);
        // The tile's own rows, which its first point is chosen from.
        let tile_where =
            format!(r#"FROM {table} WHERE "{geom_col}" IS NOT NULL AND {in_tile}{filter}"#);
        let from_where = if buffer.is_empty() {
            tile_where.clone()
        } else {
            let srid = self
                .declared_srid(&client, schema, &layer.table, geom_col)
                .await;
            let in_buffer = buffer_sql(
                geom_col,
                srid,
                &geom_4326,
                buffer.len(),
                point_keep.is_some(),
            );
            format!(
                r#"FROM {table} WHERE "{geom_col}" IS NOT NULL AND (({in_tile}) OR (GeometryType("{geom_col}") IN ('POINT', 'MULTIPOINT') AND {in_buffer})){filter}"#
            )
        };
        let mut query = format!(
            r#"SELECT
                {id_sql} as feature_id,
                ST_AsGeoJSON({geom_4326})::json as geometry,
                {props_sql} as properties
            {from_where}"#
        );
        if point_keep.is_some() {
            let key = self.id_key_sql(&client, layer).await?;
            let walk = self.point_walk(&client, layer, geom_col).await;
            let first = self.first_point(first_point_sql(
                &key,
                &geom_4326,
                &format!(
                    r#"{tile_where} AND GeometryType("{geom_col}") IN ('POINT', 'MULTIPOINT')"#
                ),
                None,
                walk.as_ref(),
            ));
            query.push_str(&point_keep_sql(&key, Some(geom_col), &first));
        }

        let rows = query_tile(&client, &query, bounds, point_keep, buffer).await?;

        let mut features = Vec::with_capacity(rows.len());
        for row in &rows {
            let feature_id: i64 = row
                .try_get::<_, i64>("feature_id")
                .or_else(|_| row.try_get::<_, i32>("feature_id").map(|v| v as i64))
                .or_else(|_| row.try_get::<_, i16>("feature_id").map(|v| v as i64))
                .unwrap_or(0);
            let geometry: JsonValue = row.get("geometry");
            let properties: JsonValue = row.get("properties");

            features.push(FeatureData {
                id: feature_id,
                geometry,
                properties,
            });
        }

        Ok(features)
    }

    /// Export a derived geometry layer (labels/boundary) as GeoJSON FeatureCollection.
    /// `tippecanoe_zoom` works as in [`Self::export_layer_geojson`].
    pub async fn export_derived_layer_geojson(
        &self,
        layer: &LayerConfig,
        derived_type: DerivedGeomType,
        output_path: &str,
        tippecanoe_zoom: Option<TippecanoeZoom>,
    ) -> Result<()> {
        let client = self.pool.get().await?;
        let schema = layer.schema.as_deref().unwrap_or("public");
        let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");

        let props_sql = properties_sql(layer, schema);
        let geom_4326 = layer.col_4326(geom_col);

        let geom_transform = match derived_type {
            DerivedGeomType::LabelPoint(method) => layer.label_point_sql(geom_col, method),
            DerivedGeomType::BoundaryLine => {
                format!("ST_Boundary({geom_4326})")
            }
        };
        let src_col = layer.derived_source_column(derived_type, geom_col);
        let id_sql = self.feature_id_sql(&client, layer).await?;

        let mut query = format!(
            r#"SELECT
                {id_sql} as feature_id,
                ST_AsGeoJSON({geom_transform})::json as geometry,
                {props_sql} as properties
            FROM "{schema}"."{table}"
            WHERE "{src_col}" IS NOT NULL"#,
            table = layer.table,
        );

        if let Some(ref filter) = layer.filter {
            query.push_str(&format!(" AND ({})", filter));
        }

        let rows = client.query(&query, &[]).await.with_context(|| {
            format!(
                "Failed to query derived {:?} layer {}.{}",
                derived_type, schema, layer.table
            )
        })?;

        let mut features = Vec::with_capacity(rows.len());
        for row in &rows {
            let feature_id: i64 = row
                .try_get::<_, i64>("feature_id")
                .or_else(|_| row.try_get::<_, i32>("feature_id").map(|v| v as i64))
                .or_else(|_| row.try_get::<_, i16>("feature_id").map(|v| v as i64))
                .unwrap_or(0);
            let geometry: JsonValue = row.get("geometry");
            let properties: JsonValue = row.get("properties");

            features.push(geojson_feature(
                feature_id,
                geometry,
                properties,
                tippecanoe_zoom,
            ));
        }

        let feature_collection = serde_json::json!({
            "type": "FeatureCollection",
            "features": features,
        });

        tokio::fs::write(output_path, serde_json::to_string(&feature_collection)?)
            .await
            .with_context(|| format!("Failed to write derived GeoJSON to {}", output_path))?;

        let type_name = match derived_type {
            DerivedGeomType::LabelPoint(_) => "label points",
            DerivedGeomType::BoundaryLine => "boundary lines",
        };
        info!(
            "Exported {} {} from {}.{} to {}",
            features.len(),
            type_name,
            schema,
            layer.table,
            output_path
        );

        Ok(())
    }

    /// Get derived geometry features (labels/boundary) intersecting a tile bounding box
    #[cfg(test)]
    pub(crate) async fn get_derived_features_in_bounds(
        &self,
        layer: &LayerConfig,
        derived_type: DerivedGeomType,
        bounds: &Bounds,
        point_keep: Option<f64>,
    ) -> Result<Vec<FeatureData>> {
        self.get_derived_features_in_buffered_bounds(layer, derived_type, bounds, point_keep, &[])
            .await
    }

    /// [`get_derived_features_in_bounds`](Self::get_derived_features_in_bounds),
    /// with the label points in `buffer` too
    /// ([`get_features_in_buffered_bounds`](Self::get_features_in_buffered_bounds));
    /// boundaries take no buffer.
    pub async fn get_derived_features_in_buffered_bounds(
        &self,
        layer: &LayerConfig,
        derived_type: DerivedGeomType,
        bounds: &Bounds,
        point_keep: Option<f64>,
        buffer: &[Bounds],
    ) -> Result<Vec<FeatureData>> {
        let client = self.pool.get().await?;
        let schema = layer.schema.as_deref().unwrap_or("public");
        let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");

        let props_sql = properties_sql(layer, schema);
        let geom_4326 = layer.col_4326(geom_col);

        let geom_transform = match derived_type {
            DerivedGeomType::LabelPoint(method) => layer.label_point_sql(geom_col, method),
            DerivedGeomType::BoundaryLine => {
                format!("ST_Boundary({geom_4326})")
            }
        };
        let src_col = layer.derived_source_column(derived_type, geom_col);
        let src_4326 = layer.col_4326(src_col);
        let prefilter = self.layer_prefilter(&client, layer, src_col).await;
        let id_sql = self.feature_id_sql(&client, layer).await?;

        let in_tile =
            format!("{prefilter}ST_Intersects({src_4326}, ST_MakeEnvelope($1, $2, $3, $4, 4326))");
        let filter = layer
            .filter
            .as_ref()
            .map_or(String::new(), |f| format!(" AND ({f})"));
        let table = format!(r#""{schema}"."{}""#, layer.table);
        let tile_where =
            format!(r#"FROM {table} WHERE "{src_col}" IS NOT NULL AND {in_tile}{filter}"#);
        // Label points thin like the layer's points; boundaries are lines.
        let label = matches!(derived_type, DerivedGeomType::LabelPoint(_));
        let point_keep = point_keep.filter(|_| label);
        let buffer = if label { buffer } else { &[] };
        let from_where = if buffer.is_empty() {
            tile_where.clone()
        } else {
            // A label point lies in its source's box: the source's
            // prefilter holds for it.
            let srid = self
                .declared_srid(&client, schema, &layer.table, src_col)
                .await;
            let in_buffer = buffer_sql(
                src_col,
                srid,
                &geom_transform,
                buffer.len(),
                point_keep.is_some(),
            );
            format!(
                r#"FROM {table} WHERE "{src_col}" IS NOT NULL AND (({in_tile}) OR {in_buffer}){filter}"#
            )
        };
        let mut query = format!(
            r#"SELECT
                {id_sql} as feature_id,
                ST_AsGeoJSON({geom_transform})::json as geometry,
                {props_sql} as properties
            {from_where}"#
        );
        if point_keep.is_some() {
            // A label is drawn wherever its polygon reaches: the first is
            // the first of those in the tile.
            let key = self.id_key_sql(&client, layer).await?;
            let first = self.first_point(first_point_sql(
                &key,
                &geom_transform,
                &tile_where,
                Some(TILE_ENVELOPE),
                None,
            ));
            query.push_str(&point_keep_sql(&key, None, &first));
        }

        let rows = query_tile(&client, &query, bounds, point_keep, buffer).await?;

        let mut features = Vec::with_capacity(rows.len());
        for row in &rows {
            let feature_id: i64 = row
                .try_get::<_, i64>("feature_id")
                .or_else(|_| row.try_get::<_, i32>("feature_id").map(|v| v as i64))
                .or_else(|_| row.try_get::<_, i16>("feature_id").map(|v| v as i64))
                .unwrap_or(0);
            let geometry: JsonValue = row.get("geometry");
            let properties: JsonValue = row.get("properties");

            features.push(FeatureData {
                id: feature_id,
                geometry,
                properties,
            });
        }

        Ok(features)
    }

    /// Check if a layer's table and columns exist in the database
    pub async fn validate_layer(&self, layer: &LayerConfig) -> Result<LayerChecks> {
        let client = self.pool.get().await?;
        let schema = layer.schema.as_deref().unwrap_or("public");
        let mut issues = Vec::new();
        let mut warnings = Vec::new();

        // Check table exists
        let table_exists: bool = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_schema = $1 AND table_name = $2)",
                &[&schema, &layer.table],
            )
            .await?
            .get(0);

        if !table_exists {
            issues.push(format!(
                "Table \"{}\".\"{}\" does not exist",
                schema, layer.table
            ));
            return Ok(LayerChecks { issues, warnings });
        }

        // Check geometry column(s) exist
        for geom_col in layer.geometry_columns() {
            let col_exists: bool = client
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema = $1 AND table_name = $2 AND column_name = $3)",
                    &[&schema, &layer.table, &geom_col],
                )
                .await?
                .get(0);
            if !col_exists {
                issues.push(format!(
                    "Geometry column \"{}\" does not exist in \"{}\".\"{}\"",
                    geom_col, schema, layer.table
                ));
                continue;
            }
            // Geometries without an SRID can't be transformed to 4326
            // unless the layer says what they are.
            if layer.srid.is_none() {
                let sql = format!(
                    r#"SELECT EXISTS(SELECT 1 FROM "{schema}"."{table}" WHERE "{geom_col}" IS NOT NULL AND ST_SRID("{geom_col}") = 0)"#,
                    table = layer.table,
                );
                let unknown_srid: bool = client.query_one(&sql, &[]).await?.get(0);
                if unknown_srid {
                    issues.push(format!(
                        "Geometry column \"{}\" in \"{}\".\"{}\" has geometries without an SRID (0): set `srid` on the layer to the SRID they are in",
                        geom_col, schema, layer.table
                    ));
                }
            }
        }

        // Check id column exists
        let id_col = layer.id_column.as_deref().unwrap_or("id");
        let id_exists: bool = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema = $1 AND table_name = $2 AND column_name = $3)",
                &[&schema, &layer.table, &id_col],
            )
            .await?
            .get(0);
        if !id_exists {
            issues.push(format!(
                "ID column \"{}\" does not exist in \"{}\".\"{}\"",
                id_col, schema, layer.table
            ));
        }

        // Check property columns exist
        if let Some(ref props) = layer.properties {
            for prop in props {
                let prop_exists: bool = client
                    .query_one(
                        "SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema = $1 AND table_name = $2 AND column_name = $3)",
                        &[&schema, &layer.table, &prop],
                    )
                    .await?
                    .get(0);
                if !prop_exists {
                    issues.push(format!(
                        "Property column \"{}\" does not exist in \"{}\".\"{}\"",
                        prop, schema, layer.table
                    ));
                }
            }
        }

        // Check if NOTIFY trigger is installed
        let trigger_exists: bool = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM information_schema.triggers WHERE event_object_schema = $1 AND event_object_table = $2 AND trigger_name LIKE '%tile_update%')",
                &[&schema, &layer.table],
            )
            .await?
            .get(0);
        if !trigger_exists {
            issues.push(format!(
                "No tile_update trigger found on \"{}\".\"{}\"",
                schema, layer.table
            ));
        }

        // Any id type works, but the trigger function of tilefeed before
        // it kept the id in a BIGINT, which fails every write of a row
        // whose id isn't an integer.
        if id_exists {
            let kind = self.id_kind(&client, layer).await?;
            if let IdKind::Hashed {
                type_name, base, ..
            } = &kind
            {
                // Ids without a key the same in every session: the
                // trigger's may differ from the lookup's under other
                // settings.
                if !kind.has_stable_key() {
                    let column = (schema.to_string(), layer.table.clone(), id_col.to_string());
                    let (unstable, why) = match self
                        .unstable_id_reason(&client, &column, type_name, base)
                        .await
                    {
                        UnstableId::Known(why) => (true, why),
                        UnstableId::Unknown(why) => (false, why),
                    };
                    let note = format!(
                        "The id column \"{}\" of \"{}\".\"{}\" is {}, {why}: an update written by a session with other settings may be missed, and the MVT ids may change with them; use an integer, uuid or text id",
                        id_col, schema, layer.table, type_name
                    );
                    // A type tilefeed only doesn't know is likely fine, and
                    // configs that worked must keep passing.
                    if unstable {
                        issues.push(note);
                    } else {
                        warnings.push(note);
                    }
                }
                let old_function: bool = client
                    .query_one(
                        r"SELECT EXISTS(SELECT 1 FROM pg_trigger t
                            JOIN pg_class c ON c.oid = t.tgrelid
                            JOIN pg_namespace n ON n.oid = c.relnamespace
                            JOIN pg_proc p ON p.oid = t.tgfoid
                            WHERE n.nspname = $1 AND c.relname = $2 AND NOT t.tgisinternal
                              AND t.tgname LIKE '%tile_update%'
                              AND p.prosrc ~* '\mfeature_id\s+bigint\M')",
                        &[&schema, &layer.table],
                    )
                    .await?
                    .get(0);
                if old_function {
                    issues.push(format!(
                        "The tile_update trigger on \"{}\".\"{}\" runs a notify function that only takes integer ids, and the id column \"{}\" is {}: writes will fail; install the function from sql/setup_notify.sql again",
                        schema, layer.table, id_col, type_name
                    ));
                }
            }
        }

        Ok(LayerChecks { issues, warnings })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Bounds {
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
}

#[derive(Debug, Clone)]
pub struct FeatureData {
    pub id: i64,
    pub geometry: JsonValue,
    pub properties: JsonValue,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_keep_sql_only_thins_points() {
        let sql = point_keep_sql(r#""gid""#, Some("geom"), "(SELECT 0.5)");
        assert!(
            sql.starts_with(" AND (GeometryType(\"geom\") NOT IN ('POINT', 'MULTIPOINT') OR "),
            "{sql}"
        );
        assert!(
            sql.contains(r#"hashtextextended(("gid")::text, 0)"#),
            "{sql}"
        );
        // A point without an id is kept, and the tile's first point.
        assert!(
            sql.ends_with("< $5::float8, true) OR (hashtextextended((\"gid\")::text, 0) & 9007199254740991)::float8 / 9007199254740992 = (SELECT 0.5)))"),
            "{sql}"
        );
        assert!(point_keep_sql(r#""gid""#, None, "(SELECT 0.5)").starts_with(" AND (COALESCE("));
    }

    #[test]
    fn prefilter_only_for_srids_with_an_exact_envelope() {
        assert_eq!(
            bbox_prefilter("geom", Some(4326)),
            r#""geom" && ST_MakeEnvelope($1, $2, $3, $4, 4326) AND "#
        );
        let mercator = bbox_prefilter("label_geom", Some(3857));
        assert!(
            mercator.starts_with(r#"("label_geom" && ST_Transform("#),
            "{mercator}"
        );
        // Rows past ±180° in Mercator pass too: ST_Transform wraps them.
        assert_eq!(
            mercator.matches(r#""label_geom" && "#).count(),
            3,
            "{mercator}"
        );
        assert!(mercator.ends_with(", 3857)) AND "), "{mercator}");
        // Another projection, or an unconstrained column: no prefilter.
        assert_eq!(bbox_prefilter("geom", Some(27700)), "");
        assert_eq!(bbox_prefilter("geom", None), "");
    }

    fn layer(extra: &str) -> LayerConfig {
        let toml = format!("name = \"parks\"\ntable = \"parks\"\n{extra}");
        config::Config::builder()
            .add_source(config::File::from_str(&toml, config::FileFormat::Toml))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap()
    }

    #[test]
    fn test_properties_sql_lists_configured_columns() {
        let sql = properties_sql(&layer(r#"properties = ["name", "area"]"#), "public");
        assert_eq!(
            sql,
            r#"row_to_json((SELECT r FROM (SELECT "name", "area") r))"#
        );
    }

    #[test]
    fn test_properties_sql_without_list_takes_the_row_minus_spatial_columns() {
        // `SELECT *` with no FROM is invalid inside the scalar subquery, so
        // the whole row must come from the outer table.
        let sql = properties_sql(&layer(""), "gis");
        assert!(!sql.contains("SELECT *"));
        assert!(sql.starts_with(r#"(to_jsonb("gis"."parks".*) - ARRAY("#));
        assert!(sql.contains(r#"'"gis"."parks"'::regclass"#));
        assert!(sql.contains("('geometry', 'geography')"));
    }

    #[test]
    fn test_geojson_feature_without_zoom_range_has_no_tippecanoe_member() {
        let f = geojson_feature(
            7,
            serde_json::json!({"type": "Point", "coordinates": [0.0, 0.0]}),
            serde_json::json!({"name": "a"}),
            None,
        );
        assert_eq!(f["type"], "Feature");
        assert_eq!(f["id"], 7);
        assert_eq!(f["properties"]["name"], "a");
        assert!(f.get("tippecanoe").is_none());
    }

    #[test]
    fn test_geojson_feature_with_zoom_range_carries_tippecanoe_object() {
        let f = geojson_feature(
            1,
            serde_json::json!({"type": "Point", "coordinates": [0.0, 0.0]}),
            serde_json::json!({}),
            Some((Some(10), Some(14))),
        );
        assert_eq!(f["tippecanoe"]["minzoom"], 10);
        assert_eq!(f["tippecanoe"]["maxzoom"], 14);
        // The zoom object is a feature member, never a property
        assert!(f["properties"].get("tippecanoe").is_none());
    }

    #[test]
    fn test_geojson_feature_stamps_only_the_bounds_the_layer_sets() {
        // min_zoom alone must not cap the layer at the source's max zoom
        // (it would stop short under --extend-zooms-if-still-dropping).
        let f = geojson_feature(
            1,
            serde_json::json!({"type": "Point", "coordinates": [0.0, 0.0]}),
            serde_json::json!({}),
            Some((Some(10), None)),
        );
        assert_eq!(f["tippecanoe"]["minzoom"], 10);
        assert!(f["tippecanoe"].get("maxzoom").is_none());
    }
}
