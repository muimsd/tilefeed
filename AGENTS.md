# AGENTS.md

This file provides guidance to Codex (Codex.ai/code) when working with code in this repository.

## Build & Test Commands

```bash
cargo build                  # dev build
cargo build --release        # release build
cargo test                   # run all tests
cargo test tiles::tests      # run specific test module
cargo check                  # fast type-check without codegen
```

The build step compiles `proto/vector_tile.proto` via `prost-build` (see `build.rs`).

### PostGIS tests

`src/pg_tests.rs` runs generation (native, memory and Tippecanoe), `watch` and
`validate` against a real database and decodes the tiles. They skip unless
`TILEFEED_TEST_PG` is set; CI's "PostGIS tests" job sets it, plus
`TILEFEED_REQUIRE_PG`/`TILEFEED_REQUIRE_TIPPECANOE` so nothing skips there:

```bash
docker run -d --name tilefeed-pg -e POSTGRES_HOST_AUTH_METHOD=trust -p 55432:5432 postgis/postgis:16-3.4
TILEFEED_TEST_PG="host=localhost port=55432 user=postgres dbname=postgres" cargo test pg_tests
```

Any change to SQL in `postgis.rs`, `updater.rs` or `sql/setup_notify.sql`
should be covered here: unit tests can't catch a query PostgreSQL rejects.
Each test owns a schema and unique layer names, because every listener
receives every test's notifications.

## Verifying before you push

CI runs these exact commands; a plain `cargo clippy` is weaker than the first one
and will let warnings through that fail the build:

```bash
cargo clippy --all-targets -- -D warnings  # what CI runs — warnings (dead code too) are errors
cargo fmt -- --check
cargo test
```

## Releases

A `v*` tag runs `.github/workflows/release.yml`. The Linux files are linked with
cargo-zigbuild against glibc 2.28 (`GLIBC_FLOOR`), never the runner's glibc, and
`verify-linux` installs each on Rocky 8/9, Amazon Linux 2023, Debian 10/12/13 and
Ubuntu 20.04/24.04 (`scripts/release-smoke-test.sh`) before the release is
created; `build-linux` also runs the unit tests, built the same way, on
debian:10 and rockylinux:8, so they must pass in a plain container (no
PostGIS, no Tippecanoe, read-only checkout). Any change to the release workflow gets a dry run from its branch first,
which builds and verifies everything but publishes nothing:

```bash
gh workflow run release.yml --ref <branch>
```

## Running

```bash
cargo run -- generate              # full tile generation from PostGIS via Tippecanoe
cargo run -- watch                 # watch LISTEN/NOTIFY and apply incremental updates
cargo run -- run                   # generate then watch
cargo run -- serve                 # generate, watch, and serve tiles over HTTP
cargo run -- serve --skip-generate # serve the existing MBTiles without rebuilding
cargo run -- inspect out.mbtiles   # dump MBTiles metadata and stats
cargo run -- export out.mbtiles out.pmtiles  # convert to a PMTiles archive
cargo run -- validate              # check config against database
cargo run -- diff a.mbtiles b.mbtiles  # compare two MBTiles files
cargo run -- -c other.toml watch   # use alternate config file
```

Requires PostgreSQL with PostGIS extension. Tippecanoe is needed for `generate`, and for `run`/`serve` unless `--skip-generate` is passed.

## Docker

```bash
docker compose up              # PostGIS + tilefeed serve
docker compose up --build      # rebuild after code changes
```

## Architecture

**tilefeed** is a PostGIS vector tile pipeline that builds MBTiles, incrementally updates them via PostgreSQL LISTEN/NOTIFY, and optionally serves tiles over HTTP.

### Multi-source model

The config defines `[[sources]]`, each producing an independent MBTiles file with its own layers and zoom range. Under `serve`, the opt-in admin API (`[admin]`, `admin.rs`) adds, replaces and removes sources at runtime. Every running source is an `Arc<LiveSource>` in the `Registry` (`registry.rs`); nothing holds a source across requests except the request using it. Notifications are routed to every source on the notification's channel that has its layer name.

### Data flow

1. **Full generation** (`generator.rs`): For each source: PostGIS → GeoJSON export → Tippecanoe → MBTiles file
2. **Incremental updates** (`updater.rs`): PostgreSQL NOTIFY → debounce window → route to source → query affected features → re-encode MVT → write source's MBTiles
3. **Publishing** (`storage.rs`): copy/upload each source's MBTiles artifact to local path, S3, Mapbox, or custom command backend
4. **HTTP serving** (`server.rs`): Serve tiles at `/{source}/{z}/{x}/{y}.pbf` with ETags and TileJSON
5. **Notifications** (`events.rs`, `webhook.rs`, `server.rs`): Webhook HTTP POST and SSE push to notify frontends of tile changes

### Key modules

- **`main.rs`** — CLI (clap), wires up all components, graceful shutdown (SIGTERM/Ctrl+C)
- **`registry.rs`** — The running sources: `LiveSource` (definition, store, reader, channel, render permits, per-source stats) in a map that is swapped whole on insert/remove, plus `ListenerState`. Replacing or removing a source `retire()`s the old one; a retired source's renders and reads are served but never stored or cached. `route(channel, layer)` is the notification routing; `subscribe()` wakes the listener when sources change.
- **`admin.rs`** — The admin API (`/admin/sources/{id}`, `/admin/health`) on its own listener (TCP or Unix socket), behind a constant-time bearer-token check. A PUT parses and validates with `SourceConfig::validate` (the config file's checks) plus admin rules (id charset, `mbtiles_path` confined to `cache_dir`, `password_env` prefix, unknown keys), prepares everything that can fail, and only then swaps. On-demand admin sources get a new render cache file `on_demand/{id}-{n}.mbtiles` per definition that draws differently (never a reused path: SQLite WAL files of an old open connection would be deleted under the new one); the file is deleted when the last `Arc` of its `LiveSource` drops. Nothing is persisted.
- **`pools.rs`** — Connection pools of sources with their own `database`, keyed by every setting (password as a SHA-256), held weakly so a pool goes with its last source, reaped of idle connections. `[source_pools]` sizes them and sets the connect/query timeouts.
- **`postgis.rs`** — PostGIS reader using `deadpool-postgres` connection pool. Exports GeoJSON, queries features by bounds or ID. Supports filter expressions, multiple geometry columns, and layer validation.
- **`pgtls.rs`** — rustls connector for PostgreSQL (`sslmode`/`sslrootcert`, libpq semantics). Shared by the pool and the LISTEN connection; both are built from `DatabaseConfig::pg_config()`, never from a connection string. tokio-postgres calls `make_tls_connect` for every connection (hostname `""` for Unix sockets, even with TLS disabled), so the connector must never fail on construction — `PgTls` substitutes a placeholder name and `pg_config()` disables TLS for socket hosts.
- **`mbtiles.rs`** — SQLite MBTiles store with WAL mode. Auto-materializes Tippecanoe's `tiles` view into a writable table on open. Includes inspect/diff query methods.
- **`ondemand.rs`** — `Renderer` for `generation_backend = "on_demand"`: `serve` renders a tile the store lacks with `generator::render_tile` (the same function incremental updates use), stores it unless an update committed meanwhile (`MbtilesStore::commit_count`), and never stores empty tiles. Requests for one tile share one render through a `OnceCell` per in-flight tile, keyed by the source `version` and the store's `commit_count` when the request found the tile missing, so a request after a commit (an update, the first LISTEN's drop) never joins, serves or caches a render that read before it (removed by a drop guard, so cancelled requests don't leak entries); renders are bounded by `pool_size` on the renderer's own pool. For these sources the updater drops affected tiles by `TileRange` (`delete_tile_range`, `TileCache::invalidate_ranges`) instead of enumerating and re-encoding them, and `widen_bounds(.., create = true)` gives an initially empty source its `bounds`, outside which nothing is rendered.
- **`memory/`** — `generation_backend = "memory"`, `"auto"` and pre-builds of on-demand sources (`[sources.memory] prebuild_max_zoom`, built as `auto` builds). `load.rs` reads each layer once (one `REPEATABLE READ` read-only transaction, portal batches, WKB via `wkb.rs`) into `store.rs` (Web Mercator world coordinates in chunked arenas, interned properties, an `rstar` R-tree; `Store::bytes()` is what the budget charges). `cut.rs` cuts one tile (exact selection, clip to tile + buffer in `clip.rs`, simplification, the native encoder's property rules and thinning, then up to ten rounds of size reduction below `max_zoom`); `build.rs` walks the quadtree zoom by zoom on a rayon pool with one writer thread, and handles fallback, pre-builds (`spawn_prebuild`, `BuildStatus` in `status.rs`, shown as `state.build` by the admin API) and per-tile renders (`render_tile`, used for on-demand renders and updates of sources drawn by this encoder). `auto_build` there picks the path: `plan.rs` estimates a load before it happens (row counts, the planner's bounding-box estimates, a measured sample), then everything in memory, quadtree chunks loaded one at a time, or tile by tile; a load that goes over budget is freed and re-planned (`switches`). `jobs.rs` sets how many tiles are cut at once from the measured per-tile working memory and the room left (budget, shared limit, `sysmem.rs`: cgroup and `MemAvailable`). `budget.rs` is the process-wide scheduler (`[memory]`: build slots, shared memory reservation, waiting for memory before loading, the cutting pool).
- **`mvt.rs`** — Native MVT/protobuf encoder with geometry simplification (Douglas-Peucker via `geo` crate) and per-zoom property filtering. Uses `prost` with generated code from `vector_tile.proto`.
- **`updater.rs`** — LISTEN/NOTIFY consumer with debounced batching and auto-reconnect with exponential backoff. Groups events by source, deduplicates affected tiles, regenerates concurrently (semaphore-bounded).
- **`server.rs`** — HTTP tile server (axum) with ETag support, TileJSON endpoints (with `bounds`/`center` from `MbtilesStore::bounds()`), CORS, health check, SSE (`GET /events`) for live tile refresh, and the map preview at `GET /` (`src/preview.html`, embedded with `include_str!`; the server only splices in the source list, escaping `</`).
- **`cache.rs`** — In-memory LRU tile cache for `serve` (byte-bounded, optional TTL, caches empty tiles). The updater invalidates the exact tiles it wrote; the server polls each store's `PRAGMA data_version` (changes only on *other* connections' commits) and clears the source on outside writes.
- **`viewport.rs`** — Per-connection SSE filter for `/events?bbox=…&zoom=…&source=…`: parses the viewport (antimeridian, unwrapped longitudes), grows it to the covering tiles at the client's tile zoom, and matches it against each `update_complete` event's `areas`. Events without `areas` and `generate_complete` always pass. The bus (`events.rs`, `EventBus`) numbers every event and keeps the last 256, so `/events?since=` replays what a reconnecting client missed; numbering, history and broadcast share one lock so replay and live stream never overlap or gap. Under an SSE cooldown, a flushed event's id is held below any event still pending, or a resume would skip it. `examples/webhook-sse/demo.rs` includes `events.rs`, `tiles.rs` and `viewport.rs` by `#[path]` (with a stub `postgis::Bounds`), so those three may only import each other and `Bounds`; `cargo test` builds the example and catches a new import.
- **`filewatch.rs`** — Polls each source's `watch_files` (size + mtime; a directory counts the files directly in it) every `[updates] file_poll_secs`, and once a change has stayed the same for a whole poll regenerates the source into `<mbtiles_path>.regen` and swaps it in with `MbtilesStore::replace_contents_from` (ATTACH + one transaction through the open connection; never rename a file under an open store, Windows refuses). Redone up to 3 times if an incremental update committed meanwhile (`commit_count`); the updater in turn re-encodes if a swap happened while it encoded (`replacement_count`). Signatures are captured (`Baseline`) before startup generation; failures retry with backoff. Then clears the cache, publishes if `publish_on_generate`, and sends `GenerateComplete`.
- **`status.rs`** — Each source's update status (`LiveSource::status`, shown as `status` by the admin API and `GET /status` on the tile port for config sources): `pending_updates`, `state`, last change/update/generation. Every routed notification's `UpdateEvent` carries a `Pending` from `SourceStatus::heard()`, and dropping it is what takes it off the count: code that drops an event before its change is in the tiles (dedup in `Held`, deferring low zooms to `LowZooms`, letting held updates go to a catch-up's `Catchup::owed`) must move its `Pending` along (`Pending::absorb`) instead. Record `updated`/`generated` before the events' `Pending`s drop. A PUT keeping the tiles shares the old `Arc<SourceStatus>`; one with new tiles gets `successor()` (shared count, fresh times).
- **`events.rs`** — Shared event types (`TileEvent` enum) and broadcast channel for fan-out to webhook and SSE consumers. Supports event merging during cooldown windows.
- **`webhook.rs`** — Webhook notifier with HMAC-SHA256 signing, retry with exponential backoff, and optional trailing-edge cooldown/throttle per source.
- **`metrics.rs`** — Prometheus registry (counters, gauges, histograms) and text exposition format, plus a dedicated listener for commands with no tile server. Process-wide singleton via `metrics()`. Labels must stay low-cardinality and must never carry request-supplied values.
- **`storage.rs`** — Publishing abstraction for MBTiles artifact sync to local filesystem, S3 (`aws s3 cp`), Mapbox Studio, or custom shell command.
- **`tiles.rs`** — Tile math: XYZ coordinate ↔ lon/lat bounds conversion, tiles-for-bounds enumeration, quadtree child expansion (`children_within`).
- **`config.rs`** — Config deserialization from TOML + env vars (prefix `TILES_`, `__` between nested keys: `TILES_DATABASE__PASSWORD`). Env values stay strings (no `try_parsing`, which would mangle passwords like `0123`); a new list-typed key outside `[[sources]]` must be added to `ENV_LIST_KEYS` (comma-split), or setting it from the environment fails to load.
- **`pmtiles.rs`** — PMTiles v3 writer: Hilbert tile IDs, varint directories with leaf fallback, content dedup and run collapsing. Archives are verified by re-reading before `export` reports success.
- **`inspect.rs`** — MBTiles inspection (metadata, tile counts per zoom, sizes).
- **`validate.rs`** — Config validation against database (tables, columns, triggers).
- **`diff.rs`** — MBTiles comparison (added/removed/changed tiles per zoom).

### Important patterns

- **MBTiles uses TMS y-coordinates** (flipped from XYZ). All `get_tile`/`put_tile` methods handle the conversion: `tms_y = (1 << z) - 1 - y`.
- **WAL mode for SQLite**: Enabled on open for concurrent read/write support.
- **No `.await` while holding MBTiles lock**: The updater pre-computes all tile data (PostGIS queries + MVT encoding) before acquiring the `Arc<Mutex<MbtilesStore>>` lock for batch writes.
- **Tippecanoe creates views, not tables**: The MBTiles `open()` method detects and materializes the `tiles` view into a real table so incremental writes work.
- **Layer→source routing**: `Registry::route(channel, layer)` gives every source on the notification's channel with that layer (derived layers included); each gets the events in its own worker task (`updater.rs`), debounced and applied separately, so one slow source doesn't hold up another. The single listener connection LISTENs/UNLISTENs as the registry's channel set changes.
- **Passwords never leave the process**: `DatabaseConfig` and `SourceDatabaseConfig` have hand-written `Debug` and serialize the password as `[redacted]`; pool labels are `user@host:port/dbname`. Keep it so for any new field holding a secret.
- **Cache races with replaced sources**: the order is retire old → clear its cache → insert new. Anything that stores or caches a tile checks `is_retired()` (and the store's `commit_count`) first, and the in-flight render key includes the source `version` (and the store's `commit_count`). An update batch that ran while its source was replaced is applied again to the successor (`source_worker`), and a served-file source keeps its open store across a replace with the same path, so one file never has two writers.
- **Auto-reconnect**: The LISTEN/NOTIFY listener reconnects with exponential backoff if the PostgreSQL connection drops (`listen`: a connection up `LISTEN_STABLE` starts the backoff over; a connect gives up after `LISTEN_CONNECT_TIMEOUT`, both in `ListenTiming`, shorter in tests). At the first LISTEN on an on-demand source's channel (once per definition, `Workers::hear`), the listener itself drops the tiles its renders stored before (`MbtilesStore::note_unheard`/`heard`, at most `UNHEARD_MAX`, past it a catch-up) and notes a commit so a render in flight stores nothing (`drop_unheard`); the worker then records it as an update (`status.updated`, as `drop_rendered` does) and sends the event (several `Job::Heard` in one batch go through `Heard::merge`, and ones a `regenerate` of a replaced definition drains are kept and handled for its successor, so a catch-up or event is never lost) and starts `serve`'s deferred startup pre-build (`LiveSource::prebuild_when_heard`, `memory::start_prebuilds`). A pre-build's copies are listed like renders (`work::swap_into`), and `drop_unheard` stops one still running under the store lock (`stop_build`: dirty everywhere, cancelled) and sets the flag for one running or done, so no pre-build that read before LISTEN keeps tiles. A definition on a channel LISTENed before that sync on the same connection only clears its list (`Workers::hear`'s `already`), so its pre-build carries on. `Job::Heard` carries `Told { version, store }`, and `hear` applies it only to that definition or to one that replaced it on the same store (`Told::is_for`; `Told::then` merges a batch). `stop_build` returns the `Start` the replacement uses, so an admin reset (`BuildStatus::is_reset`) that hadn't ended starts again as one (`LiveSource::prebuild_when_heard_with`). An admin PUT never reuses an on-demand store across a `channel` change. Tiles it didn't draw (an earlier run's under `serve --skip-generate`) stay.
- **One route parameter per path segment**: axum rejects patterns like `/{y}.pbf` or `/{source}.json` at startup (a panic, inside the spawned server task). File extensions are captured as part of the parameter and parsed in the handler.
- **PMTiles tile IDs are XYZ, MBTiles rows are TMS**: `all_tile_coords()` returns TMS rows and pairs with `get_tile_raw_tms()`; `get_tile()` takes XYZ and flips internally. Mixing the two silently drops or mis-maps tiles.
- **Native generation walks the quadtree, never the world**: `generate_with_native` starts from the data extent (`get_layer_extent`, union over layers) at `min_zoom` and only expands children of non-empty tiles. Any new per-tile query must keep "child non-empty ⇒ parent non-empty" true (same predicate at every zoom), or pruning will drop tiles. A layer with a deeper `min_zoom` isn't encoded above it, so there it is probed with `layer_has_features_in_bounds` (an `EXISTS`) to decide expansion — never seed a whole extent at a deeper zoom, that is the world scan again.
- **The memory encoder must select what the native one selects**: a row is in a tile when its geometry intersects the tile itself (the buffer only keeps the geometry crossing the edge), derived layers come from the same SQL, thinning uses the same `point_keep` positions and keeps the same first point of each tile (`postgis::first_point_sql` in SQL, `tiles::tile_order` in Rust: one quadkey, kept in step by `first_points_are_the_same_in_sql_and_rust`; in SQL a tile of `postgis::WALK_ABOVE` rows or more walks the quadtree through an indexed 4326/3857 table column (an index whose operator class answers `&&`: not `gist_geometry_ops_nd` or SP-GiST's 3-D/n-D) instead of scanning, with the walk and the scan in one scalar subquery so a parallel plan runs only one, `big_tiles_walk_and_run_one_branch`; chosen from the rows the tile loads that are in the tile's own square, not the load's box with its margin, within `[sources.memory] bounds`, multipoints by an exact test, not their box), and the walk descends on the same rule. `memory_matches_native_tile_for_tile` compares every tile's features between the two backends, and `auto_matches_native_in_memory_by_chunks_and_tile_by_tile` does it for every `auto` path (budgets and estimates forced through `plan::test::set`); differences that are intended are listed in `docs/memory-backend.md`. Tile positions go through `tiles::lonlat_to_world`/`world_to_tile_units` in both, so a point lands on the same unit.
- **A pre-build never overwrites newer tiles**: the updater marks changed areas dirty on the running `BuildStatus` (`mark_dirty`), and `LiveSink` skips dirty tiles. It commits with `commit_build_transaction`, which doesn't bump `commit_count`, so on-demand renders running beside it still store their tiles.
- **Tile cache invalidation follows every MBTiles write**: any new code path that writes tiles while `serve` runs must call `TileCache::invalidate` (exact tiles) or `clear_source` *after* committing, through the shared store connection (a separate connection is treated as an outside writer and clears the whole source). The one exception is an on-demand render: it writes a tile that was a cache miss, and the handler caches it under the generation it looked up before reading. A cache miss returns the generation via `TileCache::lookup` before the store read, so a read that straddles the commit can't re-cache the old tile.
- **Checkpoint before publishing**: stores run in WAL mode, so call `MbtilesStore::checkpoint()` before any code hands the `.mbtiles` path to the publisher, or the copy misses commits still in the `-wal`.
- **MBTiles `bounds` metadata only grows**: native generation writes it from the data extent, and the updater calls `MbtilesStore::widen_bounds` with each batch's `areas` inside the write transaction. Like `areas`, it is never narrowed (a delete leaves it as it was).
- **Update events say where they changed**: emit `UpdateComplete` with `.with_areas(...)` (bbox + the layer's zoom range per changed geometry, old and new). Without areas the viewport filter has to send the event to every client. Areas may only ever be widened when merged or compacted — narrowing one makes a client miss a visible change.
- **Feature ids go through `IdKind`** (`postgis.rs`): a query that selects a feature's MVT id uses `PostgisReader::feature_id_sql` (the bare column for `smallint`/`integer`/`bigint`, so their queries and ids never change; `hashed_id_sql`, 53 bits of `hashtextextended` of `IdKind::key_sql`, for any other type), never the bare `id_column`, or a uuid or text id is drawn as 0. The key is the id's text in a form the same in every session (dates and timestamps through `to_jsonb`, a `timestamptz` at UTC), and `sql/setup_notify.sql` sends exactly that, deciding by the type under any domains: change one only with the other (`notified_ids_are_the_keys_tilefeed_hashes`), and hash or thin by the key, never `id::text`. The id kind resolves domains at any depth (a recursive walk of `typbasetype`). Only `STABLE_KEY_ID_TYPES` (an allowlist of `pg_catalog` base types, matched with the type's schema, never the bare `typname`: a non-`pg_catalog` base is `schema.typname` in `IdKind::Hashed`), enums and the `citext` extension's own type (by `pg_depend`, in the extension's schema) have a key the same in every session (`IdKind::has_stable_key`, decided in `id_kind`); `validate` reports every other id type, with the reason from the catalog (`unstable_id_reason`): session-dependent scalars, arrays/ranges/multiranges/composites, `reg*` and no `=` are issues (exit 1), an unknown type (or a failed lookup) a warning (`LayerChecks::warnings`), which must not fail `validate`: configs that worked keep passing. Extend the allowlist only for a type whose text never depends on a setting. Looking rows up by notification id goes through `get_feature_bounds`, which compares in the column's own type (`feature_bounds_sql`: the index is used) and never fails a batch on one id the type rejects (decided by casting each id alone: any other data error, a filter's division by zero, fails the batch). Every id expression quotes the column with `quote_ident`. Notification ids are text (`UpdateEvent::feature_id`, `None` for NULL); the notify function sends integers as JSON numbers, others as strings. The id kind comes from the catalog, not the config, so the build work file records it (`feature_ids` meta, `PostgisReader::id_schemes`) and a resume under another kind starts over; `forget_columns` clears it with the SRIDs.
- **Geometry reaches EPSG:4326 only through `LayerConfig::to_4326` / `col_4326`**: never write `ST_Transform(col, 4326)` directly. It applies the layer's `srid` to geometries stored with SRID 0 (only to those: a stored SRID always wins), which a bare `ST_Transform` rejects.
- **Server tests build the production router**: `build_router()` is what both `start_server` and the tests use. Tests must never declare their own route patterns — a test harness that did exactly that hid a startup panic through two releases.
- **Tests that make a tile request panic hold `metrics::REQUEST_PANICS_TEST_LOCK`**: `tilefeed_tile_request_panics_total` is process-wide, and a test that counts panics exactly would count a concurrent test's too.

### Config (`config.toml`)

Sources are defined under `[[sources]]` with: `name`, `mbtiles_path`, `min_zoom`, `max_zoom`, `generation_backend`, `watch_files`.
Layers within each source are defined under `[[sources.layers]]` with: `name`, `table`, `schema`, `geometry_column`, `geometry_columns`, `id_column`, `srid`, `properties`, `filter`, `simplify_tolerance`, `property_rules`, `generate_label_points`, `label_point_method`, `label_point_column`, `generate_boundary_lines`, `min_zoom`, `max_zoom` (per-layer zoom range inside the source's; derived layers inherit it; validated by `AppConfig::validate()` in `load_config`). The `name` field must match the trigger argument in `sql/setup_notify.sql`.
Database settings live under `[database]` (`host`, `port`, `user`, `password`, `password_env` (read into `password` by `load_config`), `dbname`, `pool_size`, `sslmode`, `sslrootcert`, `statement_timeout_ms`, `application_name`, `jit`). Every new connection runs `DatabaseConfig::session_setup` (`SET jit = off` unless `jit = true`) through `postgis::set_up_session`: the pools' `post_create` hook (`postgis::with_session_setup`) and `updater::connect_listener`. Never as a startup option: poolers reject unknown ones and PostgreSQL 10 has no `jit`.
Incremental settings live under `[updates]` (`debounce_ms`, `worker_concurrency`, `listen`, `file_poll_secs`).
Publishing settings live under `[publish]` (`backend`, `destination`, `command`, `args`, `publish_on_generate`, `publish_on_update`).
HTTP serve settings live under `[serve]` (`host`, `port`, `cors_origins`, `max_age_secs`, `preview`, `public_url`), the tile cache under `[serve.cache]` (`enabled`, `max_size_mb`, `ttl_secs`).
Metrics settings live under `[metrics]` (`enabled`, `path`, `host`, `port`).
Webhook settings live under `[webhook]` (`urls`, `secret`, `cooldown_secs`, `timeout_ms`, `retry_count`, `on_generate`, `on_update`).

### Database setup

`sql/setup_notify.sql` installs a PostgreSQL trigger function (`notify_tile_update`) that sends JSON payloads on INSERT/UPDATE/DELETE. Each table needs its own trigger with the layer name as argument, plus the layer's `srid` as an optional second argument when its geometries have SRID 0 (without it an SRID-0 row notifies without `old_bounds`; the write still succeeds).
