//! Reading a source's rows into a [`Store`].
//!
//! A build reads each layer once, in one read-only `REPEATABLE READ`
//! transaction so every layer sees the same snapshot, through a portal: rows
//! arrive in batches and go straight into the store, never all at once as
//! JSON. A per-tile load (on-demand renders and updates of a source drawn by
//! the memory encoder) reads one tile's rows, thinned the way the native
//! backend thins them.
//!
//! A chunk or a tile is selected by bounding box (`&&`) and its rows then
//! tested against the tile in Web Mercator, as every tile is cut: a straight
//! segment in Mercator isn't one in degrees, so an exact test in degrees
//! could leave out a long segment that crosses the tile as drawn. Projecting
//! a bounding box gives the projected geometry's box, so the box test never
//! does.
//!
//! The rows are the native backend's: the same columns, `filter`, property
//! list, label points and boundaries, and below the base zoom the same point
//! thinning (by `point_keep_position_sql`, computed here once per row).

use anyhow::{Context, Result};
use serde_json::Value as JsonValue;
use tokio_postgres::types::ToSql;
use tokio_postgres::Row as PgRow;
use tracing::warn;

use super::budget::Budget;
use super::clip::{self, Rect};
use super::status::BuildStatus;
use super::store::{Row, Store, HIT_GEOM, HIT_LABEL, NONE};
use super::wkb;
use crate::config::{LayerConfig, SourceConfig};
use crate::postgis::{point_keep_position_sql, properties_sql, Bounds, PostgisReader};
use crate::tiles::TileCoord;

/// Rows fetched from the portal at a time.
const BATCH_ROWS: i32 = 2000;

/// What to read.
pub(crate) enum Area {
    /// Every row of every layer, or those touching the bounds.
    All(Option<Bounds>),
    /// A chunk: the rows whose bounding box meets this box (a
    /// [`mercator_box`]), within the configured `bounds`.
    Chunk(Bounds),
    /// The rows of the layers drawn at the tile's zoom that touch it (in Web
    /// Mercator), thinned as the native backend thins them there.
    Tile(TileCoord),
}

/// The box in degrees around tile `t`'s Web Mercator square grown by `pad`
/// (a share of its side) on every side, reaching the pole for the edge
/// rows, where latitudes past Mercator's limit are drawn. A geometry drawn
/// across the grown square has a bounding box in degrees meeting this box,
/// however its segments bend between the two projections: projecting a box
/// gives the box of the projected geometry, axis by axis.
pub(crate) fn mercator_box(t: TileCoord, pad: f64) -> Bounds {
    mercator_box_with_margin(t, pad, crate::generator::EXTENT_MARGIN_DEG)
}

/// [`mercator_box`] grown by `margin` degrees instead of
/// [`crate::generator::EXTENT_MARGIN_DEG`].
fn mercator_box_with_margin(t: TileCoord, pad: f64, margin: f64) -> Bounds {
    let n = (1u64 << t.z) as f64;
    let lon = |x: f64| x / n * 360.0 - 180.0;
    let lat = |y: f64| {
        if y <= 0.0 {
            90.0
        } else if y >= n {
            -90.0
        } else {
            (std::f64::consts::PI * (1.0 - 2.0 * y / n))
                .sinh()
                .atan()
                .to_degrees()
        }
    };
    let (x, y) = (f64::from(t.x), f64::from(t.y));
    let m = margin;
    Bounds {
        min_lon: (lon(x - pad) - m).max(-180.0),
        min_lat: (lat(y + 1.0 + pad) - m).max(-90.0),
        max_lon: (lon(x + 1.0 + pad) + m).min(180.0),
        max_lat: (lat(y - pad) + m).min(90.0),
    }
}

/// The SQL of one layer and how to read its columns.
struct LayerQuery {
    sql: String,
    /// `FROM … WHERE …` of `sql`, for counting its rows.
    from_where: String,
    /// The same rows by their bounding boxes alone, for the planner's
    /// estimate (it can't estimate an exact test on a transformed column);
    /// `None` when the column has no such test (an SRID other than 4326 and
    /// 3857, or none declared).
    estimate_where: Option<String>,
    /// Label layers, each reading column `4 + label_exprs[i]`.
    label_exprs: Vec<usize>,
    distinct_labels: usize,
    boundary: bool,
    /// A tile's load: which rows' geometry (and label column) touch this
    /// square of the tile, in world coordinates.
    hit_rect: Option<Rect>,
    label_col: bool,
    /// Bind the tile's or the bounds' `$1..$4`, and `$5` the point keep fraction.
    bounds: Option<Bounds>,
    point_keep: Option<f64>,
}

fn quote(name: &str) -> String {
    crate::postgis::quote_ident(name)
}

async fn layer_query(
    reader: &PostgisReader,
    client: &deadpool_postgres::Object,
    layer: &LayerConfig,
    area: &Area,
    point_keep: Option<f64>,
    limit: Option<&Bounds>,
) -> Result<LayerQuery> {
    let schema = layer.schema.as_deref().unwrap_or("public");
    let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");
    let geom_4326 = layer.col_4326(geom_col);
    let g = quote(geom_col);
    let label_col = layer.active_label_column();
    // The MVT id, as the native backend selects it.
    let id_sql = reader.feature_id_sql(client, layer).await?;
    // The input of point thinning's hash, as the native queries hash it.
    let id_key = reader.id_key_sql(client, layer).await?;

    // Label points: one column per distinct expression (several label
    // layers on a label column all read the column).
    let mut exprs: Vec<String> = Vec::new();
    let mut label_exprs = Vec::new();
    for (_, method) in layer.label_point_layers() {
        let expr = layer.label_point_sql(geom_col, method);
        let at = exprs.iter().position(|e| *e == expr).unwrap_or_else(|| {
            exprs.push(expr);
            exprs.len() - 1
        });
        label_exprs.push(at);
    }
    let boundary = layer.generate_boundary_lines;

    let mut select = vec![
        id_sql.to_string(),
        format!("ST_AsBinary({geom_4326})"),
        properties_sql(layer, schema),
        point_keep_position_sql(&id_key),
    ];
    for expr in &exprs {
        select.push(format!("ST_AsBinary({expr})"));
    }
    // A polygon's boundary is its rings, which the store already holds; a
    // line's or a point's is what PostGIS says it is.
    if boundary {
        select.push(format!(
            "CASE WHEN GeometryType({g}) IN ('POLYGON', 'MULTIPOLYGON') THEN NULL \
             ELSE ST_AsBinary(ST_Boundary({geom_4326})) END"
        ));
    }

    let envelope = "ST_MakeEnvelope($1, $2, $3, $4, 4326)";
    let mut predicate;
    let mut estimate;
    let mut bounds = None;
    // Whether the query reads the keep fraction ($5).
    let mut reads_keep = false;
    let (spatial, by_box, hit_rect) = match area {
        Area::All(b) => (*b, false, None),
        Area::Chunk(b) => (Some(*b), true, None),
        Area::Tile(t) => (
            Some(mercator_box(*t, 0.0)),
            true,
            Some(super::cut::tile_rect(*t)),
        ),
    };
    // A tile's own square, as the cut tests a row against it
    // ([`super::cut::tile_rect`], to within its `EDGE_EPS`), without the
    // margin the load's box has: what its first points are chosen from.
    let tile_square = match area {
        Area::Tile(t) => {
            let b = mercator_box_with_margin(*t, 0.0, super::cut::EDGE_EPS * 360.0);
            Some(format!(
                "ST_MakeEnvelope({:?}, {:?}, {:?}, {:?}, 4326)",
                b.min_lon, b.min_lat, b.max_lon, b.max_lat
            ))
        }
        _ => None,
    };
    let touches = |col: &str| {
        if by_box {
            format!("{col} && {envelope}")
        } else {
            format!("ST_Intersects({col}, {envelope})")
        }
    };
    // Within the configured `bounds`, as a full load within them reads them.
    let within_limit = limit.map_or(String::new(), |b| {
        format!(" AND {}", within_bounds(layer, b))
    });
    match spatial {
        None => {
            predicate = format!("{g} IS NOT NULL");
            if let Some(col) = label_col {
                predicate = format!("({predicate} OR {} IS NOT NULL)", quote(col));
            }
            estimate = Some(predicate.clone());
        }
        Some(b) => {
            bounds = Some(b);
            let geom_prefilter = reader.layer_prefilter(client, layer, geom_col).await;
            let mut geom_side = format!(
                "({g} IS NOT NULL AND {geom_prefilter}{})",
                touches(&geom_4326)
            );
            estimate = (!geom_prefilter.is_empty())
                .then(|| format!("({g} IS NOT NULL AND {geom_prefilter}TRUE)"));
            // Thinning as the native queries do it: the layer's points and its
            // label points below the keep fraction (and those without an id),
            // and the tile's first of each; a boundary needs every row the
            // geometry selects. Label points computed from a geometry come
            // with their rows: polygons and lines aren't thinned, and the
            // first label point of the points is kept with its row.
            let id = id_key.clone();
            let pos = point_keep_position_sql(&id);
            let filter = layer
                .filter
                .as_ref()
                .map_or(String::new(), |f| format!(" AND ({f})"));
            let table = format!("{}.{}", quote(schema), quote(&layer.table));
            // The rows a tile's first point is chosen from are those the cut
            // chooses it from: the rows loaded before thinning whose
            // geometry is in the tile's own square. The load's box is wider
            // (a point just outside the tile is loaded), and a multipoint's
            // box can meet the tile with none of its points inside.
            let candidates = |side: &str, col_4326: &str| {
                let exact = tile_square.as_ref().map_or(String::new(), |square| {
                    format!(" AND ST_Intersects({col_4326}, {square})")
                });
                format!("FROM {table} WHERE {side}{exact}{filter}{within_limit}")
            };
            let first = |rows: &str,
                         point: &str,
                         within: Option<&str>,
                         walk: Option<&crate::postgis::PointWalk>| {
                reader.first_point(crate::postgis::first_point_sql(
                    &id, point, rows, within, walk,
                ))
            };
            let keeps = |firsts: Vec<String>| {
                let firsts: Vec<String> =
                    firsts.iter().map(|f| format!(" OR {pos} = {f}")).collect();
                format!("(COALESCE({pos} < $5::float8, true){})", firsts.concat())
            };
            if point_keep.is_some() && !boundary {
                reads_keep = true;
                let points = candidates(
                    &format!("{geom_side} AND GeometryType({g}) IN ('POINT', 'MULTIPOINT')"),
                    &geom_4326,
                );
                // The layer's own points may walk (a label column's are scanned).
                let walk = reader.point_walk(client, layer, geom_col).await;
                let mut firsts = vec![first(&points, &geom_4326, None, walk.as_ref())];
                // A multipoint's label point isn't where its first point is
                // ordered: the first label of the points may be another row.
                if label_col.is_none() {
                    for expr in &exprs {
                        let within = tile_square
                            .as_deref()
                            .unwrap_or(crate::postgis::TILE_ENVELOPE);
                        firsts.push(first(&points, expr, Some(within), None));
                    }
                }
                geom_side = format!(
                    "({geom_side} AND (GeometryType({g}) NOT IN ('POINT', 'MULTIPOINT') OR {}))",
                    keeps(firsts)
                );
            }
            predicate = geom_side;
            if let Some(col) = label_col {
                let c = quote(col);
                let label_4326 = layer.col_4326(col);
                let label_prefilter = reader.layer_prefilter(client, layer, col).await;
                let mut label_side = format!(
                    "({c} IS NOT NULL AND {label_prefilter}{})",
                    touches(&label_4326)
                );
                if point_keep.is_some() {
                    reads_keep = true;
                    let rows = candidates(&label_side, &label_4326);
                    label_side = format!(
                        "({label_side} AND {})",
                        keeps(vec![first(&rows, &label_4326, None, None)])
                    );
                }
                predicate = format!("({predicate} OR {label_side})");
                estimate = estimate
                    .filter(|_| !label_prefilter.is_empty())
                    .map(|e| format!("({e} OR ({c} IS NOT NULL AND {label_prefilter}TRUE))"));
            }
        }
    }
    if let Some(filter) = &layer.filter {
        predicate = format!("{predicate} AND ({filter})");
        estimate = estimate.map(|e| format!("{e} AND ({filter})"));
    }
    let table = format!("{}.{}", quote(schema), quote(&layer.table));
    let from_where = format!("FROM {table} WHERE {predicate}{within_limit}");
    let estimate_where = estimate.map(|e| format!("FROM {table} WHERE {e}"));
    let sql = format!("SELECT {} {from_where}", select.join(", "));
    Ok(LayerQuery {
        sql,
        from_where,
        estimate_where,
        distinct_labels: exprs.len(),
        label_exprs,
        boundary,
        hit_rect,
        label_col: label_col.is_some(),
        bounds,
        point_keep: point_keep.filter(|_| reads_keep),
    })
}

/// Rows of `layer` touching `b` by their geometry (or label column): what a
/// load of `b` reads, as a condition with `b` written out.
fn within_bounds(layer: &LayerConfig, b: &Bounds) -> String {
    let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");
    let envelope = format!(
        "ST_MakeEnvelope({:?}, {:?}, {:?}, {:?}, 4326)",
        b.min_lon, b.min_lat, b.max_lon, b.max_lat
    );
    let mut sides = vec![format!(
        "({} IS NOT NULL AND ST_Intersects({}, {envelope}))",
        quote(geom_col),
        layer.col_4326(geom_col)
    )];
    if let Some(col) = layer.active_label_column() {
        sides.push(format!(
            "({} IS NOT NULL AND ST_Intersects({}, {envelope}))",
            quote(col),
            layer.col_4326(col)
        ));
    }
    format!("({})", sides.join(" OR "))
}

fn params(q: &LayerQuery) -> Vec<&(dyn ToSql + Sync)> {
    let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
    if let Some(b) = &q.bounds {
        params.extend([
            &b.min_lon as &(dyn ToSql + Sync),
            &b.min_lat,
            &b.max_lon,
            &b.max_lat,
        ]);
    }
    if let Some(keep) = &q.point_keep {
        params.push(keep);
    }
    params
}

/// How one layer's rows went into the store.
#[derive(Default)]
struct LayerLoad {
    rows: u64,
    bad_geometries: u64,
    first_error: Option<String>,
}

/// One geometry column into the store: `NONE` for NULL, empty, or a
/// geometry that can't be read (counted, the first error kept).
fn read_geom(store: &mut Store, bytes: Option<&[u8]>, stats: &mut LayerLoad) -> u32 {
    let Some(bytes) = bytes else {
        return NONE;
    };
    match wkb::read(store, bytes) {
        Ok(Some(g)) => g,
        Ok(None) => NONE,
        Err(e) => {
            stats.bad_geometries += 1;
            stats.first_error.get_or_insert_with(|| e.to_string());
            NONE
        }
    }
}

/// The id as the native backend reads it: a 64, 32 or 16-bit integer (an
/// integer id, or the hash of another: [`crate::postgis::IdKind`]), else 0.
fn feature_id(row: &PgRow) -> i64 {
    row.try_get::<_, i64>(0)
        .or_else(|_| row.try_get::<_, i32>(0).map(i64::from))
        .or_else(|_| row.try_get::<_, i16>(0).map(i64::from))
        .unwrap_or(0)
}

fn add_row(
    store: &mut Store,
    layer: usize,
    q: &LayerQuery,
    row: &PgRow,
    index: bool,
    stats: &mut LayerLoad,
) -> Result<()> {
    let geom = read_geom(store, row.try_get::<_, Option<&[u8]>>(1)?, stats);
    let props: Option<JsonValue> = row.try_get(2)?;
    let keep: Option<f64> = row.try_get(3)?;
    let mut col = 4;
    let mut distinct = Vec::with_capacity(q.distinct_labels);
    for _ in 0..q.distinct_labels {
        distinct.push(read_geom(
            store,
            row.try_get::<_, Option<&[u8]>>(col)?,
            stats,
        ));
        col += 1;
    }
    let labels = if q.label_exprs.is_empty() {
        NONE
    } else {
        let start = store.labels.len() as u32;
        for &at in &q.label_exprs {
            store.labels.push(distinct[at]);
        }
        start
    };
    let boundary = if q.boundary {
        read_geom(store, row.try_get::<_, Option<&[u8]>>(col)?, stats)
    } else {
        NONE
    };
    // As a cut from a full load tests them (`cut::select_rows`).
    let mut hits = 0;
    if let Some(rect) = &q.hit_rect {
        if geom != NONE && clip::intersects(store, &store.geom(geom), rect) {
            hits |= HIT_GEOM;
        }
        if q.label_col && labels != NONE {
            let label = store.labels.get(labels);
            if label != NONE && clip::intersects(store, &store.geom(label), rect) {
                hits |= HIT_LABEL;
            }
        }
    }
    let (props, nprops) = match &props {
        Some(p) => store.add_props(p),
        None => (0, 0),
    };
    store.add_row(
        layer,
        Row {
            id: feature_id(row),
            keep: keep.unwrap_or(f64::NAN),
            props,
            nprops,
            geom,
            labels,
            boundary,
            hits,
        },
        index,
    );
    stats.rows += 1;
    Ok(())
}

fn report(source: &SourceConfig, layer: &LayerConfig, stats: &LayerLoad) {
    if stats.bad_geometries > 0 {
        warn!(
            "Source '{}', layer '{}': {} geometries could not be read and were left out ({})",
            source.name,
            layer.name,
            stats.bad_geometries,
            stats.first_error.as_deref().unwrap_or("")
        );
    }
}

/// Read every layer of `source` (or, for a tile, those drawn at its zoom)
/// into a store. A build passes its `budget`, which stops the load once the
/// store outgrows it, and its `status`, which can cancel it.
pub(crate) async fn load(
    source: &SourceConfig,
    reader: &PostgisReader,
    area: Area,
    mut budget: Option<&mut Budget>,
    status: Option<&BuildStatus>,
) -> Result<Store> {
    let mut store = Store::new();
    let mut client = reader.client().await?;
    match area {
        Area::Tile(tile) => {
            let limit = super::plan::configured_bounds(source);
            for (i, layer) in source.layers.iter().enumerate() {
                if !source.layer_applies_at_zoom(layer, tile.z) {
                    continue;
                }
                let keep = source.point_keep_fraction(layer, tile.z);
                let q = layer_query(reader, &client, layer, &area, keep, limit.as_ref()).await?;
                let rows = crate::postgis::query_cached(&client, &q.sql, &params(&q))
                    .await
                    .with_context(|| format!("Failed to query layer '{}'", layer.name))?;
                let at = store.add_layer(i, q.label_col);
                let mut stats = LayerLoad::default();
                for row in &rows {
                    add_row(&mut store, at, &q, row, false, &mut stats)?;
                }
                report(source, layer, &stats);
            }
        }
        Area::All(_) | Area::Chunk(_) => {
            let limit = match area {
                Area::Chunk(_) => super::plan::configured_bounds(source),
                _ => None,
            };
            let mut queries = Vec::new();
            for layer in &source.layers {
                let q = layer_query(reader, &client, layer, &area, None, limit.as_ref()).await?;
                queries.push(q);
            }
            let txn = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .context("Failed to start the build's read transaction")?;
            // One long read by design: a pool's per-query timeout is for
            // tile queries. Each batch below is a statement of its own anyway.
            txn.batch_execute("SET LOCAL statement_timeout = 0")
                .await
                .context("Failed to start the build's read transaction")?;
            for (i, (layer, q)) in source.layers.iter().zip(&queries).enumerate() {
                let statement = txn.prepare(&q.sql).await.with_context(|| {
                    format!("Failed to prepare the read of layer '{}'", layer.name)
                })?;
                let portal = txn
                    .bind(&statement, &params(q))
                    .await
                    .with_context(|| format!("Failed to read layer '{}'", layer.name))?;
                let at = store.add_layer(i, q.label_col);
                let mut stats = LayerLoad::default();
                loop {
                    let rows = txn
                        .query_portal(&portal, BATCH_ROWS)
                        .await
                        .with_context(|| format!("Failed to read layer '{}'", layer.name))?;
                    if rows.is_empty() {
                        break;
                    }
                    for row in &rows {
                        add_row(&mut store, at, q, row, true, &mut stats)?;
                    }
                    drop(rows);
                    if let Some(budget) = budget.as_deref_mut() {
                        budget.charge(store.bytes() as u64)?;
                    }
                    if let Some(status) = status {
                        status.set_rows(store.rows);
                        status.check_cancelled()?;
                    }
                }
                report(source, layer, &stats);
            }
            txn.commit().await.ok();
            if let Some(budget) = budget.as_deref_mut() {
                // What the index will add, charged before it is built.
                budget.charge(store.bytes() as u64)?;
            }
            store.build_index();
            if let Some(budget) = budget {
                budget.charge(store.bytes() as u64)?;
            }
        }
    }
    Ok(store)
}

/// Rows counted exactly before an estimate falls back to the planner's.
const COUNT_CAP: i64 = 200_000;
/// Rows read to measure what a row takes in memory.
const SAMPLE_ROWS: usize = 1000;

/// One layer's size, estimated before loading it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LayerSize {
    /// Rows a full load reads: counted, or past [`COUNT_CAP`] the planner's
    /// estimate (if higher).
    pub rows: f64,
    /// The planner's estimate of the same, to scale its estimates of parts
    /// of the data by.
    pub planner_rows: f64,
    /// What a row took in memory in a sample of them.
    pub bytes_per_row: f64,
}

/// The planner's estimate of a query's rows; `None` when it can't make a
/// useful one.
async fn planner_estimate(
    client: &deadpool_postgres::Object,
    q: &LayerQuery,
) -> Result<Option<f64>> {
    let Some(mut from_where) = q.estimate_where.clone() else {
        return Ok(None);
    };
    // With the bounds as literals: given as parameters, the planner
    // estimates for any bounds at all, a fixed share of the table.
    if let Some(b) = &q.bounds {
        // $1..$4 only (the keep fraction, $5, isn't in it).
        for (i, v) in [b.min_lon, b.min_lat, b.max_lon, b.max_lat]
            .iter()
            .enumerate()
        {
            from_where = from_where.replace(&format!("${}", i + 1), &format!("({v:?})::float8"));
        }
    }
    let row = client
        .query_one(&format!("EXPLAIN (FORMAT JSON) SELECT 1 {from_where}"), &[])
        .await?;
    let plan: JsonValue = row.try_get(0)?;
    plan.get(0)
        .and_then(|p| p.get("Plan"))
        .and_then(|p| p.get("Plan Rows"))
        .and_then(JsonValue::as_f64)
        .context("EXPLAIN gave no row estimate")
        .map(Some)
}

/// Estimate each layer's size for a load of `bounds` (all of it: `None`):
/// its rows (counted up to a cap, then the planner's estimate), and the
/// bytes a row takes, measured by loading a sample of them.
pub(crate) async fn estimate_layers(
    source: &SourceConfig,
    reader: &PostgisReader,
    bounds: Option<Bounds>,
) -> Result<Vec<LayerSize>> {
    let client = reader.client().await?;
    let area = Area::All(bounds);
    let mut sizes = Vec::new();
    for (i, layer) in source.layers.iter().enumerate() {
        let q = layer_query(reader, &client, layer, &area, None, None).await?;
        let what = || format!("Failed to estimate the size of layer '{}'", layer.name);
        let counted: i64 = client
            .query_one(
                &format!(
                    "SELECT count(*) FROM (SELECT 1 {} LIMIT {COUNT_CAP}) s",
                    q.from_where
                ),
                &params(&q),
            )
            .await
            .with_context(what)?
            .try_get(0)?;
        let planner_rows = match planner_estimate(&client, &q).await.with_context(what)? {
            Some(rows) => rows,
            // Bounds the planner can't estimate: the whole layer's rows.
            None => {
                let all = layer_query(reader, &client, layer, &Area::All(None), None, None).await?;
                planner_estimate(&client, &all)
                    .await
                    .with_context(what)?
                    .unwrap_or(counted as f64)
            }
        };
        let rows = if counted < COUNT_CAP {
            counted as f64
        } else {
            planner_rows.max(counted as f64)
        };
        let sample = client
            .query(&format!("{} LIMIT {SAMPLE_ROWS}", q.sql), &params(&q))
            .await
            .with_context(what)?;
        let mut store = Store::new();
        let at = store.add_layer(i, q.label_col);
        let mut stats = LayerLoad::default();
        for row in &sample {
            add_row(&mut store, at, &q, row, true, &mut stats)?;
        }
        let bytes_per_row = if store.rows == 0 {
            0.0
        } else {
            store.used_bytes() as f64 / store.rows as f64
        };
        sizes.push(LayerSize {
            rows,
            planner_rows,
            bytes_per_row,
        });
    }
    Ok(sizes)
}

/// The planner's estimate of each layer's rows within `bounds`, `None` for
/// a layer it can't estimate (see [`LayerQuery::estimate_where`]).
pub(crate) async fn planner_rows_within(
    source: &SourceConfig,
    reader: &PostgisReader,
    bounds: Bounds,
) -> Result<Vec<Option<f64>>> {
    let client = reader.client().await?;
    let area = Area::All(Some(bounds));
    let mut rows = Vec::new();
    for layer in &source.layers {
        let q = layer_query(reader, &client, layer, &area, None, None).await?;
        rows.push(
            planner_estimate(&client, &q).await.with_context(|| {
                format!("Failed to estimate the rows of layer '{}'", layer.name)
            })?,
        );
    }
    Ok(rows)
}
