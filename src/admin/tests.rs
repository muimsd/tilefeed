use super::*;
use axum::body::Body;
use axum::http::Request;
use serde_json::json;
use std::sync::atomic::AtomicU64;
use tower::util::ServiceExt;

pub(crate) const TOKEN: &str = "test-admin-token-0123456789";

static HARNESS: AtomicU64 = AtomicU64::new(0);

/// The admin API and the tile server of one process, sharing their sources,
/// tile cache and renderer, as `serve` wires them.
pub(crate) struct Harness {
    pub admin: Router,
    pub tiles: Router,
    pub registry: Arc<Registry>,
    pub cache: Arc<TileCache>,
    pub pools: Arc<Pools>,
    pub config: Arc<AppConfig>,
    /// `[admin] cache_dir`, canonical.
    pub dir: PathBuf,
    /// Leave `dir` when dropped.
    keep: bool,
}

/// A config with `[database]` refusing connections and nothing else.
pub(crate) fn offline_config() -> AppConfig {
    let toml = r#"
[database]
host = "127.0.0.1"
port = 1
user = "tilefeed"
password = "default-db-secret"
dbname = "tilefeed"
sslmode = "disable"

[source_pools]
connect_timeout_secs = 1
query_timeout_secs = 2
"#;
    config::Config::builder()
        .add_source(config::File::from_str(toml, config::FileFormat::Toml))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap()
}

impl Harness {
    pub fn new(config: AppConfig) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tilefeed-admin-{}-{}",
            std::process::id(),
            HARNESS.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Self::at(config, dir, false)
    }

    /// The admin API with `dir` as its cache directory, as a restarted
    /// process finds it; kept when dropped, if `keep`.
    pub fn at(config: AppConfig, dir: PathBuf, keep: bool) -> Self {
        Self::with_files_dir(config, dir, keep, None)
    }

    /// [`at`](Self::at), with `[admin] files_dir` (an existing directory).
    pub fn with_files_dir(
        mut config: AppConfig,
        dir: PathBuf,
        keep: bool,
        files_dir: Option<&Path>,
    ) -> Self {
        config.admin = Some(AdminConfig {
            bind: "127.0.0.1:0".into(),
            token_env: None,
            cache_dir: dir.to_string_lossy().to_string(),
            files_dir: files_dir.map(|d| d.to_string_lossy().to_string()),
            password_env_prefix: None,
        });
        config.validate().unwrap();
        let config = Arc::new(config);
        let registry = crate::registry::tests::registry_for(&config, HashMap::new());
        let pools = Arc::new(Pools::new(&config.source_pools));
        let cache = Arc::new(TileCache::new(1 << 20, None));
        let admin = build_admin_with_token(
            config.clone(),
            registry.clone(),
            pools.clone(),
            Some(cache.clone()),
            TOKEN,
        )
        .unwrap()
        .into_router();
        let tiles = crate::server::build_server(
            &config,
            registry.clone(),
            Some(crate::events::create_event_bus()),
            Some(cache.clone()),
            Some(Arc::new(crate::ondemand::Renderer::new(8))),
        )
        .unwrap()
        .into_router();
        Self {
            admin,
            tiles,
            registry,
            cache,
            pools,
            config,
            dir: std::fs::canonicalize(&dir).unwrap(),
            keep,
        }
    }

    pub async fn send(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let body = body.map_or(Body::empty(), |b| Body::from(b.to_string()));
        let response = self
            .admin
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        read_json(response).await
    }

    pub async fn put(&self, id: &str, definition: Value) -> (StatusCode, Value) {
        self.send("PUT", &format!("/admin/sources/{id}"), Some(definition))
            .await
    }

    pub async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.send("GET", path, None).await
    }

    pub async fn delete(&self, id: &str) -> StatusCode {
        self.send("DELETE", &format!("/admin/sources/{id}"), None)
            .await
            .0
    }

    /// GET a tile server URL: status and body.
    pub async fn fetch(&self, uri: &str) -> (StatusCode, Vec<u8>) {
        let response = self
            .tiles
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes.to_vec())
    }

    /// An MBTiles under the cache directory holding one z0 tile, `data`.
    pub fn mbtiles(&self, name: &str, data: &[u8]) -> PathBuf {
        let path = self.dir.join(name);
        let store = MbtilesStore::create(&path.to_string_lossy()).unwrap();
        store.put_tile(0, 0, 0, data).unwrap();
        path
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

pub(crate) async fn read_json(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()))
    };
    (status, value)
}

/// A source serving the file `mbtiles` (under the cache directory).
fn file_source(mbtiles: &str) -> Value {
    json!({
        "generation_backend": "native",
        "min_zoom": 0,
        "max_zoom": 4,
        "mbtiles_path": mbtiles,
        "layers": [{ "name": "parks", "table": "parks" }],
    })
}

fn error_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("")
}

#[test]
fn source_ids_are_plain_names() {
    for ok in ["a", "tenant-42", "t_1", "0abc", &"x".repeat(64)] {
        assert!(valid_source_id(ok), "{ok}");
    }
    for bad in [
        "",
        "Tenant",
        "a.b",
        "..",
        ".",
        "a/b",
        "-a",
        "_a",
        "a b",
        "a%2fb",
        "ü",
        &"x".repeat(65),
        "health.json",
    ] {
        assert!(!valid_source_id(bad), "{bad:?}");
    }
}

#[test]
fn cache_paths_stay_in_the_cache_directory() {
    let dir = Path::new("/var/cache/tilefeed");
    assert_eq!(
        cache_path(dir, "tenant/parks.mbtiles", "the cache directory").unwrap(),
        dir.join("tenant/parks.mbtiles")
    );
    for bad in [
        "../escape.mbtiles",
        "a/../../escape.mbtiles",
        "/etc/passwd.mbtiles",
        "./a.mbtiles",
        ".hidden.mbtiles",
        "a/.mbtiles",
        "a//b.mbtiles",
        "a\\..\\b.mbtiles",
        "UPPER.mbtiles",
        "a.mbtiles/",
        "no-extension",
        "a.sqlite",
        "",
        "C:/x.mbtiles",
    ] {
        assert!(
            cache_path(dir, bad, "the cache directory").is_err(),
            "{bad:?}"
        );
    }
}

#[test]
fn tokens_compare_by_digest() {
    let expected: [u8; 32] = Sha256::digest(TOKEN.as_bytes()).into();
    assert!(token_matches(TOKEN, &expected));
    assert!(!token_matches("test-admin-token-012345678", &expected));
    assert!(!token_matches("", &expected));
    assert!(!token_matches(&format!("{TOKEN}x"), &expected));
}

#[test]
fn the_admin_api_refuses_to_start_without_a_token() {
    let mut config = offline_config();
    config.admin = Some(AdminConfig {
        bind: "127.0.0.1:0".into(),
        token_env: Some("TILEFEED_TEST_UNSET_ADMIN_TOKEN".into()),
        cache_dir: std::env::temp_dir()
            .join("tilefeed-admin-no-token")
            .to_string_lossy()
            .to_string(),
        files_dir: None,
        password_env_prefix: None,
    });
    let config = Arc::new(config);
    let build = |token: Option<&str>| {
        let args = (
            config.clone(),
            Arc::new(Registry::new()),
            Arc::new(Pools::new(&config.source_pools)),
            None,
        );
        match token {
            None => build_admin(args.0, args.1, args.2, args.3),
            Some(t) => build_admin_with_token(args.0, args.1, args.2, args.3, t),
        }
    };
    let err = build(None).err().expect("no token, no admin API");
    assert!(
        format!("{err:#}").contains("TILEFEED_TEST_UNSET_ADMIN_TOKEN"),
        "{err:#}"
    );
    assert!(build(Some("short")).is_err());
    assert!(build(Some(TOKEN)).is_ok());
}

#[tokio::test]
async fn every_request_needs_the_token() {
    let h = Harness::new(offline_config());
    let request = |path: &str, auth: Option<&str>| {
        let mut r = Request::get(path);
        if let Some(auth) = auth {
            r = r.header(header::AUTHORIZATION, auth);
        }
        r.body(Body::empty()).unwrap()
    };
    for path in [
        "/admin/health",
        "/admin/sources",
        "/admin/sources/a",
        "/nope",
    ] {
        for auth in [
            None,
            Some("Bearer wrong-token-0123456789"),
            Some(TOKEN),
            Some("Basic dGVzdA=="),
            Some("Bearer"),
        ] {
            let response = h.admin.clone().oneshot(request(path, auth)).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{path} {auth:?}"
            );
            assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
            let (_, body) = read_json(response).await;
            assert_eq!(error_code(&body), "unauthorized");
        }
    }
    // A PUT without it changes nothing
    let put = Request::put("/admin/sources/a")
        .body(Body::from(file_source("a.mbtiles").to_string()))
        .unwrap();
    assert_eq!(
        h.admin.clone().oneshot(put).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(h.registry.len(), 0);

    // With it: the scheme is case-insensitive
    let ok = h
        .admin
        .clone()
        .oneshot(request("/admin/health", Some(&format!("bearer {TOKEN}"))))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let (status, body) = h.get("/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_code(&body), "not_found");
}

#[tokio::test]
async fn put_get_and_delete_a_source() {
    let h = Harness::new(offline_config());
    h.mbtiles("parks.mbtiles", b"one");

    let (status, body) = h.put("parks", file_source("parks.mbtiles")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["result"], "created");
    assert_eq!(body["cache_cleared"], false);
    assert_eq!(body["source"]["id"], "parks");
    assert_eq!(body["source"]["origin"], "admin");
    assert_eq!(body["source"]["definition"]["name"], "parks");
    assert_eq!(
        body["source"]["definition"]["mbtiles_path"],
        "parks.mbtiles"
    );
    assert_eq!(body["source"]["state"]["channel"], "tile_update");
    assert_eq!(body["source"]["state"]["max_concurrent_renders"], 2);

    assert_eq!(
        h.fetch("/parks/0/0/0.pbf").await,
        (StatusCode::OK, b"one".to_vec())
    );
    let (status, tilejson) = h.fetch("/parks.json").await;
    assert_eq!(status, StatusCode::OK);
    let tilejson: Value = serde_json::from_slice(&tilejson).unwrap();
    assert_eq!(tilejson["name"], "parks");

    let (status, one) = h.get("/admin/sources/parks").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(one["id"], "parks");
    let (_, all) = h.get("/admin/sources").await;
    assert_eq!(all["sources"].as_array().unwrap().len(), 1);

    assert_eq!(h.delete("parks").await, StatusCode::NO_CONTENT);
    assert_eq!(h.fetch("/parks/0/0/0.pbf").await.0, StatusCode::NOT_FOUND);
    assert_eq!(h.fetch("/parks.json").await.0, StatusCode::NOT_FOUND);
    let (status, body) = h.get("/admin/sources/parks").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_code(&body), "not_found");
    assert_eq!(h.delete("parks").await, StatusCode::NOT_FOUND);
    // A file the source served is not tilefeed's to delete
    assert!(h.dir.join("parks.mbtiles").exists());
}

/// Every view of a source carries its status. A replace that keeps the
/// tiles keeps all of it; one with new tiles keeps what waits and the last
/// change, and starts the update and generation times afresh; a source
/// removed and added again starts afresh.
#[tokio::test]
async fn sources_show_their_status_and_a_replace_keeps_what_waits() {
    let h = Harness::new(offline_config());
    h.mbtiles("a.mbtiles", b"one");
    h.mbtiles("b.mbtiles", b"two");
    let (status, body) = h.put("a", file_source("a.mbtiles")).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        body["source"]["status"],
        json!({
            "state": "idle",
            "pending_updates": 0,
            "last_change_at": null,
            "last_update_at": null,
            "last_update_tiles": null,
            "last_generate_at": null,
            "last_generate_ms": null,
            "last_sync": null,
        })
    );

    let a = h.registry.get("a").unwrap();
    a.status.updated(3);
    let waiting = a.status.heard();
    let (_, one) = h.get("/admin/sources/a").await;
    assert_eq!(one["status"]["state"], "updating");
    assert_eq!(one["status"]["pending_updates"], 1);
    assert_eq!(one["status"]["last_update_tiles"], 3);
    assert!(one["status"]["last_change_at"].is_string());
    let (_, all) = h.get("/admin/sources").await;
    assert_eq!(all["sources"][0]["status"], one["status"]);
    // The fields already there are still there.
    assert_eq!(one["state"]["update_failures"], 0);

    // The same file: its status carries over whole.
    let mut same = file_source("a.mbtiles");
    same["max_concurrent_renders"] = json!(1);
    let (_, body) = h.put("a", same).await;
    assert_eq!(body["source"]["status"], one["status"]);

    // Another file: what waits for the old definition is applied to the new
    // one, so it still counts; the tiles are new.
    let (_, body) = h.put("a", file_source("b.mbtiles")).await;
    let status = &body["source"]["status"];
    assert_eq!(status["pending_updates"], 1);
    assert_eq!(status["last_change_at"], one["status"]["last_change_at"]);
    assert_eq!(status["last_update_at"], Value::Null);
    assert_eq!(status["last_update_tiles"], Value::Null);
    drop(waiting);
    let (_, one) = h.get("/admin/sources/a").await;
    assert_eq!(one["status"]["pending_updates"], 0);
    assert_eq!(one["status"]["state"], "idle");

    // Removed: its status goes with it.
    assert_eq!(h.delete("a").await, StatusCode::NO_CONTENT);
    let (_, body) = h.put("a", file_source("b.mbtiles")).await;
    assert_eq!(body["source"]["status"]["last_change_at"], Value::Null);
}

#[tokio::test]
async fn replacing_swaps_the_source_and_leaves_others_alone() {
    let h = Harness::new(offline_config());
    h.mbtiles("one.mbtiles", b"one");
    h.mbtiles("two.mbtiles", b"two");
    h.mbtiles("other.mbtiles", b"other");
    assert_eq!(
        h.put("a", file_source("one.mbtiles")).await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        h.put("b", file_source("other.mbtiles")).await.0,
        StatusCode::CREATED
    );
    // Cached
    assert_eq!(h.fetch("/a/0/0/0.pbf").await.1, b"one");
    assert_eq!(h.fetch("/b/0/0/0.pbf").await.1, b"other");
    let in_flight = h.registry.get("a").unwrap();
    let b_before = h.registry.get("b").unwrap();

    let (status, body) = h.put("a", file_source("two.mbtiles")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"], "replaced");
    assert_eq!(body["cache_cleared"], true);
    assert!(body["source"]["version"].as_u64() > Some(in_flight.version));

    // New requests get the new definition, not a cached tile of the old one
    assert_eq!(h.fetch("/a/0/0/0.pbf").await.1, b"two");
    // A request that resolved the old one finishes on it
    assert!(in_flight.is_retired());
    let old_tile = in_flight.store.lock().await.get_tile(0, 0, 0).unwrap();
    assert_eq!(old_tile.as_deref(), Some(&b"one"[..]));
    // b: the same source, still cached
    assert!(Arc::ptr_eq(&h.registry.get("b").unwrap(), &b_before));
    assert!(matches!(
        h.cache.lookup("b", 0, 0, 0),
        crate::cache::Lookup::Hit(_)
    ));
}

#[tokio::test]
async fn a_change_that_draws_the_same_keeps_the_store_and_cache() {
    let h = Harness::new(offline_config());
    h.mbtiles("a.mbtiles", b"one");
    assert_eq!(
        h.put("a", file_source("a.mbtiles")).await.0,
        StatusCode::CREATED
    );
    assert_eq!(h.fetch("/a/0/0/0.pbf").await.1, b"one");
    let before = h.registry.get("a").unwrap();

    let mut definition = file_source("a.mbtiles");
    definition["database"] = json!({ "password": "rotated-secret-pw" });
    definition["max_concurrent_renders"] = json!(1);
    let (status, body) = h.put("a", definition).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cache_cleared"], false);
    let after = h.registry.get("a").unwrap();
    assert!(Arc::ptr_eq(&before.store, &after.store));
    assert!(matches!(
        h.cache.lookup("a", 0, 0, 0),
        crate::cache::Lookup::Hit(_)
    ));
    assert_eq!(after.max_renders, 1);

    // Another role may see other rows
    let mut definition = file_source("a.mbtiles");
    definition["database"] = json!({ "user": "another_role" });
    let (_, body) = h.put("a", definition).await;
    assert_eq!(body["cache_cleared"], true);
    assert_eq!(h.fetch("/a/0/0/0.pbf").await.1, b"one");

    // A new layer draws differently
    let mut definition = file_source("a.mbtiles");
    definition["layers"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "lakes", "table": "lakes" }));
    let (_, body) = h.put("a", definition).await;
    assert_eq!(body["cache_cleared"], true);
    assert!(matches!(
        h.cache.lookup("a", 0, 0, 0),
        crate::cache::Lookup::Miss { .. }
    ));
    // Still the one store on the file: never two connections writing to it
    assert!(Arc::ptr_eq(
        &before.store,
        &h.registry.get("a").unwrap().store
    ));
}

#[tokio::test]
async fn a_bad_put_leaves_the_running_source_untouched() {
    let h = Harness::new(offline_config());
    h.mbtiles("a.mbtiles", b"one");
    assert_eq!(
        h.put("a", file_source("a.mbtiles")).await.0,
        StatusCode::CREATED
    );
    let before = h.registry.get("a").unwrap();

    let with = |f: &dyn Fn(&mut Value)| {
        let mut d = file_source("a.mbtiles");
        f(&mut d);
        d
    };
    let cases: Vec<(Value, &str, &str)> = vec![
        // The checks a config file gets, with the same messages
        (
            with(&|d| d["layers"][0]["min_zoom"] = json!(9)),
            "invalid_definition",
            "min_zoom 9 is outside the source's zoom range 0..=4",
        ),
        (
            with(&|d| d["layers"][0]["generate_label_points"] = json!(true)).pipe(|mut d| {
                d["layers"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({ "name": "parks_labels", "table": "x" }));
                d
            }),
            "invalid_definition",
            "is used twice",
        ),
        (
            with(&|d| d["channel"] = json!("Bad Channel")),
            "invalid_definition",
            "must be lowercase letters",
        ),
        (
            with(&|d| d["layers"][0]["table"] = json!("parks\"; DROP TABLE x; --")),
            "invalid_definition",
            "without double quotes",
        ),
        (
            with(&|d| d["min_zoom"] = json!("zero")),
            "invalid_definition",
            "invalid type",
        ),
        // Admin rules
        (
            with(&|d| d["generation_backed"] = json!("on_demand")),
            "invalid_definition",
            "unknown key generation_backed",
        ),
        (
            with(&|d| d["layers"][0]["colour"] = json!("red")),
            "invalid_definition",
            "unknown key layers[0].colour",
        ),
        (
            with(&|d| d["name"] = json!("b")),
            "invalid_definition",
            "does not match",
        ),
        (
            with(&|d| d["watch_files"] = json!(["/data/x.gpkg"])),
            "invalid_definition",
            "watch_files",
        ),
        (
            with(&|d| d["database"] = json!({ "password_env": "AWS_SECRET_ACCESS_KEY" })),
            "invalid_definition",
            "must start with TILEFEED_PG_",
        ),
        (
            with(&|d| d["database"] = json!({ "password": "x", "password_env": "TILEFEED_PG_X" })),
            "invalid_definition",
            "not both",
        ),
        (
            with(&|d| d["database"] = json!({ "password_env": "TILEFEED_PG_TEST_UNSET" })),
            "invalid_definition",
            "TILEFEED_PG_TEST_UNSET is not set",
        ),
        (
            with(&|d| d["database"] = json!({ "sslmode": "verify-ca" })),
            "invalid_definition",
            "requires sslrootcert",
        ),
        (
            with(&|d| d["mbtiles_path"] = json!("../a.mbtiles")),
            "invalid_definition",
            "inside the cache directory",
        ),
        (
            with(&|d| d["mbtiles_path"] = json!("missing.mbtiles")),
            "mbtiles_error",
            "not found",
        ),
        (
            with(&|d| d["generation_backend"] = json!("on_demand")),
            "invalid_definition",
            "render cache is kept by tilefeed",
        ),
        (json!([1, 2]), "invalid_definition", "JSON object"),
        (
            with(&|d| d["database"] = json!({ "password": 987654321 })),
            "invalid_definition",
            "database.password must be a string",
        ),
        (
            with(&|d| d["mbtiles_path"] = json!("on_demand/a-0.mbtiles")),
            "invalid_definition",
            "where tilefeed keeps render caches",
        ),
    ];
    for (definition, code, message) in cases {
        let (status, body) = h.put("a", definition.clone()).await;
        assert!(status.is_client_error(), "{definition}: {status} {body}");
        assert_eq!(error_code(&body), code, "{definition}: {body}");
        let text = body["error"]["message"].as_str().unwrap();
        assert!(text.contains(message), "{definition}: {text}");
        // Untouched: the same definition, still serving
        assert!(Arc::ptr_eq(&h.registry.get("a").unwrap(), &before));
        assert!(!before.is_retired());
    }
    let (status, body) = h.send("PUT", "/admin/sources/a", None).await;
    assert_eq!(
        (status, error_code(&body)),
        (StatusCode::BAD_REQUEST, "invalid_json")
    );
    assert_eq!(h.fetch("/a/0/0/0.pbf").await.1, b"one");
}

trait Pipe: Sized {
    fn pipe(self, f: impl FnOnce(Self) -> Self) -> Self {
        f(self)
    }
}
impl Pipe for Value {}

#[tokio::test]
async fn ids_that_could_be_paths_are_refused() {
    let h = Harness::new(offline_config());
    for id in ["..", "a.b", "UPPER", "a%2F..%2Fb", "%2E%2E", "-x"] {
        let (status, body) = h.put(id, file_source("x.mbtiles")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{id}");
        assert_eq!(error_code(&body), "invalid_id", "{id}: {body}");
    }
    // The default file name follows the id, inside the cache directory
    h.mbtiles("tenant-1.mbtiles", b"t");
    let mut definition = file_source("x");
    definition.as_object_mut().unwrap().remove("mbtiles_path");
    let (status, body) = h.put("tenant-1", definition).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["source"]["definition"]["mbtiles_path"],
        "tenant-1.mbtiles"
    );
    assert_eq!(
        h.registry.get("tenant-1").unwrap().config.mbtiles_path,
        h.dir.join("tenant-1.mbtiles").to_string_lossy()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_out_of_the_cache_directory_is_refused() {
    let h = Harness::new(offline_config());
    let outside = std::env::temp_dir().join(format!("tilefeed-outside-{}", std::process::id()));
    std::fs::create_dir_all(&outside).unwrap();
    MbtilesStore::create(&outside.join("x.mbtiles").to_string_lossy()).unwrap();
    std::os::unix::fs::symlink(&outside, h.dir.join("link")).unwrap();
    let (status, body) = h.put("a", file_source("link/x.mbtiles")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("inside the cache directory"));
    // Nor a symlinked file
    std::os::unix::fs::symlink(outside.join("x.mbtiles"), h.dir.join("y.mbtiles")).unwrap();
    let (status, body) = h.put("a", file_source("y.mbtiles")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(h.registry.get("a").is_none());
    let _ = std::fs::remove_dir_all(&outside);
}

#[cfg(unix)]
#[tokio::test]
async fn one_file_by_two_names_is_still_one_file() {
    let h = Harness::new(offline_config());
    h.mbtiles("real.mbtiles", b"s");
    std::os::unix::fs::symlink(h.dir.join("real.mbtiles"), h.dir.join("alias.mbtiles")).unwrap();
    assert_eq!(
        h.put("a", file_source("real.mbtiles")).await.0,
        StatusCode::CREATED
    );
    let (status, body) = h.put("b", file_source("alias.mbtiles")).await;
    assert_eq!(
        (status, error_code(&body)),
        (StatusCode::CONFLICT, "path_in_use")
    );
}

#[tokio::test]
async fn two_sources_cant_share_a_file() {
    let h = Harness::new(offline_config());
    h.mbtiles("shared.mbtiles", b"s");
    assert_eq!(
        h.put("a", file_source("shared.mbtiles")).await.0,
        StatusCode::CREATED
    );
    let (status, body) = h.put("b", file_source("shared.mbtiles")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_code(&body), "path_in_use");
    assert!(h.registry.get("b").is_none());
}

#[tokio::test]
async fn config_sources_are_not_the_admin_apis_to_change() {
    let mut config = offline_config();
    config.sources = vec![toml_source("from_config")];
    let h = Harness::new(config);
    h.mbtiles("x.mbtiles", b"x");
    let (status, body) = h.put("from_config", file_source("x.mbtiles")).await;
    assert_eq!(
        (status, error_code(&body)),
        (StatusCode::CONFLICT, "config_source")
    );
    assert_eq!(h.delete("from_config").await, StatusCode::CONFLICT);
    assert!(h.registry.get("from_config").is_some());
    // Listed, as config
    let (_, all) = h.get("/admin/sources").await;
    assert_eq!(all["sources"][0]["origin"], "config");
}

fn toml_source(name: &str) -> SourceConfig {
    let toml = format!(
        "name = {name:?}\nmbtiles_path = \"/tmp/unused.mbtiles\"\nmin_zoom = 0\nmax_zoom = 4\n[[layers]]\nname = \"parks\"\ntable = \"parks\"\n"
    );
    config::Config::builder()
        .add_source(config::File::from_str(&toml, config::FileFormat::Toml))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap()
}

#[tokio::test]
async fn passwords_never_leave_the_process() {
    let h = Harness::new(offline_config());
    h.mbtiles("a.mbtiles", b"one");
    let secret = "s3cr3t-tenant-password";
    let mut definition = file_source("a.mbtiles");
    definition["database"] = json!({ "user": "tenant_a", "password": secret });
    let (status, body) = h.put("a", definition).await;
    assert_eq!(status, StatusCode::CREATED);
    let on_demand = json!({
        "generation_backend": "on_demand",
        "min_zoom": 0,
        "max_zoom": 4,
        "layers": [{ "name": "parks", "table": "parks" }],
        "database": { "user": "tenant_b", "password": secret },
    });
    // The database refuses connections: the error must not carry it either
    let (status, failed) = h.put("b", on_demand).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{failed}");
    assert_eq!(error_code(&failed), "database_unavailable");

    let mut shown = vec![body.to_string(), failed.to_string()];
    for path in ["/admin/sources", "/admin/sources/a", "/admin/health"] {
        let (status, body) = h.get(path).await;
        assert_eq!(status, StatusCode::OK);
        shown.push(body.to_string());
    }
    shown.push(String::from_utf8(h.fetch("/a.json").await.1).unwrap());
    shown.push(crate::metrics::metrics().render());
    shown.push(format!("{:?}", h.registry.get("a").unwrap().config));
    shown.push(format!("{:?}", h.config.database));
    for text in &shown {
        assert!(!text.contains(secret), "password shown: {text}");
        assert!(
            !text.contains("default-db-secret"),
            "password shown: {text}"
        );
    }
    let (_, one) = h.get("/admin/sources/a").await;
    assert_eq!(one["definition"]["database"]["password"], "[redacted]");
    assert_eq!(
        one["state"]["pool"]["database"],
        "tenant_a@127.0.0.1:1/tilefeed"
    );
}

#[tokio::test]
async fn health_reports_every_source() {
    let h = Harness::new(offline_config());
    h.mbtiles("a.mbtiles", b"one");
    h.put("a", file_source("a.mbtiles")).await;
    let (status, health) = h.get("/admin/health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["sources"]["admin"], 1);
    assert_eq!(health["sources"]["total"], 1);
    assert_eq!(health["per_source"][0]["id"], "a");
    // No listener runs in this harness
    assert_eq!(health["status"], "degraded");
    assert_eq!(health["listener"]["connected"], false);
    assert_eq!(health["pools"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_restart_empties_the_render_cache_directory() {
    let h = Harness::new(offline_config());
    let dir = h.dir.join(ON_DEMAND_DIR);
    assert!(dir.is_dir(), "created at startup");
    std::fs::write(dir.join("stale-1.mbtiles"), b"from a previous run").unwrap();
    // A restart empties it
    let _again = build_admin_with_token(
        h.config.clone(),
        h.registry.clone(),
        h.pools.clone(),
        None,
        TOKEN,
    )
    .unwrap();
    assert!(!dir.join("stale-1.mbtiles").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn serves_on_a_unix_socket() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let h = Harness::new(offline_config());
    let socket = h.dir.join("admin.sock");
    let mut config = (*h.config).clone();
    config.admin.as_mut().unwrap().bind = format!("unix:{}", socket.display());
    let server = build_admin_with_token(
        Arc::new(config),
        h.registry.clone(),
        h.pools.clone(),
        None,
        TOKEN,
    )
    .unwrap();
    let task = tokio::spawn(server.run());
    let mut stream = loop {
        match tokio::net::UnixStream::connect(&socket).await {
            Ok(s) => break s,
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
        }
    };
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "only the owner may connect");
    stream
        .write_all(
            format!(
                "GET /admin/health HTTP/1.1\r\nHost: admin\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    task.abort();
}

#[test]
fn unknown_keys_are_found_at_any_depth() {
    let known = json!({ "a": 1, "b": { "c": null }, "l": [{ "x": 1 }, { "x": 2 }] });
    let input = json!({ "a": 1, "b": { "c": 2, "d": 3 }, "l": [{ "x": 1 }, { "y": 2 }], "z": 0 });
    let mut found = unknown_keys(&input, &known, "");
    found.sort();
    assert_eq!(found, ["b.d", "l[1].y", "z"]);
}

#[tokio::test]
async fn resetting_a_build_needs_a_source_with_a_prebuild() {
    let h = Harness::new(offline_config());
    h.mbtiles("parks.mbtiles", b"one");
    let (status, body) = h
        .send("POST", "/admin/sources/nope/build/reset", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(
        h.put("parks", file_source("parks.mbtiles")).await.0,
        StatusCode::CREATED
    );
    let (status, body) = h
        .send("POST", "/admin/sources/parks/build/reset", None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "no_prebuild");
    // Startup leaves the pre-builds' directory, beside the render caches.
    assert!(h.dir.join("builds").is_dir() && h.dir.join("on_demand").is_dir());
}

#[tokio::test]
async fn unused_work_files_go_after_their_grace() {
    let h = Harness::new(offline_config());
    let builds = h.dir.join("builds");
    let used = builds.join("a-0123456789abcdef.prebuild");
    let unused = builds.join("b-0123456789abcdef.prebuild");
    for p in [&used, &unused] {
        std::fs::write(p, b"work").unwrap();
        std::fs::write(crate::memory::crash::journal_path(p), b"{}").unwrap();
    }
    // A journal alone (a disabled pre-build's) too.
    let lone = builds.join("c-0123456789abcdef.prebuild.json");
    std::fs::write(&lone, b"{}").unwrap();
    let keep = |p: &Path| p == used;
    let long = std::time::Duration::from_secs(3600);
    assert_eq!(
        crate::memory::work::clean_dir(&builds, long, keep).await,
        0,
        "within the grace"
    );
    assert!(unused.exists() && lone.exists());
    let removed = crate::memory::work::clean_dir(&builds, std::time::Duration::ZERO, keep).await;
    assert_eq!(removed, 1);
    assert!(used.exists() && crate::memory::crash::journal_path(&used).exists());
    assert!(!unused.exists() && !crate::memory::crash::journal_path(&unused).exists());
    assert!(!lone.exists());
}

/// A scratch directory of its own, for `files_dir` tests: `files/` (the
/// files directory) and `cache/` (the cache directory) side by side.
struct FilesDirs {
    root: PathBuf,
    files: PathBuf,
}

impl FilesDirs {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "tilefeed-files-{name}-{}-{}",
            std::process::id(),
            HARNESS.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let files = root.join("files");
        std::fs::create_dir_all(&files).unwrap();
        Self {
            files: std::fs::canonicalize(&files).unwrap(),
            root: std::fs::canonicalize(&root).unwrap(),
        }
    }

    fn harness(&self) -> Harness {
        Harness::with_files_dir(
            offline_config(),
            self.root.join("cache"),
            false,
            Some(&self.files),
        )
    }

    /// An MBTiles at `relative` under `files/`, holding one z0 tile.
    fn mbtiles(&self, relative: &str, data: &[u8]) -> PathBuf {
        let path = self.files.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let store = MbtilesStore::create(&path.to_string_lossy()).unwrap();
        store.put_tile(0, 0, 0, data).unwrap();
        path
    }
}

impl Drop for FilesDirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// With `files_dir`, a source serving a file names it relative to the files
/// directory, not the cache directory; the file is served, shown as it was
/// given, and left in place when the source goes.
#[tokio::test]
async fn files_dir_holds_the_files_sources_serve() {
    let dirs = FilesDirs::new("serve");
    let h = dirs.harness();
    let file = dirs.mbtiles("tiles/parks-1.mbtiles", b"built");
    // The same name under the cache directory is not what it means
    h.mbtiles("cached.mbtiles", b"cached");

    let (status, body) = h.put("parks", file_source("tiles/parks-1.mbtiles")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["source"]["definition"]["mbtiles_path"],
        "tiles/parks-1.mbtiles"
    );
    assert_eq!(
        h.registry.get("parks").unwrap().config.mbtiles_path,
        file.to_string_lossy()
    );
    assert_eq!(
        h.fetch("/parks/0/0/0.pbf").await,
        (StatusCode::OK, b"built".to_vec())
    );
    let (status, body) = h.put("other", file_source("cached.mbtiles")).await;
    assert_eq!(
        (status, error_code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "mbtiles_error"),
        "{body}"
    );

    // The default name follows the id, in the files directory
    dirs.mbtiles("tenant-2.mbtiles", b"t");
    let mut definition = file_source("x");
    definition.as_object_mut().unwrap().remove("mbtiles_path");
    let (status, body) = h.put("tenant-2", definition).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        h.registry.get("tenant-2").unwrap().config.mbtiles_path,
        dirs.files.join("tenant-2.mbtiles").to_string_lossy()
    );

    assert_eq!(h.delete("parks").await, StatusCode::NO_CONTENT);
    assert!(file.exists(), "a served file is never tilefeed's to delete");
}

/// The files directory has the cache directory's rules: no `..`, no absolute
/// path, no symlink out of it (nor into the render caches), one source per
/// file whatever name it goes by.
#[cfg(unix)]
#[tokio::test]
async fn files_dir_paths_stay_inside_it() {
    let dirs = FilesDirs::new("paths");
    let h = dirs.harness();
    // Real MBTiles outside the files directory: in the cache directory, and
    // elsewhere.
    h.mbtiles("in-cache.mbtiles", b"c");
    let outside = dirs.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    MbtilesStore::create(&outside.join("x.mbtiles").to_string_lossy()).unwrap();
    let render_cache = h.dir.join("on_demand").join("r-0.mbtiles");
    MbtilesStore::create(&render_cache.to_string_lossy()).unwrap();

    std::os::unix::fs::symlink(&outside, dirs.files.join("link")).unwrap();
    std::os::unix::fs::symlink(outside.join("x.mbtiles"), dirs.files.join("y.mbtiles")).unwrap();
    std::os::unix::fs::symlink(&render_cache, dirs.files.join("r.mbtiles")).unwrap();
    let absolute = outside.join("x.mbtiles").to_string_lossy().to_string();
    // Refused by name even where they would land inside it
    let inside = dirs.mbtiles("in-files.mbtiles", b"i");
    std::fs::create_dir_all(dirs.files.join("tiles")).unwrap();
    let absolute_inside = inside.to_string_lossy().to_string();
    for path in [
        "../cache/in-cache.mbtiles",
        "../outside/x.mbtiles",
        "a/../../outside/x.mbtiles",
        "tiles/../in-files.mbtiles",
        absolute.as_str(),
        absolute_inside.as_str(),
        "link/x.mbtiles",
        "y.mbtiles",
        "r.mbtiles",
    ] {
        let (status, body) = h.put("a", file_source(path)).await;
        assert_eq!(
            (status, error_code(&body)),
            (StatusCode::BAD_REQUEST, "invalid_definition"),
            "{path}: {body}"
        );
        let message = body["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("inside [admin] files_dir"),
            "{path}: {message}"
        );
        assert!(h.registry.get("a").is_none());
    }

    // One source per file
    dirs.mbtiles("shared.mbtiles", b"s");
    std::os::unix::fs::symlink(
        dirs.files.join("shared.mbtiles"),
        dirs.files.join("alias.mbtiles"),
    )
    .unwrap();
    assert_eq!(
        h.put("a", file_source("shared.mbtiles")).await.0,
        StatusCode::CREATED
    );
    for path in ["shared.mbtiles", "alias.mbtiles"] {
        let (status, body) = h.put("b", file_source(path)).await;
        assert_eq!(
            (status, error_code(&body)),
            (StatusCode::CONFLICT, "path_in_use"),
            "{path}: {body}"
        );
    }
    assert!(h.registry.get("b").is_none());
}

/// `files_dir` is checked when the admin API starts: it must be an existing
/// directory (never created), outside what tilefeed empties.
#[test]
fn files_dir_must_be_an_existing_directory() {
    let dirs = FilesDirs::new("startup");
    let cache = dirs.root.join("cache");
    let build = |files_dir: &Path| {
        let mut config = offline_config();
        config.admin = Some(AdminConfig {
            bind: "127.0.0.1:0".into(),
            token_env: None,
            cache_dir: cache.to_string_lossy().to_string(),
            files_dir: Some(files_dir.to_string_lossy().to_string()),
            password_env_prefix: None,
        });
        config.validate().unwrap();
        let config = Arc::new(config);
        build_admin_with_token(
            config.clone(),
            Arc::new(Registry::new()),
            Arc::new(Pools::new(&config.source_pools)),
            None,
            TOKEN,
        )
        .map(|_| ())
        .map_err(|e| format!("{e:#}"))
    };
    let missing = dirs.root.join("missing");
    let err = build(&missing).unwrap_err();
    assert!(err.contains("must be an existing directory"), "{err}");
    assert!(!missing.exists(), "never created");
    let file = dirs.root.join("a-file");
    std::fs::write(&file, b"x").unwrap();
    let err = build(&file).unwrap_err();
    assert!(err.contains("is not a directory"), "{err}");
    std::fs::create_dir_all(cache.join("on_demand/sub")).unwrap();
    let err = build(&cache.join("on_demand/sub")).unwrap_err();
    assert!(err.contains("which tilefeed empties"), "{err}");
    build(&dirs.files).unwrap();
}
