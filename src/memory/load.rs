//! Reading a source's rows into a [`Store`].
//!
//! A build reads each layer once, in one read-only `REPEATABLE READ`
//! transaction so every layer sees the same snapshot, through a portal: rows
//! arrive in batches and go straight into the store, never all at once as
//! JSON. A per-tile load (on-demand renders and updates of a source drawn by
//! the memory encoder) reads one tile's rows the way the native backend
//! does, with PostGIS deciding which rows touch the tile.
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
    /// The rows of the layers drawn at the tile's zoom that touch it, thinned
    /// as the native backend thins them there.
    Tile(TileCoord),
}

/// The SQL of one layer and how to read its columns.
struct LayerQuery {
    sql: String,
    /// Label layers, each reading column `4 + label_exprs[i]`.
    label_exprs: Vec<usize>,
    distinct_labels: usize,
    boundary: bool,
    /// The query reads `hit_g` (and `hit_l` with a label column).
    hits: bool,
    label_col: bool,
    /// Bind the tile's or the bounds' `$1..$4`, and `$5` the point keep fraction.
    bounds: Option<Bounds>,
    point_keep: Option<f64>,
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

async fn layer_query(
    reader: &PostgisReader,
    client: &deadpool_postgres::Object,
    layer: &LayerConfig,
    area: &Area,
    point_keep: Option<f64>,
) -> LayerQuery {
    let schema = layer.schema.as_deref().unwrap_or("public");
    let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");
    let id_col = layer.id_column.as_deref().unwrap_or("id");
    let geom_4326 = layer.col_4326(geom_col);
    let g = quote(geom_col);
    let label_col = layer.active_label_column();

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
        quote(id_col),
        format!("ST_AsBinary({geom_4326})"),
        properties_sql(layer, schema),
        point_keep_position_sql(&quote(id_col)),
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
    let mut bounds = None;
    let hits = matches!(area, Area::Tile(_));
    let spatial = match area {
        Area::All(b) => *b,
        Area::Tile(t) => Some(t.bounds()),
    };
    match spatial {
        None => {
            predicate = format!("{g} IS NOT NULL");
            if let Some(col) = label_col {
                predicate = format!("({predicate} OR {} IS NOT NULL)", quote(col));
            }
        }
        Some(b) => {
            bounds = Some(b);
            let geom_prefilter = reader.layer_prefilter(client, layer, geom_col).await;
            let hit_g = format!("({g} IS NOT NULL AND ST_Intersects({geom_4326}, {envelope}))");
            let mut geom_side = format!(
                "({g} IS NOT NULL AND {geom_prefilter}ST_Intersects({geom_4326}, {envelope}))"
            );
            // Thinning as the native queries do it: the layer's points and its
            // label points below the keep fraction (and those without an id);
            // a boundary needs every row the geometry selects.
            let kept = format!(
                "COALESCE({} < $5::float8, true)",
                point_keep_position_sql(&quote(id_col))
            );
            if point_keep.is_some() && !boundary {
                geom_side = format!(
                    "({geom_side} AND (GeometryType({g}) NOT IN ('POINT', 'MULTIPOINT') OR {kept}))"
                );
            }
            predicate = geom_side;
            if hits {
                select.push(hit_g);
            }
            if let Some(col) = label_col {
                let c = quote(col);
                let label_4326 = layer.col_4326(col);
                let label_prefilter = reader.layer_prefilter(client, layer, col).await;
                let mut label_side = format!(
                    "({c} IS NOT NULL AND {label_prefilter}ST_Intersects({label_4326}, {envelope}))"
                );
                if point_keep.is_some() {
                    label_side = format!("({label_side} AND {kept})");
                }
                predicate = format!("({predicate} OR {label_side})");
                if hits {
                    select.push(format!(
                        "({c} IS NOT NULL AND ST_Intersects({label_4326}, {envelope}))"
                    ));
                }
            }
        }
    }
    if let Some(filter) = &layer.filter {
        predicate = format!("{predicate} AND ({filter})");
    }
    let sql = format!(
        "SELECT {} FROM {}.{} WHERE {predicate}",
        select.join(", "),
        quote(schema),
        quote(&layer.table),
    );
    LayerQuery {
        sql,
        distinct_labels: exprs.len(),
        label_exprs,
        boundary,
        hits,
        label_col: label_col.is_some(),
        bounds,
        point_keep: point_keep.filter(|_| hits),
    }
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

/// The id as the native backend reads it: a 64, 32 or 16-bit integer, else 0.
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
        let b = read_geom(store, row.try_get::<_, Option<&[u8]>>(col)?, stats);
        col += 1;
        b
    } else {
        NONE
    };
    let mut hits = 0;
    if q.hits {
        if row.try_get::<_, Option<bool>>(col)?.unwrap_or(false) {
            hits |= HIT_GEOM;
        }
        col += 1;
        if q.label_col && row.try_get::<_, Option<bool>>(col)?.unwrap_or(false) {
            hits |= HIT_LABEL;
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
            for (i, layer) in source.layers.iter().enumerate() {
                if !source.layer_applies_at_zoom(layer, tile.z) {
                    continue;
                }
                let keep = source.point_keep_fraction(layer, tile.z);
                let q = layer_query(reader, &client, layer, &area, keep).await;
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
        Area::All(_) => {
            let mut queries = Vec::new();
            for layer in &source.layers {
                queries.push(layer_query(reader, &client, layer, &area, None).await);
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
