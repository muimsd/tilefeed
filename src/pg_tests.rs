//! Tests against a real PostGIS database.
//!
//! Every SQL statement tilefeed builds only fails at runtime, so these run the
//! real generation and `watch` paths and decode the tiles they write.
//!
//! Set `TILEFEED_TEST_PG` to libpq-style `key=value` pairs to run them:
//!
//! ```text
//! TILEFEED_TEST_PG="host=localhost port=5432 user=postgres dbname=postgres" cargo test pg_tests
//! ```
//!
//! `password` may be left out (a throwaway container with trust auth).
//! Without it they pass as skipped, unless `TILEFEED_REQUIRE_PG` is set (as in
//! CI), which turns a missing database into a failure (and
//! `TILEFEED_REQUIRE_TIPPECANOE` a missing `tippecanoe`). Each test works in its
//! own schema and layer names, so they run in parallel against one database.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use prost::Message;
use tokio::sync::Mutex;

use crate::config::DerivedGeomType;
use crate::config::{load_config, AppConfig};
use crate::events::{create_event_bus, TileEvent};
use crate::generator::{generate_source, render_tile};
use crate::mbtiles::MbtilesStore;
use crate::mvt::{is_gzipped, vector_tile::tile::Value, vector_tile::Tile};
use crate::postgis::{point_keep_position_sql, Bounds, PostgisReader};
use crate::tiles::{tiles_for_bounds, TileCoord};
use crate::updater::{start_listener, UpdateOutputs};

/// The `[database]` table for the test database, or `None` to skip.
fn database_toml() -> Option<String> {
    let Ok(spec) = std::env::var("TILEFEED_TEST_PG") else {
        if std::env::var_os("TILEFEED_REQUIRE_PG").is_some() {
            panic!("TILEFEED_REQUIRE_PG is set but TILEFEED_TEST_PG is not");
        }
        eprintln!("skipped: set TILEFEED_TEST_PG to run PostGIS tests");
        return None;
    };
    let mut toml = String::from("[database]\n");
    for pair in spec.split_whitespace() {
        let (key, value) = pair
            .split_once('=')
            .unwrap_or_else(|| panic!("TILEFEED_TEST_PG: expected key=value, got {pair:?}"));
        match key {
            "port" | "pool_size" => toml.push_str(&format!("{key} = {value}\n")),
            _ => toml.push_str(&format!("{key} = {value:?}\n")),
        }
    }
    if !spec.split_whitespace().any(|p| p.starts_with("password=")) {
        toml.push_str("password = \"\"\n");
    }
    Some(toml)
}

/// A schema of its own, with the production notify trigger function installed.
struct TestDb {
    config: AppConfig,
    client: tokio_postgres::Client,
    dir: PathBuf,
}

impl TestDb {
    /// `sources` is the `[[sources]]` part of the config; `{dir}` in it is
    /// replaced by a fresh scratch directory. `sql` runs inside `schema`.
    async fn new(schema: &str, sql: &str, sources: &str) -> Option<Self> {
        Self::new_with_updates(schema, sql, sources, "").await
    }

    /// `new`, with extra `[updates]` keys (e.g. `channel = "…"`).
    async fn new_with_updates(
        schema: &str,
        sql: &str,
        sources: &str,
        updates: &str,
    ) -> Option<Self> {
        let database = database_toml()?;
        let dir = std::env::temp_dir().join(format!("tilefeed-pg-{schema}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let toml = format!(
            "{database}\n[updates]\ndebounce_ms = 50\n{updates}\n\n{}",
            sources.replace("{dir}", dir.to_str().unwrap())
        );
        let path = dir.join("config.toml");
        std::fs::write(&path, toml).unwrap();
        let config = load_config(path.to_str().unwrap()).expect("test config");

        let tls = crate::pgtls::make_tls_connector(&config.database).unwrap();
        let (client, connection) = config
            .database
            .pg_config()
            .connect(tls)
            .await
            .expect("connect to TILEFEED_TEST_PG");
        tokio::spawn(connection);

        // The function is shared by every test schema; installing it
        // concurrently fails with "tuple concurrently updated" without a lock.
        let notify_sql = include_str!("../sql/setup_notify.sql");
        let function = notify_sql
            .split("-- Example")
            .next()
            .expect("notify function");
        client
            .batch_execute(&format!(
                "BEGIN;
                 SELECT pg_advisory_xact_lock(7417);
                 CREATE EXTENSION IF NOT EXISTS postgis;
                 SET LOCAL search_path = public;
                 {function}
                 COMMIT;
                 DROP SCHEMA IF EXISTS {schema} CASCADE;
                 CREATE SCHEMA {schema};
                 SET search_path = {schema}, public;
                 {sql}"
            ))
            .await
            .expect("set up test schema");

        Some(Self {
            config,
            client,
            dir,
        })
    }

    async fn reader(&self) -> PostgisReader {
        PostgisReader::connect(&self.config.database).await.unwrap()
    }

    async fn generate(&self) {
        let reader = self.reader().await;
        for source in &self.config.sources {
            generate_source(source, &reader, None, None)
                .await
                .unwrap_or_else(|e| panic!("generate '{}': {e:#}", source.name));
        }
    }

    fn store(&self, source: usize) -> MbtilesStore {
        MbtilesStore::open(&self.config.sources[source].mbtiles_path).unwrap()
    }

    async fn exec(&self, sql: &str) {
        self.client.batch_execute(sql).await.unwrap();
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

type Props = BTreeMap<String, String>;

/// Decode a tile into `layer name -> features' properties`.
fn decode(data: &[u8]) -> BTreeMap<String, Vec<Props>> {
    let mut raw = Vec::new();
    if is_gzipped(data) {
        flate2::read::GzDecoder::new(data)
            .read_to_end(&mut raw)
            .unwrap();
    } else {
        raw.extend_from_slice(data);
    }
    let tile = Tile::decode(raw.as_slice()).expect("valid MVT");
    tile.layers
        .into_iter()
        .map(|layer| {
            let features = layer
                .features
                .iter()
                .map(|f| {
                    f.tags
                        .chunks(2)
                        .map(|kv| {
                            let key = layer.keys[kv[0] as usize].clone();
                            (key, value_string(&layer.values[kv[1] as usize]))
                        })
                        .collect()
                })
                .collect();
            (layer.name, features)
        })
        .collect()
}

fn value_string(v: &Value) -> String {
    if let Some(s) = &v.string_value {
        return s.clone();
    }
    v.int_value
        .map(|i| i.to_string())
        .or(v.sint_value.map(|i| i.to_string()))
        .or(v.uint_value.map(|i| i.to_string()))
        .or(v.double_value.map(|d| d.to_string()))
        .or(v.float_value.map(|d| d.to_string()))
        .or(v.bool_value.map(|b| b.to_string()))
        .unwrap_or_default()
}

/// The tile containing `(lon, lat)` at zoom `z`.
fn tile_at(lon: f64, lat: f64, z: u8) -> TileCoord {
    let point = Bounds {
        min_lon: lon,
        min_lat: lat,
        max_lon: lon,
        max_lat: lat,
    };
    tiles_for_bounds(&point, z, z).remove(0)
}

fn layers_at(store: &MbtilesStore, lon: f64, lat: f64, z: u8) -> BTreeMap<String, Vec<Props>> {
    let t = tile_at(lon, lat, z);
    match store.get_tile(t.z, t.x, t.y).unwrap() {
        Some(data) => decode(&data),
        None => BTreeMap::new(),
    }
}

fn keys(features: &[Props]) -> BTreeSet<&str> {
    features
        .iter()
        .flat_map(|p| p.keys().map(String::as_str))
        .collect()
}

const PARIS: (f64, f64) = (2.305, 48.855);
const TOKYO: (f64, f64) = (139.705, 35.655);
/// West of Paris, in the z10 tile beside its own: built tile by tile, the
/// two cover a few tiles (Paris and Tokyo, thousands).
const WEST: (f64, f64) = (1.5, 48.855);

/// A polygon around `(lon, lat)`, `d` degrees on each side.
fn square(lon: f64, lat: f64, d: f64) -> String {
    format!(
        "ST_MakeEnvelope({}, {}, {}, {}, 4326)",
        lon - d,
        lat - d,
        lon + d,
        lat + d
    )
}

#[tokio::test]
async fn native_without_properties_takes_every_non_spatial_column() {
    let Some(db) = TestDb::new(
        "it_native_all",
        &format!(
            "CREATE TABLE parks (id serial PRIMARY KEY, parks text, area int,
                geom geometry(Polygon, 4326), centre geometry(Point, 4326), g2 geography);
             INSERT INTO parks (parks, area, geom, centre)
             VALUES ('Luxembourg', 5, {}, ST_Point(2.305, 48.855, 4326));",
            square(PARIS.0, PARIS.1, 0.005)
        ),
        r#"
[[sources]]
name = "it_native_all"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_na_parks"
schema = "it_native_all"
table = "parks"
generate_label_points = true
generate_boundary_lines = true
drop_rate = 1
"#,
    )
    .await
    else {
        return;
    };

    db.generate().await;
    let store = db.store(0);
    for z in 10..=12 {
        let layers = layers_at(&store, PARIS.0, PARIS.1, z);
        for name in ["it_na_parks", "it_na_parks_labels", "it_na_parks_boundary"] {
            let features = layers
                .get(name)
                .unwrap_or_else(|| panic!("z{z}: no {name} layer in {layers:?}"));
            assert_eq!(features.len(), 1, "z{z} {name}");
            // A column named like its table must not replace the whole row,
            // and spatial columns must not leak in as hex WKB.
            assert_eq!(
                keys(features),
                BTreeSet::from(["area", "id", "parks"]),
                "z{z} {name}"
            );
            assert_eq!(features[0]["parks"], "Luxembourg");
        }
    }
}

#[tokio::test]
async fn native_with_properties_takes_only_those_and_honours_filter() {
    let Some(db) = TestDb::new(
        "it_native_list",
        &format!(
            "CREATE TABLE parks (id serial PRIMARY KEY, name text, area int, secret text,
                geom geometry(Polygon, 4326));
             INSERT INTO parks (name, area, secret, geom) VALUES
                ('kept', 5, 's', {}), ('filtered', 1, 's', {});",
            square(PARIS.0, PARIS.1, 0.002),
            square(PARIS.0 + 0.003, PARIS.1, 0.001)
        ),
        r#"
[[sources]]
name = "it_native_list"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 12
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_nl_parks"
schema = "it_native_list"
table = "parks"
properties = ["name", "area"]
filter = "area > 2"
"#,
    )
    .await
    else {
        return;
    };

    db.generate().await;
    // The filtered extent is recorded as MBTiles `bounds`, as Tippecanoe does.
    let [w, s, e, n] = db.store(0).bounds().unwrap().expect("bounds metadata");
    let expect = [
        PARIS.0 - 0.002,
        PARIS.1 - 0.002,
        PARIS.0 + 0.002,
        PARIS.1 + 0.002,
    ];
    for (got, want) in [w, s, e, n].iter().zip(expect) {
        assert!((got - want).abs() < 1e-9, "bounds {:?}", [w, s, e, n]);
    }
    let layers = layers_at(&db.store(0), PARIS.0, PARIS.1, 12);
    let features = &layers["it_nl_parks"];
    assert_eq!(features.len(), 1, "{features:?}");
    assert_eq!(keys(features), BTreeSet::from(["area", "name"]));
    assert_eq!(features[0]["name"], "kept");
}

#[tokio::test]
async fn native_skips_a_layer_above_its_min_zoom() {
    let Some(db) = TestDb::new(
        "it_native_zoom",
        &format!(
            "CREATE TABLE parks (id serial PRIMARY KEY, geom geometry(Polygon, 4326));
             CREATE TABLE trees (id serial PRIMARY KEY, geom geometry(Point, 4326));
             INSERT INTO parks (geom) VALUES ({});
             INSERT INTO trees (geom) VALUES (ST_Point(139.705, 35.655, 4326));",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_native_zoom"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 8
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_nz_parks"
schema = "it_native_zoom"
table = "parks"

[[sources.layers]]
name = "it_nz_trees"
schema = "it_native_zoom"
table = "trees"
min_zoom = 11
drop_rate = 1
"#,
    )
    .await
    else {
        return;
    };

    db.generate().await;
    let store = db.store(0);
    // Trees are far from every park, so their tiles at z11+ are only found
    // through the EXISTS probe at the zooms above the layer's min_zoom.
    for z in 8..=10 {
        assert!(
            layers_at(&store, TOKYO.0, TOKYO.1, z).is_empty(),
            "z{z} trees drawn above the layer's min_zoom"
        );
    }
    for z in 11..=12 {
        let layers = layers_at(&store, TOKYO.0, TOKYO.1, z);
        assert_eq!(layers["it_nz_trees"].len(), 1, "z{z}: {layers:?}");
    }
    assert_eq!(
        layers_at(&store, PARIS.0, PARIS.1, 8)["it_nz_parks"].len(),
        1
    );
}

#[tokio::test]
async fn tippecanoe_export_works_with_and_without_properties() {
    if crate::generator::check_binary("tippecanoe", None).is_err() {
        if std::env::var_os("TILEFEED_REQUIRE_TIPPECANOE").is_some() {
            panic!("TILEFEED_REQUIRE_TIPPECANOE is set but tippecanoe is not on PATH");
        }
        eprintln!("skipped: tippecanoe not on PATH");
        return;
    }
    let Some(db) = TestDb::new(
        "it_tippecanoe",
        &format!(
            "CREATE TABLE parks (id serial PRIMARY KEY, name text, area int,
                geom geometry(Polygon, 4326), centre geometry(Point, 4326));
             INSERT INTO parks (name, area, geom) VALUES ('Luxembourg', 5, {});",
            square(PARIS.0, PARIS.1, 0.005)
        ),
        r#"
[[sources]]
name = "it_tippecanoe"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12

[[sources.layers]]
name = "it_tc_all"
schema = "it_tippecanoe"
table = "parks"
generate_label_points = true

[[sources.layers]]
name = "it_tc_listed"
schema = "it_tippecanoe"
table = "parks"
properties = ["name"]
"#,
    )
    .await
    else {
        return;
    };

    db.generate().await;
    let layers = layers_at(&db.store(0), PARIS.0, PARIS.1, 12);
    assert_eq!(
        keys(&layers["it_tc_all"]),
        BTreeSet::from(["area", "id", "name"])
    );
    assert_eq!(
        keys(&layers["it_tc_all_labels"]),
        BTreeSet::from(["area", "id", "name"])
    );
    assert_eq!(keys(&layers["it_tc_listed"]), BTreeSet::from(["name"]));
}

type EventRx = tokio::sync::broadcast::Receiver<crate::events::Sequenced>;

/// Run the production listener on the test config's first source.
async fn start_watch(db: &TestDb) -> (EventRx, tokio::task::JoinHandle<anyhow::Result<()>>) {
    start_watch_on(db, Arc::new(Mutex::new(db.store(0)))).await
}

/// `start_watch` writing through `store`, shared with the caller.
async fn start_watch_on(
    db: &TestDb,
    store: Arc<Mutex<MbtilesStore>>,
) -> (EventRx, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let mut stores = HashMap::new();
    stores.insert(db.config.sources[0].name.clone(), store);
    let bus = create_event_bus();
    let rx = bus.subscribe();
    let listener = tokio::spawn(start_listener(
        Arc::new(db.config.clone()),
        crate::registry::tests::registry_for(&db.config, stores),
        UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        },
    ));
    (rx, listener)
}

/// LISTEN is set up asynchronously: repeat `touch` (a write that fires the
/// trigger) until the listener is there to see it.
async fn first_update(
    db: &TestDb,
    rx: &mut EventRx,
    touch: &str,
) -> Vec<crate::events::ChangedArea> {
    let source = db.config.sources[0].name.clone();
    loop {
        db.exec(touch).await;
        if let Ok(areas) =
            tokio::time::timeout(Duration::from_secs(2), next_update(rx, &source)).await
        {
            return areas;
        }
    }
}

/// The `areas` of the next update to `want`. Other tests' notifications
/// reach every listener too, but name layers it doesn't know.
async fn next_update(rx: &mut EventRx, want: &str) -> Vec<crate::events::ChangedArea> {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("no update within 20s")
            .expect("event bus closed")
            .event;
        if let TileEvent::UpdateComplete { source, areas, .. } = event {
            if source == want {
                return areas;
            }
        }
    }
}

#[tokio::test]
async fn watch_applies_insert_update_and_delete() {
    let Some(db) = TestDb::new(
        "it_watch",
        &format!(
            "CREATE TABLE parks (id serial PRIMARY KEY, name text,
                geom geometry(Polygon, 4326));
             INSERT INTO parks (name, geom) VALUES ('Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_w_parks');",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_watch"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_w_parks"
schema = "it_watch"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };

    db.generate().await;
    let (mut rx, listener) = start_watch(&db).await;
    let areas = first_update(
        &db,
        &mut rx,
        "UPDATE parks SET name = 'Luxembourg' WHERE id = 1",
    )
    .await;
    assert!(!areas.is_empty());

    // Move the park to Tokyo and rename it: both places are redrawn.
    db.exec(&format!(
        "UPDATE parks SET name = 'Yoyogi', geom = {} WHERE id = 1",
        square(TOKYO.0, TOKYO.1, 0.002)
    ))
    .await;
    let areas = next_update(&mut rx, "it_watch").await;
    let covers = |(lon, lat): (f64, f64)| {
        areas
            .iter()
            .any(|a| a.bbox[0] <= lon && lon <= a.bbox[2] && a.bbox[1] <= lat && lat <= a.bbox[3])
    };
    assert!(covers(PARIS) && covers(TOKYO), "areas {areas:?}");
    let store = db.store(0);
    // `bounds` grew from Paris to cover Tokyo as well
    let [w, s, e, n] = store.bounds().unwrap().unwrap();
    assert!(
        w <= PARIS.0 && e >= TOKYO.0 && s <= TOKYO.1 && n >= PARIS.1,
        "bounds {:?}",
        [w, s, e, n]
    );
    for z in 10..=12 {
        let tokyo = layers_at(&store, TOKYO.0, TOKYO.1, z);
        assert_eq!(tokyo["it_w_parks"][0]["name"], "Yoyogi", "z{z}");
        let paris = layers_at(&store, PARIS.0, PARIS.1, z);
        assert!(
            paris.get("it_w_parks").is_none_or(|f| f.is_empty()),
            "z{z}: park left behind in Paris: {paris:?}"
        );
    }

    db.exec(&format!(
        "INSERT INTO parks (name, geom) VALUES ('Tuileries', {})",
        square(PARIS.0, PARIS.1, 0.001)
    ))
    .await;
    next_update(&mut rx, "it_watch").await;
    assert_eq!(
        layers_at(&store, PARIS.0, PARIS.1, 12)["it_w_parks"][0]["name"],
        "Tuileries"
    );

    db.exec("DELETE FROM parks WHERE id = 1").await;
    next_update(&mut rx, "it_watch").await;
    let tokyo = layers_at(&store, TOKYO.0, TOKYO.1, 12);
    assert!(
        tokyo.get("it_w_parks").is_none_or(|f| f.is_empty()),
        "deleted park still drawn: {tokyo:?}"
    );

    listener.abort();
}

/// With `[updates] channel`, the listener hears only the trigger calls that name
/// that channel (third argument), so instances sharing a database stay apart.
#[tokio::test]
async fn watch_listens_on_its_own_channel() {
    let Some(db) = TestDb::new_with_updates(
        "it_chan",
        &format!(
            "CREATE TABLE parks (id serial PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks (name, geom) VALUES ('Luxembourg', {sq});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_c_parks', '', 'it_chan_mine');
             CREATE TABLE elsewhere (id serial PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO elsewhere (name, geom) VALUES ('Other', {sq});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON elsewhere
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_c_parks', '', 'it_chan_other');",
            sq = square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_chan"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_c_parks"
schema = "it_chan"
table = "parks"
"#,
        "channel = \"it_chan_mine\"",
    )
    .await
    else {
        return;
    };
    assert_eq!(db.config.updates.channel(), "it_chan_mine");
    db.generate().await;
    let (mut rx, listener) = start_watch(&db).await;
    let areas = first_update(
        &db,
        &mut rx,
        "UPDATE parks SET name = 'Luxembourg' WHERE id = 1",
    )
    .await;
    assert!(!areas.is_empty());
    // A write announced on another channel never arrives.
    db.exec("UPDATE elsewhere SET name = 'Changed' WHERE id = 1")
        .await;
    let heard = tokio::time::timeout(Duration::from_secs(3), next_update(&mut rx, "it_chan")).await;
    assert!(heard.is_err(), "heard another channel's notification");
    // And our own still does.
    db.exec("UPDATE parks SET name = 'Medicis' WHERE id = 1")
        .await;
    next_update(&mut rx, "it_chan").await;
    assert_eq!(
        layers_at(&db.store(0), PARIS.0, PARIS.1, 12)["it_c_parks"][0]["name"],
        "Medicis"
    );
    listener.abort();
}

/// `label_points` with both methods: two point layers per polygon, each with
/// the polygon's properties, and the centroid of a C shape outside it while the
/// point on surface stays inside.
#[tokio::test]
async fn label_points_list_draws_centroids_and_labels() {
    // A C opening to the east: its center of mass is in the gap.
    let (x, y) = PARIS;
    let c = format!(
        "ST_GeomFromText('POLYGON(({x0} {y0}, {x1} {y0}, {x1} {ya}, {xa} {ya}, {xa} {yb}, {x1} {yb}, {x1} {y1}, {x0} {y1}, {x0} {y0}))', 4326)",
        x0 = x - 0.01,
        x1 = x + 0.01,
        xa = x - 0.006,
        y0 = y - 0.01,
        y1 = y + 0.01,
        ya = y - 0.006,
        yb = y + 0.006,
    );
    let Some(db) = TestDb::new(
        "it_lp",
        &format!(
            "CREATE TABLE lots (id serial PRIMARY KEY, name text, geom geometry(Polygon, 4326));
                  INSERT INTO lots (name, geom) VALUES ('C', {c});"
        ),
        r#"
[[sources]]
name = "it_lp"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_lp_lots"
schema = "it_lp"
table = "lots"
label_points = [
  { method = "centroid", suffix = "_centroids" },
  { method = "point_on_surface", suffix = "_labels" },
]
"#,
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let row = db
        .client
        .query_one(
            "SELECT ST_Intersects(geom, ST_Centroid(geom)) AS centroid_inside,
                    ST_Intersects(geom, ST_PointOnSurface(geom)) AS surface_inside FROM it_lp.lots",
            &[],
        )
        .await
        .unwrap();
    assert!(!row.get::<_, bool>("centroid_inside") && row.get::<_, bool>("surface_inside"));
    // At the deepest zoom (no point thinning) both point layers carry the feature.
    let tile = layers_at(&db.store(0), x, y, 12);
    for layer in ["it_lp_lots", "it_lp_lots_centroids", "it_lp_lots_labels"] {
        let f = tile
            .get(layer)
            .unwrap_or_else(|| panic!("no {layer} in {:?}", tile.keys()));
        assert_eq!(f[0]["name"], "C", "{layer}");
    }
}

/// One statement that changes many rows arrives as one batch; every row's new
/// place is found (in one query per layer) and redrawn.
#[tokio::test]
async fn watch_redraws_every_row_of_a_multi_row_update() {
    let Some(db) = TestDb::new(
        "it_batch",
        &format!(
            "CREATE TABLE parks (id serial PRIMARY KEY, name text, open boolean NOT NULL DEFAULT true,
                geom geometry(Polygon, 4326));
             INSERT INTO parks (name, geom)
                SELECT 'park ' || i, ST_Translate({}, (i % 10) * 0.001, (i / 10) * 0.001)
                FROM generate_series(0, 49) AS i;
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_b_parks');",
            square(PARIS.0, PARIS.1, 0.0005)
        ),
        r#"
[[sources]]
name = "it_batch"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 12
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_b_parks"
schema = "it_batch"
table = "parks"
filter = "open"
"#,
    )
    .await
    else {
        return;
    };

    db.generate().await;
    let (mut rx, listener) = start_watch(&db).await;
    first_update(&db, &mut rx, "UPDATE parks SET name = name WHERE id = 1").await;

    // Move all 50 to Tokyo in one statement; close one of them on the way.
    db.exec(&format!(
        "UPDATE parks SET geom = ST_Translate(geom, {dx}, {dy}), open = (id <> 7)",
        dx = TOKYO.0 - PARIS.0,
        dy = TOKYO.1 - PARIS.1
    ))
    .await;
    next_update(&mut rx, "it_batch").await;
    let store = db.store(0);
    let tokyo = layers_at(&store, TOKYO.0, TOKYO.1, 12);
    assert_eq!(
        tokyo["it_b_parks"].len(),
        49,
        "the closed park is filtered out"
    );
    let paris = layers_at(&store, PARIS.0, PARIS.1, 12);
    assert!(
        paris.get("it_b_parks").is_none_or(|f| f.is_empty()),
        "parks left behind in Paris: {paris:?}"
    );

    listener.abort();
}

#[tokio::test]
async fn validate_reports_missing_columns_and_trigger() {
    let Some(db) = TestDb::new(
        "it_validate",
        "CREATE TABLE parks (id serial PRIMARY KEY, name text, geom geometry(Polygon, 4326));",
        r#"
[[sources]]
name = "it_validate"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 4

[[sources.layers]]
name = "it_v_parks"
schema = "it_validate"
table = "parks"
properties = ["name", "missing"]
"#,
    )
    .await
    else {
        return;
    };

    let reader = db.reader().await;
    let layer = &db.config.sources[0].layers[0];
    let issues = reader.validate_layer(layer).await.unwrap().issues;
    assert!(
        issues.iter().any(|i| i.contains("\"missing\"")),
        "{issues:?}"
    );
    assert!(issues.iter().any(|i| i.contains("trigger")), "{issues:?}");
    assert!(!issues.iter().any(|i| i.contains("\"name\"")), "{issues:?}");

    db.exec(
        "CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
            FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_v_parks');",
    )
    .await;
    let issues = reader.validate_layer(layer).await.unwrap().issues;
    assert_eq!(issues.len(), 1, "{issues:?}");
}

/// Paris in EPSG:3857 metres, stored with SRID 0 the way OGR_FDW and
/// `shp2pgsql` without `-s` leave geometries.
fn srid0_square(lon: f64, lat: f64, d: f64) -> String {
    format!("ST_SetSRID(ST_Transform({}, 3857), 0)", square(lon, lat, d))
}

#[tokio::test]
async fn srid_zero_geometries_are_read_as_the_layer_srid() {
    let Some(db) = TestDb::new(
        "it_srid0",
        &format!(
            "CREATE TABLE parcels (id serial PRIMARY KEY, name text, geom geometry);
             INSERT INTO parcels (name, geom) VALUES ('Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parcels
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_s0_parcels', '3857');",
            srid0_square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_srid0"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_s0_parcels"
schema = "it_srid0"
table = "parcels"
srid = 3857
generate_label_points = true
drop_rate = 1
"#,
    )
    .await
    else {
        return;
    };

    // The metres were reprojected: the parcel lands in Paris's tiles.
    db.generate().await;
    let store = db.store(0);
    for z in 10..=12 {
        let layers = layers_at(&store, PARIS.0, PARIS.1, z);
        assert_eq!(layers["it_s0_parcels"][0]["name"], "Luxembourg", "z{z}");
        assert_eq!(layers["it_s0_parcels_labels"].len(), 1, "z{z}");
    }

    // The trigger's second argument gives the old position, so a move
    // clears the old tiles as well as drawing the new ones.
    let (mut rx, listener) = start_watch(&db).await;
    first_update(
        &db,
        &mut rx,
        "UPDATE parcels SET name = 'Luxembourg' WHERE id = 1",
    )
    .await;
    db.exec(&format!(
        "UPDATE parcels SET name = 'Yoyogi', geom = {} WHERE id = 1",
        srid0_square(TOKYO.0, TOKYO.1, 0.002)
    ))
    .await;
    next_update(&mut rx, "it_srid0").await;
    let tokyo = layers_at(&store, TOKYO.0, TOKYO.1, 12);
    assert_eq!(tokyo["it_s0_parcels"][0]["name"], "Yoyogi");
    let paris = layers_at(&store, PARIS.0, PARIS.1, 12);
    assert!(
        paris.get("it_s0_parcels").is_none_or(|f| f.is_empty()),
        "parcel left behind in Paris: {paris:?}"
    );
    listener.abort();

    // `srid` only applies to geometries without one: a row stored with
    // EPSG:4326 next to the SRID-0 ones is still read as 4326.
    db.exec(&format!(
        "INSERT INTO parcels (name, geom) VALUES ('Tuileries', {})",
        square(PARIS.0, PARIS.1, 0.001)
    ))
    .await;
    db.generate().await;
    let paris = layers_at(&db.store(0), PARIS.0, PARIS.1, 12);
    assert_eq!(paris["it_s0_parcels"][0]["name"], "Tuileries");
}

#[tokio::test]
async fn srid_zero_without_layer_srid_is_reported_and_writes_still_succeed() {
    let Some(db) = TestDb::new(
        "it_srid0_unset",
        &format!(
            "CREATE TABLE parcels (id serial PRIMARY KEY, geom geometry);
             INSERT INTO parcels (geom) VALUES ({});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parcels
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_s0u_parcels');",
            srid0_square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_srid0_unset"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_s0u_parcels"
schema = "it_srid0_unset"
table = "parcels"
"#,
    )
    .await
    else {
        return;
    };

    let issues = db
        .reader()
        .await
        .validate_layer(&db.config.sources[0].layers[0])
        .await
        .unwrap()
        .issues;
    assert!(
        issues
            .iter()
            .any(|i| i.contains("without an SRID") && i.contains("`srid`")),
        "{issues:?}"
    );
    // The trigger can't place the old geometry, but must not fail the write.
    db.exec("UPDATE parcels SET geom = geom WHERE id = 1; DELETE FROM parcels WHERE id = 1")
        .await;
}

/// Typed 4326 and 3857 columns get an index-usable `&&` prefilter in front of
/// the exact test; an unconstrained `geometry` column gets none. The prefilter
/// must never drop a row: every tile around shapes that straddle tile edges
/// (and points exactly on them) returns the same rows, and the same probe
/// answer, with and without it.
#[tokio::test]
async fn prefiltered_columns_return_what_the_scan_returns() {
    // Tile edges at z10 around Paris: a point exactly on a corner, a line and
    // a polygon across edges, a polygon far from everything.
    let corner = tile_at(PARIS.0, PARIS.1, 10).bounds();
    let shapes = [
        format!(
            "ST_SetSRID(ST_MakePoint({}, {}), 4326)",
            corner.min_lon, corner.min_lat
        ),
        format!(
            "ST_SetSRID(ST_MakeLine(ST_MakePoint({}, {}), ST_MakePoint({}, {})), 4326)",
            PARIS.0 - 0.6,
            PARIS.1 - 0.4,
            PARIS.0 + 0.7,
            PARIS.1 + 0.5
        ),
        square(corner.min_lon, corner.max_lat, 0.05),
        square(TOKYO.0, TOKYO.1, 0.01),
    ];
    let rows = |to_srid: &str| {
        shapes
            .iter()
            .enumerate()
            .map(|(i, g)| format!("({i}, ST_Transform({g}, {to_srid}))"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let sql = format!(
        "CREATE TABLE typed_4326 (id int PRIMARY KEY, geom geometry(Geometry, 4326));
         CREATE TABLE typed_3857 (id int PRIMARY KEY, geom geometry(Geometry, 3857));
         CREATE TABLE any_4326 (id int PRIMARY KEY, geom geometry);
         CREATE TABLE any_3857 (id int PRIMARY KEY, geom geometry);
         INSERT INTO typed_4326 VALUES {r4326}; INSERT INTO any_4326 VALUES {r4326};
         INSERT INTO typed_3857 VALUES {r3857}; INSERT INTO any_3857 VALUES {r3857};
         CREATE INDEX ON typed_4326 USING gist (geom);
         CREATE INDEX ON typed_3857 USING gist (geom);",
        r4326 = rows("4326"),
        r3857 = rows("3857"),
    );
    let layer = |name: &str| {
        format!(
            "[[sources.layers]]\nname = \"it_pf_{name}\"\nschema = \"it_prefilter\"\ntable = \"{name}\"\nproperties = []\n"
        )
    };
    let sources = format!(
        "[[sources]]\nname = \"it_prefilter\"\nmbtiles_path = \"{{dir}}/out.mbtiles\"\nmin_zoom = 6\nmax_zoom = 12\ngeneration_backend = \"native\"\n\n{}{}{}{}",
        layer("typed_4326"),
        layer("typed_3857"),
        layer("any_4326"),
        layer("any_3857")
    );
    let Some(db) = TestDb::new("it_prefilter", &sql, &sources).await else {
        return;
    };
    // Past Mercator's x at 180°: `ST_Transform` wraps it to lon -175.85.
    db.exec(
        "INSERT INTO it_prefilter.typed_3857 VALUES (10, ST_SetSRID(ST_MakePoint(20500000, 0), 3857));
         INSERT INTO it_prefilter.any_3857 VALUES (10, ST_SetSRID(ST_MakePoint(20500000, 0), 3857));",
    )
    .await;
    let reader = db.reader().await;
    let layers = &db.config.sources[0].layers;
    let areas = [
        Bounds {
            min_lon: PARIS.0 - 0.8,
            min_lat: PARIS.1 - 0.6,
            max_lon: PARIS.0 + 0.8,
            max_lat: PARIS.1 + 0.6,
        },
        Bounds {
            min_lon: -176.2,
            min_lat: -0.3,
            max_lon: -175.5,
            max_lat: 0.3,
        },
    ];
    let nonempty = compare_prefiltered(&reader, layers, &areas).await;
    // The comparison means something only if tiles both hit and missed.
    assert!(nonempty > 20, "only {nonempty} non-empty tiles");
    let wrapped = tile_at(-175.85, 0.0, 12).bounds();
    let hits = reader
        .get_features_in_bounds(&layers[1], &wrapped, None)
        .await
        .unwrap();
    assert!(
        hits.iter().any(|f| f.id == 10),
        "wrapped 3857 point missing"
    );

    // A column changed to another SRID is picked up once the cache is
    // cleared, as a full generation does.
    db.exec(
        "ALTER TABLE it_prefilter.typed_4326 ALTER COLUMN geom TYPE geometry(Geometry, 3857)
             USING ST_Transform(geom, 3857);
         UPDATE it_prefilter.any_4326 SET geom = ST_Transform(geom, 3857);",
    )
    .await;
    reader.forget_columns();
    assert!(compare_prefiltered(&reader, layers, &areas[..1]).await > 10);
}

/// Every tile of `areas` at z6–12: layers 0 and 1 (typed, prefiltered)
/// return the rows, and probe answers, of layers 2 and 3 (unconstrained
/// copies). Returns how many comparisons had rows.
async fn compare_prefiltered(
    reader: &PostgisReader,
    layers: &[crate::config::LayerConfig],
    areas: &[Bounds],
) -> usize {
    let ids = |features: Vec<crate::postgis::FeatureData>| {
        features.into_iter().map(|f| f.id).collect::<BTreeSet<_>>()
    };
    let mut nonempty = 0;
    for tile in areas.iter().flat_map(|a| tiles_for_bounds(a, 6, 12)) {
        let b = tile.bounds();
        for (typed, scanned) in [(&layers[0], &layers[2]), (&layers[1], &layers[3])] {
            let want = ids(reader
                .get_features_in_bounds(scanned, &b, None)
                .await
                .unwrap());
            let got = ids(reader
                .get_features_in_bounds(typed, &b, None)
                .await
                .unwrap());
            assert_eq!(got, want, "{} at {tile:?}", typed.table);
            let probe = reader
                .layer_has_features_in_bounds(typed, &b)
                .await
                .unwrap();
            assert_eq!(probe, !want.is_empty(), "{} probe at {tile:?}", typed.table);
            nonempty += usize::from(!want.is_empty());
        }
    }
    nonempty
}

/// PostgreSQL thins points by a hash of the id: each fraction keeps about
/// its share, a smaller fraction keeps a subset of a larger one, lines and
/// polygons pass, label points thin like points, uuid ids work and points
/// without an id are kept.
#[tokio::test]
async fn point_thinning_in_sql_keeps_its_share_by_id() {
    let points: Vec<String> = (-3..1500)
        .map(|id| {
            let lon = PARIS.0 + (id as f64) * 1e-5;
            format!("({id}, ST_SetSRID(ST_MakePoint({lon}, {}), 4326))", PARIS.1)
        })
        .collect();
    let polygons: Vec<String> = (1..1000)
        .map(|id| {
            let lon = PARIS.0 + (id as f64) * 2e-5;
            format!("({id}, {})", square(lon, PARIS.1 + 0.01, 0.000005))
        })
        .collect();
    let Some(db) = TestDb::new(
        "it_thin_sql",
        &format!(
            "CREATE TABLE things (id int PRIMARY KEY, geom geometry(Geometry, 4326));
             INSERT INTO things VALUES {}, (99999, {});
             CREATE TABLE lots (id int PRIMARY KEY, geom geometry(Polygon, 4326));
             INSERT INTO lots VALUES {};
             CREATE TABLE tagged (gid uuid, name text, geom geometry(Point, 4326));
             INSERT INTO tagged SELECT md5(i::text)::uuid, 'u' || i,
                 ST_SetSRID(ST_MakePoint({} + i * 1e-5, {}), 4326) FROM generate_series(1, 1000) i;
             INSERT INTO tagged SELECT NULL, 'no id', ST_SetSRID(ST_MakePoint({}, {}), 4326)
                 FROM generate_series(1, 5);",
            points.join(", "),
            square(PARIS.0, PARIS.1, 0.02),
            polygons.join(", "),
            PARIS.0,
            PARIS.1 - 0.01,
            PARIS.0,
            PARIS.1 - 0.01,
        ),
        r#"
[[sources]]
name = "it_thin_sql"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 10
generation_backend = "native"

[[sources.layers]]
name = "it_ts_things"
schema = "it_thin_sql"
table = "things"
properties = []

[[sources.layers]]
name = "it_ts_lots"
schema = "it_thin_sql"
table = "lots"
properties = []
generate_label_points = true

[[sources.layers]]
name = "it_ts_tagged"
schema = "it_thin_sql"
table = "tagged"
id_column = "gid"
properties = ["name"]
"#,
    )
    .await
    else {
        return;
    };
    let reader = db.reader().await;
    let layers = &db.config.sources[0].layers;
    let (things, lots, tagged) = (&layers[0], &layers[1], &layers[2]);
    let area = Bounds {
        min_lon: PARIS.0 - 0.1,
        min_lat: PARIS.1 - 0.1,
        max_lon: PARIS.0 + 0.1,
        max_lat: PARIS.1 + 0.1,
    };
    let ids = |features: Vec<crate::postgis::FeatureData>| {
        features.into_iter().map(|f| f.id).collect::<BTreeSet<_>>()
    };
    let near = |kept: usize, of: usize, keep: f64| {
        let share = kept as f64 / of as f64;
        assert!(
            (share - keep).abs() < keep * 0.3 + 0.005,
            "kept {kept} of {of} at {keep}"
        );
    };
    let mut wider: Option<BTreeSet<i64>> = None;
    for keep in [0.4, 0.16, 0.0256] {
        let got = ids(reader
            .get_features_in_bounds(things, &area, Some(keep))
            .await
            .unwrap());
        assert!(got.contains(&99999), "the polygon is never thinned");
        near(got.len() - 1, 1503, keep);
        if let Some(wider) = &wider {
            assert!(
                got.is_subset(wider),
                "keep {keep} isn't a subset of the larger fraction"
            );
        }
        // The same rows every time.
        let again = ids(reader
            .get_features_in_bounds(things, &area, Some(keep))
            .await
            .unwrap());
        assert_eq!(got, again);
        wider = Some(got);

        let labels = reader
            .get_derived_features_in_bounds(
                lots,
                DerivedGeomType::LabelPoint(lots.label_point_method),
                &area,
                Some(keep),
            )
            .await
            .unwrap();
        near(labels.len(), 999, keep);
        let polys = reader
            .get_features_in_bounds(lots, &area, Some(keep))
            .await
            .unwrap();
        assert_eq!(polys.len(), 999, "polygons are never thinned");

        // uuid ids thin too; the five without an id are always kept.
        let tagged_rows = reader
            .get_features_in_bounds(tagged, &area, Some(keep))
            .await
            .unwrap();
        let without_id = tagged_rows
            .iter()
            .filter(|f| f.properties["name"] == "no id")
            .count();
        assert_eq!(without_id, 5, "points without an id at keep {keep}");
        near(tagged_rows.len() - 5, 1000, keep);
    }
}

/// Thinning keeps a tile's first point, so points never vanish from a
/// zoom; reduction can empty a tile whose deeper tiles hold data: a polygon
/// under one tile unit until the last zooms. The quadtree walk must still
/// descend to it.
#[tokio::test]
async fn thinned_away_features_still_reach_max_zoom() {
    let Some(db) = TestDb::new(
        "it_thin_walk",
        &format!(
            // Three ids kept by no fraction below 0.5, so thinned at z9
            // (0.4) and above but for the tile's first; all drawn at z10,
            // the base zoom.
            "CREATE TABLE pts (id int PRIMARY KEY, name text, geom geometry(Point, 4326));
             INSERT INTO pts SELECT i, 'p' || i,
                 ST_SetSRID(ST_MakePoint({} + row_number() OVER (ORDER BY i) * 0.0001, {}), 4326)
                 FROM generate_series(1, 1000) i WHERE {} >= 0.5 ORDER BY i LIMIT 3;
             CREATE TABLE tiny (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO tiny VALUES (1, 'tiny', {});",
            PARIS.0,
            PARIS.1,
            point_keep_position_sql("i"),
            square(TOKYO.0, TOKYO.1, 0.00005)
        ),
        r#"
[[sources]]
name = "it_thin_walk"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 10
generation_backend = "native"

[[sources.layers]]
name = "it_tw_pts"
schema = "it_thin_walk"
table = "pts"
properties = ["name"]

[[sources.layers]]
name = "it_tw_tiny"
schema = "it_thin_walk"
table = "tiny"
properties = ["name"]
# Points aren't thinned here, so only the reduced-away rows say to descend.
drop_rate = 1
"#,
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let store = db.store(0);
    // Every point at max zoom; below it (keep fraction 0.4 at z9) only the
    // tile's first, the westernmost, at every zoom.
    let names = |z: u8| -> Vec<String> {
        layers_at(&store, PARIS.0, PARIS.1, z)["it_tw_pts"]
            .iter()
            .map(|p| p["name"].clone())
            .collect()
    };
    assert_eq!(names(10).len(), 3);
    let west: String = db
        .client
        .query_one(
            "SELECT name FROM it_thin_walk.pts ORDER BY ST_X(geom) LIMIT 1",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let west = vec![west];
    for z in 0..10 {
        assert_eq!(names(z), west, "z{z}");
    }
    // The polygon at max zoom; at z5 it is under a unit and is dropped.
    assert_eq!(
        layers_at(&store, TOKYO.0, TOKYO.1, 10)["it_tw_tiny"].len(),
        1
    );
    assert!(layers_at(&store, TOKYO.0, TOKYO.1, 5).is_empty());
    // Empty tiles aren't stored.
    let tokyo = tile_at(TOKYO.0, TOKYO.1, 5);
    assert!(store.get_tile(5, tokyo.x, tokyo.y).unwrap().is_none());
}

/// On-demand renders and incremental updates draw a tile with `render_tile`;
/// it must thin exactly as full generation did.
#[tokio::test]
async fn render_tile_thins_like_generation() {
    let rows: Vec<String> = (1..600)
        .map(|id| {
            let t = id as f64;
            let lon = PARIS.0 + (t * 0.618).fract() * 0.2 - 0.1;
            let lat = PARIS.1 + (t * 0.382).fract() * 0.2 - 0.1;
            format!("({id}, 'p{id}', ST_SetSRID(ST_MakePoint({lon}, {lat}), 4326))")
        })
        .collect();
    let lots: Vec<String> = (1..200)
        .map(|id| {
            let t = id as f64;
            let lon = PARIS.0 + (t * 0.7548).fract() * 0.2 - 0.1;
            let lat = PARIS.1 + (t * 0.5698).fract() * 0.2 - 0.1;
            format!(
                "({id}, 'l{id}', {})",
                square(lon, lat, 0.0003 + (t * 0.31).fract() * 0.003)
            )
        })
        .collect();
    let Some(db) = TestDb::new(
        "it_thin_render",
        &format!(
            "CREATE TABLE pts (id int PRIMARY KEY, name text, geom geometry(Point, 4326));
             INSERT INTO pts VALUES {};
             CREATE TABLE lots (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO lots VALUES {};",
            rows.join(", "),
            lots.join(", ")
        ),
        r#"
[[sources]]
name = "it_thin_render"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 2
max_zoom = 11
generation_backend = "native"

[[sources.layers]]
name = "it_tr_pts"
schema = "it_thin_render"
table = "pts"
properties = ["name"]

[[sources.layers]]
name = "it_tr_lots"
schema = "it_thin_render"
table = "lots"
properties = ["name"]
generate_label_points = true
"#,
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let store = db.store(0);
    let source = &db.config.sources[0];
    let reader = db.reader().await;
    let area = Bounds {
        min_lon: PARIS.0 - 0.1,
        min_lat: PARIS.1 - 0.1,
        max_lon: PARIS.0 + 0.1,
        max_lat: PARIS.1 + 0.1,
    };
    let sorted = |tile: BTreeMap<String, Vec<Props>>| {
        tile.into_iter()
            .map(|(name, mut features)| {
                features.sort();
                (name, features)
            })
            .collect::<BTreeMap<_, _>>()
    };
    let mut fewer = false;
    for tile in tiles_for_bounds(&area, 2, 11) {
        let stored = store
            .get_tile(tile.z, tile.x, tile.y)
            .unwrap()
            .map(|d| sorted(decode(&d)));
        let rendered = render_tile(source, &reader, &tile)
            .await
            .unwrap()
            .map(|d| sorted(decode(&d)));
        assert_eq!(rendered, stored, "{tile:?}");
        if tile.z == 6 {
            let points = stored
                .as_ref()
                .map_or(0, |t| t.get("it_tr_pts").map_or(0, Vec::len));
            fewer |= points > 0 && points < 599;
        }
    }
    assert!(fewer, "z6 should hold some, not all, of the points");
}

/// An on-demand source starts empty; tiles are rendered (and stored) when
/// asked for, updates drop the tiles they touch so the next request renders
/// the new data, and the first feature of an empty source creates `bounds`.
#[tokio::test]
async fn on_demand_renders_when_asked_and_redraws_after_updates() {
    let Some(db) = TestDb::new(
        "it_on_demand",
        "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
         CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
            FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_od_parks');",
        r#"
[[sources]]
name = "it_on_demand"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "on_demand"

[[sources.layers]]
name = "it_od_parks"
schema = "it_on_demand"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };

    db.generate().await;
    let source = &db.config.sources[0];
    let store = Arc::new(Mutex::new(db.store(0)));
    {
        let store = store.lock().await;
        assert_eq!(store.tile_count().unwrap(), 0);
        assert_eq!(store.metadata_bounds().unwrap(), None);
    }
    let live = crate::registry::tests::registry_for(
        &db.config,
        HashMap::from([(source.name.clone(), store.clone())]),
    )
    .get(&source.name)
    .unwrap();
    let renderer = crate::ondemand::Renderer::new(4);
    let render = |(lon, lat): (f64, f64), z: u8| {
        let (renderer, live) = (&renderer, &live);
        async move {
            renderer
                .get_or_render(live, tile_at(lon, lat, z))
                .await
                .unwrap()
                .map(|data| decode(&data))
        }
    };
    let name_at = |layers: Option<BTreeMap<String, Vec<Props>>>| {
        layers.expect("a tile")["it_od_parks"][0]["name"].clone()
    };

    // Nothing to render yet: no data, so no bounds.
    assert_eq!(render(PARIS, 12).await, None);

    let (mut rx, listener) = start_watch_on(&db, store.clone()).await;
    first_update(
        &db,
        &mut rx,
        &format!(
            "INSERT INTO parks VALUES (1, 'Luxembourg', {})
             ON CONFLICT (id) DO UPDATE SET name = excluded.name",
            square(PARIS.0, PARIS.1, 0.002)
        ),
    )
    .await;
    assert!(store.lock().await.metadata_bounds().unwrap().is_some());

    for z in 10..=12 {
        assert_eq!(name_at(render(PARIS, z).await), "Luxembourg", "z{z}");
    }
    // Stored, so the next request is a plain read
    let t = tile_at(PARIS.0, PARIS.1, 12);
    assert!(store
        .lock()
        .await
        .get_tile(t.z, t.x, t.y)
        .unwrap()
        .is_some());
    // Outside the data: empty, and nothing stored
    assert_eq!(render(TOKYO, 12).await, None);
    assert_eq!(store.lock().await.tile_count().unwrap(), 3);

    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    next_update(&mut rx, "it_on_demand").await;
    assert!(
        store
            .lock()
            .await
            .get_tile(t.z, t.x, t.y)
            .unwrap()
            .is_none(),
        "the update must drop the tile it touched"
    );
    assert_eq!(name_at(render(PARIS, 12).await), "Jardin");

    db.exec(&format!(
        "INSERT INTO parks VALUES (2, 'Yoyogi', {})",
        square(TOKYO.0, TOKYO.1, 0.002)
    ))
    .await;
    next_update(&mut rx, "it_on_demand").await;
    assert_eq!(name_at(render(TOKYO, 11).await), "Yoyogi");

    // Concurrent requests for an empty tile inside the bounds share one
    // render: nothing is stored for them to find, so each would query again.
    // Bounds now span Paris to Tokyo; the Caspian Sea has no parks.
    let empty = (50.0, 41.0);
    let rendered = || {
        crate::metrics::metrics()
            .tiles_rendered
            .with(&["it_on_demand", "empty"])
            .get()
    };
    let before = rendered();
    let results = futures_util::future::join_all((0..20).map(|_| render(empty, 12))).await;
    assert!(results.iter().all(Option::is_none));
    assert_eq!(rendered() - before, 1, "one render for 20 requests");

    listener.abort();
}

/// A change to a watched file regenerates the source and swaps the result
/// into the open store, as `serve` holds it, and announces it as a
/// generation. The data changes without a trigger, as behind OGR_FDW.
#[tokio::test]
async fn watched_file_change_regenerates_the_source() {
    let Some(db) = TestDb::new(
        "it_watch_files",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_watch_files"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"
watch_files = ["{dir}/data"]

[[sources.layers]]
name = "it_wf_parks"
schema = "it_watch_files"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };
    let data = db.dir.join("data");
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("parks.shp"), b"v1").unwrap();

    let mut config = db.config.clone();
    config.updates.file_poll_secs = Some(1);
    let config = Arc::new(config);
    let baseline = crate::filewatch::Baseline::capture(&config);
    db.generate().await;
    let store = Arc::new(Mutex::new(db.store(0)));
    let mut stores = HashMap::new();
    stores.insert("it_watch_files".to_string(), store.clone());
    let bus = create_event_bus();
    let mut rx = bus.subscribe();
    let registry = crate::registry::tests::registry_for(&config, stores);
    let watcher = crate::filewatch::spawn(
        config,
        registry,
        UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        },
        baseline,
    )
    .unwrap()
    .expect("a source watches files");

    let name_in_paris = |store: &MbtilesStore| {
        layers_at(store, PARIS.0, PARIS.1, 12)
            .get("it_wf_parks")
            .map(|f| f[0]["name"].clone())
    };
    assert_eq!(
        name_in_paris(&*store.lock().await).as_deref(),
        Some("Luxembourg")
    );

    // The data moves to Tokyo with no notification; then the file changes.
    db.exec(&format!(
        "UPDATE parks SET name = 'Yoyogi', geom = {} WHERE id = 1",
        square(TOKYO.0, TOKYO.1, 0.002)
    ))
    .await;
    std::fs::write(data.join("parks.dbf"), b"v2").unwrap();

    loop {
        let event = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("no regeneration within 30s")
            .unwrap()
            .event;
        if matches!(event, TileEvent::GenerateComplete { ref source, .. } if source == "it_watch_files")
        {
            break;
        }
    }
    {
        let store = store.lock().await;
        assert_eq!(name_in_paris(&store), None, "old tiles must be gone");
        assert_eq!(
            layers_at(&store, TOKYO.0, TOKYO.1, 12)["it_wf_parks"][0]["name"],
            "Yoyogi"
        );
    }
    // The scratch file is cleaned up
    assert!(!db.dir.join("out.mbtiles.regen").exists());
    watcher.abort();
}

/// A config with no sources of its own: they come from the admin API (the
/// harness sets `[admin]` up again in a directory of its own).
const ADMIN_ONLY: &str = "[admin]\nbind = \"127.0.0.1:0\"\ncache_dir = \"{dir}/admin\"\n";

/// The admin API and tile server of `serve`, over the test database, with the
/// production listener following its sources.
struct Dynamic {
    h: crate::admin::tests::Harness,
    rx: EventRx,
    bus: crate::events::EventSender,
    listener: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Dynamic {
    fn start(db: &TestDb) -> Self {
        Self::with_harness(crate::admin::tests::Harness::new(db.config.clone()))
    }

    /// `start`, with `[admin] files_dir` set to `files` (created here), the
    /// cache directory beside it.
    fn with_files_dir(db: &TestDb, files: &std::path::Path) -> Self {
        std::fs::create_dir_all(files).unwrap();
        Self::with_harness(crate::admin::tests::Harness::with_files_dir(
            db.config.clone(),
            db.dir.join("admin"),
            false,
            Some(files),
        ))
    }

    fn with_harness(h: crate::admin::tests::Harness) -> Self {
        let mut d = Self::unheard(h);
        d.listen();
        d
    }

    /// The admin API and tile server, with nothing listening until
    /// [`Dynamic::listen`].
    fn unheard(h: crate::admin::tests::Harness) -> Self {
        let bus = create_event_bus();
        let rx = bus.subscribe();
        let listener = tokio::spawn(async { Ok(()) });
        Self {
            h,
            rx,
            bus,
            listener,
        }
    }

    /// Start the listener.
    fn listen(&mut self) {
        self.listen_timed(crate::updater::ListenTiming::default());
    }

    fn listen_timed(&mut self, timing: crate::updater::ListenTiming) {
        self.listener.abort();
        self.listener = tokio::spawn(crate::updater::start_listener_timed(
            self.h.config.clone(),
            self.h.registry.clone(),
            UpdateOutputs {
                event_tx: Some(self.bus.clone()),
                cache: Some(self.h.cache.clone()),
                ..Default::default()
            },
            timing,
        ));
    }

    /// Wait until the listener LISTENs on exactly `channels`.
    async fn listening(&self, channels: &[&str]) {
        let want: BTreeSet<String> = channels.iter().map(|c| c.to_string()).collect();
        for _ in 0..500 {
            if self.h.registry.listener.channels() == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "listening on {:?}, not {want:?}",
            self.h.registry.listener.channels()
        );
    }

    /// The decoded tile of source `id` at `(lon, lat)`, `None` when empty.
    async fn tile(
        &self,
        id: &str,
        (lon, lat): (f64, f64),
        z: u8,
    ) -> Option<BTreeMap<String, Vec<Props>>> {
        let t = tile_at(lon, lat, z);
        let (status, body) = self
            .h
            .fetch(&format!("/{id}/{}/{}/{}.pbf", t.z, t.x, t.y))
            .await;
        match status {
            axum::http::StatusCode::OK => Some(decode(&body)),
            axum::http::StatusCode::NO_CONTENT => None,
            other => panic!("tile of {id}: {other} {}", String::from_utf8_lossy(&body)),
        }
    }

    async fn name_at(&self, id: &str, layer: &str, at: (f64, f64)) -> String {
        let tile = self.tile(id, at, 12).await.expect("a tile");
        tile[layer][0]["name"].clone()
    }
}

impl Drop for Dynamic {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

fn on_demand_source(
    schema: &str,
    layers: &[(&str, &str)],
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut definition = serde_json::json!({
        "generation_backend": "on_demand",
        "min_zoom": 10,
        "max_zoom": 12,
        "layers": layers
            .iter()
            .map(|(name, table)| serde_json::json!({ "name": name, "schema": schema, "table": table }))
            .collect::<Vec<_>>(),
    });
    if let serde_json::Value::Object(extra) = extra {
        definition.as_object_mut().unwrap().extend(extra);
    }
    definition
}

/// A source added at runtime serves tiles; replaced with another layer, it
/// serves that layer too (nothing cached from before); updated rows reach it
/// through the listener; a bad PUT leaves it serving; removed, it is a 404
/// and its render cache is gone.
#[tokio::test]
async fn admin_sources_are_added_replaced_updated_and_removed() {
    let Some(db) = TestDb::new(
        "it_dyn",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_dyn_parks', '', 'it_dyn');
             CREATE TABLE lakes (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO lakes VALUES (1, 'Grand Bassin', {lake});",
            park = square(PARIS.0, PARIS.1, 0.002),
            lake = square(PARIS.0, PARIS.1, 0.001),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let mut d = Dynamic::start(&db);
    let parks = [("it_dyn_parks", "parks")];
    let both = [("it_dyn_parks", "parks"), ("it_dyn_lakes", "lakes")];
    let channel = serde_json::json!({ "channel": "it_dyn" });

    let (status, body) =
        d.h.put(
            "it-dyn",
            on_demand_source("it_dyn", &parks, channel.clone()),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    assert_eq!(
        d.name_at("it-dyn", "it_dyn_parks", PARIS).await,
        "Luxembourg"
    );
    assert_eq!(d.tile("it-dyn", TOKYO, 12).await, None, "outside the data");
    let first_file =
        std::path::PathBuf::from(&d.h.registry.get("it-dyn").unwrap().config.mbtiles_path);
    assert!(first_file.starts_with(d.h.dir.join("on_demand")));

    // Replaced with a second layer: the tile cached and stored above is not served again
    let (status, body) =
        d.h.put("it-dyn", on_demand_source("it_dyn", &both, channel.clone()))
            .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["cache_cleared"], true);
    let tile = d.tile("it-dyn", PARIS, 12).await.unwrap();
    assert_eq!(tile["it_dyn_lakes"][0]["name"], "Grand Bassin");
    assert_eq!(tile["it_dyn_parks"][0]["name"], "Luxembourg");
    assert!(!first_file.exists(), "the old render cache is removed");

    // The listener heard about the source and routes its channel to it
    d.listening(&["it_dyn"]).await;
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    // Past the first LISTEN's own event (no areas)
    while next_update(&mut d.rx, "it-dyn").await.is_empty() {}
    assert_eq!(d.name_at("it-dyn", "it_dyn_parks", PARIS).await, "Jardin");

    // A definition the database rejects changes nothing
    let missing = on_demand_source(
        "it_dyn",
        &[("it_dyn_parks", "no_such_table")],
        channel.clone(),
    );
    let (status, body) = d.h.put("it-dyn", missing).await;
    assert_eq!(
        status,
        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        "{body}"
    );
    assert_eq!(body["error"]["code"], "database_error");
    let tile = d.tile("it-dyn", PARIS, 12).await.unwrap();
    assert!(
        tile.contains_key("it_dyn_lakes"),
        "still the replaced source"
    );

    let file = std::path::PathBuf::from(&d.h.registry.get("it-dyn").unwrap().config.mbtiles_path);
    assert!(file.exists());
    assert_eq!(
        d.h.delete("it-dyn").await,
        axum::http::StatusCode::NO_CONTENT
    );
    let t = tile_at(PARIS.0, PARIS.1, 12);
    let uri = format!("/it-dyn/{}/{}/{}.pbf", t.z, t.x, t.y);
    assert_eq!(d.h.fetch(&uri).await.0, axum::http::StatusCode::NOT_FOUND);
    assert_eq!(
        d.h.fetch("/it-dyn.json").await.0,
        axum::http::StatusCode::NOT_FOUND
    );
    assert!(!file.exists(), "the render cache goes with the source");
    // And nobody listens on its channel any more
    d.listening(&[]).await;
}

/// Two tenants, each on a database role of its own that can read only its
/// table, and each announcing changes on a channel of its own with the same
/// layer name: each source reads through its own pool and hears only its own
/// channel.
#[tokio::test]
async fn admin_sources_on_their_own_roles_and_channels() {
    let roles = "DROP ROLE IF EXISTS it_dyn_role_a; DROP ROLE IF EXISTS it_dyn_role_b;";
    let Some(db) = TestDb::new(
        "it_dyn2",
        &format!(
            "{roles}
             CREATE ROLE it_dyn_role_a LOGIN PASSWORD 'it_dyn_role_a-pw';
             CREATE ROLE it_dyn_role_b LOGIN PASSWORD 'it_dyn_role_b-pw';
             GRANT USAGE ON SCHEMA it_dyn2 TO it_dyn_role_a, it_dyn_role_b;
             CREATE TABLE a_parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO a_parks VALUES (1, 'A park', {sq});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON a_parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('parks', '', 'it_dyn_a');
             CREATE TABLE b_parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO b_parks VALUES (1, 'B park', {sq});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON b_parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('parks', '', 'it_dyn_b');
             GRANT SELECT ON a_parks TO it_dyn_role_a;
             GRANT SELECT ON b_parks TO it_dyn_role_b;",
            sq = square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let mut d = Dynamic::start(&db);
    let tenant = |role: &str, table: &str, channel: &str| {
        on_demand_source(
            "it_dyn2",
            &[("parks", table)],
            serde_json::json!({
                "channel": channel,
                "database": { "user": role, "password": format!("{role}-pw") },
            }),
        )
    };
    for (id, role, table, channel) in [
        ("tenant-a", "it_dyn_role_a", "a_parks", "it_dyn_a"),
        ("tenant-b", "it_dyn_role_b", "b_parks", "it_dyn_b"),
    ] {
        let (status, body) = d.h.put(id, tenant(role, table, channel)).await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{id}: {body}");
    }
    // A role can't read another tenant's table
    let (status, body) =
        d.h.put("tenant-x", tenant("it_dyn_role_a", "b_parks", "it_dyn_a"))
            .await;
    assert_eq!(
        status,
        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        "{body}"
    );
    assert_eq!(body["error"]["code"], "database_error");
    assert!(d.h.registry.get("tenant-x").is_none());

    assert_eq!(d.name_at("tenant-a", "parks", PARIS).await, "A park");
    assert_eq!(d.name_at("tenant-b", "parks", PARIS).await, "B park");
    let (_, health) = d.h.get("/admin/health").await;
    let mut pools: Vec<String> = health["pools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            p["database"]
                .as_str()
                .unwrap()
                .split('@')
                .next()
                .unwrap()
                .to_string()
        })
        .collect();
    pools.sort();
    // tenant-x's pool went with the refused PUT
    assert_eq!(pools, ["it_dyn_role_a", "it_dyn_role_b"]);

    d.listening(&["it_dyn_a", "it_dyn_b"]).await;
    db.exec("UPDATE a_parks SET name = 'A park, renamed' WHERE id = 1")
        .await;
    next_update(&mut d.rx, "tenant-a").await;
    assert_eq!(
        d.name_at("tenant-a", "parks", PARIS).await,
        "A park, renamed"
    );
    assert_eq!(d.name_at("tenant-b", "parks", PARIS).await, "B park");
    // tenant-b heard nothing
    let heard = tokio::time::timeout(
        Duration::from_millis(1500),
        next_update(&mut d.rx, "tenant-b"),
    )
    .await;
    assert!(heard.is_err(), "tenant-b updated by tenant-a's channel");

    db.exec("UPDATE b_parks SET name = 'B park, renamed' WHERE id = 1")
        .await;
    next_update(&mut d.rx, "tenant-b").await;
    assert_eq!(
        d.name_at("tenant-b", "parks", PARIS).await,
        "B park, renamed"
    );

    assert_eq!(
        d.h.delete("tenant-b").await,
        axum::http::StatusCode::NO_CONTENT
    );
    d.listening(&["it_dyn_a"]).await;

    drop(d);
    db.exec(&format!("DROP SCHEMA it_dyn2 CASCADE; {roles}"))
        .await;
}

/// Every z0–`max_z` tile of `store` that holds `layer`, with its names.
fn stored_names(
    store: &MbtilesStore,
    layer: &str,
    max_z: u8,
) -> BTreeMap<(u8, u32, u32), BTreeSet<String>> {
    let mut out = BTreeMap::new();
    for z in 0..=max_z {
        for x in 0..1u32 << z {
            for y in 0..1u32 << z {
                if let Some(data) = store.get_tile(z, x, y).unwrap() {
                    let names = decode(&data)
                        .remove(layer)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|p| p["name"].clone())
                        .collect();
                    out.insert((z, x, y), names);
                }
            }
        }
    }
    out
}

/// The tiles each `(name, [w, s, e, n])` box should be drawn in at z0–`max_z`,
/// with the box cut at the Web Mercator square, as a renderer draws it.
fn expected_names(
    boxes: &[(&str, [f64; 4])],
    max_z: u8,
) -> BTreeMap<(u8, u32, u32), BTreeSet<String>> {
    let lim = crate::tiles::MAX_MERCATOR_LAT - 1e-3;
    let mut out: BTreeMap<_, BTreeSet<String>> = BTreeMap::new();
    for (name, [w, s, e, n]) in boxes {
        let cut = Bounds {
            min_lon: *w,
            min_lat: s.max(-lim),
            max_lon: *e,
            max_lat: n.min(lim),
        };
        for t in tiles_for_bounds(&cut, 0, max_z) {
            out.entry((t.z, t.x, t.y))
                .or_default()
                .insert(name.to_string());
        }
    }
    out
}

/// Polygons reaching the poles, past Web Mercator's ±85.0511°, are tiled like
/// the same polygons cut at it, by native generation, on-demand rendering and
/// incremental updates: no tile that holds data is left out.
#[tokio::test]
async fn polygons_reaching_the_poles_tile_like_polygons_cut_at_mercator() {
    // Edges kept off tile borders at z0-3, so every tile either clearly
    // holds a polygon or clearly doesn't.
    let south = ("south", [-62.0, -90.0, -38.0, -70.0]);
    let north = ("north", [38.0, 70.0, 62.0, 90.0]);
    let envelope = |[w, s, e, n]: [f64; 4]| format!("ST_MakeEnvelope({w}, {s}, {e}, {n}, 4326)");
    let Some(db) = TestDb::new(
        "it_polar",
        &format!(
            "CREATE TABLE regions (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO regions VALUES (1, 'south', {}), (2, 'north', {});
             CREATE TABLE cut AS SELECT id, name,
                ST_Intersection(geom, ST_MakeEnvelope(-180, -85.0511, 180, 85.0511, 4326))
                    ::geometry(Polygon, 4326) AS geom
                FROM regions;
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON regions
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_polar_regions');",
            envelope(south.1),
            envelope(north.1),
        ),
        r#"
[[sources]]
name = "it_polar"
mbtiles_path = "{dir}/native.mbtiles"
min_zoom = 0
max_zoom = 3
generation_backend = "native"

[[sources.layers]]
name = "it_polar_regions"
schema = "it_polar"
table = "regions"
properties = ["name"]

[[sources]]
name = "it_polar_on_demand"
mbtiles_path = "{dir}/on_demand.mbtiles"
min_zoom = 0
max_zoom = 3
generation_backend = "on_demand"

[[sources.layers]]
name = "it_polar_regions"
schema = "it_polar"
table = "regions"
properties = ["name"]

[[sources]]
name = "it_polar_cut"
mbtiles_path = "{dir}/cut.mbtiles"
min_zoom = 0
max_zoom = 3
generation_backend = "native"

[[sources.layers]]
name = "it_polar_regions"
schema = "it_polar"
table = "cut"
properties = ["name"]
"#,
    )
    .await
    else {
        return;
    };
    db.generate().await;
    const LAYER: &str = "it_polar_regions";

    // Native: the same tiles as the cut polygons, and as many as they cover
    let want = expected_names(&[south, north], 3);
    let native = stored_names(&db.store(0), LAYER, 3);
    assert_eq!(
        native,
        stored_names(&db.store(2), LAYER, 3),
        "native vs cut"
    );
    assert_eq!(native, want, "native");
    let per_zoom: Vec<usize> = (0..=3)
        .map(|z| native.keys().filter(|k| k.0 == z).count())
        .collect();
    assert_eq!(per_zoom, [1, 2, 2, 8]);

    // On demand: every tile of z0-3 rendered, through the renderer `serve` uses
    let stores: HashMap<String, Arc<Mutex<MbtilesStore>>> = (0..2)
        .map(|i| {
            (
                db.config.sources[i].name.clone(),
                Arc::new(Mutex::new(db.store(i))),
            )
        })
        .collect();
    let registry = crate::registry::tests::registry_for(&db.config, stores.clone());
    let live = registry.get("it_polar_on_demand").unwrap();
    let renderer = crate::ondemand::Renderer::new(4);
    let render_all = || async {
        let mut out: BTreeMap<_, BTreeSet<String>> = BTreeMap::new();
        for z in 0..=3u8 {
            for x in 0..1u32 << z {
                for y in 0..1u32 << z {
                    let tile = TileCoord { z, x, y };
                    if let Some(data) = renderer.get_or_render(&live, tile).await.unwrap() {
                        let names = decode(&data)
                            .remove(LAYER)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|p| p["name"].clone())
                            .collect();
                        out.insert((z, x, y), names);
                    }
                }
            }
        }
        out
    };
    assert_eq!(render_all().await, want, "on demand");
    // And render_tile itself, which incremental updates use
    let reader = db.reader().await;
    for &(z, x, y) in want.keys() {
        let tile = TileCoord { z, x, y };
        assert!(
            render_tile(&db.config.sources[0], &reader, &tile)
                .await
                .unwrap()
                .is_some(),
            "render_tile {tile:?}"
        );
    }

    // Incremental: more polygons reaching each pole, and a rename, are drawn
    // (native) or dropped for a fresh render (on demand) in every tile.
    let bus = create_event_bus();
    let mut rx = bus.subscribe();
    let listener = tokio::spawn(start_listener(
        Arc::new(db.config.clone()),
        crate::registry::tests::registry_for(&db.config, stores.clone()),
        UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        },
    ));
    first_update(
        &db,
        &mut rx,
        "UPDATE regions SET name = 'south' WHERE id = 1",
    )
    .await;
    let south2 = ("south2", [100.0, -90.0, 122.0, -75.0]);
    let north2 = ("north2", [-122.0, 75.0, -100.0, 90.0]);
    db.exec(&format!(
        "INSERT INTO regions VALUES (3, 'south2', {}), (4, 'north2', {});
         UPDATE regions SET name = 'south1' WHERE id = 1;",
        envelope(south2.1),
        envelope(north2.1),
    ))
    .await;
    // Both sources hear the batch, in either order (and maybe in parts)
    let renamed = ("south1", south.1);
    let want = expected_names(&[renamed, north, south2, north2], 3);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let native = stored_names(&*stores["it_polar"].lock().await, LAYER, 3);
        let on_demand = render_all().await;
        if native == want && on_demand == want {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "after the update:\nnative {native:?}\non demand {on_demand:?}\nwant {want:?}"
        );
        let _ = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await;
    }

    listener.abort();
}

// ---------------------------------------------------------------------------
// The memory backend
// ---------------------------------------------------------------------------

/// A tile's features by layer: `(id, properties)`, sorted (encoders may
/// order features and layers differently).
fn features(data: &[u8]) -> BTreeMap<String, Vec<(u64, Props)>> {
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(data)
        .read_to_end(&mut raw)
        .unwrap();
    let tile = Tile::decode(raw.as_slice()).expect("valid MVT");
    tile.layers
        .into_iter()
        .map(|layer| {
            let mut features: Vec<(u64, Props)> = layer
                .features
                .iter()
                .map(|f| {
                    let props = f
                        .tags
                        .chunks(2)
                        .map(|kv| {
                            (
                                layer.keys[kv[0] as usize].clone(),
                                value_string(&layer.values[kv[1] as usize]),
                            )
                        })
                        .collect();
                    (f.id.unwrap_or(0), props)
                })
                .collect();
            features.sort();
            (layer.name, features)
        })
        .collect()
}

/// Tiles by TMS coordinates, each decoded with [`features`].
type TileFeatures = BTreeMap<(u8, u32, u32), BTreeMap<String, Vec<(u64, Props)>>>;

/// Every stored tile, decoded with [`features`], by TMS coordinates.
fn all_features(store: &MbtilesStore) -> TileFeatures {
    store
        .all_tile_coords()
        .unwrap()
        .into_iter()
        .map(|(z, x, tms_y)| {
            let data = store.get_tile_raw_tms(z, x, tms_y).unwrap().unwrap();
            ((z, x, tms_y), features(&data))
        })
        .collect()
}

/// Wait for a build to finish, and return how it ended.
async fn finished(status: &crate::memory::status::BuildStatus) -> crate::memory::status::BuildView {
    for _ in 0..600 {
        let view = status.view();
        if view.state.finished() {
            return view;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the build did not finish: {:?}", status.view());
}

/// Points (some multi-points), lines (some multi), polygons with holes and
/// multi-polygons, big and tiny, with properties of every type, label
/// points from the geometry and from a column, boundaries, a filter, a
/// layer starting deeper, property rules and point thinning.
const MIXED_DATA: &str = "
CREATE TABLE pois (id int PRIMARY KEY, name text, kind text, rank int, score float8,
    open bool, tags jsonb, geom geometry(Geometry, 4326));
INSERT INTO pois SELECT i, 'poi ' || i, CASE WHEN i % 3 = 0 THEN 'cafe' ELSE 'shop' END,
    i % 7, i * 0.25, i % 2 = 0,
    CASE WHEN i % 5 = 0 THEN NULL ELSE jsonb_build_object('a', i, 'b', ARRAY[i, 2]) END,
    CASE WHEN i % 10 = 0
        THEN ST_Collect(ST_Point(2.2 + (i % 37) * 0.0071, 48.8 + (i % 23) * 0.0043, 4326),
                        ST_Point(2.2 + (i % 37) * 0.0071 + 0.03, 48.8 + (i % 23) * 0.0043, 4326))
        ELSE ST_Point(2.2 + (i % 37) * 0.0071 + (i / 37) * 0.00013,
                      48.8 + (i % 23) * 0.0043 + (i / 23) * 0.00011, 4326) END
FROM generate_series(1, 1500) i;

CREATE TABLE roads (id int PRIMARY KEY, name text, geom geometry(Geometry, 4326));
INSERT INTO roads SELECT i, 'road ' || i,
    CASE WHEN i % 4 = 0
        THEN ST_Collect(
            ST_MakeLine(ST_Point(2.21 + i * 0.003, 48.81, 4326), ST_Point(2.24 + i * 0.003, 48.86 + (i % 3) * 0.01, 4326)),
            ST_MakeLine(ST_Point(2.25 + i * 0.003, 48.80, 4326), ST_Point(2.26 + i * 0.003, 48.79, 4326)))
        ELSE ST_MakeLine(ARRAY[ST_Point(2.2 + i * 0.002, 48.80 + (i % 5) * 0.004, 4326),
                               ST_Point(2.23 + i * 0.002, 48.84, 4326),
                               ST_Point(2.25 + i * 0.002, 48.83 - (i % 4) * 0.01, 4326),
                               ST_Point(2.31 + i * 0.002, 48.90, 4326)]) END
FROM generate_series(1, 60) i;

CREATE TABLE parks (id int PRIMARY KEY, name text, area float8, geom geometry(Geometry, 4326));
INSERT INTO parks SELECT i, 'park ' || i, i * 1.5,
    CASE
        WHEN i % 6 = 0 THEN ST_Collect(
            ST_MakeEnvelope(2.2 + (i % 11) * 0.02, 48.8 + (i % 7) * 0.015, 2.21 + (i % 11) * 0.02, 48.808 + (i % 7) * 0.015, 4326),
            ST_MakeEnvelope(2.24 + (i % 11) * 0.02, 48.82 + (i % 7) * 0.015, 2.243 + (i % 11) * 0.02, 48.823 + (i % 7) * 0.015, 4326))
        WHEN i % 6 = 1 THEN ST_Difference(
            ST_MakeEnvelope(2.2 + (i % 11) * 0.02, 48.8 + (i % 7) * 0.015, 2.23 + (i % 11) * 0.02, 48.82 + (i % 7) * 0.015, 4326),
            ST_MakeEnvelope(2.205 + (i % 11) * 0.02, 48.805 + (i % 7) * 0.015, 2.22 + (i % 11) * 0.02, 48.81 + (i % 7) * 0.015, 4326))
        WHEN i % 6 = 2 THEN ST_MakeEnvelope(2.2 + i * 0.001, 48.85, 2.20005 + i * 0.001, 48.85005, 4326)
        ELSE ST_Buffer(ST_Point(2.2 + (i % 13) * 0.017, 48.8 + (i % 9) * 0.011, 4326), 0.004, 8) END
FROM generate_series(1, 90) i;
-- One park larger than many tiles, with a hole a tile fits in
INSERT INTO parks VALUES (1000, 'forest', 1e6, ST_Difference(
    ST_MakeEnvelope(2.0, 48.6, 2.6, 49.0, 4326), ST_MakeEnvelope(2.1, 48.65, 2.3, 48.75, 4326)));

CREATE TABLE places (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326), label geometry(Point, 4326));
INSERT INTO places SELECT i, 'place ' || i,
    ST_MakeEnvelope(2.3 + i * 0.01, 48.85, 2.305 + i * 0.01, 48.855, 4326),
    -- Some labels far from their polygon
    CASE WHEN i % 3 = 0 THEN ST_Point(2.5 + i * 0.01, 48.95, 4326) ELSE ST_Point(2.302 + i * 0.01, 48.852, 4326) END
FROM generate_series(1, 20) i;
";

/// The layers of [`MIXED_DATA`], for a source with `backend`.
fn mixed_source(name: &str, schema: &str, backend: &str, extra: &str) -> String {
    format!(
        r#"
[[sources]]
name = "{name}"
mbtiles_path = "{{dir}}/{name}.mbtiles"
min_zoom = 8
max_zoom = 13
generation_backend = "{backend}"
{extra}

[[sources.layers]]
name = "{name}_pois"
schema = "{schema}"
table = "pois"
[[sources.layers.property_rules]]
below_zoom = 12
exclude = ["tags", "score"]

[[sources.layers]]
name = "{name}_roads"
schema = "{schema}"
table = "roads"
min_zoom = 10
simplify_tolerance = 0.00001

[[sources.layers]]
name = "{name}_parks"
schema = "{schema}"
table = "parks"
properties = ["name", "area"]
filter = "id % 13 <> 0"
generate_label_points = true
generate_boundary_lines = true

[[sources.layers]]
name = "{name}_places"
schema = "{schema}"
table = "places"
max_zoom = 12
generate_label_points = true
label_point_column = "label"
"#
    )
}

/// `tiles` with its layers' names' `from` prefix replaced by `it_meq`.
fn renamed(tiles: TileFeatures, from: &str) -> TileFeatures {
    tiles
        .into_iter()
        .map(|(t, layers)| {
            let layers = layers
                .into_iter()
                .map(|(name, f)| (name.replacen(from, "it_meq", 1), f))
                .collect::<BTreeMap<_, _>>();
            (t, layers)
        })
        .collect()
}

/// `other` has the tiles `native` has, each with the same features and
/// properties (no feature missing or twice), but for boundaries, which the
/// memory encoder draws only where they are.
fn assert_same_features(native: &TileFeatures, other: &TileFeatures, what: &str) {
    let only_native: Vec<_> = native.keys().filter(|t| !other.contains_key(t)).collect();
    let only_other: Vec<_> = other.keys().filter(|t| !native.contains_key(t)).collect();
    assert!(
        only_native.is_empty() && only_other.is_empty(),
        "tiles only native drew: {only_native:?}; only {what}: {only_other:?}"
    );
    for (tile, layers) in native {
        let theirs = &other[tile];
        for (name, feats) in layers {
            // A polygon's boundary is drawn only where it is: a tile inside
            // the polygon gets none (natively it gets the whole ring).
            if name.ends_with("_boundary") {
                let mine = theirs.get(name).map(Vec::as_slice).unwrap_or_default();
                assert!(
                    mine.iter().all(|f| feats.contains(f)),
                    "{tile:?} {name}: {what} drew a boundary native didn't"
                );
                continue;
            }
            let mine = theirs
                .get(name)
                .unwrap_or_else(|| panic!("{tile:?}: no {name} in {what}"));
            if feats != mine {
                let a: BTreeSet<_> = feats.iter().map(|f| f.0).collect();
                let b: BTreeSet<_> = mine.iter().map(|f| f.0).collect();
                panic!(
                    "{tile:?} {name}: only native {:?}, only {what} {:?} ({} vs {} features)",
                    a.difference(&b).collect::<Vec<_>>(),
                    b.difference(&a).collect::<Vec<_>>(),
                    feats.len(),
                    mine.len()
                );
            }
        }
        let without_boundaries = |l: &BTreeMap<String, Vec<(u64, Props)>>| {
            l.keys().filter(|n| !n.ends_with("_boundary")).count()
        };
        assert_eq!(
            without_boundaries(layers),
            without_boundaries(theirs),
            "{tile:?}: layers in {what}"
        );
    }
}

/// The memory backend draws the same tiles as the native one, with the same
/// features and properties in each: only geometry differs (clipped to the
/// buffer). Its MBTiles exports to PMTiles like any other.
#[tokio::test]
async fn memory_matches_native_tile_for_tile() {
    // And a collection of two small polygons far apart, which isn't drawn
    // but has a label point: it is in the tiles its polygons touch, not all
    // those its box does. The first polygon ends just west of the z13 tile
    // edge at x 4147 (lon 2.2412109375), its label within the clip buffer
    // of tiles beside it, which only the box covers.
    let groups = |n: &str| {
        format!(
            r#"
[[sources.layers]]
name = "{n}_groups"
schema = "it_mem_eq"
table = "groups"
generate_label_points = true
"#
        )
    };
    let sources = format!(
        "{}{}\n{}{}",
        mixed_source("it_meq_native", "it_mem_eq", "native", ""),
        groups("it_meq_native"),
        mixed_source("it_meq_memory", "it_mem_eq", "memory", ""),
        groups("it_meq_memory")
    );
    let sql = format!(
        "{MIXED_DATA}
        CREATE TABLE groups (id int PRIMARY KEY, geom geometry(Geometry, 4326));
        -- ST_Collect of polygons alone makes a multi-polygon.
        INSERT INTO groups VALUES (1, ST_ForceCollection(ST_Collect(
            ST_MakeEnvelope(2.2412109375 - 0.0008, 48.811, 2.2412109375 - 0.0001, 48.8115, 4326),
            ST_MakeEnvelope(2.45, 48.89, 2.4501, 48.8901, 4326))));"
    );
    let Some(db) = TestDb::new("it_mem_eq", &sql, &sources).await else {
        return;
    };
    db.generate().await;
    let native = renamed(all_features(&db.store(0)), "it_meq_native");
    let memory = renamed(all_features(&db.store(1)), "it_meq_memory");
    assert!(native.len() > 50, "{} tiles", native.len());
    assert_same_features(&native, &memory, "memory");
    let labelled = tiles_with(&native, "it_meq_groups_labels", 1);
    // At z13, the base zoom, the tiles of its two polygons. Below it the
    // label is thinned out but for the tile it lies in, whose first label
    // point it is.
    let tms = |t: TileCoord| (t.z, t.x, (1 << t.z) - 1 - t.y);
    let mut expected = BTreeSet::from([
        tms(tile_at(2.2412109375 - 0.0004, 48.8112, 13)),
        tms(tile_at(2.45005, 48.89005, 13)),
    ]);
    expected.extend((8..13).map(|z| tms(tile_at(2.2412109375 - 0.0004, 48.8112, z))));
    assert_eq!(labelled, expected);
    // Thinning, the late layer and property rules all showed up
    let at = |z: u8| -> usize {
        native
            .iter()
            .filter(|((tz, _, _), _)| *tz == z)
            .map(|(_, l)| l.get("it_meq_pois").map_or(0, Vec::len))
            .sum()
    };
    assert!(at(8) < at(13), "points thin out at low zooms");
    assert!(native
        .iter()
        .all(|((z, _, _), l)| *z >= 10 || !l.contains_key("it_meq_roads")));

    // Geometry stays within the tile and its buffer (labels are drawn where
    // they are, as natively).
    let store = db.store(1);
    for (z, x, y) in store.all_tile_coords().unwrap() {
        let data = store.get_tile_raw_tms(z, x, y).unwrap().unwrap();
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(data.as_slice())
            .read_to_end(&mut raw)
            .unwrap();
        for layer in Tile::decode(raw.as_slice()).unwrap().layers {
            if layer.name.ends_with("_labels") {
                continue;
            }
            for f in &layer.features {
                for part in crate::mvt::decode_geometry(&f.geometry) {
                    for (px, py) in part {
                        assert!(
                            (-81..=4177).contains(&px) && (-81..=4177).contains(&py),
                            "{} at z{z}/{x}/{y}: ({px}, {py})",
                            layer.name
                        );
                    }
                }
            }
        }
    }

    // A memory build feeds PMTiles export
    let pmtiles = db.dir.join("memory.pmtiles");
    let stats = crate::pmtiles::export_mbtiles(
        &db.config.sources[1].mbtiles_path,
        pmtiles.to_str().unwrap(),
    )
    .unwrap();
    assert_eq!(stats.min_zoom, 8);
    assert_eq!(stats.max_zoom, 13);
    let mut archive =
        crate::pmtiles::ArchiveReader::open(std::fs::File::open(&pmtiles).unwrap()).unwrap();
    let (z, x, tms_y) = store.all_tile_coords().unwrap()[0];
    let y = (1u32 << z) - 1 - tms_y;
    let tile = archive
        .get_tile(z, x, y)
        .unwrap()
        .expect("the tile is in the archive");
    let mut raw = Vec::new();
    if is_gzipped(&tile) {
        flate2::read::GzDecoder::new(tile.as_slice())
            .read_to_end(&mut raw)
            .unwrap();
    } else {
        raw = tile;
    }
    let mut stored = Vec::new();
    flate2::read::GzDecoder::new(store.get_tile(z, x, y).unwrap().unwrap().as_slice())
        .read_to_end(&mut stored)
        .unwrap();
    assert_eq!(raw, stored);
}

/// Remove `id` from `layer` in every tile, and layers and tiles left empty.
fn without(tiles: &TileFeatures, layer: &str, id: u64) -> TileFeatures {
    tiles
        .iter()
        .filter_map(|(t, layers)| {
            let layers: BTreeMap<_, _> = layers
                .iter()
                .filter_map(|(name, f)| {
                    let f: Vec<_> = f
                        .iter()
                        .filter(|(i, _)| name != layer || *i != id)
                        .cloned()
                        .collect();
                    (!f.is_empty()).then(|| (name.clone(), f))
                })
                .collect();
            (!layers.is_empty()).then_some((*t, layers))
        })
        .collect()
}

/// Tiles by TMS coordinates.
type TileSet = BTreeSet<(u8, u32, u32)>;

/// The tiles (TMS) holding `id` in `layer`.
fn tiles_with(tiles: &TileFeatures, layer: &str, id: u64) -> TileSet {
    tiles
        .iter()
        .filter(|(_, l)| {
            l.get(layer)
                .is_some_and(|f| f.iter().any(|(i, _)| *i == id))
        })
        .map(|(t, _)| *t)
        .collect()
}

/// The tiles (TMS) of zooms `zooms` a straight segment from `a` to `b`
/// (longitude, latitude) crosses, drawn straight in Web Mercator or, with
/// `degrees`, straight in degrees (as PostGIS tests it), with the tiles it
/// comes within `eps` of an edge of in `doubtful`.
fn crossed(
    a: (f64, f64),
    b: (f64, f64),
    zooms: std::ops::RangeInclusive<u8>,
    degrees: bool,
) -> (TileSet, TileSet) {
    let (mut sure, mut doubtful) = (BTreeSet::new(), BTreeSet::new());
    // Sampled finely: a tile is crossed when a sample is inside it.
    let steps = 400_000;
    for z in zooms {
        let n = (1u64 << z) as f64;
        let eps = 1e-6;
        for i in 0..=steps {
            let t = i as f64 / steps as f64;
            let (wx, wy) = if degrees {
                crate::tiles::lonlat_to_world(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
            } else {
                let (ax, ay) = crate::tiles::lonlat_to_world(a.0, a.1);
                let (bx, by) = crate::tiles::lonlat_to_world(b.0, b.1);
                (ax + (bx - ax) * t, ay + (by - ay) * t)
            };
            let (fx, fy) = (wx * n, wy * n);
            let (x, y) = (fx.floor() as u32, fy.floor() as u32);
            let tms = (n as u32) - 1 - y;
            let near = |f: f64| f - f.floor() < eps || f.ceil() - f < eps;
            if near(fx) || near(fy) {
                doubtful.insert((z, x, tms));
            } else {
                sure.insert((z, x, tms));
            }
        }
    }
    let doubtful = doubtful.difference(&sure).cloned().collect();
    (sure, doubtful)
}

/// `generation_backend = "auto"` draws the native backend's tiles whichever
/// way it builds: in memory, by chunks (features crossing chunks drawn once
/// in every tile, on chunk edges too), tile by tile, and when loads outgrow
/// their estimates mid-build (freed, re-planned, nothing redone). And all
/// ways draw the same tiles as each other, a long, sparse segment too: in
/// every tile it crosses as drawn (in Web Mercator), where its line in
/// degrees passes far from some of the chunks it crosses.
#[tokio::test]
async fn auto_matches_native_in_memory_by_chunks_and_tile_by_tile() {
    use crate::memory::plan::{test::set, test::Override, Estimate};
    use crate::memory::status::{BuildStatus, Mode, Phase};
    let names = [
        "it_au_native",
        "it_au_memory",
        "it_au_chunks",
        "it_au_tiles",
        "it_au_switch",
    ];
    let sources = names
        .iter()
        .map(|n| {
            let backend = if *n == "it_au_native" {
                "native"
            } else {
                "auto"
            };
            let long = format!(
                r#"
[[sources.layers]]
name = "{n}_long"
schema = "it_auto"
table = "long_lines"
"#
            );
            mixed_source(n, "it_auto", backend, "") + &long
        })
        .collect::<Vec<_>>()
        .join("\n");
    // More points, over every chunk, so the data outweighs a store's fixed
    // overhead and chunks hold less than all of it. And one long segment
    // through them: drawn straight in Mercator, it passes about 0.09° north
    // of its line in degrees there, more than a chunk's clip buffer.
    let (a, b) = ((-1.0, 45.5), (5.0, 51.5));
    let sql = format!(
        "{MIXED_DATA}
        INSERT INTO pois SELECT i, 'more ' || i, 'shop', i % 7, i * 0.5, i % 3 = 0, NULL,
            ST_Point(2.0 + (i % 397) * 0.0015, 48.6 + ((i / 397) % 101) * 0.004, 4326)
        FROM generate_series(2000, 41999) i;
        CREATE TABLE long_lines (id int PRIMARY KEY, geom geometry(LineString, 4326));
        INSERT INTO long_lines VALUES (1, ST_MakeLine(ST_Point({}, {}, 4326), ST_Point({}, {}, 4326)));
        -- A place without a polygon, labelled outside all the other data:
        -- its label point is drawn, so the extent has it on every path.
        INSERT INTO places VALUES (100, 'label only', NULL, ST_Point(5.6, 52.1, 4326));
        -- Tile by tile, each tile is a query.
        CREATE INDEX ON pois USING gist (geom); CREATE INDEX ON roads USING gist (geom);
        CREATE INDEX ON parks USING gist (geom); CREATE INDEX ON places USING gist (geom);
        ANALYZE pois; ANALYZE roads; ANALYZE parks; ANALYZE places; ANALYZE long_lines;",
        a.0, a.1, b.0, b.1
    );
    let Some(db) = TestDb::new("it_auto", &sql, &sources).await else {
        return;
    };
    let reader = db.reader().await;
    let estimate = Estimate::of(&db.config.sources[1], &reader)
        .await
        .expect("an estimate");
    let (o, d) = (estimate.overhead, estimate.data);
    assert!(d > 3 * o, "{estimate:?}");
    // Room for half the data: chunks it is.
    set(
        "it_au_chunks",
        Override {
            limit_bytes: Some((o + d / 2) * 4 / 3),
            ..Override::default()
        },
    );
    // Nothing fits: tile by tile.
    set(
        "it_au_tiles",
        Override {
            limit_bytes: Some(1),
            ..Override::default()
        },
    );
    // Estimates far too low: the full load and the first chunks outgrow
    // the budget, and the build re-plans as it goes.
    set(
        "it_au_switch",
        Override {
            limit_bytes: Some(o + d * 3 / 5),
            estimate_scale: Some(0.01),
            chunk_scale: Some(0.05),
            ..Override::default()
        },
    );
    let mut views = Vec::new();
    for source in &db.config.sources {
        if source.name == "it_au_native" {
            generate_source(source, &reader, None, None).await.unwrap();
            views.push(None);
            continue;
        }
        let status = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
        crate::memory::build::generate_auto_into(
            source,
            &reader,
            status.clone(),
            crate::memory::Start::default(),
        )
        .await
        .unwrap_or_else(|e| panic!("{}: {e:#}", source.name));
        views.push(Some(status.view()));
    }
    let native_all = renamed(all_features(&db.store(0)), "it_au_native");
    let native = without(&native_all, "it_meq_long", 1);
    assert!(native.len() > 50, "{} tiles", native.len());
    // Alone in its tiles, it is their first label point: never thinned.
    assert_eq!(
        tiles_with(&native, "it_meq_places_labels", 100)
            .into_iter()
            .map(|t| t.0)
            .collect::<Vec<_>>(),
        [8, 9, 10, 11, 12],
        "the label-only place"
    );
    let memory_all = renamed(all_features(&db.store(1)), "it_au_memory");
    // The segment: in the tiles it crosses as drawn, which aren't all those
    // its line in degrees crosses (the native backend's, which PostGIS tests).
    let (drawn, doubtful) = crossed(a, b, 8..=13, false);
    let (in_degrees, _) = crossed(a, b, 8..=13, true);
    assert_eq!(
        tiles_with(&native_all, "it_meq_long", 1)
            .symmetric_difference(&in_degrees)
            .count(),
        0
    );
    assert!(
        drawn.difference(&in_degrees).count() > 20,
        "the segment bows across tiles"
    );
    for (i, name) in names.iter().enumerate().skip(1) {
        let all = renamed(all_features(&db.store(i)), name);
        assert_same_features(&native, &without(&all, "it_meq_long", 1), name);
        let long = tiles_with(&all, "it_meq_long", 1);
        let missing: Vec<_> = drawn.difference(&long).collect();
        let extra: Vec<_> = long
            .difference(&drawn)
            .filter(|t| !doubtful.contains(t))
            .collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{name}: the segment is missing from {missing:?}, extra in {extra:?}"
        );
        // The same tiles every way.
        assert_eq!(all, memory_all, "{name}");
    }
    let view = |i: usize| views[i].clone().unwrap();
    let m = crate::metrics::metrics();

    let memory = view(1);
    assert_eq!(memory.state, Phase::Done);
    assert_eq!(memory.mode, Mode::Memory, "{:?}", memory.plan);
    assert_eq!(memory.plan.switches, 0);
    assert!(
        memory.jobs.jobs >= 1 && !memory.jobs.reason.is_empty(),
        "{:?}",
        memory.jobs
    );
    assert_eq!(
        m.memory_build_path.with(&["it_au_memory", "memory"]).get(),
        1
    );

    let chunks = view(2);
    assert_eq!(chunks.mode, Mode::Chunked, "{:?}", chunks.plan);
    assert!(chunks.plan.chunks_done > 1, "{:?}", chunks.plan);
    assert_eq!(chunks.plan.chunks_done, chunks.plan.chunks_planned);
    assert_eq!(chunks.plan.switches, 0);
    assert!(
        chunks.plan.reason.contains("over the"),
        "{}",
        chunks.plan.reason
    );
    assert_eq!(chunks.progress, 1.0);
    assert!(chunks.rows > 0 && chunks.peak_memory_mb > 0.0);
    assert!(
        m.memory_build_chunks.with(&["it_au_chunks"]).get() == chunks.plan.chunks_done
            && m.memory_build_path.with(&["it_au_chunks", "chunked"]).get() == 1
    );
    // The forest crosses the deepest chunks' tiles, and is in each of its
    // tiles once (the comparison above).
    let [_, split] = chunks.plan.split_zooms.expect("split zooms");
    let forest_chunks: BTreeSet<(u32, u32)> = native
        .iter()
        .filter(|((z, _, _), l)| {
            *z >= split
                && l.get("it_meq_parks")
                    .is_some_and(|f| f.iter().any(|(id, _)| *id == 1000))
        })
        .map(|((z, x, y), _)| (x >> (z - split), y >> (z - split)))
        .collect();
    assert!(forest_chunks.len() > 1, "{forest_chunks:?} at z{split}");

    let tiles = view(3);
    assert_eq!(tiles.mode, Mode::PerTile, "{:?}", tiles.plan);
    assert_eq!(tiles.plan.chunks_done, 0);
    assert!(tiles.plan.per_tile_tiles > 0);
    assert!(
        tiles.plan.reason.contains("no chunk fits"),
        "{}",
        tiles.plan.reason
    );
    assert_eq!(
        m.memory_build_path.with(&["it_au_tiles", "per_tile"]).get(),
        1
    );

    let switch = view(4);
    assert!(switch.plan.switches >= 2, "{:?}", switch.plan);
    assert_eq!(
        m.memory_build_switches.with(&["it_au_switch"]).get(),
        switch.plan.switches
    );
    assert_ne!(switch.mode, Mode::Memory);
    assert_eq!(switch.plan.chunks_done, switch.plan.chunks_planned);
    // Every tile written once: as many as a build in memory drew.
    assert_eq!(switch.tiles as usize, memory_all.len(), "{switch:?}");
    assert_eq!(chunks.tiles as usize, memory_all.len());
    assert_eq!(tiles.tiles as usize, memory_all.len());
    assert_eq!(memory.tiles as usize, memory_all.len());
}

/// `auto` estimates parts of the data for a Web Mercator column through its
/// bounding-box test, and for a column without a declared SRID by its share
/// of the extent.
#[tokio::test]
async fn auto_estimates_parts_of_mercator_and_undeclared_columns() {
    use crate::memory::plan::Estimate;
    let sql = "CREATE TABLE merc (id int PRIMARY KEY, geom geometry(Point, 3857));
        INSERT INTO merc SELECT i, ST_Transform(ST_Point((i % 100) * 0.1, 40 + (i / 100) * 0.1, 4326), 3857)
        FROM generate_series(0, 9999) i;
        CREATE INDEX ON merc USING gist (geom);
        CREATE TABLE anysrid (id int PRIMARY KEY, geom geometry);
        INSERT INTO anysrid SELECT i, ST_Point((i % 100) * 0.1, 40 + (i / 100) * 0.1, 4326)
        FROM generate_series(0, 9999) i;
        ANALYZE merc; ANALYZE anysrid;";
    let sources = r#"
[[sources]]
name = "it_au_est"
mbtiles_path = "{dir}/est.mbtiles"
min_zoom = 0
max_zoom = 8
generation_backend = "auto"

[[sources.layers]]
name = "merc"
schema = "it_auto_est"
table = "merc"

[[sources.layers]]
name = "anysrid"
schema = "it_auto_est"
table = "anysrid"
"#;
    let Some(db) = TestDb::new("it_auto_est", sql, sources).await else {
        return;
    };
    let reader = db.reader().await;
    let source = &db.config.sources[0];
    let estimate = Estimate::of(source, &reader).await.expect("an estimate");
    let extent = Bounds {
        min_lon: 0.0,
        min_lat: 40.0,
        max_lon: 9.9,
        max_lat: 49.9,
    };
    let all = estimate
        .within(source, &reader, extent, &extent)
        .await
        .unwrap();
    let west = Bounds {
        max_lon: 4.95,
        ..extent
    };
    let half = estimate
        .within(source, &reader, west, &extent)
        .await
        .unwrap();
    let ratio = half as f64 / all as f64;
    assert!(
        all as f64 > estimate.data as f64 * 0.8,
        "{all} of {estimate:?}"
    );
    assert!((0.35..0.65).contains(&ratio), "{half} of {all}");
}

/// Tiles rendered one by one keep to `[sources.memory] bounds`, as a load
/// of the bounds does.
#[tokio::test]
async fn auto_tile_by_tile_keeps_to_bounds() {
    use crate::memory::plan::{test::set, test::Override};
    let sql = "CREATE TABLE pts (id int PRIMARY KEY, name text, geom geometry(Point, 4326));
        INSERT INTO pts SELECT i, 'p' || i, ST_Point(2.0 + (i % 60) * 0.01, 48.6 + (i / 60) * 0.01, 4326)
        FROM generate_series(0, 2399) i;";
    let source = |name: &str, backend: &str| {
        format!(
            r#"
[[sources]]
name = "{name}"
mbtiles_path = "{{dir}}/{name}.mbtiles"
min_zoom = 6
max_zoom = 11
generation_backend = "{backend}"
[sources.memory]
bounds = [2.0, 48.6, 2.3, 49.0]
[[sources.layers]]
name = "{name}_pts"
schema = "it_auto_bounds"
table = "pts"
"#
        )
    };
    let sources = format!(
        "{}{}",
        source("it_ab_memory", "memory"),
        source("it_ab_tiles", "auto")
    );
    set(
        "it_ab_tiles",
        Override {
            limit_bytes: Some(1),
            ..Override::default()
        },
    );
    let Some(db) = TestDb::new("it_auto_bounds", sql, &sources).await else {
        return;
    };
    db.generate().await;
    let memory = renamed(all_features(&db.store(0)), "it_ab_memory");
    let tiles = renamed(all_features(&db.store(1)), "it_ab_tiles");
    assert!(memory.len() > 10, "{} tiles", memory.len());
    assert_eq!(memory, tiles);
    // Rendered on its own (on demand, by an update), a tile outside the
    // bounds is empty, and one crossing them holds only what is inside.
    let reader = db.reader().await;
    let outside = tile_at(2.55, 48.9, 11);
    assert!(
        crate::memory::render_tile(&db.config.sources[0], &reader, &outside)
            .await
            .unwrap()
            .is_none()
    );
    let edge = tile_at(2.3, 48.9, 8);
    let data = crate::memory::render_tile(&db.config.sources[0], &reader, &edge)
        .await
        .unwrap()
        .expect("a tile");
    assert!(features(&data)["it_ab_memory_pts"]
        .iter()
        .all(|(id, _)| id % 60 <= 30));
    // Only points within the bounds: ids with i % 60 <= 30
    assert!(memory
        .values()
        .flat_map(|l| l.values().flatten())
        .all(|(id, _)| id % 60 <= 30));
}

/// The memory encoder tiles polygons reaching the poles as the native
/// backend does, whichever way `auto` builds them.
#[tokio::test]
async fn memory_and_auto_tile_the_poles_like_native() {
    use crate::memory::plan::{test::set, test::Override, Estimate};
    use crate::memory::status::{BuildStatus, Mode};
    let envelope = |[w, s, e, n]: [f64; 4]| format!("ST_MakeEnvelope({w}, {s}, {e}, {n}, 4326)");
    let sql = format!(
        "CREATE TABLE regions (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
         INSERT INTO regions VALUES (1, 'south', {}), (2, 'north', {});",
        envelope([-62.0, -90.0, -38.0, -70.0]),
        envelope([38.0, 70.0, 62.0, 90.0]),
    );
    let names = [
        "it_mp_native",
        "it_mp_memory",
        "it_mp_chunks",
        "it_mp_tiles",
    ];
    let sources = names
        .iter()
        .map(|n| {
            let backend = match *n {
                "it_mp_native" => "native",
                "it_mp_memory" => "memory",
                _ => "auto",
            };
            format!(
                r#"
[[sources]]
name = "{n}"
mbtiles_path = "{{dir}}/{n}.mbtiles"
min_zoom = 0
max_zoom = 4
generation_backend = "{backend}"
[[sources.layers]]
name = "{n}_regions"
schema = "it_mem_polar"
table = "regions"
"#
            )
        })
        .collect::<String>();
    let Some(db) = TestDb::new("it_mem_polar", &sql, &sources).await else {
        return;
    };
    let reader = db.reader().await;
    let data = Estimate::of(&db.config.sources[0], &reader)
        .await
        .expect("an estimate")
        .data as f64;
    // The whole data far over the budget, a chunk's estimate under it.
    let scale = 1e6;
    set(
        "it_mp_chunks",
        Override {
            estimate_scale: Some(scale),
            chunk_scale: Some(1e9 / (data * scale)),
            ..Override::default()
        },
    );
    set(
        "it_mp_tiles",
        Override {
            limit_bytes: Some(1),
            ..Override::default()
        },
    );
    let mut views = Vec::new();
    for source in &db.config.sources {
        if source.generation_backend == crate::config::GenerationBackend::Auto {
            let status = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
            crate::memory::build::generate_auto_into(
                source,
                &reader,
                status.clone(),
                crate::memory::Start::default(),
            )
            .await
            .unwrap();
            views.push(status.view());
        } else {
            generate_source(source, &reader, None, None).await.unwrap();
        }
    }
    let native = renamed(all_features(&db.store(0)), "it_mp_native");
    // Both polygons, in the top and bottom rows
    assert!(native.keys().any(|(z, _, y)| *z == 4 && *y == 0));
    assert!(native.keys().any(|(z, _, y)| *z == 4 && *y == 15));
    for (i, name) in names.iter().enumerate().skip(1) {
        assert_same_features(&native, &renamed(all_features(&db.store(i)), name), name);
    }
    assert_eq!(views[0].mode, Mode::Chunked, "{:?}", views[0].plan);
    assert!(views[0].plan.chunks_done >= 1, "{:?}", views[0].plan);
    assert_eq!(views[1].mode, Mode::PerTile, "{:?}", views[1].plan);
}

/// A build that doesn't fit its budget stops loading and fails, leaving the
/// MBTiles it would have replaced alone; with `fallback = "native"` the
/// source is generated anyway, with the native backend's tiles.
#[tokio::test]
async fn memory_budget_fails_cleanly_or_falls_back() {
    let sql = "CREATE TABLE pts (id int PRIMARY KEY, name text, geom geometry(Point, 4326));
        INSERT INTO pts SELECT i, 'point number ' || i,
            ST_Point(2.2 + (i % 300) * 0.001, 48.8 + (i / 300) * 0.001, 4326)
        FROM generate_series(1, 40000) i;";
    let source = |name: &str, backend: &str, memory: &str| {
        format!(
            r#"
[[sources]]
name = "{name}"
mbtiles_path = "{{dir}}/{name}.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "{backend}"
{memory}
[[sources.layers]]
name = "{name}_pts"
schema = "it_mem_budget"
table = "pts"
"#
        )
    };
    let sources = format!(
        "{}{}{}",
        source(
            "it_mb_fail",
            "memory",
            "[sources.memory]\nmemory_limit_mb = 1\n"
        ),
        source(
            "it_mb_native",
            "memory",
            "[sources.memory]\nmemory_limit_mb = 1\nfallback = \"native\"\n"
        ),
        source("it_mb_ref", "native", ""),
    );
    let Some(db) = TestDb::new("it_mem_budget", sql, &sources).await else {
        return;
    };
    let reader = db.reader().await;

    // A file from an earlier run
    let old = MbtilesStore::create(&db.config.sources[0].mbtiles_path).unwrap();
    old.put_tile(1, 0, 0, b"old").unwrap();
    drop(old);
    let err = generate_source(&db.config.sources[0], &reader, None, None)
        .await
        .expect_err("over budget");
    let message = format!("{err:#}");
    assert!(
        message.contains("memory_limit_mb") && message.contains("1 MB"),
        "{message}"
    );
    assert_eq!(
        db.store(0).get_tile(1, 0, 0).unwrap().as_deref(),
        Some(&b"old"[..])
    );
    let m = crate::metrics::metrics();
    assert_eq!(
        m.memory_builds.with(&["it_mb_fail", "over_budget"]).get(),
        1
    );
    let peak = m.memory_build_peak_bytes.with(&["it_mb_fail"]).get();
    assert!(
        peak > 1024 * 1024 && peak < 8 * 1024 * 1024,
        "stopped near the limit: {peak}"
    );

    generate_source(&db.config.sources[1], &reader, None, None)
        .await
        .unwrap();
    generate_source(&db.config.sources[2], &reader, None, None)
        .await
        .unwrap();
    let fallback = all_features(&db.store(1));
    let reference = all_features(&db.store(2));
    assert!(!fallback.is_empty());
    assert_eq!(fallback.len(), reference.len());
    for (tile, layers) in &reference {
        assert_eq!(
            layers["it_mb_ref_pts"], fallback[tile]["it_mb_native_pts"],
            "{tile:?}"
        );
    }
}

/// An on-demand source with `prebuild_max_zoom` serves on demand while its
/// low zooms build (here, while the build waits for a slot), stores them
/// when built, renders deeper zooms on demand, and a change drops what it
/// touched, built or rendered. A change while the build runs keeps the
/// build from writing the tiles it touched.
#[tokio::test]
async fn hybrid_serves_before_during_and_after_its_prebuild() {
    let Some(db) = TestDb::new(
        "it_hybrid",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {}), (2, 'Yoyogi', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_hy_parks');",
            square(PARIS.0, PARIS.1, 0.002),
            square(TOKYO.0, TOKYO.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_hybrid"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 13
generation_backend = "on_demand"
[sources.memory]
prebuild_max_zoom = 11

[[sources.layers]]
name = "it_hy_parks"
schema = "it_hybrid"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let source = &db.config.sources[0];
    let store = Arc::new(Mutex::new(db.store(0)));
    let registry = crate::registry::tests::registry_for(
        &db.config,
        HashMap::from([(source.name.clone(), store.clone())]),
    );
    let live = registry.get(&source.name).unwrap();
    let renderer = crate::ondemand::Renderer::new(4);
    let name_at = |(lon, lat): (f64, f64), z: u8| {
        let (renderer, live) = (&renderer, &live);
        async move {
            let data = renderer
                .get_or_render(live, tile_at(lon, lat, z))
                .await
                .unwrap()
                .expect("a tile");
            decode(&data)["it_hy_parks"][0]["name"].clone()
        }
    };

    // Before: the build waits for a slot; tiles render on demand.
    let slot = crate::memory::budget::scheduler().acquire().await;
    let status = crate::memory::spawn_prebuild(&live).expect("a pre-build");
    assert_eq!(status.view().state, crate::memory::status::Phase::Queued);
    assert_eq!(name_at(PARIS, 10).await, "Luxembourg");
    assert_eq!(store.lock().await.tile_count().unwrap(), 1);
    drop(slot);
    let view = finished(&status).await;
    assert_eq!(view.state, crate::memory::status::Phase::Done, "{view:?}");
    assert_eq!(view.progress, 1.0);
    assert!(view.rows == 2 && view.peak_memory_mb > 0.0, "{view:?}");
    // After: z10-11 stored for both parks, z12+ only once requested
    assert_eq!(store.lock().await.tile_count().unwrap(), 4);
    assert_eq!(view.tiles, 4);
    let t = tile_at(TOKYO.0, TOKYO.1, 11);
    let built = store
        .lock()
        .await
        .get_tile(t.z, t.x, t.y)
        .unwrap()
        .expect("pre-built");
    let rendered = crate::generator::render_tile(source, &live.reader, &t)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(features(&built), features(&rendered));
    assert_eq!(name_at(PARIS, 13).await, "Luxembourg");
    assert_eq!(store.lock().await.tile_count().unwrap(), 5);

    // Listening: what was drawn before, rendered or pre-built, read the
    // tables while nothing listened, and is dropped
    let (mut rx, listener) = start_watch_on(&db, store.clone()).await;
    next_update(&mut rx, &source.name).await;
    assert_eq!(store.lock().await.tile_count().unwrap(), 0);
    assert_eq!(name_at(PARIS, 11).await, "Luxembourg");
    assert_eq!(store.lock().await.tile_count().unwrap(), 1);
    // A change drops the tiles it touched
    first_update(
        &db,
        &mut rx,
        "UPDATE parks SET name = 'Jardin' WHERE id = 1",
    )
    .await;
    let p = tile_at(PARIS.0, PARIS.1, 11);
    assert!(store
        .lock()
        .await
        .get_tile(p.z, p.x, p.y)
        .unwrap()
        .is_none());
    assert_eq!(name_at(PARIS, 11).await, "Jardin");
    assert_eq!(name_at(PARIS, 13).await, "Jardin");
    listener.abort();

    // During a build: where data changed since it began, it writes nothing.
    store
        .lock()
        .await
        .delete_tile_range(&crate::tiles::TileRange {
            z: 10,
            x_min: 0,
            x_max: 1023,
            y_min: 0,
            y_max: 1023,
        })
        .unwrap();
    let status = Arc::new(crate::memory::status::BuildStatus::new(10, 10));
    status.mark_dirty(&[Bounds {
        min_lon: TOKYO.0,
        min_lat: TOKYO.1,
        max_lon: TOKYO.0,
        max_lat: TOKYO.1,
    }]);
    crate::memory::prebuild(source, &live.reader, store.clone(), status.clone())
        .await
        .unwrap();
    let paris = tile_at(PARIS.0, PARIS.1, 10);
    let tokyo = tile_at(TOKYO.0, TOKYO.1, 10);
    let store = store.lock().await;
    assert!(store.get_tile(paris.z, paris.x, paris.y).unwrap().is_some());
    assert!(store.get_tile(tokyo.z, tokyo.x, tokyo.y).unwrap().is_none());
}

/// Through the admin API: a PUT with `prebuild_max_zoom` starts a build in
/// the background and GET shows it; re-PUT with a changed definition
/// cancels it and starts another; re-PUT unchanged keeps a finished one.
#[tokio::test]
async fn admin_prebuilds_and_cancels_on_re_put() {
    let Some(db) = TestDb::new(
        "it_dyn_build",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});",
            square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let d = Dynamic::start(&db);
    let parks = [("it_dbu_parks", "parks")];
    let prebuild = serde_json::json!({ "memory": { "prebuild_max_zoom": 11 } });
    let build = |body: &serde_json::Value| body["source"]["state"]["build"].clone();

    let slot = crate::memory::budget::scheduler().acquire().await;
    let (status, body) =
        d.h.put(
            "it-dbu",
            on_demand_source("it_dyn_build", &parks, prebuild.clone()),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    assert_eq!(build(&body)["state"], "queued", "{body}");
    assert_eq!(build(&body)["max_zoom"], 11);
    // Served on demand meanwhile
    assert_eq!(
        d.name_at("it-dbu", "it_dbu_parks", PARIS).await,
        "Luxembourg"
    );
    let first = d.h.registry.get("it-dbu").unwrap().build_status().unwrap();

    // Changed: the queued build is cancelled, another takes its place
    let mut changed = prebuild.clone();
    changed["max_zoom"] = 13.into();
    let (status, body) =
        d.h.put(
            "it-dbu",
            on_demand_source("it_dyn_build", &parks, changed.clone()),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(
        finished(&first).await.state,
        crate::memory::status::Phase::Cancelled
    );
    drop(slot);
    let second = d.h.registry.get("it-dbu").unwrap().build_status().unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    let view = finished(&second).await;
    assert_eq!(view.state, crate::memory::status::Phase::Done, "{view:?}");
    let (_, body) = d.h.get("/admin/sources/it-dbu").await;
    let shown = &body["state"]["build"];
    assert_eq!(shown["state"], "done", "{body}");
    assert_eq!(shown["progress"], 1.0);
    assert_eq!(shown["tiles"], 2);
    assert!(shown["peak_memory_mb"].as_f64().unwrap() > 0.0);

    // Unchanged: the finished build stands, its tiles kept
    let (status, body) =
        d.h.put("it-dbu", on_demand_source("it_dyn_build", &parks, changed))
            .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["cache_cleared"], false);
    let third = d.h.registry.get("it-dbu").unwrap().build_status().unwrap();
    assert!(Arc::ptr_eq(&second, &third));
    assert_eq!(build(&body)["state"], "done");
}

/// After a memory build, a change redraws the deeper zooms at once and the
/// low ones together after `low_zoom_debounce_ms`.
#[tokio::test]
async fn memory_updates_redraw_low_zooms_after_their_debounce() {
    let Some(db) = TestDb::new_with_updates(
        "it_mem_watch",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_mw_parks');",
            square(PARIS.0, PARIS.1, 0.02)
        ),
        r#"
[[sources]]
name = "it_mem_watch"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 3
max_zoom = 6
generation_backend = "memory"

[[sources.layers]]
name = "it_mw_parks"
schema = "it_mem_watch"
table = "parks"
reduce_low_zooms = false
"#,
        "low_zoom_max = 4\nlow_zoom_debounce_ms = 300",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let store = Arc::new(Mutex::new(db.store(0)));
    let name = |z: u8| {
        let store = store.clone();
        async move {
            layers_at(&*store.lock().await, PARIS.0, PARIS.1, z)["it_mw_parks"][0]["name"].clone()
        }
    };
    for z in 3..=6 {
        assert_eq!(name(z).await, "Luxembourg", "z{z}");
    }
    let (mut rx, listener) = start_watch_on(&db, store.clone()).await;
    let now = first_update(
        &db,
        &mut rx,
        "UPDATE parks SET name = 'Jardin' WHERE id = 1",
    )
    .await;
    assert!(now.iter().all(|a| a.min_zoom >= 5), "{now:?}");
    assert_eq!(name(5).await, "Jardin");
    assert_eq!(name(6).await, "Jardin");
    let later = next_update(&mut rx, "it_mem_watch").await;
    assert!(later.iter().all(|a| a.max_zoom <= 4), "{later:?}");
    assert_eq!(name(3).await, "Jardin");
    assert_eq!(name(4).await, "Jardin");
    assert!(
        crate::metrics::metrics()
            .low_zoom_flushes
            .with(&["it_mem_watch"])
            .get()
            >= 1
    );
    listener.abort();
}

/// Shutting down applies the low-zoom changes held back, rather than
/// losing them.
#[tokio::test]
async fn shutdown_applies_the_held_back_low_zooms() {
    let Some(db) = TestDb::new_with_updates(
        "it_mem_stop",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_mst_parks');",
            square(PARIS.0, PARIS.1, 0.02)
        ),
        r#"
[[sources]]
name = "it_mem_stop"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 3
max_zoom = 6
generation_backend = "memory"

[[sources.layers]]
name = "it_mst_parks"
schema = "it_mem_stop"
table = "parks"
reduce_low_zooms = false
"#,
        // Held back far longer than the test runs.
        "low_zoom_max = 4\nlow_zoom_debounce_ms = 600000",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let store = Arc::new(Mutex::new(db.store(0)));
    let name = |z: u8| {
        let store = store.clone();
        async move {
            layers_at(&*store.lock().await, PARIS.0, PARIS.1, z)["it_mst_parks"][0]["name"].clone()
        }
    };
    let mut stores = HashMap::new();
    stores.insert("it_mem_stop".to_string(), store.clone());
    let bus = create_event_bus();
    let mut rx = bus.subscribe();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let listener = tokio::spawn(crate::updater::start_listener_until(
        Arc::new(db.config.clone()),
        crate::registry::tests::registry_for(&db.config, stores),
        UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        },
        Some(stopped),
    ));
    first_update(
        &db,
        &mut rx,
        "UPDATE parks SET name = 'Jardin' WHERE id = 1",
    )
    .await;
    assert_eq!(name(5).await, "Jardin");
    assert_eq!(name(4).await, "Luxembourg", "held back");
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(20), listener)
        .await
        .expect("the listener stops")
        .unwrap()
        .unwrap();
    assert_eq!(name(3).await, "Jardin");
    assert_eq!(name(4).await, "Jardin");
}

/// A source replaced (a PUT) while its held-back low zooms are applied:
/// they are applied to the new definition too.
#[tokio::test]
async fn low_zooms_reach_a_source_replaced_during_their_flush() {
    let Some(db) = TestDb::new_with_updates(
        "it_mem_swap",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_ms_parks');",
            square(PARIS.0, PARIS.1, 0.02)
        ),
        r#"
[[sources]]
name = "it_mem_swap"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 3
max_zoom = 6
generation_backend = "memory"

[[sources.layers]]
name = "it_ms_parks"
schema = "it_mem_swap"
table = "parks"
reduce_low_zooms = false
"#,
        "low_zoom_max = 4\nlow_zoom_debounce_ms = 300",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    // The new definition's store, as generated.
    let path = &db.config.sources[0].mbtiles_path;
    let next_path = format!("{path}.next");
    db.store(0).checkpoint().unwrap();
    std::fs::copy(path, &next_path).unwrap();

    let name = |store: &MbtilesStore, z: u8| {
        layers_at(store, PARIS.0, PARIS.1, z)["it_ms_parks"][0]["name"].clone()
    };
    let mut stores = HashMap::new();
    stores.insert("it_mem_swap".to_string(), Arc::new(Mutex::new(db.store(0))));
    let registry = crate::registry::tests::registry_for(&db.config, stores);
    let bus = create_event_bus();
    let mut rx = bus.subscribe();
    let gate = crate::updater::test::hold_next_flush("it_mem_swap");
    let listener = tokio::spawn(start_listener(
        Arc::new(db.config.clone()),
        registry.clone(),
        UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        },
    ));
    first_update(
        &db,
        &mut rx,
        "UPDATE parks SET name = 'Jardin' WHERE id = 1",
    )
    .await;
    tokio::time::timeout(Duration::from_secs(20), gate.started.notified())
        .await
        .expect("no low-zoom flush");
    // The flush has written to the old definition; a PUT replaces it.
    let old = registry.get("it_mem_swap").unwrap();
    let mut config = old.config.clone();
    config.mbtiles_path = next_path.clone();
    let next = Arc::new(Mutex::new(MbtilesStore::open(&next_path).unwrap()));
    registry.insert(Arc::new(crate::registry::LiveSource::new(
        crate::registry::SourceParts {
            config,
            store: next.clone(),
            reader: old.reader.clone(),
            pool: None,
            origin: old.origin,
            channel: old.channel.clone(),
            render_timeout: None,
        },
    )));
    assert_eq!(name(&*next.lock().await, 4), "Luxembourg");
    gate.go.notify_one();
    tokio::time::timeout(Duration::from_secs(20), async {
        while name(&*next.lock().await, 4) != "Jardin" {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the new definition's low zooms were never updated");
    assert_eq!(name(&*next.lock().await, 3), "Jardin");
    listener.abort();
}

/// A generation whose output stays busy fails with its work file intact,
/// and `generate --resume` puts its tiles in place without cutting again.
#[tokio::test]
async fn a_generation_into_a_busy_output_resumes_without_cutting_again() {
    use crate::memory::status::{BuildStatus, Phase};
    let Some(db) = TestDb::new(
        "it_gen_busy",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_gen_busy"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "memory"

[[sources.layers]]
name = "it_gb_parks"
schema = "it_gen_busy"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let source = &db.config.sources[0];
    let reader = db.reader().await;
    let build = |resume: bool| {
        let reader = reader.clone();
        async move {
            let status = Arc::new(BuildStatus::new(10, 12));
            let result = crate::memory::build::generate_auto_into(
                source,
                &reader,
                status.clone(),
                crate::memory::Start {
                    resume,
                    ..Default::default()
                },
            )
            .await;
            (result, status.view())
        }
    };
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    // Another process, writing to the output for longer than the swap waits.
    let holder = rusqlite::Connection::open(&source.mbtiles_path).unwrap();
    holder
        .execute_batch("BEGIN IMMEDIATE; UPDATE tiles SET tile_data = tile_data;")
        .unwrap();
    let (result, _) = build(false).await;
    let e = result.unwrap_err();
    assert!(crate::mbtiles::is_busy(&e), "{e:#}");
    assert!(format!("{e:#}").contains("generate --resume"), "{e:#}");
    holder.execute_batch("ROLLBACK").unwrap();
    drop(holder);

    let (result, view) = build(true).await;
    result.unwrap();
    assert_eq!(view.state, Phase::Done);
    // Every zoom from the work file: nothing cut again.
    assert_eq!(view.recovery.resumed_units, 3, "{view:?}");
    assert_eq!(
        layers_at(&db.store(0), PARIS.0, PARIS.1, 12)["it_gb_parks"][0]["name"],
        "Jardin"
    );
}

/// A `generate --resume` whose source changed only how it connects
/// (`application_name`, `statement_timeout_ms`, the password's variable: a
/// builder names each attempt's connections) resumes the work file the
/// failed attempt left, rather than cut every tile again.
#[tokio::test]
async fn a_resume_with_other_connection_settings_resumes() {
    use crate::memory::status::{BuildStatus, Phase};
    let Some(db) = TestDb::new(
        "it_gen_conn",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_gen_conn"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "memory"

[sources.database]
statement_timeout_ms = 600000
application_name = "tile-build-1"

[[sources.layers]]
name = "it_gc_parks"
schema = "it_gen_conn"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let build = |source: crate::config::SourceConfig, resume: bool| {
        let config = db.config.clone();
        async move {
            let reader = crate::generation_reader(&config, &source).unwrap().unwrap();
            let status = Arc::new(BuildStatus::new(10, 12));
            let result = crate::memory::build::generate_auto_into(
                &source,
                &reader,
                status.clone(),
                crate::memory::Start {
                    resume,
                    ..Default::default()
                },
            )
            .await;
            (result, status.view())
        }
    };
    let first = db.config.sources[0].clone();
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    // The output held by another process: the attempt fails, its work file
    // finished.
    let holder = rusqlite::Connection::open(&first.mbtiles_path).unwrap();
    holder
        .execute_batch("BEGIN IMMEDIATE; UPDATE tiles SET tile_data = tile_data;")
        .unwrap();
    let (result, _) = build(first.clone(), false).await;
    assert!(crate::mbtiles::is_busy(&result.unwrap_err()));
    holder.execute_batch("ROLLBACK").unwrap();
    drop(holder);

    let mut next = first;
    let database = next.database.as_mut().unwrap();
    database.application_name = Some("tile-build-2".into());
    database.statement_timeout_ms = Some(900_000);
    let (result, view) = build(next, true).await;
    result.unwrap();
    assert_eq!(view.state, Phase::Done);
    assert_eq!(
        view.recovery.resumed_units, 3,
        "nothing cut again: {view:?}"
    );
    assert_eq!(
        layers_at(&db.store(0), PARIS.0, PARIS.1, 12)["it_gc_parks"][0]["name"],
        "Jardin"
    );
}

/// A `generate` of an `auto` source while a `serve` has its MBTiles open:
/// the open connection sees the new tiles, in the file it serves.
#[tokio::test]
async fn a_generation_reaches_a_server_that_has_the_file_open() {
    let Some(db) = TestDb::new(
        "it_gen_live",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_gen_live"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "auto"

[[sources.layers]]
name = "it_gl_parks"
schema = "it_gen_live"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let served = db.store(0);
    let version = |s: &MbtilesStore| -> i64 {
        s.conn()
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap()
    };
    let before = version(&served);
    assert_eq!(
        layers_at(&served, PARIS.0, PARIS.1, 12)["it_gl_parks"][0]["name"],
        "Luxembourg"
    );
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    db.generate().await;
    assert_ne!(version(&served), before);
    assert_eq!(
        layers_at(&served, PARIS.0, PARIS.1, 12)["it_gl_parks"][0]["name"],
        "Jardin"
    );
}

/// A watched file's regeneration of an `auto` source builds the new
/// contents afresh: a work file an earlier regeneration left (of the old
/// contents) is removed first, not resumed, and nothing is left after.
#[tokio::test]
async fn a_regeneration_never_resumes_an_old_work_file() {
    use crate::memory::plan::{test::set, test::Override};
    let Some(db) = TestDb::new(
        "it_watch_auto",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {}), (2, 'West', {});",
            square(PARIS.0, PARIS.1, 0.002),
            square(WEST.0, WEST.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_watch_auto"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "auto"
watch_files = ["{dir}/data"]

[[sources.layers]]
name = "it_wa_parks"
schema = "it_watch_auto"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };
    let data = db.dir.join("data");
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("parks.shp"), b"v1").unwrap();
    let mut config = db.config.clone();
    config.updates.file_poll_secs = Some(1);
    let config = Arc::new(config);
    let baseline = crate::filewatch::Baseline::capture(&config);
    db.generate().await;
    let source = &config.sources[0];

    // An earlier regeneration that stopped after zoom 10 and 11 of the old
    // contents left its work file.
    let mut scratch = source.clone();
    scratch.mbtiles_path = format!("{}.regen", source.mbtiles_path);
    let work = format!("{}.build", scratch.mbtiles_path);
    set(
        "it_watch_auto",
        Override {
            fail_after_units: Some(2),
            ..Override::default()
        },
    );
    let reader = db.reader().await;
    crate::memory::generate_auto(&scratch, &reader, crate::memory::Start::default())
        .await
        .expect_err("stopped");
    assert!(std::path::Path::new(&work).exists());
    assert!(std::path::Path::new(&format!("{work}.json")).exists());

    let store = Arc::new(Mutex::new(db.store(0)));
    let registry = crate::registry::tests::registry_for(
        &config,
        HashMap::from([("it_watch_auto".to_string(), store.clone())]),
    );
    let bus = create_event_bus();
    let mut rx = bus.subscribe();
    let watcher = crate::filewatch::spawn(
        config.clone(),
        registry,
        UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        },
        baseline,
    )
    .unwrap()
    .expect("a source watches files");
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    std::fs::write(data.join("parks.dbf"), b"v2").unwrap();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("no regeneration within 30s")
            .unwrap()
            .event;
        if matches!(event, TileEvent::GenerateComplete { ref source, .. } if source == "it_watch_auto")
        {
            break;
        }
    }
    watcher.abort();
    let store = store.lock().await;
    for z in 10..=12 {
        assert_eq!(
            layers_at(&store, PARIS.0, PARIS.1, z)["it_wa_parks"][0]["name"],
            "Jardin",
            "z{z}"
        );
    }
    for leftover in [work.clone(), format!("{work}.json"), scratch.mbtiles_path] {
        assert!(!std::path::Path::new(&leftover).exists(), "{leftover}");
    }
}

/// A source with `prebuild_max_zoom` whose watched files change: the
/// pre-build of the old contents is cancelled (it would write them over
/// the new ones), and the new contents are pre-built afresh.
#[tokio::test]
async fn watched_file_change_rebuilds_a_prebuild() {
    use crate::memory::status::Phase;
    let Some(db) = TestDb::new(
        "it_watch_hybrid",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_watch_hybrid"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "on_demand"
watch_files = ["{dir}/data"]
[sources.memory]
prebuild_max_zoom = 11

[[sources.layers]]
name = "it_wh_parks"
schema = "it_watch_hybrid"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };
    let data = db.dir.join("data");
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("parks.shp"), b"v1").unwrap();
    let mut config = db.config.clone();
    config.updates.file_poll_secs = Some(1);
    let config = Arc::new(config);
    let baseline = crate::filewatch::Baseline::capture(&config);
    db.generate().await;
    let store = Arc::new(Mutex::new(db.store(0)));
    let registry = crate::registry::tests::registry_for(
        &config,
        HashMap::from([("it_watch_hybrid".to_string(), store.clone())]),
    );
    let live = registry.get("it_watch_hybrid").unwrap();

    // A pre-build of the old contents, still waiting when the files change.
    let slot = crate::memory::budget::scheduler().acquire().await;
    let first = crate::memory::spawn_prebuild(&live).unwrap();
    let bus = create_event_bus();
    let mut rx = bus.subscribe();
    let watcher = crate::filewatch::spawn(
        config,
        registry,
        UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        },
        baseline,
    )
    .unwrap()
    .expect("a source watches files");
    db.exec(&format!(
        "UPDATE parks SET name = 'Yoyogi', geom = {} WHERE id = 1",
        square(TOKYO.0, TOKYO.1, 0.002)
    ))
    .await;
    std::fs::write(data.join("parks.dbf"), b"v2").unwrap();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("no regeneration within 30s")
            .unwrap()
            .event;
        if matches!(event, TileEvent::GenerateComplete { ref source, .. } if source == "it_watch_hybrid")
        {
            break;
        }
    }
    assert_eq!(finished(&first).await.state, Phase::Cancelled);
    let second = live.build_status().expect("a new pre-build");
    assert!(!Arc::ptr_eq(&first, &second));
    drop(slot);
    let view = finished(&second).await;
    assert_eq!(view.state, Phase::Done, "{view:?}");
    assert_eq!(view.tiles, 2, "z10 and z11 of the new contents");
    let store = store.lock().await;
    assert_eq!(store.tile_count().unwrap(), 2);
    assert_eq!(
        layers_at(&store, TOKYO.0, TOKYO.1, 11)["it_wh_parks"][0]["name"],
        "Yoyogi"
    );
    assert!(layers_at(&store, PARIS.0, PARIS.1, 11).is_empty());
    watcher.abort();
}

/// A build that stops after some units of work (as if the process died)
/// leaves its work file, never the output; the next build of the same
/// definition skips what it finished, in memory, by chunks and tile by
/// tile, and draws what a build from scratch draws.
#[tokio::test]
async fn resumed_builds_skip_what_they_finished() {
    use crate::memory::plan::{test::set, test::Override, Estimate};
    use crate::memory::status::{BuildStatus, Mode};
    use crate::memory::Start;
    let names = [
        "it_rs_native",
        "it_rs_memory",
        "it_rs_chunks",
        "it_rs_tiles",
    ];
    let sources = names
        .iter()
        .map(|n| {
            let backend = if *n == "it_rs_native" {
                "native"
            } else {
                "auto"
            };
            mixed_source(n, "it_resume", backend, "")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let sql = format!("{MIXED_DATA} ANALYZE pois; ANALYZE roads; ANALYZE parks; ANALYZE places;");
    let Some(db) = TestDb::new("it_resume", &sql, &sources).await else {
        return;
    };
    let reader = db.reader().await;
    let estimate = Estimate::of(&db.config.sources[1], &reader)
        .await
        .expect("an estimate");
    let (o, d) = (estimate.overhead, estimate.data);
    // In memory: stop after zooms 8 and 9.
    set(
        "it_rs_memory",
        Override {
            fail_after_units: Some(2),
            ..Override::default()
        },
    );
    // By chunks: stop after the first.
    set(
        "it_rs_chunks",
        Override {
            limit_bytes: Some((o + d / 2) * 4 / 3),
            fail_after_units: Some(1),
            fail_after_kind: Some("chunk"),
            ..Override::default()
        },
    );
    // Tile by tile: stop after the first batch.
    set(
        "it_rs_tiles",
        Override {
            limit_bytes: Some(1),
            fail_after_units: Some(1),
            ..Override::default()
        },
    );
    generate_source(&db.config.sources[0], &reader, None, None)
        .await
        .unwrap();
    let native = renamed(all_features(&db.store(0)), "it_rs_native");
    let m = crate::metrics::metrics();
    for (i, (name, mode)) in names
        .iter()
        .zip([Mode::Memory, Mode::Memory, Mode::Chunked, Mode::PerTile])
        .enumerate()
        .skip(1)
    {
        let source = &db.config.sources[i];
        let work = format!("{}.build", source.mbtiles_path);
        let first = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
        let err =
            crate::memory::build::generate_auto_into(source, &reader, first, Start::default())
                .await
                .expect_err("stopped");
        assert!(format!("{err:#}").contains("test stop"), "{err:#}");
        assert!(
            !std::path::Path::new(&source.mbtiles_path).exists(),
            "{name}: nothing is written over the output before it is complete"
        );
        let (units, kinds): (i64, String) = MbtilesStore::open(&work)
            .unwrap()
            .conn()
            .query_row(
                "SELECT COUNT(*), group_concat(DISTINCT kind) FROM tilefeed_build_units",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let kind = match mode {
            Mode::Memory => "zoom",
            Mode::Chunked => "chunk",
            Mode::PerTile => "tile",
        };
        assert!(
            units > 0 && kinds.split(',').any(|k| k == kind),
            "{name}: {units} units of {kinds}"
        );
        let journal: serde_json::Value =
            serde_json::from_slice(&std::fs::read(format!("{work}.json")).unwrap()).unwrap();
        assert_eq!(journal["state"], "failed", "{journal}");

        if *name == "it_rs_memory" {
            // A later build doesn't resume it: the data may have changed.
            let status = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
            crate::memory::build::generate_auto_into(
                source,
                &reader,
                status.clone(),
                Start::default(),
            )
            .await
            .unwrap();
            let view = status.view();
            assert_eq!(view.recovery.resumed_units, 0, "{:?}", view.recovery);
            assert_eq!(view.tiles as usize, native.len());
            assert!(!std::path::Path::new(&work).exists());
            // Nor does a later start, which removes it (and keeps the
            // journal, for the crash count); `generate --resume` keeps it.
            set(
                name,
                Override {
                    fail_after_units: Some(2),
                    ..Override::default()
                },
            );
            let again = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
            crate::memory::build::generate_auto_into(source, &reader, again, Start::default())
                .await
                .expect_err("stopped");
            crate::memory::remove_stale_work(source, true);
            assert!(std::path::Path::new(&work).exists());
            let copy = format!("{work}.copy");
            std::fs::copy(&work, &copy).unwrap();
            crate::memory::remove_stale_work(source, false);
            assert!(!std::path::Path::new(&work).exists());
            assert!(std::path::Path::new(&format!("{work}.json")).exists());
            std::fs::rename(&copy, &work).unwrap();
        }

        let status = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
        crate::memory::build::generate_auto_into(
            source,
            &reader,
            status.clone(),
            Start {
                resume: true,
                ..Start::default()
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{name}: {e:#}"));
        let view = status.view();
        assert_eq!(view.mode, mode, "{name}: {:?}", view.plan);
        assert_eq!(view.recovery.attempt, 2, "{name}: {:?}", view.recovery);
        assert_eq!(view.recovery.crashes, 0, "a failure is not a crash");
        assert!(
            view.recovery.resumed_units as i64 >= units,
            "{name}: {:?}, {units} units in the work file",
            view.recovery
        );
        assert_eq!(
            m.memory_build_resumed_units.with(&[name]).get(),
            view.recovery.resumed_units
        );
        let tiles = renamed(all_features(&db.store(i)), name);
        assert_same_features(&native, &tiles, name);
        assert!(
            (view.tiles as usize) < native.len(),
            "{name}: {} tiles cut again of {}",
            view.tiles,
            native.len()
        );
        // The work file and its journal are gone, its tables too.
        assert!(!std::path::Path::new(&work).exists());
        assert!(!std::path::Path::new(&format!("{work}.json")).exists());
        let tables: i64 = db
            .store(i)
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'tilefeed_build%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }
}

/// A pre-build whose earlier attempts crashed (the journal still says
/// running) steps down each time: fewer jobs, by chunks, by smaller chunks,
/// tile by tile, and after five crashes not at all, its tiles rendering on
/// demand, until a reset. Every step draws the same tiles. A damaged work
/// file is discarded.
#[tokio::test]
async fn crashed_prebuilds_step_down_to_on_demand_only() {
    use crate::memory::crash::{fingerprint, Journal, Step};
    use crate::memory::status::{BuildStatus, Mode, Phase};
    let Some(db) = TestDb::new(
        "it_ladder",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {}), (2, 'Yoyogi', {});",
            square(PARIS.0, PARIS.1, 0.002),
            square(WEST.0, WEST.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_ladder"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 13
generation_backend = "on_demand"
[sources.memory]
prebuild_max_zoom = 11

[[sources.layers]]
name = "it_la_parks"
schema = "it_ladder"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let source = &db.config.sources[0];
    let store = Arc::new(Mutex::new(db.store(0)));
    let registry = crate::registry::tests::registry_for(
        &db.config,
        HashMap::from([(source.name.clone(), store.clone())]),
    );
    let live = registry.get(&source.name).unwrap();
    let work = crate::memory::prebuild_work(source).unwrap();
    assert_eq!(work, db.dir.join("out.mbtiles.prebuild"));
    let fp = fingerprint(source, "prebuild", (10, 11));
    // What dying mid-build leaves: a journal saying the attempt runs.
    let crash = |n: u32| {
        for _ in 0..n {
            let mut j = Journal::open(&source.name, &fp, &work, true);
            j.begin(1, 0, &BuildStatus::new(10, 11));
            std::mem::forget(j);
        }
    };
    let clear = || async {
        let store = store.lock().await;
        for z in [10u8, 11] {
            let n = (1u32 << z) - 1;
            store
                .delete_tile_range(&crate::tiles::TileRange {
                    z,
                    x_min: 0,
                    x_max: n,
                    y_min: 0,
                    y_max: n,
                })
                .unwrap();
        }
    };
    let threads = crate::memory::budget::scheduler().threads();
    let m = crate::metrics::metrics();

    // A work file a crash left damaged: discarded, the build starts over.
    std::fs::write(&work, b"half a database").unwrap();
    let mut expected = None;
    for (crashes, step, mode) in [
        (0, Step::Full, Mode::Memory),
        (1, Step::FewerJobs, Mode::Memory),
        (2, Step::Chunked, Mode::Chunked),
        (3, Step::DeeperChunks, Mode::Chunked),
        (4, Step::PerTile, Mode::PerTile),
    ] {
        clear().await;
        crash(crashes);
        let status = crate::memory::spawn_prebuild(&live).unwrap();
        let view = finished(&status).await;
        assert_eq!(view.state, Phase::Done, "{crashes} crashes: {view:?}");
        assert_eq!(view.recovery.step, step, "{crashes} crashes");
        assert_eq!(view.recovery.crashes, crashes);
        assert_eq!(view.mode, mode, "{crashes} crashes: {:?}", view.plan);
        if crashes > 0 {
            assert!(
                view.plan.reason.contains("stepped down"),
                "{}",
                view.plan.reason
            );
            assert_eq!(view.jobs.configured, (threads / 2).max(1));
        }
        let tiles = all_features(&*store.lock().await);
        assert_eq!(tiles.len(), 4, "{crashes} crashes");
        match &expected {
            None => expected = Some(tiles),
            Some(e) => assert_eq!(e, &tiles, "{crashes} crashes"),
        }
        // A finished build starts the ladder over.
        assert!(!work.exists());
        assert_eq!(m.memory_build_crashes.with(&["it_ladder"]).get(), 0);
    }

    // Five: no pre-build; tiles render on demand.
    clear().await;
    crash(5);
    let status = crate::memory::spawn_prebuild(&live).unwrap();
    let view = finished(&status).await;
    assert_eq!(view.state, Phase::Disabled, "{view:?}");
    assert_eq!(view.recovery.step, Step::Disabled);
    assert!(
        view.error
            .as_deref()
            .is_some_and(|e| e.contains("disabled after 5 crashes")),
        "{view:?}"
    );
    assert_eq!(m.memory_prebuild_disabled.with(&["it_ladder"]).get(), 1);
    assert_eq!(m.memory_build_crashes.with(&["it_ladder"]).get(), 5);
    assert_eq!(store.lock().await.tile_count().unwrap(), 0);
    let renderer = crate::ondemand::Renderer::new(2);
    let paris = renderer
        .get_or_render(&live, tile_at(PARIS.0, PARIS.1, 11))
        .await
        .unwrap()
        .expect("rendered on demand");
    assert_eq!(decode(&paris)["it_la_parks"][0]["name"], "Luxembourg");
    // Still disabled on the next attempt
    let again = crate::memory::spawn_prebuild(&live).unwrap();
    assert_eq!(finished(&again).await.state, Phase::Disabled);

    // Reset: a full build again.
    let reset = crate::memory::reset_prebuild(&live).unwrap();
    let view = finished(&reset).await;
    assert_eq!(view.state, Phase::Done, "{view:?}");
    assert_eq!(view.recovery.step, Step::Full);
    assert_eq!(m.memory_prebuild_disabled.with(&["it_ladder"]).get(), 0);
    assert_eq!(store.lock().await.tile_count().unwrap(), 4);
}

/// A panic in one tile's job is caught: the tile is tried again, then
/// rendered on its own; tile by tile, tried again, then left out. The
/// build and the process go on. A panic answering a tile request answers
/// that request 500.
#[tokio::test]
async fn a_panicking_walk_is_a_crash_the_build_recovers_from() {
    use crate::memory::plan::{test::set, test::Override};
    use crate::memory::status::{BuildStatus, Phase};
    let Some(db) = TestDb::new(
        "it_walk_panic",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_walk_panic"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "memory"

[[sources.layers]]
name = "it_wp_parks"
schema = "it_walk_panic"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };
    // Outside any tile's job: on the cutting task's own thread.
    set(
        "it_walk_panic",
        Override {
            panic_walk_times: 1,
            ..Override::default()
        },
    );
    let source = &db.config.sources[0];
    let reader = db.reader().await;
    let status = Arc::new(BuildStatus::new(10, 12));
    crate::memory::build::generate_auto_into(
        source,
        &reader,
        status.clone(),
        crate::memory::Start::default(),
    )
    .await
    .expect("a crash the build retries, not a failure");
    let view = status.view();
    assert_eq!(view.state, Phase::Done);
    assert_eq!(view.recovery.panics, 1);
    assert_eq!(
        layers_at(&db.store(0), PARIS.0, PARIS.1, 12)["it_wp_parks"][0]["name"],
        "Luxembourg"
    );
}

#[tokio::test]
async fn a_panicking_tile_job_leaves_the_build_alive() {
    use crate::memory::plan::{test::set, test::Override};
    use crate::memory::status::{BuildStatus, Mode, Phase};
    let Some(db) = TestDb::new(
        "it_panic",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {}), (2, 'Yoyogi', {});",
            square(PARIS.0, PARIS.1, 0.002),
            square(WEST.0, WEST.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_panic"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 13
generation_backend = "on_demand"
[sources.memory]
prebuild_max_zoom = 11

[[sources.layers]]
name = "it_pa_parks"
schema = "it_panic"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let source = &db.config.sources[0];
    let reader = db.reader().await;
    let m = crate::metrics::metrics();
    let paris = tile_at(PARIS.0, PARIS.1, 11);
    let tokyo = tile_at(WEST.0, WEST.1, 10);
    let fresh = || {
        let path = db.dir.join("out.mbtiles");
        let store = MbtilesStore::create(&path.to_string_lossy()).unwrap();
        store.write_default_metadata("it_panic", "test").unwrap();
        // On-demand renders keep to the bounds.
        store.set_metadata("bounds", "-180,-85,180,85").unwrap();
        Arc::new(Mutex::new(store))
    };
    let build = |store: Arc<Mutex<MbtilesStore>>| {
        let reader = reader.clone();
        async move {
            let status = Arc::new(BuildStatus::new(10, 11));
            crate::memory::prebuild(source, &reader, store, status.clone())
                .await
                .unwrap();
            status.view()
        }
    };

    // In memory: the job panics twice; the tile is rendered on its own.
    set(
        "it_panic",
        Override {
            panic_tile: Some(paris),
            panic_times: 2,
            ..Override::default()
        },
    );
    let store = fresh();
    let view = build(store.clone()).await;
    assert_eq!((view.state, view.mode), (Phase::Done, Mode::Memory));
    assert_eq!(view.recovery.panics, 2);
    assert_eq!(view.tiles, 4);
    let built = store
        .lock()
        .await
        .get_tile(paris.z, paris.x, paris.y)
        .unwrap()
        .expect("the tile");
    let rendered = render_tile(source, &reader, &paris).await.unwrap().unwrap();
    assert_eq!(features(&built), features(&rendered));
    assert_eq!(
        m.memory_tile_panics.with(&["it_panic", "per_tile"]).get(),
        1
    );

    // In memory, and its render from PostGIS panicking twice too: that tile
    // is left out, the tiles below it aren't.
    let paris10 = tile_at(PARIS.0, PARIS.1, 10);
    set(
        "it_panic",
        Override {
            panic_tile: Some(paris10),
            panic_times: 4,
            ..Override::default()
        },
    );
    let skipped = m.memory_tile_panics.with(&["it_panic", "skipped"]).get();
    let store = fresh();
    let view = build(store.clone()).await;
    assert_eq!((view.state, view.mode), (Phase::Done, Mode::Memory));
    assert_eq!(view.recovery.panics, 4);
    assert_eq!(view.tiles, 3);
    let held = store.lock().await;
    assert!(held
        .get_tile(paris10.z, paris10.x, paris10.y)
        .unwrap()
        .is_none());
    assert!(held.get_tile(paris.z, paris.x, paris.y).unwrap().is_some());
    drop(held);
    assert_eq!(
        m.memory_tile_panics.with(&["it_panic", "skipped"]).get(),
        skipped + 1
    );

    // Tile by tile: once, tried again; twice, left out.
    for (times, outcome, tiles) in [(1, "retried", 4), (2, "skipped", 3)] {
        set(
            "it_panic",
            Override {
                limit_bytes: Some(1),
                panic_tile: Some(tokyo),
                panic_times: times,
                ..Override::default()
            },
        );
        let store = fresh();
        let view = build(store.clone()).await;
        assert_eq!((view.state, view.mode), (Phase::Done, Mode::PerTile));
        assert_eq!(view.recovery.panics, u64::from(times));
        assert_eq!(store.lock().await.tile_count().unwrap(), tiles, "{outcome}");
        assert_eq!(
            m.memory_tile_panics.with(&["it_panic", outcome]).get(),
            if outcome == "skipped" { 2 } else { 1 }
        );
    }

    // A request: 500 for it, the next one answered.
    let z12 = tile_at(PARIS.0, PARIS.1, 12);
    set(
        "it_panic",
        Override {
            panic_tile: Some(z12),
            panic_times: 1,
            ..Override::default()
        },
    );
    let registry = crate::registry::tests::registry_for(
        &db.config,
        HashMap::from([("it_panic".to_string(), fresh())]),
    );
    let router = crate::server::build_server(
        &Arc::new(db.config.clone()),
        registry,
        None,
        None,
        Some(Arc::new(crate::ondemand::Renderer::new(2))),
    )
    .unwrap()
    .into_router();
    let get = |uri: String| {
        let router = router.clone();
        async move {
            use tower::ServiceExt;
            router
                .oneshot(
                    axum::http::Request::get(uri)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }
    };
    let uri = format!("/it_panic/12/{}/{}.pbf", z12.x, z12.y);
    let _panics = crate::metrics::REQUEST_PANICS_TEST_LOCK.lock().await;
    let before = m.tile_request_panics.get().get();
    assert_eq!(
        get(uri.clone()).await,
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(m.tile_request_panics.get().get(), before + 1);
    assert_eq!(get(uri).await, axum::http::StatusCode::OK);
}

/// The child side of [`a_killed_prebuild_starts_over_a_step_down`]: with
/// `TILEFEED_CRASH_CHILD` naming its instructions, it serves the admin API
/// over a cache directory a killed process may have left, PUTs a source
/// with a pre-build, and either waits to be killed or waits for the build
/// and reports it. Without, it does nothing.
#[tokio::test]
#[ignore = "run in a process of its own by a_killed_prebuild_starts_over_a_step_down"]
async fn crash_child() {
    use crate::memory::plan::{test::set, test::Override};
    let Ok(spec) = std::env::var("TILEFEED_CRASH_CHILD") else {
        return;
    };
    // Its log is the parent's to read.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
        .with_writer(std::io::stderr)
        .try_init();
    let spec: serde_json::Value = serde_json::from_slice(&std::fs::read(spec).unwrap()).unwrap();
    let text = |key: &str| spec[key].as_str().unwrap().to_string();
    let mut config = load_config(&text("config")).unwrap();
    config.sources.clear();
    let id = text("id");
    set(
        &id,
        Override {
            limit_bytes: Some(1),
            render_delay_ms: spec["delay_ms"].as_u64().unwrap(),
            ..Override::default()
        },
    );
    let h = crate::admin::tests::Harness::at(config, PathBuf::from(text("dir")), true);
    let (status, body) = h.put(&id, spec["definition"].clone()).await;
    assert!(status.is_success(), "{body}");
    let live = h.registry.get(&id).unwrap();
    let build = live.build_status().unwrap();
    if spec["mode"] == "hold" {
        std::future::pending::<()>().await;
    }
    let view = finished(&build).await;
    let store = live.store.lock().await;
    store.checkpoint().unwrap();
    std::fs::copy(
        &live.config.mbtiles_path,
        format!("{}.mbtiles", text("report")),
    )
    .unwrap();
    std::fs::write(text("report"), serde_json::to_vec(&view).unwrap()).unwrap();
}

/// A pre-build killed with SIGKILL mid-way: the restart removes its work
/// file (the data may have changed meanwhile), and a re-PUT of the same
/// definition finds the attempt that didn't finish in its journal, steps
/// down, builds afresh and draws what native draws.
#[cfg(unix)]
#[tokio::test]
async fn a_killed_prebuild_starts_over_a_step_down() {
    let sources = format!(
        r#"
[[sources]]
name = "it_kill_native"
mbtiles_path = "{{dir}}/native.mbtiles"
min_zoom = 8
max_zoom = 13
generation_backend = "native"

[[sources.layers]]
name = "it_kill_pois"
schema = "it_kill"
table = "pois"

[[sources.layers]]
name = "it_kill_parks"
schema = "it_kill"
table = "parks"
properties = ["name", "area"]

{ADMIN_ONLY}"#
    );
    let Some(db) = TestDb::new("it_kill", MIXED_DATA, &sources).await else {
        return;
    };
    db.generate().await;
    // Thinning depends on the max zoom: the same, compared where pre-built.
    let mut native = all_features(&db.store(0));
    native.retain(|(z, _, _), _| *z <= 11);
    let admin = db.dir.join("admin");
    std::fs::create_dir_all(&admin).unwrap();
    let definition = serde_json::json!({
        "generation_backend": "on_demand",
        "min_zoom": 8,
        "max_zoom": 13,
        "memory": { "prebuild_max_zoom": 11 },
        "layers": [
            { "name": "it_kill_pois", "schema": "it_kill", "table": "pois" },
            { "name": "it_kill_parks", "schema": "it_kill", "table": "parks",
              "properties": ["name", "area"] },
        ],
    });
    let report = db.dir.join("report.json");
    let log = db.dir.join("child.log");
    let run = |mode: &str, delay_ms: u64| {
        let spec = db.dir.join(format!("{mode}.json"));
        std::fs::write(
            &spec,
            serde_json::json!({
                "config": db.dir.join("config.toml"),
                "dir": admin,
                "id": "it-kill",
                "definition": definition,
                "mode": mode,
                "delay_ms": delay_ms,
                "report": report,
            })
            .to_string(),
        )
        .unwrap();
        let out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pg_tests::crash_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TILEFEED_CRASH_CHILD", &spec)
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap()
    };
    let child_log = || std::fs::read_to_string(&log).unwrap_or_default();
    let builds = admin.join("builds");
    let work_file = || {
        std::fs::read_dir(&builds)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "prebuild"))
    };
    let units_in = |path: &std::path::Path| -> i64 {
        let conn =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        conn.query_row("SELECT COUNT(*) FROM tilefeed_build_units", [], |r| {
            r.get(0)
        })
        .unwrap_or(0)
    };

    // A slow build, tile by tile: killed once a few units are committed.
    let mut child = run("hold", 300);
    let started = std::time::Instant::now();
    let (work, units) = loop {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("the child exited ({status}):\n{}", child_log());
        }
        assert!(
            started.elapsed() < Duration::from_secs(90),
            "no units committed:\n{}",
            child_log()
        );
        if let Some(work) = work_file() {
            let units = units_in(&work);
            if units >= 4 {
                break (work, units);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    child.kill().unwrap(); // SIGKILL
    child.wait().unwrap();
    let journal: serde_json::Value =
        serde_json::from_slice(&std::fs::read(crate::memory::crash::journal_path(&work)).unwrap())
            .unwrap();
    assert_eq!(journal["state"], "running", "{journal}");
    assert_eq!(journal["attempt"], 1);

    // Restarted, the same definition PUT again.
    let status = run("finish", 0).wait().unwrap();
    assert!(status.success(), "the child failed:\n{}", child_log());
    let view: serde_json::Value = serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    assert_eq!(view["state"], "done", "{view}");
    let recovery = &view["recovery"];
    assert_eq!(recovery["attempt"], 2, "{view}");
    assert_eq!(recovery["crashes"], 1, "{view}");
    assert_eq!(recovery["step"], "fewer_jobs", "{view}");
    // Its work file was removed at startup, not resumed: the data may have
    // changed while the process was down.
    assert!(units > 0);
    assert_eq!(recovery["resumed_units"], 0, "{view}");
    let log = child_log();
    assert!(log.contains("did not finish (attempt 1"), "{log}");
    assert!(log.contains("pre-builds start afresh"), "{log}");
    let served =
        all_features(&MbtilesStore::open(&format!("{}.mbtiles", report.display())).unwrap());
    assert_same_features(&native, &served, "the pre-build after the kill");
    assert_eq!(view["tiles"].as_u64().unwrap() as usize, served.len());
    assert!(!work.exists());
    assert!(!crate::memory::crash::journal_path(&work).exists());
}

// --- Files built elsewhere, served by admin sources --------------------------

/// What a builder process separate from `serve` does: a config of its own
/// with one `auto` source on its own `database` settings, `tilefeed
/// generate`'s path (`generate_all_sources`) into `work/out.mbtiles`, then the
/// finished file moved to `to`. Zooms 10–12, as `on_demand_source`.
async fn build_elsewhere(db: &TestDb, schema: &str, layers: &[(&str, &str)], to: &std::path::Path) {
    let work = db.dir.join(format!(
        "build-{}",
        to.file_stem().unwrap().to_string_lossy()
    ));
    std::fs::create_dir_all(&work).unwrap();
    let out = work.join("out.mbtiles");
    let mut toml = format!(
        "{}\n[[sources]]\nname = \"build\"\nmbtiles_path = {:?}\nmin_zoom = 10\nmax_zoom = 12\n\
         generation_backend = \"auto\"\n\n[sources.database]\nstatement_timeout_ms = 600000\n\
         application_name = \"tile-build-test\"\n",
        database_toml().unwrap(),
        out.to_str().unwrap()
    );
    for (name, table) in layers {
        toml.push_str(&format!(
            "\n[[sources.layers]]\nname = {name:?}\nschema = {schema:?}\ntable = {table:?}\n"
        ));
    }
    let path = work.join("job.toml");
    std::fs::write(&path, toml).unwrap();
    let job = load_config(path.to_str().unwrap()).expect("builder config");
    let reader = PostgisReader::connect(&job.database).await.unwrap();
    crate::generate_all_sources(&job, &reader, &create_event_bus(), true, Default::default())
        .await
        .expect("generate");
    // Finished and closed: moving the file alone moves every tile.
    for companion in ["-wal", "-shm", "-journal"] {
        let path = format!("{}{companion}", out.display());
        assert!(!std::path::Path::new(&path).exists(), "{path} left behind");
    }
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::rename(&out, to).unwrap();
}

/// The admin definition serving a file `build_elsewhere` built: the same
/// layers and zooms, `auto`, `mbtiles_path` relative to `files_dir`.
fn built_source(
    schema: &str,
    layers: &[(&str, &str)],
    mbtiles_path: &str,
    channel: &str,
) -> serde_json::Value {
    let mut definition = on_demand_source(
        schema,
        layers,
        serde_json::json!({ "channel": channel, "mbtiles_path": mbtiles_path }),
    );
    definition["generation_backend"] = serde_json::json!("auto");
    definition
}

/// Every tile of an MBTiles (raw, by TMS row) and some of its metadata.
type FileContents = (BTreeMap<(u8, u32, u32), Vec<u8>>, Vec<Option<String>>);

/// Every tile of the MBTiles at `path` and its metadata, read through a
/// connection of its own.
fn file_contents(path: &std::path::Path) -> FileContents {
    let store = MbtilesStore::open(path.to_str().unwrap()).unwrap();
    let tiles = store
        .all_tile_coords()
        .unwrap()
        .into_iter()
        .map(|(z, x, y)| ((z, x, y), store.get_tile_raw_tms(z, x, y).unwrap().unwrap()))
        .collect();
    let metadata = ["name", "format", "minzoom", "maxzoom", "bounds", "json"]
        .iter()
        .map(|k| store.get_metadata(k).unwrap())
        .collect();
    (tiles, metadata)
}

/// The `name` of the first `layer` feature at `at`, z12, in the MBTiles at
/// `path` (read through a connection of its own, so from the file itself).
fn name_in_file(path: &std::path::Path, layer: &str, at: (f64, f64)) -> Option<String> {
    let store = MbtilesStore::open(path.to_str().unwrap()).unwrap();
    layers_at(&store, at.0, at.1, 12)
        .get(layer)
        .and_then(|f| f.first())
        .map(|p| p["name"].clone())
}

/// Wait until the file at `path` has `want` at `at`.
async fn file_reaches(path: &std::path::Path, layer: &str, at: (f64, f64), want: &str) {
    let reached = tokio::time::timeout(Duration::from_secs(20), async {
        while name_in_file(path, layer, at).as_deref() != Some(want) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        reached.is_ok(),
        "the file never had {want:?}: {:?}",
        name_in_file(path, layer, at)
    );
}

/// A file `generate` built in a separate step, moved into `files_dir`, is
/// served by an admin source PUT with a file-backed backend: the PUT opens it
/// as it is (it neither regenerates nor rewrites it), and a NOTIFY then
/// updates its tiles, in the file.
#[tokio::test]
async fn an_admin_source_serves_a_file_built_elsewhere_and_takes_its_updates() {
    let Some(db) = TestDb::new(
        "it_built",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_built_parks', '', 'it_built');",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let layers = [("it_built_parks", "parks")];
    let files = db.dir.join("files");
    let file = files.join("tiles/it-built-1.mbtiles");
    build_elsewhere(&db, "it_built", &layers, &file).await;
    // A row added after the build, without a notification: a PUT that
    // regenerated the file would draw it.
    db.exec(&format!(
        "SET session_replication_role = replica;
         INSERT INTO parks VALUES (2, 'Unheard', {});
         SET session_replication_role = DEFAULT;",
        square(WEST.0, WEST.1, 0.002)
    ))
    .await;
    let built = file_contents(&file);
    assert!(!built.0.is_empty(), "the build wrote tiles");

    let mut d = Dynamic::with_files_dir(&db, &files);
    let (status, body) =
        d.h.put(
            "it-built",
            built_source("it_built", &layers, "tiles/it-built-1.mbtiles", "it_built"),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    assert_eq!(
        body["source"]["definition"]["mbtiles_path"],
        "tiles/it-built-1.mbtiles"
    );
    assert_eq!(
        std::path::PathBuf::from(&d.h.registry.get("it-built").unwrap().config.mbtiles_path),
        std::fs::canonicalize(&file).unwrap()
    );
    // Opened as it was: not regenerated, not rewritten
    assert!(file_contents(&file) == built, "the PUT changed the file");
    assert_eq!(
        d.name_at("it-built", "it_built_parks", PARIS).await,
        "Luxembourg"
    );
    assert_eq!(d.tile("it-built", WEST, 12).await, None, "never drawn");

    d.listening(&["it_built"]).await;
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    next_update(&mut d.rx, "it-built").await;
    assert_eq!(
        name_in_file(&file, "it_built_parks", PARIS).as_deref(),
        Some("Jardin"),
        "the update is in the file"
    );
    assert_eq!(
        d.name_at("it-built", "it_built_parks", PARIS).await,
        "Jardin"
    );

    // Removed, the source leaves its file
    assert_eq!(
        d.h.delete("it-built").await,
        axum::http::StatusCode::NO_CONTENT
    );
    assert!(file.exists());
}

/// An on-demand source replaced by the file built for it (the swap of a tile
/// build): once the PUT has returned and the new definition shows, a NOTIFY
/// sent at once reaches the file. The on-demand render cache stays in the
/// cache directory with `files_dir` set.
#[tokio::test]
async fn a_notify_right_after_an_on_demand_source_is_replaced_by_its_file_reaches_the_file() {
    let Some(db) = TestDb::new(
        "it_swap",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_swap_parks', '', 'it_swap');",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let layers = [("it_swap_parks", "parks")];
    let files = db.dir.join("files");
    let mut d = Dynamic::with_files_dir(&db, &files);
    let channel = serde_json::json!({ "channel": "it_swap" });
    let (status, body) =
        d.h.put("it-swap", on_demand_source("it_swap", &layers, channel))
            .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    assert_eq!(
        d.name_at("it-swap", "it_swap_parks", PARIS).await,
        "Luxembourg"
    );
    let render_cache =
        std::path::PathBuf::from(&d.h.registry.get("it-swap").unwrap().config.mbtiles_path);
    assert!(render_cache.starts_with(d.h.dir.join("on_demand")));
    // On demand, it takes edits (its update worker is running from here on)
    d.listening(&["it_swap"]).await;
    db.exec("UPDATE parks SET name = 'On demand' WHERE id = 1")
        .await;
    next_update(&mut d.rx, "it-swap").await;
    assert_eq!(
        d.name_at("it-swap", "it_swap_parks", PARIS).await,
        "On demand"
    );

    let file = files.join("it-swap-1.mbtiles");
    build_elsewhere(&db, "it_swap", &layers, &file).await;
    let (status, body) =
        d.h.put(
            "it-swap",
            built_source("it_swap", &layers, "it-swap-1.mbtiles", "it_swap"),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["result"], "replaced");
    // The confirmation a builder waits for: the new definition is live
    let (_, view) = d.h.get("/admin/sources/it-swap").await;
    assert_eq!(view["definition"]["generation_backend"], "auto");
    assert_eq!(view["definition"]["mbtiles_path"], "it-swap-1.mbtiles");

    db.exec("UPDATE parks SET name = 'Right after' WHERE id = 1")
        .await;
    file_reaches(&file, "it_swap_parks", PARIS, "Right after").await;
    assert_eq!(
        d.name_at("it-swap", "it_swap_parks", PARIS).await,
        "Right after"
    );
    assert!(!render_cache.exists(), "the render cache went with it");
}

/// An update batch running on the on-demand definition while the built file
/// replaces it is applied again to the file: the batch is held inside its
/// first query (the table locked) across the PUT.
#[tokio::test]
async fn an_update_in_flight_while_on_demand_is_replaced_by_its_file_reaches_the_file() {
    let Some(db) = TestDb::new(
        "it_inflight",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let layers = [("it_inflight_parks", "parks")];
    let files = db.dir.join("files");
    let d = Dynamic::with_files_dir(&db, &files);
    let channel = serde_json::json!({ "channel": "it_inflight" });
    let (status, body) =
        d.h.put(
            "it-inflight",
            on_demand_source("it_inflight", &layers, channel),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    d.listening(&["it_inflight"]).await;
    let file = files.join("it-inflight-1.mbtiles");
    build_elsewhere(&db, "it_inflight", &layers, &file).await;
    let on_demand = d.h.registry.get("it-inflight").unwrap();

    // A transaction that holds the table, with the change in it.
    let tls = crate::pgtls::make_tls_connector(&db.config.database).unwrap();
    let (holder, connection) = db.config.database.pg_config().connect(tls).await.unwrap();
    tokio::spawn(connection);
    holder
        .batch_execute(
            "BEGIN;
             LOCK TABLE it_inflight.parks IN ACCESS EXCLUSIVE MODE;
             SET LOCAL session_replication_role = replica;
             UPDATE it_inflight.parks SET name = 'In flight' WHERE id = 1;",
        )
        .await
        .unwrap();
    // Its notification, sent now (no trigger: the only one there is).
    db.exec(r#"SELECT pg_notify('it_inflight', '{"layer": "it_inflight_parks", "id": 1}')"#)
        .await;
    // The batch is in its first query, on the on-demand definition.
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting: i64 = db
                .client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE wait_event_type = 'Lock' AND query LIKE '%it_inflight%'
                       AND pid <> pg_backend_pid()",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waiting > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the update batch never queried");

    let (status, body) =
        d.h.put(
            "it-inflight",
            built_source(
                "it_inflight",
                &layers,
                "it-inflight-1.mbtiles",
                "it_inflight",
            ),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert!(on_demand.is_retired());
    drop(on_demand);
    assert_eq!(
        name_in_file(&file, "it_inflight_parks", PARIS).as_deref(),
        Some("Luxembourg")
    );
    holder.batch_execute("COMMIT").await.unwrap();

    file_reaches(&file, "it_inflight_parks", PARIS, "In flight").await;
    assert_eq!(
        d.name_at("it-inflight", "it_inflight_parks", PARIS).await,
        "In flight"
    );
}

// --- statement_timeout and application_name ---------------------------------

/// `statement_timeout` (as `SHOW` gives it) and `application_name` (as
/// `pg_stat_activity` shows it to another session) of `client`'s connection.
async fn session_settings(db: &TestDb, client: &deadpool_postgres::Object) -> (String, String) {
    let pid: i32 = client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let timeout: String = client
        .query_one("SHOW statement_timeout", &[])
        .await
        .unwrap()
        .get(0);
    let name: String = db
        .client
        .query_one(
            "SELECT application_name FROM pg_stat_activity WHERE pid = $1",
            &[&pid],
        )
        .await
        .unwrap()
        .get(0);
    (timeout, name)
}

fn settings(timeout: &str, name: &str) -> (String, String) {
    (timeout.to_string(), name.to_string())
}

/// `statement_timeout_ms` and `application_name` reach the server on every
/// connection tilefeed opens: `[database]`'s (generate's reader), a config
/// source's own database (its generation reader, inheriting what it leaves
/// out), a source pool (where an explicit timeout replaces
/// `query_timeout_secs`), and an admin source's pool.
#[tokio::test]
async fn statement_timeout_and_application_name_reach_the_server() {
    let Some(db) = TestDb::new(
        "it_session",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let mut config = db.config.clone();
    config.database.statement_timeout_ms = Some(600_000);
    config.database.application_name = Some("it-session-default".into());
    config.validate().unwrap();

    // `generate`'s reader on [database]
    let reader = PostgisReader::connect(&config.database).await.unwrap();
    assert_eq!(
        session_settings(&db, &reader.client().await.unwrap()).await,
        settings("10min", "it-session-default")
    );

    // A config source's own database, through its generation reader
    let source = |database: serde_json::Value| -> crate::config::SourceConfig {
        serde_json::from_value(serde_json::json!({
            "name": "it_session_own",
            "mbtiles_path": db.dir.join("own.mbtiles"),
            "min_zoom": 0,
            "max_zoom": 1,
            "database": database,
            "layers": [{ "name": "it_session_parks", "schema": "it_session", "table": "parks" }],
        }))
        .unwrap()
    };
    let own = source(serde_json::json!({
        "statement_timeout_ms": 90_000,
        "application_name": "tile-build-7",
    }));
    own.validate().unwrap();
    let reader = crate::generation_reader(&config, &own).unwrap().unwrap();
    assert_eq!(
        session_settings(&db, &reader.client().await.unwrap()).await,
        settings("90s", "tile-build-7")
    );
    let inherits = source(serde_json::json!({}));
    let reader = crate::generation_reader(&config, &inherits)
        .unwrap()
        .unwrap();
    assert_eq!(
        session_settings(&db, &reader.client().await.unwrap()).await,
        settings("10min", "it-session-default")
    );

    // Source pools: query_timeout_secs unless the database sets its own
    let pools = crate::pools::Pools::new(&config.source_pools);
    let plain = pools.get(&db.config.database).unwrap();
    assert_eq!(
        session_settings(&db, &plain.reader.client().await.unwrap()).await,
        settings("30s", "")
    );
    let tenant = crate::config::SourceDatabaseConfig {
        statement_timeout_ms: Some(5_000),
        application_name: Some("tenant-7".into()),
        ..Default::default()
    }
    .resolve(&db.config.database)
    .unwrap();
    let pool = pools.get(&tenant).unwrap();
    assert!(!Arc::ptr_eq(&pool, &plain), "other settings, another pool");
    assert_eq!(
        session_settings(&db, &pool.reader.client().await.unwrap()).await,
        settings("5s", "tenant-7")
    );
    // [database]'s timeout (raised for long generations) doesn't reach source
    // pools: a config source's, and an admin source's without a `database`.
    let pool = crate::source_pool(&config, &pools, &inherits)
        .unwrap()
        .unwrap();
    assert_eq!(
        session_settings(&db, &pool.reader.client().await.unwrap()).await,
        settings("30s", "it-session-default")
    );
    let h = crate::admin::tests::Harness::new(config.clone());
    let (status, body) = h
        .put(
            "it-session-plain",
            on_demand_source(
                "it_session",
                &[("it_session_parks", "parks")],
                serde_json::json!({}),
            ),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    let live = h.registry.get("it-session-plain").unwrap();
    assert_eq!(
        session_settings(
            &db,
            &live.pool.as_ref().unwrap().reader.client().await.unwrap()
        )
        .await,
        settings("30s", "it-session-default")
    );

    // An admin source's pool, from its definition
    let d = Dynamic::start(&db);
    let (status, body) =
        d.h.put(
            "it-session",
            on_demand_source(
                "it_session",
                &[("it_session_parks", "parks")],
                serde_json::json!({
                    "database": { "statement_timeout_ms": 45_000, "application_name": "it-session-admin" },
                }),
            ),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    assert_eq!(
        body["source"]["definition"]["database"]["application_name"],
        "it-session-admin"
    );
    let live = d.h.registry.get("it-session").unwrap();
    let pool = live.pool.as_ref().unwrap();
    assert_eq!(
        session_settings(&db, &pool.reader.client().await.unwrap()).await,
        settings("45s", "it-session-admin")
    );
}

// --- `[database]` passwords ------------------------------------------------

/// `database_toml()` without the lines setting `keys`.
fn database_toml_without(keys: &[&str]) -> String {
    database_toml()
        .unwrap()
        .lines()
        .filter(|line| !keys.iter().any(|k| line.starts_with(&format!("{k} = "))))
        .map(|line| format!("{line}\n"))
        .collect()
}

/// A `tilefeed generate` job with `database` as its `[database]` table and
/// one native source drawing `schema.parks`, its `[sources.database]` table
/// being `own` (none when empty); loaded as `generate` loads it, generated
/// through `generate`'s path, and the park's features at z12 returned.
async fn generate_job(db: &TestDb, schema: &str, database: &str, own: &str) -> usize {
    let out = db.dir.join(format!("{schema}.mbtiles"));
    let own = if own.is_empty() {
        String::new()
    } else {
        format!("[sources.database]\n{own}\n")
    };
    let toml = format!(
        "{database}\n[[sources]]\nname = {schema:?}\nmbtiles_path = {:?}\nmin_zoom = 10\n\
         max_zoom = 12\ngeneration_backend = \"native\"\n\n{own}\n[[sources.layers]]\n\
         name = \"{schema}_parks\"\nschema = {schema:?}\ntable = \"parks\"\n",
        out.to_str().unwrap()
    );
    let path = db.dir.join(format!("{schema}.toml"));
    std::fs::write(&path, toml).unwrap();
    let job = load_config(path.to_str().unwrap()).expect("job config");
    let reader = crate::default_generation_reader(&job, false)
        .await
        .expect("[database] reader");
    crate::generate_all_sources(&job, &reader, &create_event_bus(), true, Default::default())
        .await
        .expect("generate");
    let store = MbtilesStore::open(out.to_str().unwrap()).unwrap();
    layers_at(&store, PARIS.0, PARIS.1, 12)
        .get(&format!("{schema}_parks"))
        .map_or(0, Vec::len)
}

async fn parks_db(schema: &str) -> Option<TestDb> {
    TestDb::new(
        schema,
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        ADMIN_ONLY,
    )
    .await
}

/// A builder's job where every source has its own `database` (its password
/// from `password_env`) needs nothing from `[database]`: `generate` must not
/// connect through it. Here it couldn't: no password and no such database.
#[tokio::test]
async fn generate_with_every_source_on_its_own_database_never_connects_default() {
    let schema = "it_dbpass_own";
    let Some(db) = parks_db(schema).await else {
        return;
    };
    // A variable no other test sets.
    let var = "TILEFEED_TEST_PG_OWN_DATABASE_PASSWORD";
    std::env::set_var(var, &db.config.database.password);
    let database = format!(
        "{}password = \"\"\ndbname = \"tilefeed_no_such_database\"\n",
        database_toml_without(&["password", "dbname"])
    );
    let own = format!(
        "dbname = {:?}\npassword_env = \"{var}\"",
        db.config.database.dbname
    );
    assert_eq!(generate_job(&db, schema, &database, &own).await, 1);
}

/// `[database] password_env` instead of `password`: the job connects with
/// the variable's value.
#[tokio::test]
async fn database_password_env_connects() {
    let schema = "it_dbpass_env";
    let Some(db) = parks_db(schema).await else {
        return;
    };
    let var = "TILEFEED_TEST_PG_DATABASE_PASSWORD_ENV";
    std::env::set_var(var, &db.config.database.password);
    let database = format!(
        "{}password_env = \"{var}\"\n",
        database_toml_without(&["password"])
    );
    assert_eq!(generate_job(&db, schema, &database, "").await, 1);
}

// --- Catching up after the listener reconnects ---

/// End the listener's connection from the server's side, as a database
/// restart or a dropped network would, and wait until its backend is gone
/// and the listener knows it. `channel` is a prefix of the channels it
/// LISTENs on (its last query is one of those LISTENs).
async fn kill_listener(db: &TestDb, registry: &crate::registry::Registry, channel: &str) {
    for _ in 0..500 {
        if registry.listener.is_connected() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        registry.listener.is_connected(),
        "the listener never connected"
    );
    let pattern = format!("LISTEN \"{channel}%");
    let rows = db
        .client
        .query(
            "SELECT pid, pg_terminate_backend(pid) FROM pg_stat_activity
             WHERE query LIKE $1 AND pid <> pg_backend_pid()",
            &[&pattern],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "one listener on {channel}*");
    let pid: i32 = rows[0].get(0);
    for _ in 0..500 {
        let gone = db
            .client
            .query_one(
                "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)",
                &[&pid],
            )
            .await
            .unwrap()
            .get::<_, bool>(0);
        if gone && !registry.listener.is_connected() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the listener's backend {pid} is still there");
}

/// Wait (up to 30s) until each of `sources` has caught up after a
/// reconnect: an update without `areas` (on-demand drop, redraw) or a
/// generation (regeneration). The tiles the test reads next tell whether
/// they did.
async fn caught_up(rx: &mut EventRx, sources: &[&str]) {
    let mut waiting: BTreeSet<&str> = sources.iter().copied().collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !waiting.is_empty() {
        let Ok(event) = tokio::time::timeout_at(deadline, rx.recv()).await else {
            eprintln!("{waiting:?} didn't catch up within 30s");
            return;
        };
        let event = event.expect("event bus closed").event;
        let done = match &event {
            TileEvent::UpdateComplete { source, areas, .. } if areas.is_empty() => source,
            TileEvent::GenerateComplete { source, .. } => source,
            _ => continue,
        };
        waiting.remove(done.as_str());
    }
}

/// The production listener over `db`'s config sources, each writing through
/// the store it is given.
fn listen_to_config_sources(
    db: &TestDb,
    stores: HashMap<String, Arc<Mutex<MbtilesStore>>>,
) -> (
    Arc<crate::registry::Registry>,
    EventRx,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let registry = crate::registry::tests::registry_for(&db.config, stores);
    let bus = create_event_bus();
    let rx = bus.subscribe();
    let listener = tokio::spawn(start_listener(
        Arc::new(db.config.clone()),
        registry.clone(),
        UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        },
    ));
    (registry, rx, listener)
}

fn names_at(store: &MbtilesStore, layer: &str, (lon, lat): (f64, f64), z: u8) -> BTreeSet<String> {
    layers_at(store, lon, lat, z)
        .get(layer)
        .map(|f| f.iter().map(|p| p["name"].clone()).collect())
        .unwrap_or_default()
}

/// Notifications sent while the listener is disconnected are lost. Once it
/// is back, on-demand sources drop what they rendered (store and tile cache)
/// and widen `bounds` to the data, so the next request draws rows written
/// meanwhile, outside the old bounds too; a source added through the admin
/// API while nothing listened catches up as well; and notifications work
/// again after.
#[tokio::test]
async fn on_demand_sources_catch_up_after_the_listener_reconnects() {
    let Some(db) = TestDb::new(
        "it_rc_od",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('parks', '', 'it_rc_od_a');
             CREATE TABLE lakes (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO lakes VALUES (1, 'Before', {park});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON lakes
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('lakes', '', 'it_rc_od_b');",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let mut d = Dynamic::start(&db);
    let (status, body) =
        d.h.put(
            "rc-parks",
            on_demand_source(
                "it_rc_od",
                &[("parks", "parks")],
                serde_json::json!({ "channel": "it_rc_od_a" }),
            ),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    d.listening(&["it_rc_od_a"]).await;
    // Rendered, stored and cached
    assert_eq!(d.name_at("rc-parks", "parks", PARIS).await, "Luxembourg");
    assert_eq!(d.tile("rc-parks", TOKYO, 12).await, None, "outside bounds");

    kill_listener(&db, &d.h.registry, "it_rc_od_").await;
    // While nothing listens: a rename, a row far outside the bounds, and a
    // new source whose tile is rendered and then changes.
    db.exec(&format!(
        "UPDATE parks SET name = 'Jardin' WHERE id = 1;
         INSERT INTO parks VALUES (2, 'Yoyogi', {});",
        square(TOKYO.0, TOKYO.1, 0.002)
    ))
    .await;
    let (status, body) =
        d.h.put(
            "rc-lakes",
            on_demand_source(
                "it_rc_od",
                &[("lakes", "lakes")],
                serde_json::json!({ "channel": "it_rc_od_b" }),
            ),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    assert_eq!(d.name_at("rc-lakes", "lakes", PARIS).await, "Before");
    db.exec("UPDATE lakes SET name = 'After' WHERE id = 1")
        .await;
    assert!(
        !d.h.registry.listener.is_connected(),
        "the listener came back too soon for this test"
    );
    // Still the old tiles until it is back
    assert_eq!(d.name_at("rc-parks", "parks", PARIS).await, "Luxembourg");

    caught_up(&mut d.rx, &["rc-parks", "rc-lakes"]).await;
    d.listening(&["it_rc_od_a", "it_rc_od_b"]).await;
    assert_eq!(d.name_at("rc-parks", "parks", PARIS).await, "Jardin");
    // `bounds` widens in the background, then the cache is cleared again.
    let mut tokyo = None;
    for _ in 0..100 {
        tokyo = d.tile("rc-parks", TOKYO, 12).await;
        if tokyo.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(tokyo.expect("a tile")["parks"][0]["name"], "Yoyogi");
    assert_eq!(d.name_at("rc-lakes", "lakes", PARIS).await, "After");
    let refreshed = crate::metrics::metrics()
        .reconnect_refreshes
        .with(&["rc-parks", "dropped"])
        .get();
    assert!(refreshed >= 1);

    // Notifications are applied again
    db.exec("UPDATE parks SET name = 'Jardin 2' WHERE id = 1")
        .await;
    // Past the widening's own event (no areas)
    while next_update(&mut d.rx, "rc-parks").await.is_empty() {}
    assert_eq!(d.name_at("rc-parks", "parks", PARIS).await, "Jardin 2");

    drop(d);
    db.exec("DROP SCHEMA it_rc_od CASCADE").await;
}

/// At the listener's first connection, an on-demand source drops only the
/// tiles it rendered before (nothing listened yet, and no attempt failed): a
/// row changed meanwhile is drawn as it is now, from the store and the tile
/// cache. Tiles it didn't render (an earlier run's, as `serve
/// --skip-generate` serves them) stay, nothing catches up as after a
/// reconnect, and a source that rendered nothing sends no event.
#[tokio::test]
async fn only_tiles_rendered_before_the_first_connection_are_dropped() {
    let Some(db) = TestDb::new(
        "it_fc",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('parks', '', 'it_fc_a');",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let mut d = Dynamic::unheard(crate::admin::tests::Harness::new(db.config.clone()));
    let kept = tile_at(TOKYO.0, TOKYO.1, 12);
    for id in ["fc-parks", "fc-quiet"] {
        let (status, body) =
            d.h.put(
                id,
                on_demand_source(
                    "it_fc",
                    &[("parks", "parks")],
                    serde_json::json!({ "channel": "it_fc_a" }),
                ),
            )
            .await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
        // A tile it didn't render
        let live = d.h.registry.get(id).unwrap();
        live.store
            .lock()
            .await
            .put_tile(kept.z, kept.x, kept.y, b"an earlier run's")
            .unwrap();
    }
    let registry = d.h.registry.clone();
    let has_kept = |id: &str| {
        let live = registry.get(id).unwrap();
        async move {
            let store = live.store.lock().await;
            store.get_tile(kept.z, kept.x, kept.y).unwrap().is_some()
        }
    };
    // Rendered, stored and cached before anything listens; then a rename
    // nobody hears.
    assert_eq!(d.name_at("fc-parks", "parks", PARIS).await, "Luxembourg");
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    assert_eq!(d.name_at("fc-parks", "parks", PARIS).await, "Luxembourg");

    d.listen();
    d.listening(&["it_fc_a"]).await;
    next_update(&mut d.rx, "fc-parks").await;
    // The drop counts as its update in its status (#60); the quiet one's has none
    let status = |id: &str| d.h.registry.get(id).unwrap().status.view();
    let parks = status("fc-parks");
    assert!(
        parks.last_update_at.is_some() && parks.last_update_tiles.is_some_and(|n| n >= 1),
        "{parks:?}"
    );
    assert_eq!(status("fc-quiet").last_update_at, None);
    assert_eq!(d.name_at("fc-parks", "parks", PARIS).await, "Jardin");
    tokio::time::sleep(Duration::from_millis(500)).await;
    for id in ["fc-parks", "fc-quiet"] {
        assert!(has_kept(id).await, "{id} kept the tile it didn't render");
        let refreshed = crate::metrics::metrics()
            .reconnect_refreshes
            .with(&[id, "dropped"])
            .get();
        assert_eq!(refreshed, 0, "{id} didn't catch up as after a reconnect");
    }
    while let Ok(event) = d.rx.try_recv() {
        if let TileEvent::UpdateComplete { source, .. } = event.event {
            assert_ne!(source, "fc-quiet", "it rendered nothing");
        }
    }

    // Heard from here on
    db.exec("UPDATE parks SET name = 'Jardin 2' WHERE id = 1")
        .await;
    next_update(&mut d.rx, "fc-parks").await;
    assert_eq!(d.name_at("fc-parks", "parks", PARIS).await, "Jardin 2");

    drop(d);
    db.exec("DROP SCHEMA it_fc CASCADE").await;
}

/// A render that read before the listener's first connection, and stores
/// after it has LISTENed, stores nothing: a row it read may have changed
/// meanwhile, unheard. A request that arrives after the LISTEN doesn't wait
/// on it (and serve and cache what it read): it renders afresh.
#[tokio::test]
async fn a_render_in_flight_at_the_first_connection_stores_nothing() {
    let Some(db) = TestDb::new(
        "it_ifr",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('parks', '', 'it_ifr_a');",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let d = Dynamic::unheard(crate::admin::tests::Harness::new(db.config.clone()));
    let (status, body) =
        d.h.put(
            "ifr-parks",
            on_demand_source(
                "it_ifr",
                &[("parks", "parks")],
                serde_json::json!({ "channel": "it_ifr_a" }),
            ),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    let mut rx = d.bus.subscribe();

    // Read, held before storing
    let gate = crate::updater::test::hold_next_render_store("ifr-parks");
    let mut render = Box::pin(d.tile("ifr-parks", PARIS, 12));
    tokio::select! {
        _ = &mut render => panic!("the render wasn't held"),
        _ = gate.started.notified() => {}
    }
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    let listener = tokio::spawn(crate::updater::start_listener_timed(
        d.h.config.clone(),
        d.h.registry.clone(),
        UpdateOutputs {
            event_tx: Some(d.bus.clone()),
            cache: Some(d.h.cache.clone()),
            ..Default::default()
        },
        Default::default(),
    ));
    d.listening(&["it_ifr_a"]).await;
    // Told: it rendered before
    next_update(&mut rx, "ifr-parks").await;
    let after = tokio::time::timeout(Duration::from_secs(10), d.tile("ifr-parks", PARIS, 12))
        .await
        .expect("a request after the LISTEN waited on the render that read before")
        .expect("a tile");
    assert_eq!(after["parks"][0]["name"], "Jardin");
    gate.go.notify_one();
    let served = render.await.expect("a tile");
    assert_eq!(served["parks"][0]["name"], "Luxembourg");

    let t = tile_at(PARIS.0, PARIS.1, 12);
    let live = d.h.registry.get("ifr-parks").unwrap();
    // The later request's tile, not overwritten by the one that read before
    let stored = live
        .store
        .lock()
        .await
        .get_tile(t.z, t.x, t.y)
        .unwrap()
        .expect("the later request's tile");
    assert_eq!(
        decode(&stored)["parks"][0]["name"],
        "Jardin",
        "the render that read before stored its tile"
    );
    match d.h.cache.lookup("ifr-parks", t.z, t.x, t.y) {
        crate::cache::Lookup::Hit(crate::cache::CachedTile::Tile { data, .. }) => {
            assert_eq!(decode(&data)["parks"][0]["name"], "Jardin", "cached");
        }
        crate::cache::Lookup::Hit(crate::cache::CachedTile::Empty) => panic!("cached empty"),
        crate::cache::Lookup::Miss { .. } => panic!("not cached"),
    }
    assert_eq!(d.name_at("ifr-parks", "parks", PARIS).await, "Jardin");

    listener.abort();
    drop(d);
    db.exec("DROP SCHEMA it_ifr CASCADE").await;
}

/// `serve`'s startup pre-build reads nothing before the listener LISTENs on
/// its source's channel: a change made until then is in what it builds.
#[tokio::test]
async fn the_startup_prebuild_waits_for_the_listener() {
    let Some(db) = TestDb::new_with_updates(
        "it_spb",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_spb_parks', '', 'it_spb_a');",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        r#"
[[sources]]
name = "it_spb"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "on_demand"
[sources.memory]
prebuild_max_zoom = 11

[[sources.layers]]
name = "it_spb_parks"
schema = "it_spb"
table = "parks"
"#,
        "channel = \"it_spb_a\"",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let mut d = Dynamic::unheard(crate::admin::tests::Harness::new(db.config.clone()));
    let live = d.h.registry.get("it_spb").unwrap();
    crate::memory::start_prebuilds(&d.h.registry, true);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        live.build_status().is_none(),
        "the pre-build started before anything listened"
    );
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;

    d.listen();
    let mut status = None;
    for _ in 0..200 {
        status = live.build_status();
        if status.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let view = finished(&status.expect("a pre-build once it listens")).await;
    assert_eq!(view.state, crate::memory::status::Phase::Done, "{view:?}");
    let t = tile_at(PARIS.0, PARIS.1, 11);
    let built = live
        .store
        .lock()
        .await
        .get_tile(t.z, t.x, t.y)
        .unwrap()
        .expect("a pre-built tile");
    assert_eq!(decode(&built)["it_spb_parks"][0]["name"], "Jardin");

    drop(d);
    db.exec("DROP SCHEMA it_spb CASCADE").await;
}

/// A pre-build started before the first LISTEN, still queued then, is
/// stopped: only the one started after LISTEN finishes, and its tiles have a
/// write made after. With `serve`'s startup one waiting for LISTEN (`waits`;
/// this one a watched file's regeneration or an admin reset) or not (an admin
/// definition's).
async fn prebuild_queued_before_the_first_listen(schema: &str, waits: bool) {
    let Some(db) = TestDb::new_with_updates(
        schema,
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        &r#"
[[sources]]
name = "SCHEMA"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "on_demand"
[sources.memory]
prebuild_max_zoom = 11

[[sources.layers]]
name = "SCHEMA_parks"
schema = "SCHEMA"
table = "parks"
"#
        .replace("SCHEMA", schema),
        &format!("channel = \"{schema}_a\""),
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let mut d = Dynamic::unheard(crate::admin::tests::Harness::new(db.config.clone()));
    let live = d.h.registry.get(schema).unwrap();
    if waits {
        crate::memory::start_prebuilds(&d.h.registry, true);
    }
    // Held queued: it would read once a slot frees up
    let slot = crate::memory::budget::scheduler().acquire().await;
    let early = crate::memory::spawn_prebuild(&live).expect("a pre-build");

    d.listen();
    d.listening(&[&format!("{schema}_a")]).await;
    let mut later = None;
    for _ in 0..200 {
        later = live.build_status().filter(|b| !Arc::ptr_eq(b, &early));
        if later.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let later = later.expect("no pre-build started once it listened");
    // After LISTEN; no trigger, so only a build that reads after it has it
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    drop(slot);

    let view = finished(&later).await;
    assert_eq!(view.state, crate::memory::status::Phase::Done, "{view:?}");
    let view = finished(&early).await;
    assert_eq!(
        view.state,
        crate::memory::status::Phase::Cancelled,
        "the pre-build from before LISTEN finished too: {view:?}"
    );
    let t = tile_at(PARIS.0, PARIS.1, 11);
    let built = live
        .store
        .lock()
        .await
        .get_tile(t.z, t.x, t.y)
        .unwrap()
        .expect("a pre-built tile");
    assert_eq!(
        decode(&built)[format!("{schema}_parks").as_str()][0]["name"],
        "Jardin"
    );

    drop(d);
    db.exec(&format!("DROP SCHEMA {schema} CASCADE")).await;
}

#[tokio::test]
async fn a_prebuild_queued_before_the_first_listen_gives_way() {
    prebuild_queued_before_the_first_listen("it_pbw", true).await;
}

#[tokio::test]
async fn an_admin_prebuild_queued_before_the_first_listen_gives_way() {
    prebuild_queued_before_the_first_listen("it_pbwa", false).await;
}

/// A pre-build copying into the store at the first LISTEN, its batch past
/// the cancellation check, read before: it copies nothing more (replacing
/// it alone cancels it, too late for that batch), and the one started after
/// LISTEN writes tiles with a write made after.
#[tokio::test]
async fn a_prebuild_copying_at_the_first_listen_copies_nothing_more() {
    let Some(db) = TestDb::new_with_updates(
        "it_pbc",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        r#"
[[sources]]
name = "it_pbc"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "on_demand"
[sources.memory]
prebuild_max_zoom = 11

[[sources.layers]]
name = "it_pbc_parks"
schema = "it_pbc"
table = "parks"
"#,
        "channel = \"it_pbc_a\"",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let mut d = Dynamic::unheard(crate::admin::tests::Harness::new(db.config.clone()));
    let live = d.h.registry.get("it_pbc").unwrap();
    crate::memory::start_prebuilds(&d.h.registry, true);
    let slot = crate::memory::budget::scheduler().acquire().await;
    let early = crate::memory::spawn_prebuild(&live).expect("a pre-build");
    let gate = crate::memory::work::test::hold_next_swap_batch(&early);
    drop(slot);
    for _ in 0..500 {
        if gate.reached() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(gate.reached(), "the pre-build didn't reach its copy");
    // It read before; no trigger, so only a build that reads later has it
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;

    // The one after LISTEN waits for a slot until the first has copied
    let slot = crate::memory::budget::scheduler().acquire().await;
    d.listen();
    d.listening(&["it_pbc_a"]).await;
    let mut later = None;
    for _ in 0..200 {
        later = live.build_status().filter(|b| !Arc::ptr_eq(b, &early));
        if later.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let later = later.expect("no pre-build started once it listened");
    gate.release();
    let view = finished(&early).await;
    assert_eq!(
        view.state,
        crate::memory::status::Phase::Cancelled,
        "{view:?}"
    );
    drop(slot);
    let view = finished(&later).await;
    assert_eq!(view.state, crate::memory::status::Phase::Done, "{view:?}");
    let t = tile_at(PARIS.0, PARIS.1, 11);
    let built = live
        .store
        .lock()
        .await
        .get_tile(t.z, t.x, t.y)
        .unwrap()
        .expect("a pre-built tile");
    assert_eq!(
        decode(&built)["it_pbc_parks"][0]["name"],
        "Jardin",
        "the pre-build from before LISTEN copied a tile after it"
    );

    drop(d);
    db.exec("DROP SCHEMA it_pbc CASCADE").await;
}

/// A definition moved to another channel keeps nothing it rendered before
/// the listener LISTENs there: a write announced on it meanwhile reached
/// nobody. Its store isn't reused, so each of its renders is listed again.
#[tokio::test]
async fn a_definition_moved_to_another_channel_drops_what_it_rendered_before() {
    let Some(db) = TestDb::new(
        "it_chg",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let mut d = Dynamic::start(&db);
    let parks = [("it_chg_parks", "parks")];
    let on = |channel: &str| {
        on_demand_source("it_chg", &parks, serde_json::json!({ "channel": channel }))
    };
    let (status, body) = d.h.put("it-chg", on("it_chg_a")).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    d.listening(&["it_chg_a"]).await;

    // Nothing listens while it moves and renders
    d.listener.abort();
    let (status, body) = d.h.put("it-chg", on("it_chg_b")).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(
        d.name_at("it-chg", "it_chg_parks", PARIS).await,
        "Luxembourg"
    );
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;

    d.listen();
    d.listening(&["it_chg_b"]).await;
    let mut name = String::new();
    for _ in 0..100 {
        name = d.name_at("it-chg", "it_chg_parks", PARIS).await;
        if name == "Jardin" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        name, "Jardin",
        "a tile rendered before LISTEN on its new channel stayed"
    );

    drop(d);
    db.exec("DROP SCHEMA it_chg CASCADE").await;
}

/// An admin reset's pre-build stopped at the first LISTEN before its reset
/// took effect (waiting for the work file an earlier build holds) starts
/// again as a reset: after five crashes, a full build, not none.
#[tokio::test]
async fn a_reset_prebuild_stopped_at_the_first_listen_starts_again_as_one() {
    use crate::memory::crash::{fingerprint, work_lock, Journal, Step};
    use crate::memory::status::{BuildStatus, Phase};
    let Some(db) = TestDb::new_with_updates(
        "it_pbr",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        r#"
[[sources]]
name = "it_pbr"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "on_demand"
[sources.memory]
prebuild_max_zoom = 11

[[sources.layers]]
name = "it_pbr_parks"
schema = "it_pbr"
table = "parks"
"#,
        "channel = \"it_pbr_a\"",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let mut d = Dynamic::unheard(crate::admin::tests::Harness::new(db.config.clone()));
    let live = d.h.registry.get("it_pbr").unwrap();
    let work = crate::memory::prebuild_work(&live.config).unwrap();
    let fp = fingerprint(&live.config, "prebuild", (10, 11));
    // Five crashes: a pre-build without a reset doesn't start
    for _ in 0..5 {
        let mut j = Journal::open("it_pbr", &fp, &work, true);
        j.begin(1, 0, &BuildStatus::new(10, 11));
        std::mem::forget(j);
    }
    // An earlier build still holds the work file
    let held = work_lock(&work).lock_owned().await;
    let early = crate::memory::reset_prebuild(&live).expect("a pre-build");

    d.listen();
    d.listening(&["it_pbr_a"]).await;
    let mut later = None;
    for _ in 0..200 {
        later = live.build_status().filter(|b| !Arc::ptr_eq(b, &early));
        if later.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let later = later.expect("no pre-build started once it listened");
    drop(held);
    assert_eq!(finished(&early).await.state, Phase::Cancelled);
    let view = finished(&later).await;
    assert_eq!(
        view.state,
        Phase::Done,
        "started again without its reset: {view:?}"
    );
    assert_eq!(view.recovery.step, Step::Full);

    drop(d);
    db.exec("DROP SCHEMA it_pbr CASCADE").await;
}

/// A definition added on a channel the listener already LISTENs on reads
/// nothing from before: its pre-build carries on, not started again.
#[tokio::test]
async fn an_admin_prebuild_on_a_heard_channel_carries_on() {
    let Some(db) = TestDb::new(
        "it_pbk",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let d = Dynamic::start(&db);
    let parks = [("it_pbk_parks", "parks")];
    let (status, body) =
        d.h.put(
            "it-pbk-a",
            on_demand_source("it_pbk", &parks, serde_json::json!({ "channel": "it_pbk" })),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    d.listening(&["it_pbk"]).await;

    let slot = crate::memory::budget::scheduler().acquire().await;
    let (status, body) =
        d.h.put(
            "it-pbk-b",
            on_demand_source(
                "it_pbk",
                &parks,
                serde_json::json!({ "channel": "it_pbk", "memory": { "prebuild_max_zoom": 11 } }),
            ),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    let live = d.h.registry.get("it-pbk-b").unwrap();
    let build = live.build_status().expect("a pre-build");
    // Time for the listener to hear of it
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let now = live.build_status().expect("a pre-build");
        assert!(Arc::ptr_eq(&now, &build), "its pre-build was started again");
    }
    drop(slot);
    let view = finished(&build).await;
    assert_eq!(view.state, crate::memory::status::Phase::Done, "{view:?}");

    drop(d);
    db.exec("DROP SCHEMA it_pbk CASCADE").await;
}

/// A pre-build that finished before the first LISTEN (an admin
/// definition's) copied tiles read before it: they are dropped then, like a
/// render's, and it is started again after LISTEN, its tiles with a write
/// made after.
#[tokio::test]
async fn a_prebuild_finished_before_the_first_listen_is_dropped() {
    let Some(db) = TestDb::new_with_updates(
        "it_pbf",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        r#"
[[sources]]
name = "it_pbf"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "on_demand"
[sources.memory]
prebuild_max_zoom = 11

[[sources.layers]]
name = "it_pbf_parks"
schema = "it_pbf"
table = "parks"
"#,
        "channel = \"it_pbf_a\"",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let mut d = Dynamic::unheard(crate::admin::tests::Harness::new(db.config.clone()));
    let live = d.h.registry.get("it_pbf").unwrap();
    let early = crate::memory::spawn_prebuild(&live).expect("a pre-build");
    let view = finished(&early).await;
    assert_eq!(view.state, crate::memory::status::Phase::Done, "{view:?}");
    let t = tile_at(PARIS.0, PARIS.1, 11);
    let name_at = || {
        let live = live.clone();
        async move {
            let built = live
                .store
                .lock()
                .await
                .get_tile(t.z, t.x, t.y)
                .unwrap()
                .expect("a pre-built tile");
            decode(&built)["it_pbf_parks"][0]["name"].clone()
        }
    };
    assert_eq!(name_at().await, "Luxembourg");

    // The one after LISTEN waits for a slot while a row changes
    let slot = crate::memory::budget::scheduler().acquire().await;
    d.listen();
    d.listening(&["it_pbf_a"]).await;
    let mut later = None;
    for _ in 0..200 {
        later = live.build_status().filter(|b| !Arc::ptr_eq(b, &early));
        if later.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let later = later.expect("no pre-build started once it listened");
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    drop(slot);
    let view = finished(&later).await;
    assert_eq!(view.state, crate::memory::status::Phase::Done, "{view:?}");
    assert_eq!(
        name_at().await,
        "Jardin",
        "the tile from the pre-build before LISTEN was kept"
    );

    drop(d);
    db.exec("DROP SCHEMA it_pbf CASCADE").await;
}

/// `serve --skip-generate` serves an earlier run's tiles and pre-builds
/// nothing: at the listener's first connection, its pre-built tiles stay and
/// no pre-build starts.
#[tokio::test]
async fn skip_generate_keeps_its_prebuilt_tiles_at_the_first_connection() {
    let Some(db) = TestDb::new_with_updates(
        "it_skg",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        r#"
[[sources]]
name = "it_skg"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "on_demand"
[sources.memory]
prebuild_max_zoom = 11

[[sources.layers]]
name = "it_skg_parks"
schema = "it_skg"
table = "parks"
"#,
        "channel = \"it_skg_a\"",
    )
    .await
    else {
        return;
    };
    // The earlier run's generation and pre-build
    db.generate().await;
    let source = &db.config.sources[0];
    crate::memory::prebuild(
        source,
        &db.reader().await,
        Arc::new(Mutex::new(db.store(0))),
        Arc::new(crate::memory::status::BuildStatus::new(10, 11)),
    )
    .await
    .unwrap();
    let built = db.store(0).tile_count().unwrap();
    assert!(built > 0);

    // Served without generating (no pre-build), then listening
    let store = Arc::new(Mutex::new(db.store(0)));
    let registry = crate::registry::tests::registry_for(
        &db.config,
        HashMap::from([(source.name.clone(), store.clone())]),
    );
    let live = registry.get(&source.name).unwrap();
    let listener = tokio::spawn(crate::updater::start_listener_timed(
        Arc::new(db.config.clone()),
        registry.clone(),
        UpdateOutputs::default(),
        Default::default(),
    ));
    for _ in 0..500 {
        if registry.listener.channels().contains("it_skg_a") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(registry.listener.channels().contains("it_skg_a"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(live.build_status().is_none(), "a pre-build started");
    assert_eq!(store.lock().await.tile_count().unwrap(), built);

    listener.abort();
    db.exec("DROP SCHEMA it_skg CASCADE").await;
}

/// A LISTEN connection that stayed up for a while starts the reconnect
/// backoff over: lost again and again, each time after it had been up that
/// long, it is back within the first delay (2 s) every time, not after 2, 4,
/// then 8 s.
#[tokio::test]
async fn the_reconnect_backoff_starts_over_after_a_stable_connection() {
    let Some(db) = TestDb::new(
        "it_bo",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {park});",
            park = square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let mut d = Dynamic::unheard(crate::admin::tests::Harness::new(db.config.clone()));
    let (status, body) =
        d.h.put(
            "bo-parks",
            on_demand_source(
                "it_bo",
                &[("parks", "parks")],
                serde_json::json!({ "channel": "it_bo_a" }),
            ),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    let stable = Duration::from_millis(500);
    d.listen_timed(crate::updater::ListenTiming {
        stable,
        ..Default::default()
    });
    for n in 1..=3 {
        d.listening(&["it_bo_a"]).await;
        tokio::time::sleep(stable + Duration::from_millis(200)).await;
        kill_listener(&db, &d.h.registry, "it_bo_a").await;
        let lost = std::time::Instant::now();
        while !d.h.registry.listener.is_connected() {
            assert!(
                lost.elapsed() < Duration::from_secs(20),
                "loss {n}: never back"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let took = lost.elapsed();
        assert!(
            took < Duration::from_millis(3500),
            "loss {n}: back after {took:?}, not within the first delay"
        );
    }

    drop(d);
    db.exec("DROP SCHEMA it_bo CASCADE").await;
}

/// A generated source is regenerated after the listener reconnects, served
/// from its current file meanwhile, and the result swapped in through the
/// open store: a row moved while nothing listened is drawn where it is now.
#[tokio::test]
async fn generated_sources_regenerate_after_the_listener_reconnects() {
    let Some(db) = TestDb::new_with_updates(
        "it_rc_gen",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_rcg_parks', '', 'it_rc_gen');",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_rc_gen"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_rcg_parks"
schema = "it_rc_gen"
table = "parks"
"#,
        "channel = \"it_rc_gen\"",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let store = Arc::new(Mutex::new(db.store(0)));
    let (registry, mut rx, listener) = listen_to_config_sources(
        &db,
        HashMap::from([("it_rc_gen".to_string(), store.clone())]),
    );
    let names = |store: &MbtilesStore, at| names_at(store, "it_rcg_parks", at, 12);
    assert_eq!(
        names(&*store.lock().await, PARIS),
        BTreeSet::from(["Luxembourg".into()])
    );

    kill_listener(&db, &registry, "it_rc_gen").await;
    db.exec(&format!(
        "UPDATE parks SET name = 'Yoyogi', geom = {} WHERE id = 1",
        square(TOKYO.0, TOKYO.1, 0.002)
    ))
    .await;
    assert!(!registry.listener.is_connected(), "reconnected too soon");

    caught_up(&mut rx, &["it_rc_gen"]).await;
    {
        let store = store.lock().await;
        assert!(names(&store, PARIS).is_empty(), "old tile left in Paris");
        assert_eq!(names(&store, TOKYO), BTreeSet::from(["Yoyogi".into()]));
        assert!(
            store.replacement_count() >= 1,
            "swapped in through the open store"
        );
    }
    assert!(
        !std::fs::read_dir(&db.dir).unwrap().flatten().any(|e| e
            .file_name()
            .to_string_lossy()
            .starts_with("out.mbtiles.catchup")),
        "scratch file left"
    );
    assert!(
        crate::metrics::metrics()
            .reconnect_refreshes
            .with(&["it_rc_gen", "regenerated"])
            .get()
            >= 1
    );
    // Its status: regenerated, and no longer catching up.
    let status = status_until(&registry, "it_rc_gen", 5, |s| {
        s.state == crate::status::State::Idle
    })
    .await;
    assert!(status.last_generate_at.is_some(), "{status:?}");
    assert!(status.last_generate_ms.is_some(), "{status:?}");
    listener.abort();
}

/// A watched file's regeneration whose updates keep landing swaps in its
/// last attempt anyway, but not over a catch-up that wrote meanwhile: that
/// attempt read the database before the reconnect, and the caught-up source
/// would never look again. The source stays caught up, and the watched
/// regeneration is retried (reading afresh).
#[tokio::test]
async fn a_forced_watched_swap_never_goes_over_a_catch_up() {
    let Some(db) = TestDb::new_with_updates(
        "it_rc_force",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_rcf_parks', '', 'it_rc_force');",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_rc_force"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_rcf_parks"
schema = "it_rc_force"
table = "parks"
"#,
        "channel = \"it_rc_force\"",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let store = Arc::new(Mutex::new(db.store(0)));
    let (registry, mut rx, listener) = listen_to_config_sources(
        &db,
        HashMap::from([("it_rc_force".to_string(), store.clone())]),
    );
    let names = |store: &MbtilesStore, at| names_at(store, "it_rcf_parks", at, 12);

    let watch = {
        let config = db.config.clone();
        let source = config.sources[0].clone();
        let reader = db.reader().await;
        let watched = store.clone();
        let mut gate = crate::updater::test::hold_next_flush("watch:it_rc_force");
        let watch = tokio::spawn(async move {
            crate::filewatch::regenerate(&config, &reader, &source, &watched).await
        });
        // Something commits during every attempt but the last, which has to
        // swap in anyway.
        for _ in 1..crate::filewatch::MAX_ATTEMPTS {
            gate.started.notified().await;
            {
                let store = store.lock().await;
                store.begin_transaction().unwrap();
                store.commit_transaction().unwrap();
            }
            let next = crate::updater::test::hold_next_flush("watch:it_rc_force");
            gate.go.notify_one();
            gate = next;
        }
        // The last attempt has read 'Luxembourg' in Paris; now the listener
        // drops, the row moves, and the catch-up swaps it in.
        gate.started.notified().await;
        kill_listener(&db, &registry, "it_rc_force").await;
        db.exec(&format!(
            "UPDATE parks SET name = 'Yoyogi', geom = {} WHERE id = 1",
            square(TOKYO.0, TOKYO.1, 0.002)
        ))
        .await;
        caught_up(&mut rx, &["it_rc_force"]).await;
        assert_eq!(
            names(&*store.lock().await, TOKYO),
            BTreeSet::from(["Yoyogi".into()]),
            "not caught up"
        );
        gate.go.notify_one();
        watch
    };
    let result = tokio::time::timeout(Duration::from_secs(30), watch)
        .await
        .expect("the watched regeneration never ended")
        .unwrap();
    assert!(result.is_err(), "swapped in over the catch-up");
    let store = store.lock().await;
    assert!(names(&store, PARIS).is_empty(), "the old tile came back");
    assert_eq!(names(&store, TOKYO), BTreeSet::from(["Yoyogi".into()]));
    listener.abort();
}

/// A notification that arrives while a catch-up regeneration runs waits in
/// the source's worker: the served file doesn't change under it, and once
/// the regenerated tiles are swapped in it is applied over them (the
/// regeneration read the database before it, and must not take it away).
/// While it waits, the worker says so in its metrics.
#[tokio::test]
async fn a_notification_during_a_catch_up_regeneration_is_kept() {
    let Some(db) = TestDb::new_with_updates(
        "it_rc_during",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_rcd_parks', '', 'it_rc_during');",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_rc_during"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_rcd_parks"
schema = "it_rc_during"
table = "parks"
"#,
        "channel = \"it_rc_during\"",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let store = Arc::new(Mutex::new(db.store(0)));
    let (registry, mut rx, listener) = listen_to_config_sources(
        &db,
        HashMap::from([("it_rc_during".to_string(), store.clone())]),
    );
    let names = |store: &MbtilesStore| names_at(store, "it_rcd_parks", PARIS, 12);
    let gate = crate::updater::test::hold_next_regeneration("it_rc_during");

    kill_listener(&db, &registry, "it_rc_during").await;
    db.exec("UPDATE parks SET name = 'Gap' WHERE id = 1").await;
    assert!(!registry.listener.is_connected(), "reconnected too soon");

    // The regeneration has read the database (with 'Gap') and waits to swap.
    tokio::time::timeout(Duration::from_secs(30), gate.started.notified())
        .await
        .expect("no catch-up regeneration");
    db.exec(&format!(
        "INSERT INTO parks VALUES (2, 'During', {})",
        square(PARIS.0 + 0.001, PARIS.1, 0.0005)
    ))
    .await;
    let m = crate::metrics::metrics();
    let held = || m.catchup_held_updates.with(&["it_rc_during"]).get();
    for _ in 0..200 {
        if held() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(held(), 1, "the update isn't held");
    assert_eq!(m.catchup_regenerating.with(&["it_rc_during"]).get(), 1);
    assert_eq!(
        names(&*store.lock().await),
        BTreeSet::from(["Luxembourg".to_string()]),
        "the served file changed while it regenerated"
    );

    gate.go.notify_one();
    caught_up(&mut rx, &["it_rc_during"]).await;
    // The swap put the regenerated tiles in, and the update is applied over
    // them before the catch-up is told (and published).
    assert_eq!(
        names(&*store.lock().await),
        BTreeSet::from(["Gap".to_string(), "During".to_string()]),
        "told before the update made during the regeneration was in, or it was lost"
    );
    assert_eq!(held(), 0);
    assert_eq!(m.catchup_regenerating.with(&["it_rc_during"]).get(), 0);
    listener.abort();
}

/// The listener never waits for a source that regenerates: hundreds of
/// notifications for it, held until its swap, don't delay another
/// source's update, and all of them are applied once it is in.
#[tokio::test]
async fn a_regenerating_source_never_holds_up_another() {
    let Some(db) = TestDb::new_with_updates(
        "it_rc_busy",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks SELECT g, 'p' || g, {} FROM generate_series(1, 300) g;
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_rcb_parks', '', 'it_rc_busy_a');
             CREATE TABLE lakes (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO lakes VALUES (1, 'Before', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON lakes
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_rcb_lakes', '', 'it_rc_busy_b');",
            square(PARIS.0, PARIS.1, 0.002),
            square(TOKYO.0, TOKYO.1, 0.002),
        ),
        r#"
[[sources]]
name = "it_rc_busy_a"
mbtiles_path = "{dir}/a.mbtiles"
channel = "it_rc_busy_a"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_rcb_parks"
schema = "it_rc_busy"
table = "parks"

[[sources]]
name = "it_rc_busy_b"
mbtiles_path = "{dir}/b.mbtiles"
channel = "it_rc_busy_b"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_rcb_lakes"
schema = "it_rc_busy"
table = "lakes"
"#,
        "",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let a = Arc::new(Mutex::new(db.store(0)));
    let b = Arc::new(Mutex::new(db.store(1)));
    let (registry, mut rx, listener) = listen_to_config_sources(
        &db,
        HashMap::from([
            ("it_rc_busy_a".to_string(), a.clone()),
            ("it_rc_busy_b".to_string(), b.clone()),
        ]),
    );
    let parks = |store: &MbtilesStore| names_at(store, "it_rcb_parks", PARIS, 12);
    let gate = crate::updater::test::hold_next_regeneration("it_rc_busy_a");

    kill_listener(&db, &registry, "it_rc_busy").await;
    tokio::time::timeout(Duration::from_secs(30), gate.started.notified())
        .await
        .expect("no catch-up regeneration");
    // 300 notifications for the regenerating source, then one for the other
    db.exec("UPDATE parks SET name = name || '!'").await;
    db.exec("UPDATE lakes SET name = 'After' WHERE id = 1")
        .await;
    let updated = std::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(5), next_update(&mut rx, "it_rc_busy_b"))
        .await
        .expect("the other source's update waited for the regeneration");
    assert!(updated.elapsed() < Duration::from_secs(5));
    assert_eq!(
        names_at(&*b.lock().await, "it_rcb_lakes", TOKYO, 12),
        BTreeSet::from(["After".to_string()])
    );
    let held = || {
        crate::metrics::metrics()
            .catchup_held_updates
            .with(&["it_rc_busy_a"])
            .get()
    };
    for _ in 0..200 {
        if held() == 300 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(held(), 300, "the regenerating source's updates aren't held");
    assert!(
        parks(&*a.lock().await).iter().all(|n| !n.ends_with('!')),
        "applied before the swap"
    );

    gate.go.notify_one();
    let want: BTreeSet<String> = (1..=300).map(|g| format!("p{g}!")).collect();
    let mut seen = BTreeSet::new();
    for _ in 0..200 {
        seen = parks(&*a.lock().await);
        if seen == want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(seen, want, "held updates lost");
    listener.abort();
}

/// A shutdown during a catch-up regeneration stops it at once (the worker
/// doesn't wait for it to finish) and leaves its scratch file, which a
/// cancelled build may still be writing, for the next start to remove. The
/// updates it held are applied to the served file first, and the next
/// start (here without a startup generation, as `serve --skip-generate`)
/// catches the source up as soon as it LISTENs, though its first
/// connection is no reconnect.
#[tokio::test]
async fn shutdown_stops_a_catch_up_regeneration_at_once() {
    let Some(db) = TestDb::new_with_updates(
        "it_rc_stop",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_rcs_parks', '', 'it_rc_stop');",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_rc_stop"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "it_rcs_parks"
schema = "it_rc_stop"
table = "parks"
"#,
        "channel = \"it_rc_stop\"",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let store = Arc::new(Mutex::new(db.store(0)));
    let registry = crate::registry::tests::registry_for(
        &db.config,
        HashMap::from([("it_rc_stop".to_string(), store.clone())]),
    );
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let listener = tokio::spawn(crate::updater::start_listener_until(
        Arc::new(db.config.clone()),
        registry.clone(),
        UpdateOutputs::default(),
        Some(stopped),
    ));
    // Holds the regeneration as a long one would run
    let gate = crate::updater::test::hold_next_regeneration("it_rc_stop");
    kill_listener(&db, &registry, "it_rc_stop").await;
    // Only a regeneration draws this one: no update touches its tile.
    db.exec(&format!(
        "INSERT INTO parks VALUES (3, 'Yoyogi', {})",
        square(TOKYO.0, TOKYO.1, 0.002)
    ))
    .await;
    tokio::time::timeout(Duration::from_secs(30), gate.started.notified())
        .await
        .expect("no catch-up regeneration");
    db.exec(&format!(
        "INSERT INTO parks VALUES (2, 'During', {})",
        square(PARIS.0 + 0.001, PARIS.1, 0.0005)
    ))
    .await;
    let held = || {
        crate::metrics::metrics()
            .catchup_held_updates
            .with(&["it_rc_stop"])
            .get()
    };
    for _ in 0..200 {
        if held() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(held(), 1, "the update isn't held");

    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(5), listener)
        .await
        .expect("the shutdown waited for the regeneration")
        .unwrap()
        .unwrap();
    let source = &db.config.sources[0];
    let scratch = crate::updater::catchup_scratch(source);
    assert!(
        std::path::Path::new(&scratch).exists(),
        "removed while its writer may still run"
    );
    assert_eq!(
        crate::metrics::metrics()
            .catchup_regenerating
            .with(&["it_rc_stop"])
            .get(),
        0
    );
    let names = |store: &MbtilesStore, at| names_at(store, "it_rcs_parks", at, 12);
    assert_eq!(
        names(&*store.lock().await, PARIS),
        BTreeSet::from(["Luxembourg".to_string(), "During".to_string()]),
        "the held update wasn't applied before the shutdown"
    );
    assert!(names(&*store.lock().await, TOKYO).is_empty(), "swapped in");
    let marker = crate::updater::pending_marker(source);
    assert!(
        std::path::Path::new(&marker).exists(),
        "nothing tells the next start to catch up"
    );

    // The next start: no startup generation, and a first connection.
    crate::filewatch::remove_stale_scratch(source);
    assert!(!std::path::Path::new(&scratch).exists());
    assert!(std::path::Path::new(&marker).exists());
    let (_registry, mut rx, listener) = listen_to_config_sources(
        &db,
        HashMap::from([("it_rc_stop".to_string(), store.clone())]),
    );
    caught_up(&mut rx, &["it_rc_stop"]).await;
    let want = BTreeSet::from(["Yoyogi".to_string()]);
    let mut seen = BTreeSet::new();
    for _ in 0..100 {
        seen = names(&*store.lock().await, TOKYO);
        if seen == want && !std::path::Path::new(&marker).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(seen, want, "not caught up at the next start");
    assert!(
        !std::path::Path::new(&marker).exists(),
        "marker left after the catch-up"
    );
    listener.abort();
}

/// A redraw page rendered for a definition that is replaced (same file,
/// same open store) before the page is written is never stored: those are
/// the old definition's tiles. The new definition catches up itself.
#[tokio::test]
async fn a_redraw_never_writes_a_replaced_definitions_page() {
    let Some(db) = TestDb::new(
        "it_rc_rdswap",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('parks', '', 'it_rc_rdswap');",
            square(PARIS.0, PARIS.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let mut d = Dynamic::start(&db);
    let definition = |renders: usize| {
        serde_json::json!({
            "name": "rc-rdswap",
            "generation_backend": "native",
            "mbtiles_path": "rc-rdswap.mbtiles",
            "channel": "it_rc_rdswap",
            "min_zoom": 10,
            "max_zoom": 12,
            "max_concurrent_renders": renders,
            "layers": [{ "name": "parks", "schema": "it_rc_rdswap", "table": "parks" }],
        })
    };
    let mut built: crate::config::SourceConfig = serde_json::from_value(definition(2)).unwrap();
    built.mbtiles_path = d.h.dir.join("rc-rdswap.mbtiles").to_string_lossy().into();
    generate_source(&built, &db.reader().await, None, None)
        .await
        .unwrap();
    let (status, body) = d.h.put("rc-rdswap", definition(2)).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    d.listening(&["it_rc_rdswap"]).await;
    let stored = || async {
        let source = d.h.registry.get("rc-rdswap").unwrap();
        let store = source.store.lock().await;
        names_at(&store, "parks", PARIS, 12)
    };
    assert_eq!(stored().await, BTreeSet::from(["Luxembourg".to_string()]));

    let first = crate::updater::test::hold_next_redraw_write("rc-rdswap");
    kill_listener(&db, &d.h.registry, "it_rc_rdswap").await;
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    tokio::time::timeout(Duration::from_secs(30), first.started.notified())
        .await
        .expect("no redraw");
    // Rendered for the old definition; replaced before it is written.
    let (status, body) = d.h.put("rc-rdswap", definition(3)).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    let second = crate::updater::test::hold_next_redraw_write("rc-rdswap");
    first.go.notify_one();
    tokio::time::timeout(Duration::from_secs(30), second.started.notified())
        .await
        .expect("the new definition doesn't catch up");
    assert_eq!(
        stored().await,
        BTreeSet::from(["Luxembourg".to_string()]),
        "the replaced definition's page was written"
    );
    second.go.notify_one();
    caught_up(&mut d.rx, &["rc-rdswap"]).await;
    assert_eq!(stored().await, BTreeSet::from(["Jardin".to_string()]));
    drop(d);
    db.exec("DROP SCHEMA it_rc_rdswap CASCADE").await;
}

/// An admin source serving a file tilefeed doesn't generate has its stored
/// tiles redrawn after the listener reconnects.
#[tokio::test]
async fn admin_file_sources_redraw_after_the_listener_reconnects() {
    let Some(db) = TestDb::new(
        "it_rc_file",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {}), (2, 'Gone', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('parks', '', 'it_rc_file');",
            square(PARIS.0, PARIS.1, 0.002),
            square(TOKYO.0, TOKYO.1, 0.002),
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    let mut d = Dynamic::start(&db);
    // The file, built beforehand as `tilefeed generate` would
    let definition = serde_json::json!({
        "name": "rc-file",
        "generation_backend": "native",
        "mbtiles_path": "rc-file.mbtiles",
        "channel": "it_rc_file",
        "min_zoom": 10,
        "max_zoom": 12,
        "layers": [{ "name": "parks", "schema": "it_rc_file", "table": "parks" }],
    });
    let mut built: crate::config::SourceConfig =
        serde_json::from_value(definition.clone()).unwrap();
    built.mbtiles_path = d.h.dir.join("rc-file.mbtiles").to_string_lossy().into();
    generate_source(&built, &db.reader().await, None, None)
        .await
        .unwrap();
    let (status, body) = d.h.put("rc-file", definition).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    d.listening(&["it_rc_file"]).await;
    assert_eq!(d.name_at("rc-file", "parks", PARIS).await, "Luxembourg");
    assert_eq!(d.name_at("rc-file", "parks", TOKYO).await, "Gone");

    kill_listener(&db, &d.h.registry, "it_rc_file").await;
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1; DELETE FROM parks WHERE id = 2")
        .await;
    assert!(
        !d.h.registry.listener.is_connected(),
        "reconnected too soon"
    );

    caught_up(&mut d.rx, &["rc-file"]).await;
    assert_eq!(d.name_at("rc-file", "parks", PARIS).await, "Jardin");
    assert_eq!(
        d.tile("rc-file", TOKYO, 12).await,
        None,
        "deleted row still drawn"
    );
    drop(d);
    db.exec("DROP SCHEMA it_rc_file CASCADE").await;
}

/// A generation dropped while Tippecanoe runs (shutdown, a catch-up given
/// up) kills it and removes its GeoJSON exports, so nothing goes on
/// writing its output after it.
#[cfg(unix)]
#[tokio::test]
async fn a_dropped_generation_kills_tippecanoe_and_removes_its_exports() {
    use std::os::unix::fs::PermissionsExt;
    let Some(db) = TestDb::new(
        "it_kill_gen",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        r#"
[[sources]]
name = "it_kill_gen"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 4
generation_backend = "tippecanoe"

[[sources.layers]]
name = "it_kg_parks"
schema = "it_kill_gen"
table = "parks"
"#,
    )
    .await
    else {
        return;
    };
    // Stands in for a long Tippecanoe run: records its pid, then waits.
    let pid_file = db.dir.join("pid");
    let script = db.dir.join("fake-tippecanoe");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > '{}.tmp'\nmv '{0}.tmp' '{0}'\nexec sleep 60\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    // This process's: an earlier run may have left its own.
    let prefix = format!("tilefeed-export-it_kill_gen-{}-", std::process::id());
    let exports = || {
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .count()
    };

    let reader = db.reader().await;
    let source = db.config.sources[0].clone();
    let bin = script.to_string_lossy().to_string();
    let generation =
        tokio::spawn(async move { generate_source(&source, &reader, Some(&bin), None).await });
    let mut pid = String::new();
    for _ in 0..400 {
        if let Ok(read) = std::fs::read_to_string(&pid_file) {
            pid = read.trim().to_string();
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!pid.is_empty(), "the fake tippecanoe never started");
    assert_eq!(exports(), 1, "exported while it runs");

    generation.abort();
    let _ = generation.await;
    let running = || {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
        // Gone, or a zombie not reaped yet
        !stat.is_empty() && !stat.starts_with('Z')
    };
    for _ in 0..200 {
        if !running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let left = running();
    if left {
        let _ = std::process::Command::new("kill").arg(&pid).status();
    }
    assert!(
        !left,
        "tippecanoe {pid} kept running after its generation was dropped"
    );
    assert_eq!(exports(), 0, "exports left behind");
}

// ---------------------------------------------------------------------------
// Feature ids of any type
// ---------------------------------------------------------------------------

const NYC: (f64, f64) = (-73.98, 40.75);
const SYDNEY: (f64, f64) = (151.21, -33.87);
const RIO: (f64, f64) = (-43.2, -22.9);

/// `(MVT id, name)` of every feature of `layer` in a tile.
fn ids_in(data: Option<&[u8]>, layer: &str) -> BTreeSet<(u64, String)> {
    let Some(data) = data else {
        return BTreeSet::new();
    };
    let mut raw = Vec::new();
    if is_gzipped(data) {
        flate2::read::GzDecoder::new(data)
            .read_to_end(&mut raw)
            .unwrap();
    } else {
        raw.extend_from_slice(data);
    }
    let tile = Tile::decode(raw.as_slice()).expect("valid MVT");
    tile.layers
        .iter()
        .filter(|l| l.name == layer)
        .flat_map(|l| {
            l.features.iter().map(|f| {
                let name = f
                    .tags
                    .chunks(2)
                    .find(|kv| l.keys[kv[0] as usize] == "name")
                    .map(|kv| value_string(&l.values[kv[1] as usize]))
                    .unwrap_or_default();
                (f.id.expect("every feature has an id"), name)
            })
        })
        .collect()
}

/// Three sources over one table, drawn by the memory encoder (with label
/// points), on demand and by the native encoder, all on layer `layer`.
fn three_sources(schema: &str, layer: &str, extra: &str) -> String {
    let mut toml = String::new();
    for (i, backend) in ["memory", "on_demand", "native"].iter().enumerate() {
        let labels = if i == 0 {
            "generate_label_points = true"
        } else {
            ""
        };
        toml.push_str(&format!(
            r#"
[[sources]]
name = "{schema}_{i}"
mbtiles_path = "{{dir}}/{i}.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "{backend}"

[[sources.layers]]
name = "{layer}"
schema = "{schema}"
table = "places"
properties = ["name"]
{labels}
{extra}
"#
        ));
    }
    toml
}

/// The three sources of [`three_sources`], watched.
struct Watched {
    stores: Vec<Arc<Mutex<MbtilesStore>>>,
    on_demand: Arc<crate::registry::LiveSource>,
    renderer: crate::ondemand::Renderer,
    rx: EventRx,
    listener: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Watched {
    async fn start(db: &TestDb) -> Self {
        let stores: Vec<_> = (0..3).map(|i| Arc::new(Mutex::new(db.store(i)))).collect();
        let by_name = db
            .config
            .sources
            .iter()
            .zip(&stores)
            .map(|(s, store)| (s.name.clone(), store.clone()))
            .collect();
        let registry = crate::registry::tests::registry_for(&db.config, by_name);
        let on_demand = registry.get(&db.config.sources[1].name).unwrap();
        let bus = create_event_bus();
        let rx = bus.subscribe();
        let listener = tokio::spawn(start_listener(
            Arc::new(db.config.clone()),
            registry,
            UpdateOutputs {
                event_tx: Some(bus),
                ..Default::default()
            },
        ));
        Self {
            stores,
            on_demand,
            renderer: crate::ondemand::Renderer::new(4),
            rx,
            listener,
        }
    }

    /// What each source draws of `layer` at `place`, zoom `z`: memory,
    /// on demand (rendered now), native.
    async fn at(&self, layer: &str, place: (f64, f64), z: u8) -> [BTreeSet<(u64, String)>; 3] {
        let t = tile_at(place.0, place.1, z);
        let stored = |i: usize| {
            let store = &self.stores[i];
            async move { store.lock().await.get_tile(t.z, t.x, t.y).unwrap() }
        };
        let rendered = self
            .renderer
            .get_or_render(&self.on_demand, t)
            .await
            .unwrap();
        [
            ids_in(stored(0).await.as_deref(), layer),
            ids_in(rendered.as_deref(), layer),
            ids_in(stored(2).await.as_deref(), layer),
        ]
    }

    /// Wait until every source draws `want` of `layer` at `place`, at every
    /// zoom (and the memory source's label points too, at the deepest).
    async fn expect(&self, layer: &str, place: (f64, f64), want: &[(u64, &str)], what: &str) {
        let want: BTreeSet<(u64, String)> =
            want.iter().map(|(id, n)| (*id, n.to_string())).collect();
        let labels = format!("{layer}_labels");
        let mut got = Default::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            let mut all = true;
            for z in 10..=12 {
                let drawn = self.at(layer, place, z).await;
                let label_t = tile_at(place.0, place.1, z);
                let label = ids_in(
                    self.stores[0]
                        .lock()
                        .await
                        .get_tile(label_t.z, label_t.x, label_t.y)
                        .unwrap()
                        .as_deref(),
                    &labels,
                );
                // Label points thin like points below the deepest zoom.
                if drawn.iter().any(|d| *d != want) || (z == 12 && label != want) {
                    all = false;
                    got = (z, drawn, label);
                    break;
                }
            }
            if all {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{what}: want {want:?} at {place:?}, got (zoom, [memory, on demand, native], labels) {got:?}");
    }
}

/// The key of an id of `id_type` as SQL over `id`, by the rule the
/// notify trigger and tilefeed share: the text, but ISO 8601 for dates and
/// timestamps (at UTC for a `timestamptz`, or a domain `tz_*` over one).
fn key_of(id_type: &str) -> &'static str {
    match id_type {
        "date" | "timestamp" => "to_jsonb(id) #>> '{}'",
        t if t == "timestamptz" || t.starts_with("tz_") => {
            "to_jsonb(id AT TIME ZONE 'UTC') #>> '{}'"
        }
        _ => "id::text",
    }
}

/// The MVT id tilefeed must give the row with id `id` (as text) of
/// `places`: its id's key's 53-bit hash.
async fn hashed_id(db: &TestDb, id_type: &str, id: &str) -> u64 {
    let row = db
        .client
        .query_one(
            &format!(
                "SELECT hashtextextended({}, 0) & 9007199254740991 FROM places
                 WHERE id = $1::text::{id_type} LIMIT 1",
                key_of(id_type)
            ),
            &[&id],
        )
        .await
        .unwrap();
    let h: i64 = row.get(0);
    assert!(h > 0 && h < (1 << 53), "{h}");
    h as u64
}

async fn insert_place(db: &TestDb, id_type: &str, id: Option<&str>, name: &str, at: (f64, f64)) {
    db.client
        .execute(
            &format!(
                "INSERT INTO places (id, name, geom) VALUES ($1::text::{id_type}, $2, {})",
                square(at.0, at.1, 0.002)
            ),
            &[&id, &name],
        )
        .await
        .unwrap();
}

/// A table keyed by `id_type` through generation (memory, on demand,
/// native), `validate`, and an insert, an update, a move and a delete by
/// NOTIFY, each checked in every source at every zoom with the ids it must
/// have. `ids` are rows A (Paris), B (Tokyo) and C (inserted at WEST).
/// `quiet_notify`: SQL that notifies of row A under another form of its id
/// after A changed without the trigger; `bad_notify`, SQL sending an id the
/// column's type rejects. The listener is left running, for the caller.
async fn any_type_ids_round_trip(
    db: &TestDb,
    id_type: &str,
    layer: &str,
    ids: [&str; 3],
    quiet_notify: &str,
    bad_notify: Option<&str>,
) -> Watched {
    let [a, b, c] = ids;
    insert_place(db, id_type, Some(a), "A", PARIS).await;
    insert_place(db, id_type, Some(b), "B", TOKYO).await;
    db.generate().await;
    let (ha, hb) = (
        hashed_id(db, id_type, a).await,
        hashed_id(db, id_type, b).await,
    );
    assert_ne!(ha, hb);

    let reader = db.reader().await;
    let issues = reader
        .validate_layer(&db.config.sources[0].layers[0])
        .await
        .unwrap()
        .issues;
    assert!(issues.is_empty(), "validate: {issues:?}");

    let mut w = Watched::start(db).await;
    w.expect(layer, PARIS, &[(ha, "A")], "generated A").await;
    w.expect(layer, TOKYO, &[(hb, "B")], "generated B").await;

    // LISTEN is set up asynchronously: touch A until an update lands.
    let source = db.config.sources[0].name.clone();
    let mut listening = false;
    for _ in 0..15 {
        db.exec("UPDATE places SET name = name WHERE name = 'A'")
            .await;
        if tokio::time::timeout(Duration::from_secs(2), next_update(&mut w.rx, &source))
            .await
            .is_ok()
        {
            listening = true;
            break;
        }
    }
    assert!(listening, "no update reached '{source}'");

    insert_place(db, id_type, Some(c), "C", WEST).await;
    let hc = hashed_id(db, id_type, c).await;
    w.expect(layer, WEST, &[(hc, "C")], "inserted C").await;

    db.client
        .execute(
            &format!("UPDATE places SET name = 'A2' WHERE id = $1::text::{id_type}"),
            &[&a],
        )
        .await
        .unwrap();
    w.expect(layer, PARIS, &[(ha, "A2")], "renamed A").await;

    db.client
        .execute(
            &format!(
                "UPDATE places SET geom = {} WHERE id = $1::text::{id_type}",
                square(NYC.0, NYC.1, 0.002)
            ),
            &[&b],
        )
        .await
        .unwrap();
    w.expect(layer, NYC, &[(hb, "B")], "moved B").await;
    w.expect(layer, TOKYO, &[], "B's old place").await;

    db.client
        .execute(
            &format!("DELETE FROM places WHERE id = $1::text::{id_type}"),
            &[&c],
        )
        .await
        .unwrap();
    w.expect(layer, WEST, &[], "deleted C").await;

    // Another form of A's id finds it, compared in the column's type.
    db.exec(&format!(
        "ALTER TABLE places DISABLE TRIGGER tile_update_trigger;
         UPDATE places SET name = 'A3' WHERE name = 'A2';
         ALTER TABLE places ENABLE TRIGGER tile_update_trigger;
         {quiet_notify}"
    ))
    .await;
    w.expect(layer, PARIS, &[(ha, "A3")], "notified under another form")
        .await;

    // An id the type rejects doesn't hold up the rest of its batch.
    if let Some(bad) = bad_notify {
        db.client
            .batch_execute(&format!(
                "BEGIN;
                 {bad}
                 UPDATE places SET name = 'A4' WHERE name = 'A3';
                 COMMIT;"
            ))
            .await
            .unwrap();
        w.expect(layer, PARIS, &[(ha, "A4")], "batch with a rejected id")
            .await;
    }
    w
}

fn places_table(id_type: &str, key: &str, layer: &str) -> String {
    format!(
        "CREATE TABLE places (id {id_type} {key}, name text, geom geometry(Polygon, 4326));
         CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON places
            FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('{layer}');"
    )
}

/// The query an update finds rows with must use the id column's index.
async fn assert_lookup_uses_index(
    db: &TestDb,
    layer: usize,
    kind_of: &str,
    base: &str,
    id: &str,
    index: &str,
) {
    let reader = db.reader().await;
    let client = reader.client().await.unwrap();
    let layer = &db.config.sources[0].layers[layer];
    let kind = reader.id_kind(&client, layer).await.unwrap();
    assert_eq!(
        kind,
        crate::postgis::IdKind::Hashed {
            type_name: kind_of.into(),
            base: base.into(),
            stable: true,
        }
    );
    // Rows without a geometry, never drawn, and announced to nobody.
    db.exec(
        "ALTER TABLE places DISABLE TRIGGER tile_update_trigger;
         INSERT INTO places (id, name)
         SELECT md5(i::text)::uuid, 'far' FROM generate_series(1, 20000) i;
         ANALYZE places;",
    )
    .await;
    let sql = crate::postgis::feature_bounds_sql(layer, &kind);
    let plan: Vec<String> = client
        .query(&format!("EXPLAIN {sql}"), &[&vec![id]])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    let plan = plan.join("\n");
    assert!(
        plan.contains(&format!("using {index}")),
        "the lookup doesn't use {index}:\n{plan}"
    );
}

#[tokio::test]
async fn uuid_ids_are_drawn_and_updated() {
    let layer = "it_uuid_places";
    let Some(db) = TestDb::new(
        "it_uuid",
        &places_table("uuid", "PRIMARY KEY", layer),
        &three_sources("it_uuid", layer, ""),
    )
    .await
    else {
        return;
    };
    let a = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
    let quiet = format!(
        "SELECT pg_notify('tile_update', json_build_object('layer', '{layer}', 'id', '{{{}}}')::text);",
        a.to_uppercase()
    );
    let bad = format!(
        "SELECT pg_notify('tile_update', json_build_object('layer', '{layer}', 'id', 'not-a-uuid')::text);"
    );
    let w = any_type_ids_round_trip(
        &db,
        "uuid",
        layer,
        [
            a,
            "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
            "00000000-0000-0000-0000-000000000001",
        ],
        &quiet,
        Some(&bad),
    )
    .await;
    w.listener.abort();
    assert_lookup_uses_index(&db, 0, "uuid", "uuid", a, "places_pkey").await;
}

#[tokio::test]
async fn text_ids_with_any_characters_are_drawn_and_updated() {
    let layer = "it_text_places";
    let Some(db) = TestDb::new(
        "it_text",
        &format!(
            "{}
             CREATE INDEX places_id_idx ON places (id);",
            places_table("text", "", layer)
        ),
        &three_sources("it_text", layer, ""),
    )
    .await
    else {
        return;
    };
    let a = r#"it's "quoted" \ back:slash, {braces}"#;
    // The `layer:id` form, the id taking everything after the first colon.
    let quiet = format!("SELECT pg_notify('tile_update', '{layer}:' || $q${a}$q$);");
    let w = any_type_ids_round_trip(
        &db,
        "text",
        layer,
        [a, "東京 🗺 ünïcødé", " padded \n "],
        &quiet,
        None,
    )
    .await;

    // Rows sharing an id: each is drawn, and a change of one redraws the
    // places of all of them.
    insert_place(&db, "text", Some("dup"), "D1", RIO).await;
    insert_place(&db, "text", Some("dup"), "D2", SYDNEY).await;
    let hd = hashed_id(&db, "text", "dup").await;
    w.expect(layer, RIO, &[(hd, "D1")], "first dup").await;
    w.expect(layer, SYDNEY, &[(hd, "D2")], "second dup").await;
    // One notification of the id, its rows changed unannounced: both
    // places are redrawn.
    db.exec(&format!(
        "ALTER TABLE places DISABLE TRIGGER tile_update_trigger;
         UPDATE places SET name = name || '+' WHERE id = 'dup';
         ALTER TABLE places ENABLE TRIGGER tile_update_trigger;
         SELECT pg_notify('tile_update', json_build_object('layer', '{layer}', 'id', 'dup')::text);"
    ))
    .await;
    w.expect(layer, RIO, &[(hd, "D1+")], "first dup, notified")
        .await;
    w.expect(layer, SYDNEY, &[(hd, "D2+")], "second dup, notified")
        .await;

    // A row without an id can't be looked up, but is drawn (as id 0) when
    // its tiles are redrawn, and its delete clears its place.
    insert_place(&db, "text", None, "N", WEST).await;
    insert_place(&db, "text", Some("e"), "E", WEST).await;
    let he = hashed_id(&db, "text", "e").await;
    w.expect(
        layer,
        WEST,
        &[(0, "N"), (he, "E")],
        "redrawn beside a row without an id",
    )
    .await;
    db.exec("DELETE FROM places WHERE id IS NULL").await;
    w.expect(layer, WEST, &[(he, "E")], "deleted without an id")
        .await;
    w.listener.abort();

    assert_lookup_uses_index(&db, 0, "text", "text", a, "places_id_idx").await;
}

#[tokio::test]
async fn numeric_ids_are_drawn_and_updated() {
    let layer = "it_numeric_places";
    let Some(db) = TestDb::new(
        "it_numeric",
        &places_table("numeric", "PRIMARY KEY", layer),
        &three_sources("it_numeric", layer, ""),
    )
    .await
    else {
        return;
    };
    // 1.5 is 1.50 as numeric, though not as text.
    let quiet =
        format!("SELECT pg_notify('tile_update', '{{\"layer\": \"{layer}\", \"id\": 1.5}}');");
    let bad = format!(
        "SELECT pg_notify('tile_update', json_build_object('layer', '{layer}', 'id', 'x1')::text);"
    );
    let w = any_type_ids_round_trip(
        &db,
        "numeric",
        layer,
        ["1.50", "-2", "12345678901234567890.000001"],
        &quiet,
        Some(&bad),
    )
    .await;
    w.listener.abort();
}

/// The update lookup of tilefeed before ids of any type, verbatim: integer
/// columns must keep it.
fn integer_lookup_before(layer: &crate::config::LayerConfig) -> String {
    let schema = layer.schema.as_deref().unwrap_or("public");
    let geom_col = layer.geometry_column.as_deref().unwrap_or("geom");
    let id_col = layer.id_column.as_deref().unwrap_or("id");

    let geom_4326 = layer.col_4326(geom_col);

    // Affected tiles must cover the label point too, which a
    // label_point_column may place outside the geometry.
    let bounds_geom = match layer.active_label_column() {
        Some(label_col) => format!(
            "ST_Envelope(ST_Collect({geom_4326}, {}))",
            layer.to_4326(&format!(r#"COALESCE("{label_col}", "{geom_col}")"#))
        ),
        None => format!("ST_Envelope({geom_4326})"),
    };
    let mut query = format!(
        r#"SELECT
                "{id_col}"::bigint as feature_id,
                ST_XMin({bounds_geom}) as xmin,
                ST_YMin({bounds_geom}) as ymin,
                ST_XMax({bounds_geom}) as xmax,
                ST_YMax({bounds_geom}) as ymax
            FROM "{schema}"."{table}"
            WHERE "{id_col}" = ANY($1::bigint[]) AND "{geom_col}" IS NOT NULL"#,
        table = layer.table,
    );

    if let Some(ref filter) = layer.filter {
        query.push_str(&format!(" AND ({})", filter));
    }
    query
}

/// Integer ids are drawn and looked up exactly as before: the value is the
/// MVT id (past 2⁵³ and negative ones too), the queries select the bare
/// column, and updates use the same lookup.
#[tokio::test]
async fn integer_ids_keep_their_values_and_queries() {
    use crate::postgis::IdKind;
    let layer = "it_int_places";
    let Some(db) = TestDb::new(
        "it_int_ids",
        &format!(
            "{}
             CREATE TABLE smalls (id smallint PRIMARY KEY, geom geometry(Point, 4326));
             CREATE TABLE ints (id integer PRIMARY KEY, geom geometry(Point, 4326));
             CREATE DOMAIN gid AS integer;
             CREATE TABLE doms (id gid PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO doms VALUES (11, 'D', {});
             CREATE DOMAIN gid2 AS gid;
             CREATE TABLE doms2 (id gid2 PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO doms2 VALUES (12, 'D2', {});",
            places_table("bigint", "PRIMARY KEY", layer),
            square(RIO.0, RIO.1, 0.002),
            square(SYDNEY.0, SYDNEY.1, 0.002)
        ),
        &format!(
            "{}
[[sources]]
name = \"it_int_ids_kinds\"
mbtiles_path = \"{{dir}}/kinds.mbtiles\"
min_zoom = 10
max_zoom = 12
generation_backend = \"native\"

[[sources.layers]]
name = \"it_int_smalls\"
schema = \"it_int_ids\"
table = \"smalls\"

[[sources.layers]]
name = \"it_int_ints\"
schema = \"it_int_ids\"
table = \"ints\"

[[sources.layers]]
name = \"it_int_doms\"
schema = \"it_int_ids\"
table = \"doms\"
properties = [\"name\"]

[[sources.layers]]
name = \"it_int_doms2\"
schema = \"it_int_ids\"
table = \"doms2\"
properties = [\"name\"]
",
            three_sources("it_int_ids", layer, "")
        ),
    )
    .await
    else {
        return;
    };
    let reader = db.reader().await;
    let client = reader.client().await.unwrap();
    let source = &db.config.sources[0];
    let places = &source.layers[0];
    let kinds = &db.config.sources[3].layers;
    for layer in [places, &kinds[0], &kinds[1]] {
        assert_eq!(
            reader.id_kind(&client, layer).await.unwrap(),
            IdKind::Integer,
            "{}",
            layer.name
        );
        assert_eq!(
            reader.feature_id_sql(&client, layer).await.unwrap(),
            r#""id""#
        );
    }
    // A domain over an integer, and a domain over that.
    for layer in &kinds[2..4] {
        assert_eq!(
            reader.id_kind(&client, layer).await.unwrap(),
            IdKind::IntegerDomain,
            "{}",
            layer.name
        );
    }
    // The same lookup, also with a filter and a label column.
    let mut variants = vec![places.clone()];
    let mut filtered = places.clone();
    filtered.filter = Some("name <> 'x'".into());
    variants.push(filtered);
    let mut labelled = places.clone();
    labelled.generate_label_points = true;
    labelled.label_point_column = Some("label".into());
    variants.push(labelled);
    for layer in &variants {
        assert_eq!(
            crate::postgis::feature_bounds_sql(layer, &IdKind::Integer),
            integer_lookup_before(layer)
        );
    }
    // Point thinning hashes the id as it did.
    assert_eq!(
        point_keep_position_sql(r#""id""#),
        r#"(hashtextextended(("id")::text, 0) & 9007199254740991)::float8 / 9007199254740992"#
    );

    let big = 9_007_199_254_740_993i64; // 2⁵³ + 1: not a double
    insert_place(&db, "bigint", Some("1"), "A", PARIS).await;
    insert_place(&db, "bigint", Some(&big.to_string()), "B", TOKYO).await;
    insert_place(&db, "bigint", Some("-5"), "C", NYC).await;
    db.generate().await;
    let mut w = Watched::start(&db).await;
    w.expect(layer, PARIS, &[(1, "A")], "id 1").await;
    w.expect(layer, TOKYO, &[(big as u64, "B")], "id past 2^53")
        .await;
    w.expect(layer, NYC, &[(-5i64 as u64, "C")], "negative id")
        .await;
    // A domain over an integer keeps its value too.
    let t = tile_at(RIO.0, RIO.1, 12);
    let rio = db.store(3).get_tile(t.z, t.x, t.y).unwrap();
    assert_eq!(
        ids_in(rio.as_deref(), "it_int_doms"),
        BTreeSet::from([(11, "D".to_string())])
    );
    let t = tile_at(SYDNEY.0, SYDNEY.1, 12);
    let sydney = db.store(3).get_tile(t.z, t.x, t.y).unwrap();
    assert_eq!(
        ids_in(sydney.as_deref(), "it_int_doms2"),
        BTreeSet::from([(12, "D2".to_string())])
    );

    // Updates by NOTIFY, the id a JSON number.
    let name = source.name.clone();
    let mut listening = false;
    for _ in 0..15 {
        db.exec("UPDATE places SET name = name WHERE id = 1").await;
        if tokio::time::timeout(Duration::from_secs(2), next_update(&mut w.rx, &name))
            .await
            .is_ok()
        {
            listening = true;
            break;
        }
    }
    assert!(listening, "no update reached '{name}'");
    let bigger = big + 2;
    insert_place(&db, "bigint", Some(&bigger.to_string()), "E", WEST).await;
    w.expect(layer, WEST, &[(bigger as u64, "E")], "inserted past 2^53")
        .await;
    db.exec(&format!(
        "UPDATE places SET name = 'B2', geom = {} WHERE id = {big}",
        square(SYDNEY.0, SYDNEY.1, 0.002)
    ))
    .await;
    w.expect(layer, SYDNEY, &[(big as u64, "B2")], "moved")
        .await;
    w.expect(layer, TOKYO, &[], "moved away").await;
    db.exec("DELETE FROM places WHERE id = -5").await;
    w.expect(layer, NYC, &[], "deleted").await;
    w.listener.abort();
}

/// Lookups of ids an update can't find as they are: a type without `=`
/// compares text, ids the column's type rejects are left out (alone or
/// beside valid ones, by its input or a domain's CHECK), a typmod is kept
/// (`char(8)`), and an integer column takes only integers.
#[tokio::test]
async fn feature_bounds_of_odd_ids() {
    let Some(db) = TestDb::new(
        "it_odd_ids",
        &format!(
            "CREATE TABLE jsons (id json, geom geometry(Point, 4326));
             INSERT INTO jsons VALUES ('{{\"a\": 1}}', ST_Point({p}, 4326));
             CREATE TABLE uuids (id uuid PRIMARY KEY, geom geometry(Point, 4326));
             INSERT INTO uuids VALUES ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', ST_Point({p}, 4326));
             CREATE TABLE ints (id int PRIMARY KEY, geom geometry(Point, 4326));
             INSERT INTO ints VALUES (3, ST_Point({p}, 4326));
             CREATE TABLE chars (id char(8) PRIMARY KEY, geom geometry(Point, 4326));
             INSERT INTO chars VALUES ('abc', ST_Point({p}, 4326));
             CREATE DOMAIN code AS text CHECK (VALUE ~ '^[a-z]+$');
             CREATE TABLE codes (id code PRIMARY KEY, geom geometry(Point, 4326));
             INSERT INTO codes VALUES ('ok', ST_Point({p}, 4326));",
            p = format_args!("{}, {}", PARIS.0, PARIS.1)
        ),
        r#"
[[sources]]
name = "it_odd_ids"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12

[[sources.layers]]
name = "it_odd_jsons"
schema = "it_odd_ids"
table = "jsons"

[[sources.layers]]
name = "it_odd_uuids"
schema = "it_odd_ids"
table = "uuids"

[[sources.layers]]
name = "it_odd_ints"
schema = "it_odd_ids"
table = "ints"

[[sources.layers]]
name = "it_odd_chars"
schema = "it_odd_ids"
table = "chars"

[[sources.layers]]
name = "it_odd_codes"
schema = "it_odd_ids"
table = "codes"
"#,
    )
    .await
    else {
        return;
    };
    let reader = db.reader().await;
    let layers = &db.config.sources[0].layers;
    let found = |layer: usize, ids: &[&str]| {
        let reader = &reader;
        let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        async move {
            let found = reader.get_feature_bounds(&layers[layer], &ids).await;
            let found = found.unwrap_or_else(|e| panic!("{}: {e:#}", layers[layer].name));
            for boxes in found.values() {
                assert_eq!(boxes.len(), 1);
                assert!((boxes[0].min_lon - PARIS.0).abs() < 1e-9);
            }
            found.into_keys().collect::<BTreeSet<_>>()
        }
    };
    assert_eq!(
        found(0, &[r#"{"a": 1}"#, "nope"]).await,
        BTreeSet::from([r#"{"a": 1}"#.to_string()])
    );
    let a = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
    assert_eq!(found(1, &["not-a-uuid"]).await, BTreeSet::new());
    assert_eq!(
        found(1, &[a, "zzz", &a.to_uppercase()]).await,
        BTreeSet::from([a.to_string(), a.to_uppercase()])
    );
    assert_eq!(
        found(2, &["3", "03", "x", "3.0", "4"]).await,
        BTreeSet::from(["3".to_string(), "03".to_string()])
    );
    // Cast to character(8), not character(1), which would make it 'a'.
    assert_eq!(
        found(3, &["abc", "abc  "]).await,
        BTreeSet::from(["abc".to_string(), "abc  ".to_string()])
    );
    // A domain's CHECK rejects an id as its type's input would.
    assert_eq!(
        found(4, &["ok", "NOT OK"]).await,
        BTreeSet::from(["ok".to_string()])
    );
}

/// GeoJSON exports (Tippecanoe and GDAL generation) carry the hashed ids,
/// and Tippecanoe's tiles keep them.
#[tokio::test]
async fn exports_and_tippecanoe_carry_hashed_ids() {
    let layer = "it_tc_ids_places";
    let Some(db) = TestDb::new(
        "it_tc_ids",
        &places_table("uuid", "PRIMARY KEY", layer),
        &format!(
            r#"
[[sources]]
name = "it_tc_ids"
mbtiles_path = "{{dir}}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "tippecanoe"

[[sources.layers]]
name = "{layer}"
schema = "it_tc_ids"
table = "places"
properties = ["name"]
generate_label_points = true
"#
        ),
    )
    .await
    else {
        return;
    };
    let a = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
    insert_place(&db, "uuid", Some(a), "A", PARIS).await;
    let ha = hashed_id(&db, "uuid", a).await;
    let reader = db.reader().await;
    let layer_config = &db.config.sources[0].layers[0];
    let path = db.dir.join("export.geojson");
    let path = path.to_str().unwrap();
    let ids = |path: &str| {
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        json["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_u64().expect("a numeric id"))
            .collect::<Vec<_>>()
    };
    reader
        .export_layer_geojson(layer_config, path, None)
        .await
        .unwrap();
    assert_eq!(ids(path), vec![ha]);
    reader
        .export_derived_layer_geojson(
            layer_config,
            DerivedGeomType::LabelPoint(layer_config.label_point_method),
            path,
            None,
        )
        .await
        .unwrap();
    assert_eq!(ids(path), vec![ha]);

    if crate::generator::check_binary("tippecanoe", None).is_err() {
        if std::env::var_os("TILEFEED_REQUIRE_TIPPECANOE").is_some() {
            panic!("TILEFEED_REQUIRE_TIPPECANOE is set but tippecanoe is not on PATH");
        }
        eprintln!("skipped: tippecanoe not on PATH");
        return;
    }
    db.generate().await;
    let t = tile_at(PARIS.0, PARIS.1, 12);
    let data = db.store(0).get_tile(t.z, t.x, t.y).unwrap();
    assert_eq!(
        ids_in(data.as_deref(), layer),
        BTreeSet::from([(ha, "A".to_string())])
    );
    assert_eq!(
        ids_in(data.as_deref(), &format!("{layer}_labels")),
        BTreeSet::from([(ha, "A".to_string())])
    );
}

/// `validate` takes an id column of any type, still reports a missing
/// one, and reports a trigger whose notify function predates non-integer
/// ids (it fails every write of such a row).
#[tokio::test]
async fn validate_takes_any_id_type_and_reports_an_old_notify_function() {
    // The notify function as it was: the id kept in a BIGINT.
    let old_function = r#"
        CREATE FUNCTION old_notify() RETURNS trigger AS $$
        DECLARE
            feature_id BIGINT;
        BEGIN
            feature_id := NEW.id;
            PERFORM pg_notify('it_validate_ids_unheard', feature_id::text);
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;"#;
    let Some(db) = TestDb::new(
        "it_validate_ids",
        &format!(
            "{old_function}
             CREATE TABLE fresh (id uuid PRIMARY KEY, geom geometry(Point, 4326));
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON fresh
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_vi_fresh');
             CREATE TABLE stale (id text, geom geometry(Point, 4326));
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON stale
                FOR EACH ROW EXECUTE FUNCTION old_notify();
             CREATE TABLE stale_ints (id int, geom geometry(Point, 4326));
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON stale_ints
                FOR EACH ROW EXECUTE FUNCTION old_notify();
             CREATE DOMAIN f_d1 AS float8;
             CREATE DOMAIN f_d2 AS f_d1;
             CREATE TABLE floats (id f_d2, geom geometry(Point, 4326));
             CREATE TABLE spans (id interval, geom geometry(Point, 4326));
             CREATE TABLE stamps (id timestamptz, geom geometry(Point, 4326));"
        ),
        r#"
[[sources]]
name = "it_validate_ids"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 4

[[sources.layers]]
name = "it_vi_fresh"
schema = "it_validate_ids"
table = "fresh"

[[sources.layers]]
name = "it_vi_stale"
schema = "it_validate_ids"
table = "stale"

[[sources.layers]]
name = "it_vi_stale_ints"
schema = "it_validate_ids"
table = "stale_ints"

[[sources.layers]]
name = "it_vi_missing"
schema = "it_validate_ids"
table = "fresh"
id_column = "nope"

[[sources.layers]]
name = "it_vi_floats"
schema = "it_validate_ids"
table = "floats"

[[sources.layers]]
name = "it_vi_spans"
schema = "it_validate_ids"
table = "spans"

[[sources.layers]]
name = "it_vi_stamps"
schema = "it_validate_ids"
table = "stamps"
"#,
    )
    .await
    else {
        return;
    };
    let reader = db.reader().await;
    let layers = &db.config.sources[0].layers;
    let issues = |i: usize| {
        let reader = &reader;
        async move { reader.validate_layer(&layers[i]).await.unwrap().issues }
    };
    assert_eq!(issues(0).await, Vec::<String>::new(), "uuid ids");
    let stale = issues(1).await;
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert!(
        stale[0].contains("only takes integer ids") && stale[0].contains("is text"),
        "{stale:?}"
    );
    // Why: the old function fails the write itself.
    let write = db
        .client
        .batch_execute("INSERT INTO stale VALUES ('abc', NULL)")
        .await;
    assert!(write.is_err(), "the old function took a text id");
    // Integer ids never needed the new function.
    assert_eq!(issues(2).await, Vec::<String>::new(), "integer ids");
    let missing = issues(3).await;
    assert_eq!(missing.len(), 1, "{missing:?}");
    assert!(
        missing[0].contains(r#"ID column "nope" does not exist"#),
        "{missing:?}"
    );
    // Ids whose text depends on the session, under domains too (no
    // trigger on these: that issue aside).
    let floats = issues(4).await;
    assert!(
        floats
            .iter()
            .any(|i| i.contains("f_d2, whose text depends on the session's extra_float_digits")),
        "{floats:?}"
    );
    let spans = issues(5).await;
    assert!(
        spans.iter().any(|i| i.contains("IntervalStyle")),
        "{spans:?}"
    );
    // A timestamptz has a key of its own.
    let stamps = issues(6).await;
    assert!(
        stamps.iter().all(|i| i.contains("No tile_update trigger")),
        "{stamps:?}"
    );
}

/// Only an id its column's type rejects is left out of an update's lookup:
/// a data error the rows raise (a division by zero in the filter) fails
/// the lookup, so the batch is retried rather than its tiles left stale.
#[tokio::test]
async fn id_lookup_fails_on_data_errors_that_are_not_ids() {
    let a = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
    let b = "6ba7b810-9dad-11d1-80b4-00c04fd430c8";
    let Some(db) = TestDb::new(
        "it_id_errors",
        &format!(
            "CREATE TABLE places (id uuid PRIMARY KEY, area float8, width float8,
                geom geometry(Point, 4326));
             INSERT INTO places VALUES ('{a}', 2, 1, ST_Point({p}, 4326)),
                ('{b}', 2, 1, ST_Point({p}, 4326));",
            p = format_args!("{}, {}", PARIS.0, PARIS.1)
        ),
        r#"
[[sources]]
name = "it_id_errors"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 10
max_zoom = 12

[[sources.layers]]
name = "it_ie_places"
schema = "it_id_errors"
table = "places"
filter = "area / width > 1"
"#,
    )
    .await
    else {
        return;
    };
    let reader = db.reader().await;
    let layer = &db.config.sources[0].layers[0];
    let lookup = |ids: &[&str]| {
        let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        let reader = &reader;
        async move { reader.get_feature_bounds(layer, &ids).await }
    };
    let keys = |found: HashMap<String, Vec<Bounds>>| found.into_keys().collect::<BTreeSet<_>>();
    assert_eq!(
        keys(lookup(&[a, b]).await.unwrap()),
        BTreeSet::from([a.to_string(), b.to_string()])
    );
    db.exec(&format!("UPDATE places SET width = 0 WHERE id = '{b}'"))
        .await;
    for ids in [&[b][..], &[b, "not-a-uuid"], &[a, b]] {
        let err = lookup(ids)
            .await
            .expect_err("a division by zero is no rejected id");
        assert!(format!("{err:#}").contains("division by zero"), "{err:#}");
    }
    // A rejected id is still left out beside a row that is fine.
    assert_eq!(
        keys(lookup(&[a, "not-a-uuid"]).await.unwrap()),
        BTreeSet::from([a.to_string()])
    );
}

/// An id type whose name needs quoting is drawn by the memory and native
/// encoders (generation and per-tile renders) and looked up by updates, and
/// so is an id column whose name holds `"`. The config refuses such a name
/// (`check_identifiers`), so the test sets it after loading: every id
/// expression escapes the name as `quote_ident` does, as the memory
/// loader always had.
#[tokio::test]
async fn quoted_id_columns_and_types_are_drawn_and_looked_up() {
    let u = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
    let mut sources = String::new();
    for backend in ["memory", "native"] {
        sources.push_str(&format!(
            r#"
[[sources]]
name = "it_quoted_ids_{backend}"
mbtiles_path = "{{dir}}/{backend}.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "{backend}"

[[sources.layers]]
name = "it_qi_uuids"
schema = "it_quoted_ids"
table = "uuids"
id_column = "my_id"
properties = ["name"]

[[sources.layers]]
name = "it_qi_ints"
schema = "it_quoted_ids"
table = "ints"
id_column = "my_id"
properties = ["name"]

[[sources.layers]]
name = "it_qi_weird"
schema = "it_quoted_ids"
table = "weird"
properties = ["name"]
"#
        ));
    }
    let Some(mut db) = TestDb::new(
        "it_quoted_ids",
        &format!(
            r#"CREATE TABLE uuids ("my""id" uuid PRIMARY KEY, name text, geom geometry(Polygon, 4326));
               INSERT INTO uuids VALUES ('{u}', 'U', {sq});
               CREATE TABLE ints ("my""id" int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
               INSERT INTO ints VALUES (7, 'I', {sq});
               CREATE DOMAIN "we""ird" AS text;
               CREATE TABLE weird (id "we""ird" PRIMARY KEY, name text, geom geometry(Polygon, 4326));
               INSERT INTO weird VALUES ('x', 'W', {sq});"#,
            sq = square(PARIS.0, PARIS.1, 0.002)
        ),
        &sources,
    )
    .await
    else {
        return;
    };
    for source in &mut db.config.sources {
        for layer in &mut source.layers[..2] {
            layer.id_column = Some(r#"my"id"#.into());
        }
    }
    let hash = |sql: &'static str| {
        let db = &db;
        async move {
            let h: i64 = db.client.query_one(sql, &[]).await.unwrap().get(0);
            h as u64
        }
    };
    let hu =
        hash(r#"SELECT hashtextextended("my""id"::text, 0) & 9007199254740991 FROM uuids"#).await;
    let hw = hash("SELECT hashtextextended(id::text, 0) & 9007199254740991 FROM weird").await;
    db.generate().await;
    let reader = db.reader().await;
    let want = [
        ("it_qi_uuids", hu, "U"),
        ("it_qi_ints", 7, "I"),
        ("it_qi_weird", hw, "W"),
    ];
    for (i, source) in db.config.sources.iter().enumerate() {
        for z in 10..=12 {
            let t = tile_at(PARIS.0, PARIS.1, z);
            let stored = db.store(i).get_tile(t.z, t.x, t.y).unwrap();
            let rendered = render_tile(source, &reader, &t).await.unwrap();
            for (layer, id, name) in want {
                let want = BTreeSet::from([(id, name.to_string())]);
                assert_eq!(
                    ids_in(stored.as_deref(), layer),
                    want,
                    "{} z{z} {layer} generated",
                    source.name
                );
                assert_eq!(
                    ids_in(rendered.as_deref(), layer),
                    want,
                    "{} z{z} {layer} rendered",
                    source.name
                );
            }
        }
    }
    let layers = &db.config.sources[0].layers;
    for (layer, id) in [(&layers[0], u), (&layers[1], "7"), (&layers[2], "x")] {
        let found = reader
            .get_feature_bounds(layer, &[id.to_string(), "zzz".to_string()])
            .await
            .unwrap_or_else(|e| panic!("{}: {e:#}", layer.name));
        assert_eq!(
            found.into_keys().collect::<Vec<_>>(),
            vec![id.to_string()],
            "{}",
            layer.name
        );
    }
}

// ---------------------------------------------------------------------------
// Ids the same in every session
// ---------------------------------------------------------------------------

/// A login role of a test's own ([`as_other_session`]), dropped when this
/// is, even when the test fails: its privileges, its sessions and the role.
struct OtherSession {
    role: String,
    admin: crate::config::DatabaseConfig,
}

impl Drop for OtherSession {
    fn drop(&mut self) {
        let (role, admin) = (self.role.clone(), self.admin.clone());
        // Drop runs inside the test's runtime: clean up on a thread with its
        // own, and wait for it.
        let done = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let tls = crate::pgtls::make_tls_connector(&admin).unwrap();
                let (client, connection) = admin.pg_config().connect(tls).await?;
                tokio::spawn(connection);
                client
                    .batch_execute(&format!(
                        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{role}';
                         DROP OWNED BY {role};
                         DROP ROLE {role};"
                    ))
                    .await
            })
        })
        .join();
        if !matches!(done, Ok(Ok(()))) {
            eprintln!("test role {} not dropped: {done:?}", self.role);
        }
    }
}

/// Switch `db`'s tilefeed connections to a login role of the test's own
/// (with a random password), whose sessions read and write dates month
/// first, in Auckland's time zone, with SQL-standard intervals, unlike the
/// writer's ([`WRITER_SESSION`]), and let it read `schema`. The role lives
/// as long as the guard returned.
async fn as_other_session(db: &mut TestDb, schema: &str) -> OtherSession {
    let role = format!("tilefeed_test_{schema}_{}", std::process::id());
    // The server makes the password up and sets it: it never travels in a
    // statement, only back to the connection settings.
    db.client
        .batch_execute(&format!(
            "DO $$
             DECLARE secret text := md5(random()::text || clock_timestamp()::text);
             BEGIN
                 -- Left by a run that was killed: its password was as random.
                 IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{role}') THEN
                     DROP OWNED BY {role};
                     DROP ROLE {role};
                 END IF;
                 EXECUTE format('CREATE ROLE %I LOGIN PASSWORD %L', '{role}', secret);
                 PERFORM set_config('tilefeed_test.login', secret, false);
             END $$;"
        ))
        .await
        .unwrap();
    let login: String = db
        .client
        .query_one(
            "SELECT current_setting('tilefeed_test.login'), set_config('tilefeed_test.login', '', false)",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let guard = OtherSession {
        role: role.clone(),
        admin: db.config.database.clone(),
    };
    db.client
        .batch_execute(&format!(
            "ALTER ROLE {role} SET DateStyle = 'SQL, MDY';
             ALTER ROLE {role} SET TimeZone = 'Pacific/Auckland';
             ALTER ROLE {role} SET IntervalStyle = 'sql_standard';
             GRANT USAGE ON SCHEMA {schema} TO {role};
             GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO {role};
             -- information_schema.triggers shows only tables a role has
             -- more than SELECT on (`validate` reads it).
             GRANT TRIGGER ON ALL TABLES IN SCHEMA {schema} TO {role};"
        ))
        .await
        .unwrap();
    db.config.database.user = role;
    db.config.database.password = login;
    // The role's settings are what its sessions run with.
    let reader = db.reader().await;
    let client = reader.client().await.unwrap();
    let row = client
        .query_one(
            "SELECT current_setting('DateStyle'), current_setting('TimeZone')",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (row.get::<_, String>(0), row.get::<_, String>(1)),
        ("SQL, MDY".to_string(), "Pacific/Auckland".to_string())
    );
    guard
}

/// The writer's session: German dates, India's time zone (whose
/// abbreviation, IST, reads back as Israel's), ISO 8601 intervals.
const WRITER_SESSION: &str = "SET DateStyle = 'German, DMY';
     SET TimeZone = 'Asia/Kolkata';
     SET IntervalStyle = 'iso_8601';
     SET extra_float_digits = 0;";

/// [`any_type_ids_round_trip`] for a date or time id, written by a session
/// with other settings than tilefeed's: the MVT ids are the hashes of the
/// keys, the same in both, and every update finds its row.
async fn ids_of_every_session(
    schema: &str,
    id_type: &str,
    sql_type: &str,
    domains: &str,
    ids: [&str; 3],
    another_form: &str,
) {
    let layer = format!("{schema}_places");
    let Some(mut db) = TestDb::new(
        schema,
        &format!("{domains}{}", places_table(sql_type, "PRIMARY KEY", &layer)),
        &three_sources(schema, &layer, ""),
    )
    .await
    else {
        return;
    };
    let _role = as_other_session(&mut db, schema).await;
    db.exec(WRITER_SESSION).await;
    let quiet = format!(
        "SELECT pg_notify('tile_update', json_build_object('layer', '{layer}', 'id', '{another_form}')::text);"
    );
    let bad = format!(
        "SELECT pg_notify('tile_update', json_build_object('layer', '{layer}', 'id', 'no date')::text);"
    );
    let w = any_type_ids_round_trip(&db, id_type, &layer, ids, &quiet, Some(&bad)).await;
    w.listener.abort();
}

#[tokio::test]
async fn date_ids_are_the_same_in_every_session() {
    ids_of_every_session(
        "it_ses_date",
        "date",
        "date",
        "",
        // 2024-02-03 is 03.02.2024 to the writer, which tilefeed, month
        // first, would read as 2 March.
        ["2024-02-03", "1999-12-31", "2024-11-05"],
        "2024-02-03 00:00:00",
    )
    .await;
}

#[tokio::test]
async fn timestamp_ids_are_the_same_in_every_session() {
    ids_of_every_session(
        "it_ses_ts",
        "timestamp",
        "timestamp",
        "",
        [
            "2024-02-03T04:05:06.5",
            "1999-12-31T23:59:59",
            "2024-11-05T00:00:00.000001",
        ],
        "2024-02-03 04:05:06.500",
    )
    .await;
}

#[tokio::test]
async fn timestamptz_ids_are_the_same_in_every_session() {
    ids_of_every_session(
        "it_ses_tstz",
        "timestamptz",
        "timestamptz",
        "",
        [
            "2024-02-03T04:05:06.5+00",
            "1999-12-31T23:59:59-08",
            "2024-11-05T00:00:00.000001+05:30",
        ],
        // The instant, in another zone.
        "2024-02-03 15:05:06.5+11",
    )
    .await;
}

/// A domain over a domain over a `timestamptz` is keyed as one.
#[tokio::test]
async fn timestamptz_domain_ids_are_the_same_in_every_session() {
    ids_of_every_session(
        "it_ses_tzd",
        "tz_d2",
        "tz_d2",
        "CREATE DOMAIN tz_d1 AS timestamptz; CREATE DOMAIN tz_d2 AS tz_d1;",
        [
            "2024-02-03T04:05:06.5+00",
            "1999-12-31T23:59:59-08",
            "2024-11-05T00:00:00.000001+05:30",
        ],
        "2024-02-03T04:05:06.5",
    )
    .await;
}

/// The `id` of each notification on `channel` while `sql` runs, in order.
async fn notified_ids(db: &TestDb, channel: &str, sql: &str) -> Vec<serde_json::Value> {
    use futures_util::StreamExt;
    let tls = crate::pgtls::make_tls_connector(&db.config.database).unwrap();
    let (client, mut connection) = db.config.database.pg_config().connect(tls).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let conn = tokio::spawn(async move {
        let mut stream = futures_util::stream::poll_fn(move |cx| connection.poll_message(cx));
        while let Some(Ok(message)) = stream.next().await {
            if let tokio_postgres::AsyncMessage::Notification(n) = message {
                let _ = tx.send(n.payload().to_string());
            }
        }
    });
    client
        .batch_execute(&format!("LISTEN {channel}; {WRITER_SESSION} {sql}"))
        .await
        .unwrap();
    let mut ids = Vec::new();
    while let Ok(Some(payload)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
        let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
        ids.push(v["id"].clone());
    }
    conn.abort();
    ids
}

/// The ids the notify trigger sends, from a writer with other settings than
/// tilefeed's, and the keys tilefeed hashes in its own session: integers and
/// domains over them (at any depth) as JSON numbers; dates and timestamps in
/// ISO 8601, a `timestamptz` at UTC; other types as their text.
#[tokio::test]
async fn notified_ids_are_the_keys_tilefeed_hashes() {
    let types = [
        // (table, column type, id written, the id notified)
        ("i_d2", "int_d2", "11", serde_json::json!(11)),
        (
            "i_big",
            "bigint",
            "9007199254740993",
            serde_json::json!(9007199254740993i64),
        ),
        ("d", "date", "2024-02-03", serde_json::json!("2024-02-03")),
        (
            "ts",
            "timestamp",
            "2024-02-03 04:05:06.5",
            serde_json::json!("2024-02-03T04:05:06.5"),
        ),
        (
            "tz",
            "timestamptz",
            "2024-02-03 04:05:06.5+00",
            serde_json::json!("2024-02-03T04:05:06.5"),
        ),
        (
            "tz_inf",
            "timestamptz",
            "infinity",
            serde_json::json!("infinity"),
        ),
        (
            "tz_d",
            "tz_d2",
            "2024-02-03 09:35:06.5+05:30",
            serde_json::json!("2024-02-03T04:05:06.5"),
        ),
        (
            "d_bc",
            "date",
            "0044-03-15 BC",
            serde_json::json!("0044-03-15 BC"),
        ),
        ("t", "time", "04:05:06.5", serde_json::json!("04:05:06.5")),
        (
            "ttz",
            "timetz",
            "04:05:06.5+02:30",
            serde_json::json!("04:05:06.5+02:30"),
        ),
        (
            "u",
            "uuid",
            "5f1e7b3c-0000-4000-8000-000000000001",
            serde_json::json!("5f1e7b3c-0000-4000-8000-000000000001"),
        ),
        ("n", "numeric", "1.50", serde_json::json!("1.50")),
    ];
    let mut sql = String::from(
        "CREATE DOMAIN int_d1 AS integer; CREATE DOMAIN int_d2 AS int_d1;
         CREATE DOMAIN tz_d1 AS timestamptz; CREATE DOMAIN tz_d2 AS tz_d1;",
    );
    let mut sources = String::from(
        r#"
[[sources]]
name = "it_keys"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 4
"#,
    );
    for (table, id_type, _, _) in &types {
        sql.push_str(&format!(
            "CREATE TABLE {table} (id {id_type}, geom geometry(Point, 4326));
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON {table}
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('{table}', '', 'it_keys');"
        ));
        sources.push_str(&format!(
            "\n[[sources.layers]]\nname = \"{table}\"\nschema = \"it_keys\"\ntable = \"{table}\"\n"
        ));
    }
    let Some(mut db) = TestDb::new("it_keys", &sql, &sources).await else {
        return;
    };
    let writes: String = types
        .iter()
        .map(|(table, id_type, id, _)| {
            format!("INSERT INTO it_keys.{table} VALUES ('{id}'::{id_type}, NULL);")
        })
        .collect();
    let deletes: String = types
        .iter()
        .map(|(table, _, _, _)| format!("DELETE FROM it_keys.{table};"))
        .collect();
    let want: Vec<_> = types.iter().map(|t| t.3.clone()).collect();
    // Search path aside: the domains are the schema's.
    let ids = notified_ids(
        &db,
        "it_keys",
        &format!("SET search_path = it_keys, public; {writes}"),
    )
    .await;
    assert_eq!(ids, want, "inserts");
    // A delete sends the old row's id.
    assert_eq!(
        notified_ids(&db, "it_keys", &deletes).await,
        want,
        "deletes"
    );

    // tilefeed, in a session of its own settings, hashes what was sent.
    db.exec(&format!("SET search_path = it_keys, public; {writes}"))
        .await;
    let _role = as_other_session(&mut db, "it_keys").await;
    let reader = db.reader().await;
    let client = reader.client().await.unwrap();
    for (layer, (table, _, _, sent)) in db.config.sources[0].layers.iter().zip(&types) {
        let kind = reader.id_kind(&client, layer).await.unwrap();
        let row = client
            .query_one(
                &format!(
                    "SELECT {}::text, {} FROM it_keys.{table}",
                    kind.key_sql(r#""id""#),
                    kind.select_sql(r#""id""#)
                ),
                &[],
            )
            .await
            .unwrap();
        let key: String = row.get(0);
        let id: i64 = row.get(1);
        match sent {
            // Integers, and domains over them, keep their values.
            serde_json::Value::Number(n) => {
                assert_eq!(Some(id), n.as_i64(), "{table}");
            }
            _ => {
                assert_eq!(Some(key.as_str()), sent.as_str(), "{table}");
                let hash: i64 = client
                    .query_one("SELECT hashtextextended($1, 0) & 9007199254740991", &[&key])
                    .await
                    .unwrap()
                    .get(0);
                assert_eq!(id, hash, "{table}");
            }
        }
    }
}

/// Point thinning hashes a timestamptz id's key in every backend, so
/// memory and native keep the same points in tilefeed's session, whatever
/// its settings.
#[tokio::test]
async fn timestamptz_ids_thin_alike_in_memory_and_native() {
    let mut sources = String::new();
    for backend in ["native", "memory"] {
        sources.push_str(&format!(
            r#"
[[sources]]
name = "it_ses_thin_{backend}"
mbtiles_path = "{{dir}}/{backend}.mbtiles"
min_zoom = 0
max_zoom = 3
generation_backend = "{backend}"

[[sources.layers]]
name = "pts"
schema = "it_ses_thin"
table = "pts"
properties = ["name"]
"#
        ));
    }
    let Some(mut db) = TestDb::new(
        "it_ses_thin",
        "CREATE TABLE pts (id timestamptz PRIMARY KEY, name text, geom geometry(Point, 4326));
         INSERT INTO pts SELECT timestamptz '2024-01-01 00:00+00' + i * interval '1 hour', 'p' || i,
             ST_SetSRID(ST_MakePoint((i * 37) % 360 - 179.5, (i * 53) % 160 - 79.5), 4326)
         FROM generate_series(1, 400) i;",
        &sources,
    )
    .await
    else {
        return;
    };
    let _role = as_other_session(&mut db, "it_ses_thin").await;
    db.generate().await;
    let names = |source: usize, z: u8| -> BTreeSet<String> {
        let store = db.store(source);
        let mut names = BTreeSet::new();
        for x in 0..1u32 << z {
            for y in 0..1u32 << z {
                if let Some(data) = store.get_tile(z, x, y).unwrap() {
                    for props in decode(&data).remove("pts").unwrap_or_default() {
                        names.insert(props["name"].clone());
                    }
                }
            }
        }
        names
    };
    for z in 0..=3u8 {
        let native = names(0, z);
        assert!(native.len() < 400 || z == 3, "z{z}: nothing thinned");
        assert_eq!(names(1, z), native, "z{z}");
    }
}

/// A test's own login role is dropped when the test ends, also when it
/// fails: none is left in a shared cluster.
#[tokio::test]
async fn a_failed_test_drops_its_role() {
    let Some(mut db) = TestDb::new(
        "it_role_drop",
        "CREATE TABLE t (id int);",
        r#"
[[sources]]
name = "it_role_drop"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 0

[[sources.layers]]
name = "t"
schema = "it_role_drop"
table = "t"
"#,
    )
    .await
    else {
        return;
    };
    let admin = db.config.database.clone();
    let failed = tokio::spawn(async move {
        let _role = as_other_session(&mut db, "it_role_drop").await;
        // A session of the role open, as a test's listener would have.
        let reader = db.reader().await;
        let _client = reader.client().await.unwrap();
        panic!("the test fails");
    })
    .await;
    assert!(failed.unwrap_err().is_panic());
    let tls = crate::pgtls::make_tls_connector(&admin).unwrap();
    let (client, connection) = admin.pg_config().connect(tls).await.unwrap();
    tokio::spawn(connection);
    let left: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_roles WHERE rolname = $1",
            &[&format!(
                "tilefeed_test_it_role_drop_{}",
                std::process::id()
            )],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(left, 0, "the role is left");
}

/// Every tilefeed connection runs with JIT off (tile queries are short,
/// and compiling them took most of a zoom-0 tile's time), set once it is
/// made, not by a startup option: the main pool, a source pool (with its
/// statement timeout too), and the LISTEN connection. `jit = true` keeps
/// the server's setting.
#[tokio::test]
async fn sessions_run_with_jit_off_unless_jit_is_kept() {
    let Some(db) = TestDb::new(
        "it_jit",
        "CREATE TABLE t (id int);",
        r#"
[[sources]]
name = "it_jit"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 0

[[sources.layers]]
name = "t"
schema = "it_jit"
table = "t"
"#,
    )
    .await
    else {
        return;
    };
    async fn setting(client: &tokio_postgres::Client) -> (String, String) {
        let row = client
            .query_one(
                "SELECT current_setting('jit'), current_setting('statement_timeout')",
                &[],
            )
            .await
            .unwrap();
        (row.get(0), row.get(1))
    }
    // What the server gives a session without options.
    let bare = db.config.database.pg_config();
    assert_eq!(bare.get_options(), None, "no startup options");
    let tls = crate::pgtls::make_tls_connector(&db.config.database).unwrap();
    let (client, connection) = bare.connect(tls.clone()).await.unwrap();
    tokio::spawn(connection);
    let (server_jit, _) = setting(&client).await;

    let main = db.reader().await;
    assert_eq!(
        setting(&main.client().await.unwrap()).await.0,
        "off",
        "main pool"
    );
    let pools = crate::pools::Pools::new(&Default::default());
    let source_db = crate::config::SourceDatabaseConfig::default()
        .resolve_for_pool(&db.config.database)
        .unwrap();
    let pool = pools.get(&source_db).unwrap();
    let (jit, timeout) = setting(&pool.reader.client().await.unwrap()).await;
    assert_eq!(jit, "off", "source pool");
    assert_ne!(timeout, "0", "and its statement timeout");
    let (client, _pump, _) = crate::updater::connect_listener(
        &db.config.database,
        crate::updater::LISTEN_CONNECT_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(setting(&client).await.0, "off", "the LISTEN connection");

    // Kept: the server's, everywhere.
    let mut kept = db.config.database.clone();
    kept.jit = true;
    let main = crate::postgis::PostgisReader::connect(&kept).await.unwrap();
    assert_eq!(setting(&main.client().await.unwrap()).await.0, server_jit);
    let source_db = crate::config::SourceDatabaseConfig::default()
        .resolve_for_pool(&kept)
        .unwrap();
    let pool = pools.get(&source_db).unwrap();
    assert_eq!(
        setting(&pool.reader.client().await.unwrap()).await.0,
        server_jit
    );
    let (client, _pump, _) =
        crate::updater::connect_listener(&kept, crate::updater::LISTEN_CONNECT_TIMEOUT)
            .await
            .unwrap();
    assert_eq!(setting(&client).await.0, server_jit);
}

/// A setting the server doesn't have (as `jit` before PostgreSQL 11) is
/// skipped when a connection is set up, and the connection serves queries;
/// another error (a bad value) fails it.
#[tokio::test]
async fn a_session_setting_the_server_lacks_is_skipped() {
    let Some(db) = TestDb::new(
        "it_jit_unknown",
        "CREATE TABLE t (id int);",
        r#"
[[sources]]
name = "it_jit_unknown"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 0

[[sources.layers]]
name = "t"
schema = "it_jit_unknown"
table = "t"
"#,
    )
    .await
    else {
        return;
    };
    let pool = |setup: &'static str| {
        let manager = deadpool_postgres::Manager::from_config(
            db.config.database.pg_config(),
            crate::pgtls::make_tls_connector(&db.config.database).unwrap(),
            deadpool_postgres::ManagerConfig::default(),
        );
        crate::postgis::with_session_setup(deadpool_postgres::Pool::builder(manager), Some(setup))
            .max_size(1)
            .build()
            .unwrap()
    };
    let unknown = pool("SET tilefeed_no_such_setting = off");
    let client = unknown.get().await.expect("connected without the setting");
    let one: i32 = client.query_one("SELECT 1", &[]).await.unwrap().get(0);
    assert_eq!(one, 1);
    let bad = pool("SET jit = sideways");
    assert!(bad.get().await.is_err(), "a bad value fails the connection");
}

// --- per-source status ---

/// Source `name`'s status in `registry`.
fn status_of(registry: &crate::registry::Registry, name: &str) -> crate::status::StatusView {
    registry.get(name).expect("the source").status.view()
}

/// Wait (up to `secs`) until source `name`'s status is `done`; it then.
async fn status_until(
    registry: &crate::registry::Registry,
    name: &str,
    secs: u64,
    done: impl Fn(&crate::status::StatusView) -> bool,
) -> crate::status::StatusView {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let status = status_of(registry, name);
        if done(&status) {
            return status;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "source {name}: status still {status:?} after {secs}s"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Wait until the listener LISTENs on `channel`: a notification sent from
/// then on is heard.
async fn listening_on(registry: &crate::registry::Registry, channel: &str) {
    for _ in 0..1000 {
        if registry.listener.channels().contains(channel) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never listened on {channel}");
}

/// A native config source `name` over `schema.parks` (one park in Paris),
/// whose trigger names layer `{name}_parks`.
async fn status_db(name: &str, debounce_ms: u64) -> Option<TestDb> {
    let mut db = TestDb::new(
        name,
        &format!(
            "CREATE TABLE parks (id serial PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks (name, geom) VALUES ('Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('{name}_parks');",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        &format!(
            r#"
[[sources]]
name = "{name}"
mbtiles_path = "{{dir}}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "{name}_parks"
schema = "{name}"
table = "parks"
"#
        ),
    )
    .await?;
    // Long enough to see the changes wait.
    db.config.updates.debounce_ms = Some(debounce_ms);
    db.generate().await;
    Some(db)
}

/// `status_db`'s source, listened to: the registry, the events, the listener.
async fn listen_to_status_db(
    db: &TestDb,
) -> (
    Arc<crate::registry::Registry>,
    EventRx,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let name = db.config.sources[0].name.clone();
    let mut stores = HashMap::new();
    stores.insert(name, Arc::new(Mutex::new(db.store(0))));
    let (registry, rx, listener) = listen_to_config_sources(db, stores);
    listening_on(&registry, db.config.updates.channel()).await;
    (registry, rx, listener)
}

/// An insert is pending from when it is heard until it is drawn; then the
/// status says when the data changed and when, and how many, tiles were
/// drawn.
#[tokio::test]
async fn status_counts_an_insert_until_it_is_drawn() {
    let Some(db) = status_db("it_st_ins", 1000).await else {
        return;
    };
    let (registry, mut rx, listener) = listen_to_status_db(&db).await;
    let before = status_of(&registry, "it_st_ins");
    assert_eq!(before.state, crate::status::State::Idle);
    assert_eq!(before.pending_updates, 0);
    assert_eq!(before.last_change_at, None);
    assert_eq!(before.last_update_at, None);

    db.exec(&format!(
        "INSERT INTO parks (name, geom) VALUES ('Tuileries', {})",
        square(PARIS.0, PARIS.1, 0.001)
    ))
    .await;
    let waiting = status_until(&registry, "it_st_ins", 5, |s| s.pending_updates > 0).await;
    assert_eq!(waiting.pending_updates, 1);
    assert_eq!(waiting.state, crate::status::State::Updating);
    assert!(waiting.last_change_at.is_some());
    assert_eq!(waiting.last_update_at, None, "not drawn yet");

    next_update(&mut rx, "it_st_ins").await;
    let done = status_until(&registry, "it_st_ins", 5, |s| s.pending_updates == 0).await;
    assert_eq!(done.state, crate::status::State::Idle);
    assert_eq!(done.last_change_at, waiting.last_change_at);
    assert!(done.last_update_at.is_some(), "{done:?}");
    assert!(done.last_update_tiles.unwrap() > 0, "{done:?}");
    listener.abort();
}

/// Every notification of a burst inside one debounce window counts, each
/// edit of the same row too, and all of them stop counting once their one
/// batch is drawn.
#[tokio::test]
async fn status_counts_every_notification_of_a_burst() {
    let Some(db) = status_db("it_st_burst", 2000).await else {
        return;
    };
    let (registry, mut rx, listener) = listen_to_status_db(&db).await;
    let sq = square(PARIS.0, PARIS.1, 0.001);
    // Three rows in one statement, then the same row twice.
    db.exec(&format!(
        "INSERT INTO parks (name, geom) VALUES ('A', {sq}), ('B', {sq}), ('C', {sq})"
    ))
    .await;
    db.exec("UPDATE parks SET name = 'A2' WHERE name = 'A'")
        .await;
    db.exec("UPDATE parks SET name = 'A3' WHERE name = 'A2'")
        .await;
    let all = status_until(&registry, "it_st_burst", 5, |s| s.pending_updates >= 5).await;
    assert_eq!(all.pending_updates, 5, "{all:?}");

    next_update(&mut rx, "it_st_burst").await;
    let done = status_until(&registry, "it_st_burst", 5, |s| s.pending_updates == 0).await;
    assert!(done.last_update_tiles.unwrap() > 0);
    assert_eq!(
        crate::metrics::metrics()
            .update_batches
            .with(&["it_st_burst"])
            .get(),
        1,
        "one batch"
    );
    listener.abort();
}

/// A batch that fails (its table is gone) counts while it is retried and
/// stops counting once it is given up on.
#[tokio::test]
async fn status_stops_counting_a_failed_update_once_given_up() {
    let Some(db) = status_db("it_st_fail", 200).await else {
        return;
    };
    let (registry, _rx, listener) = listen_to_status_db(&db).await;
    // Announced as the transaction commits, by when the table is renamed.
    db.exec(&format!(
        "INSERT INTO parks (name, geom) VALUES ('Tuileries', {});
         ALTER TABLE parks RENAME TO parks_gone",
        square(PARIS.0, PARIS.1, 0.001)
    ))
    .await;
    status_until(&registry, "it_st_fail", 5, |s| s.pending_updates > 0).await;
    let source = registry.get("it_st_fail").unwrap();
    let failures = || {
        source
            .stats
            .update_failures
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    for _ in 0..500 {
        if failures() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(failures() > 0, "the update never failed");
    assert_eq!(
        status_of(&registry, "it_st_fail").pending_updates,
        1,
        "retried"
    );

    // Retried after 1, 2 and 4 seconds, then given up on.
    let done = status_until(&registry, "it_st_fail", 30, |s| s.pending_updates == 0).await;
    assert_eq!(failures(), 4);
    assert_eq!(done.state, crate::status::State::Idle);
    assert_eq!(done.last_update_at, None, "nothing was drawn");
    assert!(done.last_change_at.is_some());
    listener.abort();
}

/// A memory source's low zooms wait for their flush: the change counts
/// after its deeper zooms are drawn, until the low ones are.
#[tokio::test]
async fn status_counts_held_low_zooms_until_flushed() {
    let Some(db) = TestDb::new_with_updates(
        "it_st_low",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_st_low_parks');",
            square(PARIS.0, PARIS.1, 0.02)
        ),
        r#"
[[sources]]
name = "it_st_low"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 3
max_zoom = 6
generation_backend = "memory"

[[sources.layers]]
name = "it_st_low_parks"
schema = "it_st_low"
table = "parks"
reduce_low_zooms = false
"#,
        "low_zoom_max = 4\nlow_zoom_debounce_ms = 2000",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let (registry, mut rx, listener) = listen_to_status_db(&db).await;
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    let now = next_update(&mut rx, "it_st_low").await;
    assert!(now.iter().all(|a| a.min_zoom >= 5), "{now:?}");
    // The event goes out as the deeper zooms are written, just before the
    // update is recorded.
    let held = status_until(&registry, "it_st_low", 5, |s| s.last_update_at.is_some()).await;
    assert_eq!(held.pending_updates, 1, "its low zooms wait: {held:?}");
    assert_eq!(held.state, crate::status::State::Updating);

    let later = next_update(&mut rx, "it_st_low").await;
    assert!(later.iter().all(|a| a.max_zoom <= 4), "{later:?}");
    let done = status_until(&registry, "it_st_low", 5, |s| s.pending_updates == 0).await;
    assert_eq!(done.state, crate::status::State::Idle);
    assert!(
        done.last_update_at > held.last_update_at,
        "{held:?} then {done:?}"
    );
    listener.abort();
}

/// An on-demand source's change counts until its rendered tiles are
/// dropped, and the admin API's source and list views show it.
#[tokio::test]
async fn status_of_on_demand_invalidations_in_the_admin_api() {
    let Some(mut db) = TestDb::new(
        "it_st_od",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_st_od_parks', '', 'it_st_od');",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        ADMIN_ONLY,
    )
    .await
    else {
        return;
    };
    db.config.updates.debounce_ms = Some(1000);
    let mut d = Dynamic::start(&db);
    let (status, body) =
        d.h.put(
            "it-st-od",
            on_demand_source(
                "it_st_od",
                &[("it_st_od_parks", "parks")],
                serde_json::json!({ "channel": "it_st_od" }),
            ),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    assert_eq!(body["source"]["status"]["state"], "idle");
    assert_eq!(
        d.name_at("it-st-od", "it_st_od_parks", PARIS).await,
        "Luxembourg"
    );
    d.listening(&["it_st_od"]).await;

    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    async fn one(d: &Dynamic) -> serde_json::Value {
        d.h.get("/admin/sources/it-st-od").await.1["status"].clone()
    }
    let mut waiting = serde_json::Value::Null;
    for _ in 0..500 {
        waiting = one(&d).await;
        if waiting["pending_updates"] != 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(waiting["pending_updates"], 1, "{waiting}");
    assert_eq!(waiting["state"], "updating");
    assert!(waiting["last_change_at"].is_string());
    assert!(waiting["last_update_at"].is_null());
    let (_, all) = d.h.get("/admin/sources").await;
    assert_eq!(all["sources"][0]["id"], "it-st-od");
    assert_eq!(all["sources"][0]["status"]["pending_updates"], 1);

    next_update(&mut d.rx, "it-st-od").await;
    let done = status_until(&d.h.registry, "it-st-od", 5, |s| s.pending_updates == 0).await;
    assert_eq!(done.state, crate::status::State::Idle);
    let shown = one(&d).await;
    assert_eq!(shown["pending_updates"], 0);
    assert!(shown["last_update_at"].is_string(), "{shown}");
    assert!(shown["last_update_tiles"].as_u64().unwrap() > 0, "{shown}");
    let (_, all) = d.h.get("/admin/sources").await;
    assert_eq!(all["sources"][0]["status"], shown);
    assert_eq!(
        d.name_at("it-st-od", "it_st_od_parks", PARIS).await,
        "Jardin"
    );
}

/// `GET /status` on the tile port shows a config source's status as its
/// updates come and go.
#[tokio::test]
async fn status_endpoint_shows_config_sources() {
    use tower::util::ServiceExt;
    let Some(db) = status_db("it_st_http", 1000).await else {
        return;
    };
    let (registry, mut rx, listener) = listen_to_status_db(&db).await;
    let app = crate::server::build_server(
        &Arc::new(db.config.clone()),
        registry.clone(),
        None,
        None,
        None,
    )
    .unwrap()
    .into_router();
    let get = || async {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::get("/status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["sources"][0]["id"], "it_st_http", "{body}");
        body["sources"][0]["status"].clone()
    };
    assert_eq!(get().await["pending_updates"], 0);

    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    status_until(&registry, "it_st_http", 5, |s| s.pending_updates > 0).await;
    let waiting = get().await;
    assert_eq!(waiting["pending_updates"], 1);
    assert_eq!(waiting["state"], "updating");
    assert!(waiting["last_change_at"].is_string());

    next_update(&mut rx, "it_st_http").await;
    status_until(&registry, "it_st_http", 5, |s| s.pending_updates == 0).await;
    let done = get().await;
    assert_eq!(done["state"], "idle");
    assert!(done["last_update_at"].is_string(), "{done}");
    assert!(done["last_update_tiles"].as_u64().unwrap() > 0, "{done}");
    listener.abort();
}

// ---------------------------------------------------------------------------
// Low zooms of a small source, through updates
// ---------------------------------------------------------------------------

const AUCKLAND: (f64, f64) = (174.76, -36.85);
/// Where Rio moves to: beside Sydney, in its tile down to zoom 9.
const BY_SYDNEY: (f64, f64) = (151.7, -33.87);

/// Whether `tippecanoe` is on PATH; panics without it under
/// `TILEFEED_REQUIRE_TIPPECANOE`.
fn tippecanoe_available() -> bool {
    if crate::generator::check_binary("tippecanoe", None).is_ok() {
        return true;
    }
    if std::env::var_os("TILEFEED_REQUIRE_TIPPECANOE").is_some() {
        panic!("TILEFEED_REQUIRE_TIPPECANOE is set but tippecanoe is not on PATH");
    }
    eprintln!("skipped: tippecanoe not on PATH");
    false
}

/// The names a layer draws at each zoom, over every tile given.
type NamesByZoom = BTreeMap<u8, BTreeSet<String>>;

fn names_by_zoom<'a>(
    tiles: impl IntoIterator<Item = (u8, Option<&'a [u8]>)>,
    layer: &str,
) -> NamesByZoom {
    let mut out = NamesByZoom::new();
    for (z, data) in tiles {
        let names = out.entry(z).or_default();
        if let Some(features) = data.map(decode).and_then(|mut t| t.remove(layer)) {
            names.extend(features.into_iter().map(|p| p["name"].clone()));
        }
    }
    out
}

/// [`names_by_zoom`] of every stored tile of `store`, zooms 0..=`max`.
fn stored_names_by_zoom(store: &MbtilesStore, layer: &str, max: u8) -> NamesByZoom {
    let tiles: Vec<(u8, Vec<u8>)> = store
        .all_tile_coords()
        .unwrap()
        .into_iter()
        .map(|(z, x, tms_y)| (z, store.get_tile_raw_tms(z, x, tms_y).unwrap().unwrap()))
        .collect();
    let mut names = names_by_zoom(tiles.iter().map(|(z, d)| (*z, Some(d.as_slice()))), layer);
    for z in 0..=max {
        names.entry(z).or_default();
    }
    names
}

/// A source of a handful of points, zooms 0–14, drawn by every backend.
/// Tippecanoe's own file keeps the first point of every tile at every zoom
/// (its drop rate thins the rest), so even zoom 0 shows a point. The
/// updates redraw a Tippecanoe file's tiles with tilefeed's thinning, which
/// once kept a share of the points by id alone: a share of five points is
/// none, so one edit left zooms 0–9 empty, untouched points and all. Every
/// backend, before and after each edit, draws at each zoom what a fresh
/// Tippecanoe run on the same rows draws; a GDAL source (when `ogr2ogr` is
/// on PATH), which keeps every point, what a fresh GDAL run draws.
#[tokio::test]
async fn updates_keep_the_low_zooms_of_a_small_source() {
    low_zooms_through_updates("it_lowzoom", "it_lz_pts", "int", |i| i.to_string()).await;
}

/// [`updates_keep_the_low_zooms_of_a_small_source`] with uuid ids.
#[tokio::test]
async fn updates_keep_the_low_zooms_of_a_small_source_of_uuids() {
    low_zooms_through_updates("it_lowzoom_uuid", "it_lzu_pts", "uuid", |i| {
        format!("md5('{i}')::uuid")
    })
    .await;
}

async fn low_zooms_through_updates(
    schema: &str,
    layer: &str,
    id_type: &str,
    id: fn(u32) -> String,
) {
    if !tippecanoe_available() {
        return;
    }
    let point = |(lon, lat): (f64, f64)| format!("ST_SetSRID(ST_MakePoint({lon}, {lat}), 4326)");
    let mut backends = vec!["tippecanoe", "native", "memory", "on_demand"];
    if crate::generator::check_binary("ogr2ogr", None).is_ok() {
        backends.push("gdal");
    } else {
        eprintln!("ogr2ogr not on PATH: no GDAL source");
    }
    let mut sources = String::new();
    for backend in &backends {
        sources.push_str(&format!(
            r#"
[[sources]]
name = "{schema}_{backend}"
mbtiles_path = "{{dir}}/{backend}.mbtiles"
min_zoom = 0
max_zoom = 14
generation_backend = "{backend}"

[[sources.layers]]
name = "{layer}"
schema = "{schema}"
table = "pts"
properties = ["name"]
"#
        ));
    }
    let Some(db) = TestDb::new_with_updates(
        schema,
        &format!(
            "CREATE TABLE pts (id {id_type} PRIMARY KEY, name text, geom geometry(Point, 4326));
             INSERT INTO pts VALUES ({}, 'nyc', {}), ({}, 'paris', {}), ({}, 'tokyo', {}),
                 ({}, 'rio', {}), ({}, 'sydney', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON pts
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('{layer}');",
            id(1),
            point(NYC),
            id(2),
            point(PARIS),
            id(3),
            point(TOKYO),
            id(4),
            point(RIO),
            id(5),
            point(SYDNEY),
        ),
        &sources,
        "low_zoom_debounce_ms = 50",
    )
    .await
    else {
        return;
    };
    db.generate().await;

    // What a fresh run of each generator draws now, at each zoom: the
    // backends all draw Tippecanoe's, GDAL its own.
    let run = &std::sync::atomic::AtomicUsize::new(0);
    let (db, backends) = (&db, &backends);
    let fresh = || {
        let reader = db.reader();
        let run = run.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        async move {
            let reader = reader.await;
            let mut want = Vec::new();
            for (i, backend) in backends.iter().enumerate() {
                let generator = if *backend == "gdal" { i } else { 0 };
                let mut source = db.config.sources[generator].clone();
                source.mbtiles_path = db
                    .dir
                    .join(format!("fresh{run}_{backend}.mbtiles"))
                    .display()
                    .to_string();
                generate_source(&source, &reader, None, None).await.unwrap();
                want.push(stored_names_by_zoom(
                    &MbtilesStore::open(&source.mbtiles_path).unwrap(),
                    layer,
                    14,
                ));
            }
            want
        }
    };
    let first = fresh().await;
    for (z, names) in &first[0] {
        assert!(
            !names.is_empty(),
            "Tippecanoe draws nothing at z{z}: {first:?}"
        );
    }
    if let Some(gdal) = backends.iter().position(|b| *b == "gdal") {
        assert!(
            first[gdal].values().all(|names| names.len() == 5),
            "{first:?}"
        );
    }

    let stores: Vec<_> = (0..backends.len())
        .map(|i| Arc::new(Mutex::new(db.store(i))))
        .collect();
    let by_name = db
        .config
        .sources
        .iter()
        .zip(&stores)
        .map(|(s, store)| (s.name.clone(), store.clone()))
        .collect();
    let registry = crate::registry::tests::registry_for(&db.config, by_name);
    let on_demand = registry.get(&db.config.sources[3].name).unwrap();
    let renderer = crate::ondemand::Renderer::new(4);
    let bus = create_event_bus();
    let mut rx = bus.subscribe();
    let listener = tokio::spawn(start_listener(
        Arc::new(db.config.clone()),
        registry,
        UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        },
    ));

    // Every place a point has been: the tiles on-demand renders are those.
    let places = [NYC, PARIS, TOKYO, RIO, SYDNEY, AUCKLAND, BY_SYDNEY];
    let drawn = || async {
        let mut all = Vec::new();
        for (backend, store) in backends.iter().zip(&stores) {
            if *backend != "on_demand" {
                all.push(stored_names_by_zoom(&*store.lock().await, layer, 14));
            }
        }
        let mut tiles = BTreeSet::new();
        for (lon, lat) in places {
            for z in 0..=14 {
                let t = tile_at(lon, lat, z);
                tiles.insert((t.z, t.x, t.y));
            }
        }
        let mut rendered = Vec::new();
        for (z, x, y) in tiles {
            let data = renderer
                .get_or_render(&on_demand, TileCoord { z, x, y })
                .await
                .unwrap();
            rendered.push((z, data));
        }
        all.insert(
            3,
            names_by_zoom(rendered.iter().map(|(z, d)| (*z, d.as_deref())), layer),
        );
        all
    };
    let matches = |what: &str, want: Vec<NamesByZoom>| {
        let drawn = &drawn;
        let what = what.to_string();
        async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            loop {
                let got = drawn().await;
                if got == want {
                    return;
                }
                if std::time::Instant::now() > deadline {
                    for ((backend, g), w) in backends.iter().zip(&got).zip(&want) {
                        for z in 0..=14u8 {
                            assert_eq!(g.get(&z), w.get(&z), "{what}: {backend} at z{z}");
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    };
    matches("freshly generated", first.clone()).await;

    // An edit that changes nothing drawn: NYC's tiles are redrawn as they were.
    first_update(
        db,
        &mut rx,
        "UPDATE pts SET name = 'nyc' WHERE name = 'nyc'",
    )
    .await;
    matches("after redrawing nyc", first.clone()).await;

    db.exec(&format!(
        "INSERT INTO pts VALUES ({}, 'auckland', {})",
        id(6),
        point(AUCKLAND)
    ))
    .await;
    let want = fresh().await;
    assert!(want[0][&14].contains("auckland") && want[0][&0] == first[0][&0]);
    matches("after inserting auckland", want).await;

    // NYC is zoom 0's point; once it's gone another takes its place.
    db.exec("DELETE FROM pts WHERE name = 'nyc'").await;
    let want = fresh().await;
    assert!(!want[0][&0].contains("nyc") && !want[0][&0].is_empty());
    matches("after deleting nyc", want).await;

    // Rio moves next to Sydney.
    db.exec(&format!(
        "UPDATE pts SET geom = {} WHERE name = 'rio'",
        point(BY_SYDNEY)
    ))
    .await;
    let want = fresh().await;
    matches("after moving rio", want).await;

    listener.abort();
}

/// The first point of every tile with two or more, in SQL, is Rust's
/// [`crate::tiles::tile_order`] first, found by the scan and by the walk
/// alike: over points spread across the map, a dense cluster (whose tiles
/// walk at every zoom), points sharing a spot (the lowest position wins),
/// through a layer filter that rejects most rows, and through a view (which
/// always scans). In a 3857 column, the walk finds the scan's point.
#[tokio::test]
async fn first_points_are_the_same_in_sql_and_rust() {
    use crate::postgis::WALK_ABOVE;
    // A fixed spread of points over the whole map.
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as f64 / (1u64 << 53) as f64
    };
    let mut points: Vec<(i64, f64, f64)> = (1..=3000)
        .map(|id| (id, next() * 360.0 - 180.0, next() * 170.0 - 85.0))
        .collect();
    // A cluster a few metres across, more than a walk's worth: its tiles
    // walk at every zoom, ordered by the cells' lowest bits.
    let cluster = WALK_ABOVE as i64 + 500;
    points.extend(
        (3001..=3000 + cluster).map(|id| (id, 12.34 + next() * 1e-4, 45.67 + next() * 1e-4)),
    );
    // Points sharing one spot, inside the cluster's box.
    points.extend((3001 + cluster..3031 + cluster).map(|id| (id, 12.34005, 45.67005)));
    let rows: Vec<String> = points
        .iter()
        .map(|(id, lon, lat)| format!("({id}, ST_SetSRID(ST_MakePoint({lon:?}, {lat:?}), 4326))"))
        .collect();
    let layer = |name: &str, table: &str, filter: &str| {
        format!(
            "\n[[sources.layers]]\nname = \"{name}\"\nschema = \"it_first_pts\"\ntable = \"{table}\"\nproperties = []\n{filter}"
        )
    };
    let Some(db) = TestDb::new(
        "it_first_pts",
        &format!(
            "CREATE TABLE pts (id int PRIMARY KEY, geom geometry(Point, 4326));
             INSERT INTO pts VALUES {};
             CREATE INDEX ON pts USING gist (geom);
             CREATE VIEW pts_view AS SELECT * FROM pts;
             CREATE TABLE pts_3857 (id int PRIMARY KEY, geom geometry(Point, 3857));
             INSERT INTO pts_3857 SELECT id, ST_Transform(geom, 3857) FROM pts;
             CREATE INDEX ON pts_3857 USING gist (geom);
             ANALYZE pts; ANALYZE pts_3857;",
            rows.join(", ")
        ),
        &format!(
            r#"
[[sources]]
name = "it_first_pts"
mbtiles_path = "{{dir}}/out.mbtiles"
min_zoom = 0
max_zoom = 14
generation_backend = "native"
{}{}{}{}"#,
            layer("it_fp_pts", "pts", ""),
            layer("it_fp_some", "pts", "filter = \"id % 7 = 3\"\n"),
            layer("it_fp_view", "pts_view", ""),
            layer("it_fp_3857", "pts_3857", ""),
        ),
    )
    .await
    else {
        return;
    };
    // Each way: as it comes, always walking, never walking.
    let mut readers = Vec::new();
    for above in [WALK_ABOVE, 0, u32::MAX] {
        let mut reader = db.reader().await;
        reader.walk_above = above;
        readers.push(reader);
    }
    let layers = &db.config.sources[0].layers;
    let client = readers[0].client().await.unwrap();
    for (layer, walks) in layers.iter().zip([true, true, false, true]) {
        assert_eq!(
            readers[0]
                .point_walk(&client, layer, "geom")
                .await
                .is_some(),
            walks,
            "{}",
            layer.name
        );
    }
    let first = |reader: usize, layer: usize, tile: TileCoord| {
        let (reader, layer) = (&readers[reader], &layers[layer]);
        async move {
            reader
                .get_features_in_bounds(layer, &tile.bounds(), Some(1e-300))
                .await
                .unwrap()
                .into_iter()
                .map(|f| f.id)
                .collect::<Vec<i64>>()
        }
    };
    let positions: HashMap<i64, f64> = client
        .query(
            "SELECT id::int8, (hashtextextended(id::text, 0) & 9007199254740991)::float8 FROM it_first_pts.pts",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    let (mut checked, mut walked, mut sampled) = (0, 0, [0, 0]);
    for z in 0..=14u8 {
        // Each tile's (quadkey, position, id): all points, then the filter's.
        type Tiles = BTreeMap<(u32, u32), Vec<(u64, f64, i64)>>;
        let mut by_tile: [Tiles; 2] = Default::default();
        for &(id, lon, lat) in &points {
            let (x, y) = crate::tiles::lonlat_to_world(lon, lat);
            let t = tile_at(lon, lat, z);
            // The position breaks ties, as in SQL.
            let key = (crate::tiles::tile_order(x, y), positions[&id], id);
            by_tile[0].entry((t.x, t.y)).or_default().push(key);
            if id % 7 == 3 {
                by_tile[1].entry((t.x, t.y)).or_default().push(key);
            }
        }
        for (filtered, tiles) in by_tile.iter().enumerate() {
            for (&(x, y), in_tile) in tiles {
                if in_tile.len() < 2 {
                    continue;
                }
                let want = in_tile
                    .iter()
                    .min_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)))
                    .unwrap()
                    .2;
                let tile = TileCoord { z, x, y };
                let layer = if filtered == 1 { 1 } else { 0 };
                assert_eq!(
                    first(0, layer, tile).await,
                    [want],
                    "{tile:?} layer {layer}"
                );
                // Forced either way, the view and 3857: the tiles that walk as
                // they come, and a sample of the others (a walk takes
                // milliseconds, whatever the tile).
                sampled[filtered] += 1;
                if in_tile.len() < WALK_ABOVE as usize && sampled[filtered] % 8 != 1 {
                    checked += 1;
                    continue;
                }
                for reader in 1..3 {
                    assert_eq!(
                        first(reader, layer, tile).await,
                        [want],
                        "{tile:?} layer {layer} reader {reader}"
                    );
                }
                if filtered == 0 {
                    assert_eq!(first(0, 2, tile).await, [want], "{tile:?} view");
                    // 3857: the walk and the scan agree (their points went
                    // through ST_Transform twice).
                    assert_eq!(
                        first(1, 3, tile).await,
                        first(2, 3, tile).await,
                        "{tile:?} 3857"
                    );
                }
                if in_tile.len() >= WALK_ABOVE as usize {
                    walked += 1;
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 500, "{checked} tiles");
    // The cluster's tiles at every zoom, and the world's at z0 and z1.
    assert!(walked >= 15, "{walked} tiles walked as they come");
}

/// The walk finds the scan's first point on and past the edges of Web
/// Mercator's square, whose cells reach past it (the north row to the pole,
/// the last column past 180°): points at ±180°, on the latitude limit and
/// beyond it, near the poles, in 3857 past ±180° (drawn wrapped), and on
/// cells' edges. Each point is found alone, and with the points after it.
#[tokio::test]
async fn the_walk_finds_first_points_at_the_edges_of_the_map() {
    let spots = [
        (180.0, 0.0),
        (-180.0, 10.0),
        (179.9999999, -85.06),
        (0.0, 85.0511287798066),
        (0.0, 85.06),
        (10.0, 89.0),
        (20.0, -89.0),
        (-179.9999999, 85.06),
        (0.0, 0.0),
        (90.0, -45.0),
        // A hair outside their cells' envelopes, as rounding computes the
        // cells: a hair off a float4 box (the index's, rounded outward)...
        (30.0, 7.814019999996977),
        (-60.0, 50.05851122287741),
        (120.0, -50.31692898749565),
        (-100.0, 25.583294451771057),
        // ... and off 0, which float4 holds exactly: found only with the
        // probes' margin.
        (-77.63457177707363, 3e-15),
        (-3e-15, 20.0),
    ];
    let rows: Vec<String> = spots
        .iter()
        .enumerate()
        .map(|(i, (lon, lat))| {
            format!(
                "({}, ST_SetSRID(ST_MakePoint({lon:?}, {lat:?}), 4326))",
                i + 1
            )
        })
        .collect();
    let n = spots.len();
    let mut layers = String::new();
    for table in ["pts", "pts_3857"] {
        for k in 1..=n + 1 {
            for (name, op) in [("from", ">="), ("alone", "=")] {
                layers.push_str(&format!(
                    "\n[[sources.layers]]\nname = \"{table}_{name}_{k}\"\nschema = \"it_walk_edges\"\ntable = \"{table}\"\nproperties = []\nfilter = \"id {op} {k}\"\n"
                ));
            }
        }
    }
    let Some(db) = TestDb::new(
        "it_walk_edges",
        &format!(
            "CREATE TABLE pts (id int PRIMARY KEY, geom geometry(Point, 4326));
             INSERT INTO pts VALUES {};
             CREATE INDEX ON pts USING gist (geom);
             CREATE TABLE pts_3857 (id int PRIMARY KEY, geom geometry(Point, 3857));
             INSERT INTO pts_3857 SELECT id, ST_Transform(geom, 3857) FROM pts WHERE abs(ST_Y(geom)) < 89;
             -- Past 180°, as a 3857 row can be: drawn at -180°.
             INSERT INTO pts_3857 VALUES ({}, ST_SetSRID(ST_MakePoint(20037508.342789244 + 1, 5), 3857));
             CREATE INDEX ON pts_3857 USING gist (geom);
             CREATE TABLE bare (id int PRIMARY KEY, geom geometry(Point, 4326));",
            rows.join(", "),
            n + 1,
        ),
        &format!(
            r#"
[[sources]]
name = "it_walk_edges"
mbtiles_path = "{{dir}}/out.mbtiles"
min_zoom = 0
max_zoom = 4
generation_backend = "native"
{layers}
[[sources.layers]]
name = "bare"
schema = "it_walk_edges"
table = "bare"
"#
        ),
    )
    .await
    else {
        return;
    };
    let mut walk = db.reader().await;
    walk.walk_above = 0;
    let mut scan = db.reader().await;
    scan.walk_above = u32::MAX;
    let client = walk.client().await.unwrap();
    let layers = &db.config.sources[0].layers;
    // Without an index of its own, a column never walks.
    assert!(walk
        .point_walk(&client, layers.last().unwrap(), "geom")
        .await
        .is_none());
    // The whole world, past its edges, and the corner tiles of z1 and z4
    // with a margin past the map's edge.
    let mut areas = vec![Bounds {
        min_lon: -180.0,
        min_lat: -90.0,
        max_lon: 180.0,
        max_lat: 90.0,
    }];
    for z in [1u8, 4] {
        let last = (1u32 << z) - 1;
        for (x, y) in [(0, 0), (last, 0), (0, last), (last, last)] {
            let b = TileCoord { z, x, y }.bounds();
            areas.push(Bounds {
                min_lon: (b.min_lon - 1.0).max(-180.0),
                min_lat: if y == last { -90.0 } else { b.min_lat },
                max_lon: (b.max_lon + 1.0).min(180.0),
                max_lat: if y == 0 { 90.0 } else { b.max_lat },
            });
        }
    }
    let mut found = 0;
    for layer in &layers[..layers.len() - 1] {
        assert!(
            walk.point_walk(&client, layer, "geom").await.is_some(),
            "{}",
            layer.name
        );
        for area in &areas {
            let ids = |reader: &crate::postgis::PostgisReader| {
                let (reader, area) = (reader.clone(), *area);
                async move {
                    let mut ids: Vec<i64> = reader
                        .get_features_in_bounds(layer, &area, Some(1e-300))
                        .await
                        .unwrap()
                        .into_iter()
                        .map(|f| f.id)
                        .collect();
                    ids.sort();
                    ids
                }
            };
            let scanned = ids(&scan).await;
            assert_eq!(ids(&walk).await, scanned, "{} in {area:?}", layer.name);
            found += scanned.len();
        }
    }
    assert!(found > 50, "{found} first points");
}

/// A tile of [`crate::postgis::WALK_ABOVE`] rows or more walks, in the
/// native query and in a memory per-tile load: the layer's filter, which
/// counts its calls, runs about once per row (the query's own pass), not
/// twice as when the first point is scanned. And under a parallel plan,
/// only the branch taken runs (a parallel plan computes its subqueries
/// before it starts: the walk and the scan are inside one).
#[tokio::test]
async fn big_tiles_walk_and_run_one_branch() {
    use crate::postgis::{first_point_sql, point_keep_position_sql, WALK_ABOVE};
    let n = WALK_ABOVE as i64 + 1000;
    let layer = |source: &str, backend: &str| {
        format!(
            r#"
[[sources]]
name = "{source}"
mbtiles_path = "{{dir}}/{source}.mbtiles"
min_zoom = 0
max_zoom = 14
generation_backend = "{backend}"

[[sources.layers]]
name = "{source}_pts"
schema = "it_walk_branch"
table = "pts"
properties = []
filter = "it_walk_branch.tick()"
"#
        )
    };
    let Some(db) = TestDb::new(
        "it_walk_branch",
        &format!(
            "CREATE TABLE pts (id int PRIMARY KEY, geom geometry(Point, 4326));
             INSERT INTO pts SELECT i, ST_SetSRID(ST_MakePoint(12.34 + (i % 61) * 1e-3, 45.67 + (i / 61) * 1e-3), 4326)
                 FROM generate_series(1, {n}) i;
             CREATE INDEX ON pts USING gist (geom);
             ANALYZE pts;
             CREATE SEQUENCE calls;
             CREATE FUNCTION tick() RETURNS bool LANGUAGE sql VOLATILE
                 AS 'SELECT nextval(''it_walk_branch.calls'') > 0';"
        ),
        &(layer("it_wb_native", "native") + &layer("it_wb_memory", "memory")),
    )
    .await
    else {
        return;
    };
    let calls = || async {
        db.client
            .query_one("SELECT last_value FROM it_walk_branch.calls", &[])
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    let world = TileCoord { z: 0, x: 0, y: 0 };
    let (native, memory) = (&db.config.sources[0], &db.config.sources[1]);
    let keep = native.point_keep_fraction(&native.layers[0], 0);
    assert!(keep.is_some());
    let mut scan = db.reader().await;
    scan.walk_above = u32::MAX;
    for (name, reader, walks) in [
        ("as it comes", db.reader().await, true),
        ("scan", scan, false),
    ] {
        let before = calls().await;
        let got = reader
            .get_features_in_bounds(&native.layers[0], &world.bounds(), keep)
            .await
            .unwrap();
        assert!(!got.is_empty());
        let native_calls = calls().await - before;
        let before = calls().await;
        crate::memory::load::load(
            memory,
            &reader,
            crate::memory::load::Area::Tile(world),
            None,
            None,
        )
        .await
        .unwrap();
        let memory_calls = calls().await - before;
        for (path, c) in [("native", native_calls), ("memory", memory_calls)] {
            assert!(c >= n, "{name} {path}: {c} calls of {n} rows");
            if walks {
                assert!(
                    c < n * 3 / 2,
                    "{name} {path}: {c} calls of {n} rows: not walked"
                );
            } else {
                assert!(c >= 2 * n, "{name} {path}: {c} calls of {n} rows");
            }
        }
    }

    // A parallel plan of a query that keeps a tile's first point.
    db.client
        .batch_execute(
            "SET parallel_setup_cost = 0; SET parallel_tuple_cost = 0;
             SET min_parallel_table_scan_size = 0; SET max_parallel_workers_per_gather = 2;",
        )
        .await
        .unwrap();
    let client = db.reader().await.client().await.unwrap();
    let mut walk = db
        .reader()
        .await
        .point_walk(&client, &native.layers[0], "geom")
        .await
        .expect("an indexed table walks");
    let key = r#""id""#;
    let pos = point_keep_position_sql(key);
    let b = world.bounds();
    for (above, walked) in [(WALK_ABOVE, true), (u32::MAX, false)] {
        walk.set_above(above);
        let first = first_point_sql(
            key,
            "geom",
            "FROM it_walk_branch.pts WHERE geom && ST_MakeEnvelope($1, $2, $3, $4, 4326)",
            None,
            Some(&walk),
        );
        let mut sql = format!("SELECT count(*) FROM it_walk_branch.pts WHERE {pos} = {first}");
        for (i, v) in [b.min_lon, b.min_lat, b.max_lon, b.max_lat]
            .iter()
            .enumerate()
        {
            sql = sql.replace(&format!("${}", i + 1), &format!("({v:?})::float8"));
        }
        let plan: serde_json::Value = db
            .client
            .query_one(&format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}"), &[])
            .await
            .unwrap()
            .get(0);
        // Loops of each node of a kind, through the plan.
        fn loops(node: &serde_json::Value, kind: &str, out: &mut Vec<i64>) {
            if node["Node Type"] == kind {
                out.push(node["Actual Loops"].as_i64().unwrap());
            }
            for child in node["Plans"].as_array().into_iter().flatten() {
                loops(child, kind, out);
            }
        }
        let root = &plan[0]["Plan"];
        let (mut gathers, mut walks, mut sorts) = (vec![], vec![], vec![]);
        loops(root, "Gather", &mut gathers);
        loops(root, "CTE Scan", &mut walks);
        loops(root, "Sort", &mut sorts);
        assert!(!gathers.is_empty(), "not a parallel plan: {plan}");
        let ran = |l: &[i64]| l.iter().any(|&l| l > 0);
        assert_eq!(ran(&walks), walked, "the walk ran: {walks:?}");
        assert_eq!(ran(&sorts), !walked, "the scan ran: {sorts:?}");
    }
}

/// The names each tile of `store` draws in `layer`, by `(z, x, y)` (XYZ).
fn names_by_tile(store: &MbtilesStore, layer: &str) -> BTreeMap<(u8, u32, u32), BTreeSet<String>> {
    let mut out = BTreeMap::new();
    for (z, x, tms_y) in store.all_tile_coords().unwrap() {
        let data = store.get_tile_raw_tms(z, x, tms_y).unwrap().unwrap();
        if let Some(features) = decode(&data).remove(layer) {
            out.insert(
                (z, x, (1u32 << z) - 1 - tms_y),
                features.into_iter().map(|p| p["name"].clone()).collect(),
            );
        }
    }
    out
}

/// A tile's first point is chosen from the rows a memory source loads:
/// within its `bounds`. A point outside them, first in the tile, once left
/// the tile with nothing: thinning dropped the point inside, the bounds the
/// first.
#[tokio::test]
async fn memory_bounds_keep_a_first_point_inside_them() {
    let Some(db) = TestDb::new(
        "it_lz_bounds",
        "CREATE TABLE pts (id int PRIMARY KEY, name text, geom geometry(Point, 4326));
         INSERT INTO pts VALUES (1, 'outside', ST_SetSRID(ST_MakePoint(-170, 80), 4326)),
             (2, 'inside', ST_SetSRID(ST_MakePoint(10, 10), 4326));",
        r#"
[[sources]]
name = "it_lz_bounds"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 6
generation_backend = "auto"

[sources.memory]
bounds = [0.0, 0.0, 20.0, 20.0]

[[sources.layers]]
name = "it_lzb_pts"
schema = "it_lz_bounds"
table = "pts"
properties = ["name"]
drop_rate = 1000.0
"#,
    )
    .await
    else {
        return;
    };
    let reader = db.reader().await;
    let source = &db.config.sources[0];
    for z in 0..=6 {
        let tile = tile_at(10.0, 10.0, z);
        let names: Vec<String> = crate::memory::build::render_tile(source, &reader, &tile)
            .await
            .unwrap()
            .and_then(|d| decode(&d).remove("it_lzb_pts"))
            .unwrap_or_default()
            .into_iter()
            .map(|p| p["name"].clone())
            .collect();
        assert_eq!(names, ["inside"], "z{z}");
    }
}

/// Memory tiles drawn one by one from PostGIS, and in memory, draw the
/// native backend's first points of multipoints: a multipoint whose box
/// meets a tile with none of its points inside isn't the tile's first
/// point (it once was, chosen by box, and the cut dropped it with the
/// tile's real first point); a multipoint first in a tile while another
/// row's label point is first (the label's row once wasn't loaded); and a
/// label column holding a multipoint whose box meets the tile.
#[tokio::test]
async fn memory_tiles_choose_first_points_from_points_in_them() {
    use crate::memory::plan::{test::set, test::Override};
    use crate::memory::status::{BuildStatus, Mode};
    let names = ["it_lzm_native", "it_lzm_tiles", "it_lzm_memory"];
    let sources: String = names
        .iter()
        .map(|n| {
            let backend = if *n == "it_lzm_native" {
                "native"
            } else {
                "auto"
            };
            format!(
                r#"
[[sources]]
name = "{n}"
mbtiles_path = "{{dir}}/{n}.mbtiles"
min_zoom = 0
max_zoom = 4
generation_backend = "{backend}"

[[sources.layers]]
name = "it_lzm_box"
schema = "it_lz_multi"
table = "boxed"
properties = ["name"]
drop_rate = 1000.0

[[sources.layers]]
name = "it_lzm_lbl"
schema = "it_lz_multi"
table = "labelled"
properties = ["name"]
drop_rate = 1000.0
generate_label_points = true
label_point_method = "centroid"

[[sources.layers]]
name = "it_lzm_col"
schema = "it_lz_multi"
table = "label_col"
properties = ["name"]
drop_rate = 1000.0
generate_label_points = true
label_point_column = "lbl"
"#
            )
        })
        .collect();
    let Some(db) = TestDb::new(
        "it_lz_multi",
        // At zoom 1, the multipoint's box meets tile (1, 0) (and its north-
        // west corner, in tile (0, 0), orders it first) but neither point is
        // in it; `real` is. At zoom 0, `m2`'s corner is first, `p2`'s label
        // before `m2`'s (its centroid, at 0, 0).
        "CREATE TABLE boxed (id int PRIMARY KEY, name text, geom geometry(Geometry, 4326));
         INSERT INTO boxed VALUES
             (1, 'box', ST_GeomFromText('MULTIPOINT((-10 60), (170 -10))', 4326)),
             (2, 'real', ST_SetSRID(ST_MakePoint(100, 30), 4326));
         CREATE TABLE labelled (id int PRIMARY KEY, name text, geom geometry(Geometry, 4326));
         INSERT INTO labelled VALUES
             (1, 'm2', ST_GeomFromText('MULTIPOINT((-170 80), (170 -80))', 4326)),
             (2, 'p2', ST_SetSRID(ST_MakePoint(-100, 50), 4326));
         CREATE TABLE label_col (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326),
             lbl geometry(Geometry, 4326));
         INSERT INTO label_col VALUES
             (1, 'boxlbl', ST_MakeEnvelope(-51, -51, -50, -50, 4326),
                 ST_GeomFromText('MULTIPOINT((-10 60), (170 -10))', 4326)),
             (2, 'reallbl', ST_MakeEnvelope(-49, -49, -48, -48, 4326),
                 ST_SetSRID(ST_MakePoint(100, 30), 4326));",
        &sources,
    )
    .await
    else {
        return;
    };
    // Nothing fits: tile by tile.
    set(
        "it_lzm_tiles",
        Override {
            limit_bytes: Some(1),
            ..Override::default()
        },
    );
    let reader = db.reader().await;
    let mut modes = Vec::new();
    for source in &db.config.sources {
        if source.name == "it_lzm_native" {
            generate_source(source, &reader, None, None).await.unwrap();
            continue;
        }
        let status = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
        crate::memory::build::generate_auto_into(
            source,
            &reader,
            status.clone(),
            crate::memory::Start::default(),
        )
        .await
        .unwrap_or_else(|e| panic!("{}: {e:#}", source.name));
        modes.push(status.view().mode);
    }
    assert_eq!(modes, [Mode::PerTile, Mode::Memory]);
    let layers = [
        "it_lzm_box",
        "it_lzm_lbl",
        "it_lzm_lbl_labels",
        "it_lzm_col_labels",
    ];
    let native: Vec<_> = layers
        .iter()
        .map(|l| names_by_tile(&db.store(0), l))
        .collect();
    let set_of = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<BTreeSet<_>>();
    assert_eq!(
        native[0].get(&(1, 1, 0)),
        Some(&set_of(&["real"])),
        "{:?}",
        native[0]
    );
    assert_eq!(
        native[1].get(&(0, 0, 0)),
        Some(&set_of(&["m2"])),
        "{:?}",
        native[1]
    );
    assert_eq!(
        native[2].get(&(0, 0, 0)),
        Some(&set_of(&["p2"])),
        "{:?}",
        native[2]
    );
    assert_eq!(
        native[3].get(&(1, 1, 0)),
        Some(&set_of(&["reallbl"])),
        "{:?}",
        native[3]
    );
    for i in [1, 2] {
        let store = db.store(i);
        for (layer, want) in layers.iter().zip(&native) {
            assert_eq!(&names_by_tile(&store, layer), want, "{} {layer}", names[i]);
        }
    }
}

/// A tile whose thinned points come back empty while it holds points (its
/// first point chosen wrong) still has its children drawn: the first point
/// is lost at that zoom, never the tiles under it. Forced for tiles wider
/// than 100°: zooms 0 and 1 draw nothing, natively and tile by tile, and
/// zooms 2–4 draw every point.
#[tokio::test]
async fn a_tile_thinned_to_nothing_still_has_its_children_drawn() {
    use crate::memory::plan::{test::set, test::Override};
    use crate::memory::status::{BuildStatus, Mode};
    let point = |(lon, lat): (f64, f64)| format!("ST_SetSRID(ST_MakePoint({lon}, {lat}), 4326)");
    let sources: String = ["it_lzd_native", "it_lzd_tiles"]
        .iter()
        .map(|n| {
            let backend = if *n == "it_lzd_native" {
                "native"
            } else {
                "auto"
            };
            format!(
                r#"
[[sources]]
name = "{n}"
mbtiles_path = "{{dir}}/{n}.mbtiles"
min_zoom = 0
max_zoom = 4
generation_backend = "{backend}"

[[sources.layers]]
name = "it_lzd_pts"
schema = "it_lz_descend"
table = "pts"
properties = ["name"]
drop_rate = 1000.0
"#
            )
        })
        .collect();
    let Some(db) = TestDb::new(
        "it_lz_descend",
        &format!(
            "CREATE TABLE pts (id int PRIMARY KEY, name text, geom geometry(Point, 4326));
             INSERT INTO pts VALUES (1, 'nyc', {}), (2, 'paris', {}), (3, 'tokyo', {}),
                 (4, 'rio', {}), (5, 'sydney', {});",
            point(NYC),
            point(PARIS),
            point(TOKYO),
            point(RIO),
            point(SYDNEY)
        ),
        &sources,
    )
    .await
    else {
        return;
    };
    set(
        "it_lzd_tiles",
        Override {
            limit_bytes: Some(1),
            ..Override::default()
        },
    );
    let mut reader = db.reader().await;
    reader.lose_first_wider_than = Some(100.0);
    let source = &db.config.sources;
    generate_source(&source[0], &reader, None, None)
        .await
        .unwrap();
    let status = Arc::new(BuildStatus::new(source[1].min_zoom, source[1].max_zoom));
    crate::memory::build::generate_auto_into(
        &source[1],
        &reader,
        status.clone(),
        crate::memory::Start::default(),
    )
    .await
    .unwrap();
    assert_eq!(status.view().mode, Mode::PerTile);
    let all: BTreeSet<String> = ["nyc", "paris", "tokyo", "rio", "sydney"]
        .iter()
        .map(|n| n.to_string())
        .collect();
    for (i, source) in source.iter().enumerate() {
        let drawn = stored_names_by_zoom(&db.store(i), "it_lzd_pts", 4);
        for (z, names) in &drawn {
            let want = if *z < 2 { BTreeSet::new() } else { all.clone() };
            assert_eq!(names, &want, "{} z{z}", source.name);
        }
    }
}

/// Tippecanoe draws a point at 179.999° in the buffer of the westernmost
/// tiles too, zooms 2–12. Deleted, the point leaves those tiles, and
/// the update's event reaches a map showing them (its areas are the
/// buffers the redrawn tiles draw), not one far away.
#[tokio::test]
async fn updates_redraw_buffers_across_the_antimeridian() {
    if !tippecanoe_available() {
        return;
    }
    let Some(db) = TestDb::new_with_updates(
        "it_lz_wrap",
        "CREATE TABLE pts (id int PRIMARY KEY, name text, geom geometry(Point, 4326));
         INSERT INTO pts VALUES (1, 'east', ST_SetSRID(ST_MakePoint(179.999, 10), 4326)),
             (2, 'paris', ST_SetSRID(ST_MakePoint(2.35, 48.85), 4326));
         CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON pts
            FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_lzw_pts');",
        r#"
[[sources]]
name = "it_lz_wrap"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 12
generation_backend = "tippecanoe"

[[sources.layers]]
name = "it_lzw_pts"
schema = "it_lz_wrap"
table = "pts"
properties = ["name"]
"#,
        "low_zoom_debounce_ms = 50",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    // The westernmost tile beside the point at each zoom.
    let west = |z: u8| (z, 0u32, tile_at(179.999, 10.0, z).y);
    let stale = |store: &MbtilesStore| -> Vec<u8> {
        let drawn = names_by_tile(store, "it_lzw_pts");
        (1..=12u8)
            .filter(|z| drawn.get(&west(*z)).is_some_and(|n| n.contains("east")))
            .collect()
    };
    // (At zoom 1 Tippecanoe's thinning leaves the copy out.)
    assert_eq!(stale(&db.store(0)), (2..=12).collect::<Vec<_>>());

    let store = Arc::new(Mutex::new(db.store(0)));
    let registry = crate::registry::tests::registry_for(
        &db.config,
        [(db.config.sources[0].name.clone(), store.clone())]
            .into_iter()
            .collect(),
    );
    let bus = create_event_bus();
    let mut rx = bus.subscribe();
    let listener = tokio::spawn(start_listener(
        Arc::new(db.config.clone()),
        registry,
        UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        },
    ));
    let viewport = |bbox: &str| {
        crate::viewport::Viewport::parse(
            &crate::viewport::EventsQuery {
                bbox: Some(bbox.to_string()),
                zoom: Some(8.0),
                ..Default::default()
            },
            ["it_lz_wrap"],
        )
        .unwrap()
    };
    let mut at_the_west_edge = viewport("-180,9.5,-179.9,10.5");
    let mut over_paris = viewport("2.3,48.8,2.4,48.9");
    // Once the listener listens.
    first_update(
        &db,
        &mut rx,
        "UPDATE pts SET name = 'paris' WHERE name = 'paris'",
    )
    .await;
    db.exec("DELETE FROM pts WHERE name = 'east'").await;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let (mut seen, mut seen_far) = (false, false);
    loop {
        let left = stale(&*store.lock().await);
        if left.is_empty() && seen {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "still drawn at the west edge at zooms {left:?}; an event for it: {seen}"
        );
        if let Ok(Ok(message)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            if message.event.source() == "it_lz_wrap" {
                seen |= at_the_west_edge.wants(&message.event);
                seen_far |= over_paris.wants(&message.event);
            }
        }
    }
    assert!(!seen_far, "a map over Paris was told");
    listener.abort();
}

/// A point column walks only through an index whose operator class
/// answers `&&`: PostGIS's 2-D GiST and SP-GiST classes, not the n-D GiST
/// one nor the 3-D and n-D SP-GiST ones, where every probe would read the
/// table (minutes for zoom 0 of a million 3-D points).
#[tokio::test]
async fn walks_only_through_indexes_that_answer_the_box_test() {
    let classes = [
        ("gist2d", "gist (geom)", true),
        ("gistnd", "gist (geom gist_geometry_ops_nd)", false),
        ("sp2d", "spgist (geom)", true),
        ("sp3d", "spgist (geom spgist_geometry_ops_3d)", false),
        ("spnd", "spgist (geom spgist_geometry_ops_nd)", false),
    ];
    let mut sql = String::new();
    let mut layers = String::new();
    for (table, index, _) in &classes {
        sql.push_str(&format!(
            "CREATE TABLE {table} (id int PRIMARY KEY, geom geometry(PointZ, 4326));
             INSERT INTO {table} VALUES (1, ST_SetSRID(ST_MakePoint(1, 2, 3), 4326));
             CREATE INDEX ON {table} USING {index};\n"
        ));
        layers.push_str(&format!(
            "\n[[sources.layers]]\nname = \"it_wi_{table}\"\nschema = \"it_walk_index\"\ntable = \"{table}\"\n"
        ));
    }
    let Some(db) = TestDb::new(
        "it_walk_index",
        &sql,
        &format!(
            r#"
[[sources]]
name = "it_walk_index"
mbtiles_path = "{{dir}}/out.mbtiles"
min_zoom = 0
max_zoom = 4
generation_backend = "native"
{layers}"#
        ),
    )
    .await
    else {
        return;
    };
    let reader = db.reader().await;
    let client = reader.client().await.unwrap();
    for ((table, _, walks), layer) in classes.iter().zip(&db.config.sources[0].layers) {
        assert_eq!(
            reader.point_walk(&client, layer, "geom").await.is_some(),
            *walks,
            "{table}"
        );
        // Either way, the tile's point.
        let ids: Vec<i64> = reader
            .get_features_in_bounds(
                layer,
                &TileCoord { z: 0, x: 0, y: 0 }.bounds(),
                Some(1e-300),
            )
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.id)
            .collect();
        assert_eq!(ids, [1], "{table}");
    }
}

/// A memory tile's first point is chosen from its own square, as the cut
/// and native choose it: a point 5 cm west of zoom 1's north-east tile,
/// which that tile's load reads (its box has a margin) and which comes
/// first in the order, once was its first point, and the tile drew none
/// of its own points (the one inside is thinned away). Its label points
/// the same. Native, auto tile by tile and auto in memory draw the same.
#[tokio::test]
async fn memory_tiles_choose_first_points_inside_the_tile() {
    use crate::memory::plan::{test::set, test::Override};
    use crate::memory::status::{BuildStatus, Mode};
    let names = ["it_lze_native", "it_lze_tiles", "it_lze_memory"];
    let sources: String = names
        .iter()
        .map(|n| {
            let backend = if *n == "it_lze_native" {
                "native"
            } else {
                "auto"
            };
            format!(
                r#"
[[sources]]
name = "{n}"
mbtiles_path = "{{dir}}/{n}.mbtiles"
min_zoom = 0
max_zoom = 2
generation_backend = "{backend}"

[[sources.layers]]
name = "it_lze_pts"
schema = "it_lz_edge"
table = "pts"
properties = ["name"]
drop_rate = 1000.0

[[sources.layers]]
name = "it_lze_multi"
schema = "it_lz_edge"
table = "multi"
properties = ["name"]
drop_rate = 1000.0
generate_label_points = true
"#
            )
        })
        .collect();
    let Some(db) = TestDb::new(
        "it_lz_edge",
        "CREATE TABLE pts (id int PRIMARY KEY, name text, geom geometry(Point, 4326));
         INSERT INTO pts VALUES (1, 'outside', ST_SetSRID(ST_MakePoint(-0.00000045, 10), 4326)),
             (2, 'inside', ST_SetSRID(ST_MakePoint(100, 30), 4326));
         -- A multipoint in the tile whose label point is 5 cm outside it.
         CREATE TABLE multi (id int PRIMARY KEY, name text, geom geometry(Geometry, 4326));
         INSERT INTO multi VALUES
             (1, 'straddles', ST_GeomFromText('MULTIPOINT((-0.0000009 10), (0.0000001 10))', 4326)),
             (2, 'inside', ST_SetSRID(ST_MakePoint(100, 30), 4326));",
        &sources,
    )
    .await
    else {
        return;
    };
    // Nothing fits: tile by tile.
    set(
        "it_lze_tiles",
        Override {
            limit_bytes: Some(1),
            ..Override::default()
        },
    );
    let reader = db.reader().await;
    let mut modes = Vec::new();
    for source in &db.config.sources {
        if source.name == "it_lze_native" {
            generate_source(source, &reader, None, None).await.unwrap();
            continue;
        }
        let status = Arc::new(BuildStatus::new(source.min_zoom, source.max_zoom));
        crate::memory::build::generate_auto_into(
            source,
            &reader,
            status.clone(),
            crate::memory::Start::default(),
        )
        .await
        .unwrap_or_else(|e| panic!("{}: {e:#}", source.name));
        modes.push(status.view().mode);
    }
    assert_eq!(modes, [Mode::PerTile, Mode::Memory]);
    let set_of = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<BTreeSet<_>>();
    for (layer, want) in [
        ("it_lze_pts", &["inside"][..]),
        ("it_lze_multi_labels", &["inside"][..]),
    ] {
        let native = names_by_tile(&db.store(0), layer);
        assert_eq!(
            native.get(&(1, 1, 0)),
            Some(&set_of(want)),
            "{layer}: {native:?}"
        );
        for i in [1, 2] {
            assert_eq!(
                names_by_tile(&db.store(i), layer),
                native,
                "{} {layer}",
                names[i]
            );
        }
    }
}

/// An update redraws a Tippecanoe file's tiles with the points in their
/// buffer, as Tippecanoe drew them: three points beside the seam at 0°,
/// one edited, and both tiles beside the seam (the edited one and its
/// neighbour, whose buffer the edit reaches) still draw all three, and
/// their label points, as a fresh Tippecanoe run does. Without the buffer, the redrawn tiles lost
/// the copies of the points across the seam, cutting their icons off.
#[tokio::test]
async fn updates_draw_the_points_in_a_redrawn_tiles_buffer() {
    if !tippecanoe_available() {
        return;
    }
    let Some(db) = TestDb::new_with_updates(
        "it_lz_seam",
        "CREATE TABLE pts (id int PRIMARY KEY, name text, geom geometry(Point, 4326));
         INSERT INTO pts VALUES (1, 'p', ST_SetSRID(ST_MakePoint(-0.0005, 10), 4326)),
             (2, 'q', ST_SetSRID(ST_MakePoint(-0.0008, 10.0001), 4326)),
             (3, 'r', ST_SetSRID(ST_MakePoint(0.0005, 10), 4326));
         CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON pts
            FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_lzs_pts');",
        r#"
[[sources]]
name = "it_lz_seam"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 12
generation_backend = "tippecanoe"

[[sources.layers]]
name = "it_lzs_pts"
schema = "it_lz_seam"
table = "pts"
properties = ["name"]
generate_label_points = true
"#,
        "low_zoom_debounce_ms = 50",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let y = tile_at(0.0, 10.0, 12).y;
    let seam = [(12u8, 2047u32, y), (12, 2048, y)];
    // The points and their label points, in both tiles.
    let beside = |store: &MbtilesStore| -> Vec<Option<BTreeSet<String>>> {
        ["it_lzs_pts", "it_lzs_pts_labels"]
            .iter()
            .flat_map(|layer| {
                let drawn = names_by_tile(store, layer);
                seam.iter()
                    .map(|t| drawn.get(t).cloned())
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    let all: BTreeSet<String> = ["p", "q", "r"].iter().map(|n| n.to_string()).collect();
    let everywhere = vec![Some(all.clone()); 4];
    assert_eq!(beside(&db.store(0)), everywhere);

    let store = Arc::new(Mutex::new(db.store(0)));
    let registry = crate::registry::tests::registry_for(
        &db.config,
        [(db.config.sources[0].name.clone(), store.clone())]
            .into_iter()
            .collect(),
    );
    let bus = create_event_bus();
    let mut rx = bus.subscribe();
    let listener = tokio::spawn(start_listener(
        Arc::new(db.config.clone()),
        registry,
        UpdateOutputs {
            event_tx: Some(bus),
            ..Default::default()
        },
    ));
    // Q moves a little, staying beside the seam.
    first_update(
        &db,
        &mut rx,
        "UPDATE pts SET geom = ST_SetSRID(ST_MakePoint(-0.0007, 10.0001), 4326) WHERE name = 'q'",
    )
    .await;
    let mut fresh = db.config.sources[0].clone();
    fresh.mbtiles_path = db.dir.join("fresh.mbtiles").display().to_string();
    generate_source(&fresh, &db.reader().await, None, None)
        .await
        .unwrap();
    let want = beside(&MbtilesStore::open(&fresh.mbtiles_path).unwrap());
    assert_eq!(want, everywhere);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let got = beside(&*store.lock().await);
        if got == want {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{got:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    listener.abort();
}

/// `validate` reports every id type without a key the same in every
/// session ([`crate::postgis::STABLE_KEY_ID_TYPES`]), and why: as an issue
/// when its text depends on the session (arrays, ranges, multiranges and
/// composites of dates and floats, `reg*` types, types without `=`, which
/// includes a type named like a stable one outside `pg_catalog`), as a
/// warning, which doesn't fail `validate`, when tilefeed only doesn't know
/// (geometry, jsonb). The listed types, enums and the `citext` extension's
/// type pass, under domains too; a `citext` that isn't the extension's
/// doesn't. Configs with only warnings pass `validate`: they worked before,
/// and an exit code of 1 broke their deploys.
#[tokio::test]
async fn validate_reports_id_types_without_a_stable_key() {
    let s = "it_validate_stable";
    let other = "it_validate_stable_other";
    let reported = [
        ("dates", "date[]", "an array"),
        ("floats", "float_list", "an array"),
        ("spans", "tstzrange", "a range"),
        ("ints", "int4range", "a range"),
        ("multi", "tstzmultirange", "a multirange"),
        ("pairs", "pair", "a composite type"),
        ("classes", "regclass", "search_path"),
        ("types", "regtype", "search_path"),
        ("points", "point", "no = operator"),
        ("polygons", "polygon", "no = operator"),
        ("reals", "real", "extra_float_digits"),
        // Named like stable types, but not pg_catalog's or the extension's.
        ("fake_texts", "it_validate_stable.text", "no = operator"),
        ("fake_dates", "it_validate_stable.date", "no = operator"),
        // Not pg_catalog's float8: its text follows no setting of floats.
        ("fake_floats", "it_validate_stable.float8", "no = operator"),
        (
            "fake_citexts",
            "it_validate_stable_other.citext",
            "no = operator",
        ),
    ];
    let warned = [("shapes", "geometry"), ("docs", "jsonb")];
    let stable = [
        ("times", "time"),
        ("zoned", "timetz"),
        ("chars", "char(3)"),
        ("words", "varchar(10)"),
        ("amounts", "numeric"),
        ("days", "date"),
        ("moments", "timestamp"),
        ("instants", "timestamptz"),
        ("labels", "label"),
        ("smalls", "smallint"),
        ("flags", "bool"),
        ("oids", "oid"),
        ("names", "name"),
        ("hosts", "inet"),
        ("nets", "cidr"),
        ("macs", "macaddr"),
        ("macs8", "macaddr8"),
        ("moods", "mood"),
        ("tempers", "temper"),
        ("emails", "it_validate_stable.citext"),
    ];
    // A base type named `name` in schema `schema`, with text's I/O and no `=`.
    let fake = |schema: &str, name: &str| {
        format!(
            "CREATE TYPE {schema}.{name};
             CREATE FUNCTION {schema}.{name}_in(cstring) RETURNS {schema}.{name}
                 LANGUAGE internal IMMUTABLE STRICT AS 'textin';
             CREATE FUNCTION {schema}.{name}_out({schema}.{name}) RETURNS cstring
                 LANGUAGE internal IMMUTABLE STRICT AS 'textout';
             CREATE TYPE {schema}.{name} (INPUT = {schema}.{name}_in,
                 OUTPUT = {schema}.{name}_out, INTERNALLENGTH = VARIABLE);"
        )
    };
    let mut sql = format!(
        "CREATE TYPE pair AS (d date, f float8);
         CREATE TYPE mood AS ENUM ('calm', 'busy');
         CREATE DOMAIN temper AS mood;
         CREATE DOMAIN float_list AS float8[];
         CREATE DOMAIN label AS text;
         CREATE EXTENSION citext SCHEMA {s};
         DROP SCHEMA IF EXISTS {other} CASCADE;
         CREATE SCHEMA {other};
         {}{}{}{}",
        fake(s, "text"),
        fake(s, "date"),
        fake(s, "float8"),
        fake(other, "citext"),
    );
    let mut layers = String::new();
    let tables: Vec<(&str, &str)> = reported
        .iter()
        .map(|(t, ty, _)| (*t, *ty))
        .chain(warned.iter().copied())
        .chain(stable.iter().copied())
        .collect();
    for (table, id_type) in &tables {
        sql.push_str(&format!(
            "\nCREATE TABLE {table} (id {id_type}, geom geometry(Point, 4326));
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON {table}
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_vs_{table}');"
        ));
        layers.push_str(&format!(
            "\n[[sources.layers]]\nname = \"it_vs_{table}\"\nschema = \"{s}\"\ntable = \"{table}\"\n"
        ));
    }
    let Some(db) = TestDb::new(
        s,
        &sql,
        &format!(
            r#"
[[sources]]
name = "it_validate_stable"
mbtiles_path = "{{dir}}/out.mbtiles"
min_zoom = 0
max_zoom = 4
{layers}"#
        ),
    )
    .await
    else {
        return;
    };
    let reader = db.reader().await;
    let layers = &db.config.sources[0].layers;
    for (i, layer) in layers.iter().enumerate() {
        let checks = reader.validate_layer(layer).await.unwrap();
        let ids = |notes: &[String]| -> Vec<String> {
            notes
                .iter()
                .filter(|n| n.starts_with("The id column"))
                .cloned()
                .collect()
        };
        let (issues, warnings) = (ids(&checks.issues), ids(&checks.warnings));
        let table = &layer.table;
        if let Some((_, _, why)) = reported.get(i) {
            assert_eq!(issues.len(), 1, "{table}: {checks:?}");
            assert!(issues[0].contains(why), "{table}: {issues:?}");
            assert!(warnings.is_empty(), "{table}: {warnings:?}");
        } else if i < reported.len() + warned.len() {
            assert!(issues.is_empty(), "{table}: {issues:?}");
            assert_eq!(warnings.len(), 1, "{table}: {checks:?}");
            assert!(
                warnings[0].contains("doesn't know"),
                "{table}: {warnings:?}"
            );
        } else {
            assert_eq!(checks, Default::default(), "{table}");
        }
    }

    // `validate` passes with warnings, and fails with an issue.
    let validates = |range: std::ops::Range<usize>| {
        let mut config = db.config.clone();
        config.sources[0].layers = layers[range].to_vec();
        async move {
            let pools = crate::pools::Pools::new(&config.source_pools);
            crate::validate::validate_config(&config, &pools)
                .await
                .unwrap()
        }
    };
    assert!(validates(reported.len()..layers.len()).await);
    assert!(!validates(0..layers.len()).await);
}

/// An id type whose reason `validate` can't look up (here, `=` is
/// ambiguous: two implicit casts give two candidates) is warned of with
/// the generic reason, and the layer's other checks still run: the old
/// notify function's "writes will fail" too. The lookup's error once
/// failed the whole layer's validation.
#[tokio::test]
async fn validate_goes_on_when_an_id_types_reason_cant_be_looked_up() {
    let Some(db) = TestDb::new(
        "it_validate_ambiguous",
        r#"
        CREATE TYPE pt;
        CREATE FUNCTION pt_in(cstring) RETURNS pt LANGUAGE internal IMMUTABLE STRICT AS 'point_in';
        CREATE FUNCTION pt_out(pt) RETURNS cstring LANGUAGE internal IMMUTABLE STRICT AS 'point_out';
        CREATE TYPE pt (INPUT = pt_in, OUTPUT = pt_out, INTERNALLENGTH = 16, ALIGNMENT = double);
        CREATE CAST (pt AS int4) WITH INOUT AS IMPLICIT;
        CREATE CAST (pt AS date) WITH INOUT AS IMPLICIT;
        CREATE FUNCTION old_notify() RETURNS trigger AS $$
        DECLARE
            feature_id BIGINT;
        BEGIN
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TABLE things (id pt, geom geometry(Point, 4326));
        CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON things
            FOR EACH ROW EXECUTE FUNCTION old_notify();"#,
        r#"
[[sources]]
name = "it_validate_ambiguous"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 0
max_zoom = 4

[[sources.layers]]
name = "it_va_things"
schema = "it_validate_ambiguous"
table = "things"
"#,
    )
    .await
    else {
        return;
    };
    // The premise: comparing two of them is ambiguous.
    let err = db
        .client
        .prepare("SELECT NULL::it_validate_ambiguous.pt = NULL::it_validate_ambiguous.pt")
        .await
        .unwrap_err();
    assert_eq!(
        err.code(),
        Some(&tokio_postgres::error::SqlState::AMBIGUOUS_FUNCTION),
        "{err}"
    );
    let reader = db.reader().await;
    let checks = reader
        .validate_layer(&db.config.sources[0].layers[0])
        .await
        .expect("validated");
    assert_eq!(checks.warnings.len(), 1, "{checks:?}");
    assert!(
        checks.warnings[0].starts_with("The id column")
            && checks.warnings[0].contains("doesn't know"),
        "{checks:?}"
    );
    assert_eq!(checks.issues.len(), 1, "{checks:?}");
    assert!(checks.issues[0].contains("writes will fail"), "{checks:?}");
}

// --- syncs ---

/// A native config source `name` over `schema.parks` (one park in Paris,
/// layer `{name}_parks`), announcing on a channel of its own (`{name}_ch`:
/// every listener hears every channel it LISTENs on, and a sync reaches
/// every source on its channel), generated.
async fn sync_db(name: &str, debounce_ms: u64) -> Option<TestDb> {
    let mut db = TestDb::new_with_updates(
        name,
        &format!(
            "CREATE TABLE parks (id serial PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks (name, geom) VALUES ('Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('{name}_parks', '', '{name}_ch');",
            square(PARIS.0, PARIS.1, 0.002)
        ),
        &format!(
            r#"
[[sources]]
name = "{name}"
mbtiles_path = "{{dir}}/out.mbtiles"
min_zoom = 10
max_zoom = 12
generation_backend = "native"

[[sources.layers]]
name = "{name}_parks"
schema = "{name}"
table = "parks"
"#
        ),
        &format!("channel = \"{name}_ch\""),
    )
    .await?;
    db.config.updates.debounce_ms = Some(debounce_ms);
    db.generate().await;
    Some(db)
}

/// `db`'s first source, listened to until the returned sender says stop:
/// the registry, the sender and the listener.
async fn listen_until_stopped(
    db: &TestDb,
) -> (
    Arc<crate::registry::Registry>,
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let mut stores = HashMap::new();
    stores.insert(
        db.config.sources[0].name.clone(),
        Arc::new(Mutex::new(db.store(0))),
    );
    let registry = crate::registry::tests::registry_for(&db.config, stores);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let listener = tokio::spawn(crate::updater::start_listener_until(
        Arc::new(db.config.clone()),
        registry.clone(),
        UpdateOutputs::default(),
        Some(stopped),
    ));
    listening_on(&registry, db.config.updates.channel()).await;
    (registry, stop, listener)
}

/// Send sync `token` on `db`'s channel.
async fn send_sync(db: &TestDb, token: &str) {
    db.exec(&format!(
        "SELECT pg_notify('{}', '{{\"sync\": \"{token}\"}}')",
        db.config.updates.channel()
    ))
    .await;
}

/// Wait (up to `secs`) until source `name` has reached sync `token`.
async fn synced(
    registry: &crate::registry::Registry,
    name: &str,
    token: &str,
    secs: u64,
) -> crate::status::SyncView {
    status_until(registry, name, secs, |s| {
        s.last_sync.as_ref().is_some_and(|x| x.token == token)
    })
    .await
    .last_sync
    .unwrap()
}

/// A sync sent after a write is reached once the write is drawn: the
/// file has it, and the sync is complete.
#[tokio::test]
async fn a_sync_is_reached_once_the_writes_before_it_are_drawn() {
    let Some(db) = sync_db("it_sync_drawn", 500).await else {
        return;
    };
    let (registry, _stop, listener) = listen_until_stopped(&db).await;
    assert_eq!(status_of(&registry, "it_sync_drawn").last_sync, None);
    db.exec("UPDATE parks SET name = 'Tuileries' WHERE id = 1")
        .await;
    send_sync(&db, "after-tuileries").await;
    let sync = synced(&registry, "it_sync_drawn", "after-tuileries", 10).await;
    assert!(sync.complete, "{sync:?}");
    let status = status_of(&registry, "it_sync_drawn");
    assert_eq!(status.pending_updates, 0);
    assert!(status.last_update_at.is_some(), "{status:?}");
    assert_eq!(
        layers_at(&db.store(0), PARIS.0, PARIS.1, 12)["it_sync_drawn_parks"][0]["name"],
        "Tuileries"
    );
    // A sync with nothing before it is reached too.
    send_sync(&db, "idle").await;
    assert!(synced(&registry, "it_sync_drawn", "idle", 5).await.complete);
    listener.abort();
}

/// A write given up on (its table is gone) leaves the tiles without it:
/// the sync after it is reached once it is given up on, not complete.
#[tokio::test]
async fn a_sync_after_a_write_given_up_on_is_not_complete() {
    let Some(db) = sync_db("it_sync_lost", 100).await else {
        return;
    };
    let (registry, _stop, listener) = listen_until_stopped(&db).await;
    db.exec(&format!(
        "INSERT INTO parks (name, geom) VALUES ('Tuileries', {});
         ALTER TABLE parks RENAME TO parks_gone",
        square(PARIS.0, PARIS.1, 0.001)
    ))
    .await;
    send_sync(&db, "after-loss").await;
    // Retried after 1, 2 and 4 seconds first.
    let sync = synced(&registry, "it_sync_lost", "after-loss", 30).await;
    assert!(!sync.complete, "{sync:?}");
    assert_eq!(status_of(&registry, "it_sync_lost").pending_updates, 0);
    // And stays so for the file's life in this process.
    db.exec("ALTER TABLE parks_gone RENAME TO parks").await;
    send_sync(&db, "later").await;
    assert!(
        !synced(&registry, "it_sync_lost", "later", 10)
            .await
            .complete
    );
    listener.abort();
}

/// A memory source's held-back low zooms are applied for a sync at once,
/// not at their due time.
#[tokio::test]
async fn a_sync_applies_the_held_back_low_zooms_at_once() {
    let Some(db) = TestDb::new_with_updates(
        "it_sync_low",
        &format!(
            "CREATE TABLE parks (id int PRIMARY KEY, name text, geom geometry(Polygon, 4326));
             INSERT INTO parks VALUES (1, 'Luxembourg', {});
             CREATE TRIGGER tile_update_trigger AFTER INSERT OR UPDATE OR DELETE ON parks
                FOR EACH ROW EXECUTE FUNCTION public.notify_tile_update('it_syl_parks', '', 'it_sync_low_ch');",
            square(PARIS.0, PARIS.1, 0.02)
        ),
        r#"
[[sources]]
name = "it_sync_low"
mbtiles_path = "{dir}/out.mbtiles"
min_zoom = 3
max_zoom = 6
generation_backend = "memory"

[[sources.layers]]
name = "it_syl_parks"
schema = "it_sync_low"
table = "parks"
reduce_low_zooms = false
"#,
        // Held back far longer than the test runs.
        "channel = \"it_sync_low_ch\"\nlow_zoom_max = 4\nlow_zoom_debounce_ms = 600000",
    )
    .await
    else {
        return;
    };
    db.generate().await;
    let (registry, _stop, listener) = listen_until_stopped(&db).await;
    db.exec("UPDATE parks SET name = 'Jardin' WHERE id = 1")
        .await;
    send_sync(&db, "low").await;
    let sync = synced(&registry, "it_sync_low", "low", 20).await;
    assert!(sync.complete, "{sync:?}");
    let store = db.store(0);
    for z in [3, 4, 5] {
        assert_eq!(
            layers_at(&store, PARIS.0, PARIS.1, z)["it_syl_parks"][0]["name"],
            "Jardin",
            "zoom {z}"
        );
    }
    listener.abort();
}

/// Shutting down applies the updates already sent to a source but still in
/// its queue (behind a batch being drawn), rather than dropping them.
#[tokio::test]
async fn shutdown_applies_the_updates_still_queued() {
    let Some(db) = sync_db("it_sync_stop", 0).await else {
        return;
    };
    let (registry, stop, listener) = listen_until_stopped(&db).await;
    let batches = || {
        crate::metrics::metrics()
            .update_batches
            .with(&["it_sync_stop"])
            .get()
    };
    // The first batch waits for the store, holding up the worker.
    let store = registry.get("it_sync_stop").unwrap().store.clone();
    let held = store.lock().await;
    db.exec("UPDATE parks SET name = 'A' WHERE id = 1").await;
    status_until(&registry, "it_sync_stop", 5, |s| s.pending_updates == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    db.exec("UPDATE parks SET name = 'B' WHERE id = 1").await;
    status_until(&registry, "it_sync_stop", 5, |s| s.pending_updates == 2).await;
    stop.send_replace(true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(held);
    tokio::time::timeout(Duration::from_secs(20), listener)
        .await
        .expect("the listener stops")
        .unwrap()
        .unwrap();
    assert_eq!(batches(), 2, "the queued update was dropped");
    assert_eq!(
        layers_at(&db.store(0), PARIS.0, PARIS.1, 12)["it_sync_stop_parks"][0]["name"],
        "B"
    );
}
