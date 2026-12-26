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
    let issues = reader.validate_layer(layer).await.unwrap();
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
    let issues = reader.validate_layer(layer).await.unwrap();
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
        .unwrap();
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
    reader.forget_srids();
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

/// Thinning can empty a tile whose deeper tiles hold data: points dropped at
/// every zoom but the last, and a polygon under one tile unit
/// until the last zooms. The quadtree walk must still descend to them.
#[tokio::test]
async fn thinned_away_features_still_reach_max_zoom() {
    let Some(db) = TestDb::new(
        "it_thin_walk",
        &format!(
            // Three ids kept by no fraction below 0.5, so dropped at z9
            // (0.4) and above; drawn at z10, the base zoom.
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
    // Every point at max zoom, none below it (keep fraction 0.4 at z9).
    assert_eq!(
        layers_at(&store, PARIS.0, PARIS.1, 10)["it_tw_pts"].len(),
        3
    );
    assert!(layers_at(&store, PARIS.0, PARIS.1, 9).is_empty());
    // The polygon at max zoom; at z5 it is under a unit and is dropped.
    assert_eq!(
        layers_at(&store, TOKYO.0, TOKYO.1, 10)["it_tw_tiny"].len(),
        1
    );
    assert!(layers_at(&store, TOKYO.0, TOKYO.1, 5).is_empty());
    // Empty tiles aren't stored.
    assert!(store.get_tile(0, 0, 0).unwrap().is_none());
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
    listener: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Dynamic {
    fn start(db: &TestDb) -> Self {
        let h = crate::admin::tests::Harness::new(db.config.clone());
        let bus = create_event_bus();
        let rx = bus.subscribe();
        let listener = tokio::spawn(start_listener(
            h.config.clone(),
            h.registry.clone(),
            UpdateOutputs {
                event_tx: Some(bus),
                cache: Some(h.cache.clone()),
                ..Default::default()
            },
        ));
        Self { h, rx, listener }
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
    next_update(&mut d.rx, "it-dyn").await;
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
             CREATE ROLE it_dyn_role_a LOGIN PASSWORD 'tenant-a-pw';
             CREATE ROLE it_dyn_role_b LOGIN PASSWORD 'tenant-b-pw';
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
